use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use globset::GlobBuilder;

use crate::file_lock::with_file_lock as with_permissions_file_lock;

use super::normalize::{
    is_non_compound_path_prefix, is_path_bearing_tool, rules_have_same_scope,
};
use super::{
    default_permissions_path, PermissionAction, PermissionRule, PermissionStore, PermissionsFile,
};

impl PermissionStore {
    pub fn new(rules: Vec<PermissionRule>, user_rules_path: Option<PathBuf>) -> Self {
        Self {
            user_rules_path,
            rules,
            workspace_deny_rules: Vec::new(),
            session_rules: Vec::new(),
            load_error: None,
            glob_cache: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Loads permissions from disk:
    /// 1. Global user rules at `~/.mehh/agent/permissions.json`
    /// 2. Workspace rules at `<cwd>/.mehh/permissions.json` (only if `trusted` is true)
    ///
    /// Fails closed on unresolvable home directory, non-`NotFound` I/O errors,
    /// invalid UTF-8, or malformed JSON.
    pub fn load(cwd: &Path, trusted: bool) -> Result<Self> {
        let user_path = default_permissions_path()?;
        let ws_path = if trusted {
            Some(cwd.join(".mehh").join("permissions.json"))
        } else {
            None
        };
        Self::load_from_paths(&user_path, ws_path.as_deref())
    }

    /// Loads global user rules from `user_path` and optional trusted workspace rules
    /// from `ws_path`, keeping workspace `NeverAllow` rules isolated.
    pub fn load_from_paths(user_path: &Path, ws_path: Option<&Path>) -> Result<Self> {
        let rules = Self::read_rules_from_file(user_path)?.unwrap_or_default();
        let workspace_deny_rules = match ws_path {
            Some(ws) => Self::read_rules_from_file(ws)?
                .unwrap_or_default()
                .into_iter()
                .filter(|r| r.action == PermissionAction::NeverAllow)
                .collect(),
            None => Vec::new(),
        };

        Ok(Self {
            user_rules_path: Some(user_path.to_path_buf()),
            rules,
            workspace_deny_rules,
            session_rules: Vec::new(),
            load_error: None,
            glob_cache: Arc::new(Mutex::new(HashMap::new())),
        })
    }

    pub(super) fn read_rules_from_file(path: &Path) -> Result<Option<Vec<PermissionRule>>> {
        let raw = match std::fs::read_to_string(path) {
            Ok(s) => s,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => {
                return Err(e).with_context(|| {
                    format!("Failed to read permissions file '{}'", path.display())
                });
            }
        };

        let clean = mehh_ai::strip_utf8_bom(&raw);
        let file: PermissionsFile = serde_json::from_str(clean)
            .with_context(|| format!("Failed to parse permissions JSON in '{}'", path.display()))?;

        // A malformed glob (or malformed URL arg_prefix on web_fetch) would
        // silently turn a NeverAllow rule into a no-op during evaluate().
        // Reject the whole file instead so load_fail_closed can substitute a deny-all store.
        let source = format!("permissions file '{}'", path.display());
        for rule in &file.rules {
            Self::validate_permission_rule(rule, &source)?;
        }

        Ok(Some(file.rules))
    }

    pub(crate) fn validate_permission_rule(rule: &PermissionRule, source: &str) -> Result<()> {
        if rule.tool_name != rule.tool_name.trim() {
            anyhow::bail!(
                "Rule tool_name cannot have leading or trailing whitespace in {}",
                source
            );
        }
        if rule.tool_name.is_empty() {
            anyhow::bail!("Rule tool_name cannot be empty in {}", source);
        }
        if let Some(ref prefix) = rule.arg_prefix {
            if prefix.trim().is_empty() {
                anyhow::bail!("Rule arg_prefix cannot be empty or whitespace-only in {}", source);
            }
        }
        if let Some(ref pattern) = rule.path_glob {
            if pattern.trim().is_empty() {
                anyhow::bail!("Rule path_glob cannot be empty or whitespace-only in {}", source);
            }
            if rule.tool_name != "*" && !is_path_bearing_tool(&rule.tool_name) {
                anyhow::bail!(
                    "Rule path_glob is only valid for path-bearing tools or '*', got '{}' in {}",
                    rule.tool_name,
                    source
                );
            }
            GlobBuilder::new(pattern)
                .case_insensitive(cfg!(windows))
                .literal_separator(true)
                .build()
                .with_context(|| format!("Invalid path_glob '{}' in {}", pattern, source))?;
        }
        if rule.tool_name.eq_ignore_ascii_case("web_fetch") {
            if let Some(ref prefix) = rule.arg_prefix {
                mehh_ai::http_safety::normalize_and_validate_http_url(prefix).map_err(|err| {
                    anyhow::anyhow!("Invalid URL arg_prefix '{}' in {}: {err}", prefix, source)
                })?;
            }
        }
        if mehh_execpolicy::is_shell_tool(&rule.tool_name) {
            if let Some(ref prefix) = rule.arg_prefix {
                let dialect = mehh_execpolicy::ShellDialect::for_tool(&rule.tool_name);
                let eval = mehh_execpolicy::check_prefix_for_dialect(prefix, prefix, dialect);
                if !eval.safe_parse || !eval.all_covered {
                    anyhow::bail!(
                        "Invalid or compound shell arg_prefix '{}' in {}",
                        prefix,
                        source
                    );
                }
            }
        } else if rule.tool_name == "*" {
            if let Some(ref prefix) = rule.arg_prefix {
                let valid_url =
                    mehh_ai::http_safety::normalize_and_validate_http_url(prefix).is_ok();
                let valid_shell = [
                    mehh_execpolicy::ShellDialect::Posix,
                    mehh_execpolicy::ShellDialect::PowerShell,
                    mehh_execpolicy::ShellDialect::Cmd,
                ]
                .into_iter()
                .all(|dialect| {
                    let eval = mehh_execpolicy::check_prefix_for_dialect(prefix, prefix, dialect);
                    eval.safe_parse && eval.all_covered
                });
                if !valid_url && !valid_shell && !is_non_compound_path_prefix(prefix) {
                    anyhow::bail!(
                        "Invalid or compound arg_prefix '{}' for wildcard rule in {}",
                        prefix,
                        source
                    );
                }
            }
        }
        Ok(())
    }

    pub(crate) fn user_rules_path(&self) -> Option<&Path> {
        self.user_rules_path.as_deref()
    }

    pub(crate) fn persist_rule_to_file(path: &Path, rule: &PermissionRule) -> Result<()> {
        with_permissions_file_lock(path, || {
            let mut file_rules = Self::read_rules_from_file(path)?.unwrap_or_default();
            file_rules.retain(|r| !rules_have_same_scope(r, rule));
            file_rules.push(rule.clone());
            let file = PermissionsFile { rules: file_rules };
            let serialized = serde_json::to_string_pretty(&file)?;
            crate::settings::write_file_atomic(path, serialized.as_bytes(), true)
        })
    }

    pub(crate) fn insert_in_memory_rule(&mut self, rule: PermissionRule) {
        self.rules.retain(|r| !rules_have_same_scope(r, &rule));
        self.rules.push(rule);
    }

    pub fn rules(&self) -> &[PermissionRule] {
        &self.rules
    }

    pub fn workspace_deny_rules(&self) -> &[PermissionRule] {
        &self.workspace_deny_rules
    }

    pub fn session_rules(&self) -> &[PermissionRule] {
        &self.session_rules
    }

    pub(crate) fn restore_session_rules(&mut self, rules: Vec<PermissionRule>) {
        self.session_rules = rules;
    }

    pub(crate) fn merge_workspace_denies(&mut self, prev: &[PermissionRule]) {
        for rule in prev {
            if rule.action != PermissionAction::NeverAllow {
                continue;
            }
            // `workspace_deny_rules` only ever holds NeverAllow rules, like
            // `rule` after the filter above, so scope alone decides duplication.
            let already = self
                .workspace_deny_rules
                .iter()
                .any(|r| rules_have_same_scope(r, rule));
            if !already {
                self.workspace_deny_rules.push(rule.clone());
            }
        }
    }

    /// Clears all in-memory session-only rules without touching persisted rules.
    pub fn clear_session_rules(&mut self) {
        self.session_rules.clear();
    }

    /// Appends a new rule and persists it to the user's global `permissions.json`
    /// under an advisory file lock.
    pub fn add_rule(&mut self, rule: PermissionRule) -> Result<()> {
        Self::validate_permission_rule(&rule, "PermissionStore::add_rule")?;
        if let Some(ref path) = self.user_rules_path {
            Self::persist_rule_to_file(path, &rule)?;
        }
        self.insert_in_memory_rule(rule);
        Ok(())
    }

    /// Appends a validated rule for the current session only (no disk persistence).
    /// Kept isolated from global and workspace `NeverAllow` rules.
    pub fn add_session_rule(&mut self, rule: PermissionRule) -> Result<()> {
        Self::validate_permission_rule(&rule, "PermissionStore::add_session_rule")?;
        self.session_rules
            .retain(|r| !rules_have_same_scope(r, &rule));
        self.session_rules.push(rule);
        Ok(())
    }

    /// Fail-closed loader: a corrupt/unreadable permissions file must never
    /// become an empty, permissive store. Deny everything until it is repaired.
    pub fn load_fail_closed(cwd: &Path, trusted: bool) -> Self {
        let user_rules_path = default_permissions_path().ok();
        match Self::load(cwd, trusted) {
            Ok(store) => store,
            Err(err) => Self::deny_all(user_rules_path, format!("{err:#}")),
        }
    }

    pub(super) fn deny_all(user_rules_path: Option<PathBuf>, load_error: String) -> Self {
        Self {
            user_rules_path,
            rules: vec![PermissionRule {
                tool_name: "*".to_string(),
                arg_prefix: None,
                path_glob: None,
                action: PermissionAction::NeverAllow,
            }],
            workspace_deny_rules: Vec::new(),
            session_rules: Vec::new(),
            load_error: Some(load_error),
            glob_cache: Arc::new(Mutex::new(HashMap::new())),
        }
    }
}
