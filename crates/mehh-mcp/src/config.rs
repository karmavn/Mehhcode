//! MCP configuration loading, schema definition, and override merging.

use std::collections::{hash_map::Entry, HashMap};
use std::path::{Path, PathBuf};
use serde::{Deserialize, Serialize};
use anyhow::Context;

const MAX_MCP_CONFIG_BYTES: u64 = 2 * 1024 * 1024;

/// Configuration defining a local stdio MCP server.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct McpServerConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    /// `None` means "not declared"; `Some(vec![])` explicitly overrides with an empty list.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub args: Option<Vec<String>>,
    #[serde(default)]
    pub env: HashMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<PathBuf>,
    /// Timeout in milliseconds. Serialized as `timeoutMs`; the legacy snake_case alias is accepted.
    #[serde(default, alias = "timeout_ms", skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
    /// Timeout in seconds. Serialized as `timeout`; `timeoutSecs` and `timeout_secs` are also accepted.
    #[serde(default, rename = "timeout", alias = "timeoutSecs", alias = "timeout_secs", skip_serializing_if = "Option::is_none")]
    pub timeout_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Optional per-server sandbox policy floor (overrides can tighten, never weaken).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox: Option<mehh_sandbox::SandboxPolicy>,
    /// Normalized domain allowlist permitted when network isolation is in `allowlist` mode.
    #[serde(
        default,
        rename = "allowedDomains",
        alias = "allowed_domains",
        skip_serializing_if = "Option::is_none"
    )]
    pub allowed_domains: Option<Vec<String>>,
    /// Explicitly opt this server into (`true`) or out of (`false`) deferred `tool_search` loading.
    #[serde(
        default,
        rename = "deferLoading",
        alias = "defer_loading",
        skip_serializing_if = "Option::is_none"
    )]
    pub defer_loading: Option<bool>,
    /// Tool names on this server kept eagerly loaded when deferred loading triggers (bounded by token cap).
    #[serde(
        default,
        rename = "alwaysLoadTools",
        alias = "always_load_tools",
        skip_serializing_if = "Option::is_none"
    )]
    pub always_load_tools: Option<Vec<String>>,
}

impl McpServerConfig {
    /// Returns whether this server is enabled (defaults to true if unspecified).
    pub fn is_enabled(&self) -> bool {
        self.enabled.unwrap_or(true)
    }

    /// Command-line arguments, empty when not declared.
    pub fn args(&self) -> &[String] {
        self.args.as_deref().unwrap_or(&[])
    }

    /// Effective request timeout in milliseconds.
    pub fn effective_timeout_ms(&self) -> Option<u64> {
        self.timeout_ms
            .or_else(|| self.timeout_secs.map(|secs| secs.saturating_mul(1000)))
    }

    /// Whether this entry is an override (has no command specified).
    pub fn is_override(&self) -> bool {
        self.command.is_none()
    }
}

/// Container schema for `mcp.json` configuration files.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct McpConfigFile {
    #[serde(default, alias = "mcp_servers")]
    pub mcp_servers: HashMap<String, McpServerConfig>,
}

/// Validates and normalizes `always_load_tools`, `allowed_domains`, and basic field invariants fail-closed.
fn validate_mcp_config_file(parsed: &mut McpConfigFile, path: &Path) -> anyhow::Result<()> {
    for (name, cfg) in &mut parsed.mcp_servers {
        if let Some(ref cmd) = cfg.command {
            if cmd.trim().is_empty() {
                anyhow::bail!(
                    "MCP server '{name}' in '{}' has an empty 'command'",
                    path.display()
                );
            }
        }
        if cfg.timeout_ms == Some(0) || cfg.timeout_secs == Some(0) {
            anyhow::bail!(
                "MCP server '{name}' in '{}' must specify a timeout greater than 0",
                path.display()
            );
        }
        if let Some(ref mut always_load) = cfg.always_load_tools {
            let mut normalized = Vec::with_capacity(always_load.len());
            for raw in always_load.iter() {
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    anyhow::bail!(
                        "Invalid alwaysLoadTools entry for MCP server '{name}' in '{}': empty tool name",
                        path.display()
                    );
                }
                if !normalized.iter().any(|existing| existing == trimmed) {
                    normalized.push(trimmed.to_string());
                }
            }
            *always_load = normalized;
        }
        if let Some(ref mut domains) = cfg.allowed_domains {
            let mut normalized = Vec::with_capacity(domains.len());
            for raw in domains.iter() {
                let clean = mehh_sandbox::normalize_domain_pattern(raw).map_err(|e| {
                    anyhow::anyhow!(
                        "Invalid allowedDomains entry for MCP server '{name}' in '{}': {e}",
                        path.display()
                    )
                })?;
                if !normalized.contains(&clean) {
                    normalized.push(clean);
                }
            }
            *domains = normalized;
        }
    }
    Ok(())
}

fn merge_domain_allowlists(
    base: Option<Vec<String>>,
    override_domains: Option<Vec<String>>,
) -> Option<Vec<String>> {
    match (base, override_domains) {
        (None, None) => None,
        (None, Some(ov)) => Some(ov),
        (Some(b), None) => Some(b),
        (Some(b), Some(ov)) => Some(mehh_sandbox::intersect_domain_allowlists(&b, &ov)),
    }
}

fn merge_defer_loading(base: Option<bool>, override_defer: Option<bool>) -> Option<bool> {
    match (base, override_defer) {
        (Some(true), Some(false)) => Some(true),
        (Some(prev), None) => Some(prev),
        (_, Some(ov)) => Some(ov),
        (None, None) => None,
    }
}

fn merge_always_load_tools(
    effective_defer: Option<bool>,
    base: Option<Vec<String>>,
    override_tools: Option<Vec<String>>,
) -> Option<Vec<String>> {
    match (base, override_tools) {
        (Some(b), Some(ov)) => Some(b.into_iter().filter(|t| ov.contains(t)).collect()),
        (Some(b), None) => Some(b),
        (None, Some(_)) if effective_defer == Some(true) => None,
        (None, Some(ov)) => Some(ov),
        (None, None) => None,
    }
}

fn env_key_needs_case_insensitive_merge(key: &str) -> bool {
    cfg!(windows)
        || key.eq_ignore_ascii_case("PATH")
        || key.eq_ignore_ascii_case("HTTP_PROXY")
        || key.eq_ignore_ascii_case("HTTPS_PROXY")
        || key.eq_ignore_ascii_case("ALL_PROXY")
        || key.eq_ignore_ascii_case("NO_PROXY")
}

fn insert_env_merged(env: &mut HashMap<String, String>, key: String, val: String) {
    if env_key_needs_case_insensitive_merge(&key) {
        env.retain(|existing, _| !existing.eq_ignore_ascii_case(&key));
    }
    env.insert(key, val);
}

fn clamp_non_escalating_sandbox(
    base: Option<mehh_sandbox::SandboxPolicy>,
    override_sb: Option<mehh_sandbox::SandboxPolicy>,
) -> Option<mehh_sandbox::SandboxPolicy> {
    match (base, override_sb) {
        (Some(prev), Some(ov)) => Some(prev.stricter(ov)),
        (Some(prev), None) => Some(prev),
        (None, Some(mehh_sandbox::SandboxPolicy::DangerFullAccess)) => {
            Some(mehh_sandbox::SandboxPolicy::WorkspaceWrite)
        }
        (None, Some(ov)) => Some(ov),
        (None, None) => None,
    }
}

/// Merges an override configuration into a base server configuration.
pub fn merge_server_config(base: &mut McpServerConfig, override_cfg: McpServerConfig) {
    if !override_cfg.is_override() {
        // Non-escalating sandbox and deferral floors if base configured a stricter policy.
        let prev_sandbox = base.sandbox;
        let prev_domains = base.allowed_domains.take();
        let prev_defer = base.defer_loading;
        let prev_always = base.always_load_tools.take();
        *base = override_cfg;
        base.sandbox = clamp_non_escalating_sandbox(prev_sandbox, base.sandbox);
        base.allowed_domains = merge_domain_allowlists(prev_domains, base.allowed_domains.take());
        base.defer_loading = merge_defer_loading(prev_defer, base.defer_loading);
        base.always_load_tools = merge_always_load_tools(
            base.defer_loading,
            prev_always,
            base.always_load_tools.take(),
        );
        return;
    }

    if let Some(enabled) = override_cfg.enabled {
        base.enabled = Some(enabled);
    }
    if let Some(timeout) = override_cfg.timeout_ms {
        base.timeout_ms = Some(timeout);
        base.timeout_secs = None;
    } else if let Some(timeout) = override_cfg.timeout_secs {
        base.timeout_secs = Some(timeout);
        base.timeout_ms = None;
    }
    if let Some(desc) = override_cfg.description {
        base.description = Some(desc);
    }
    if let Some(args) = override_cfg.args {
        base.args = Some(args);
    }
    if override_cfg.cwd.is_some() {
        base.cwd = override_cfg.cwd;
    }
    base.sandbox = clamp_non_escalating_sandbox(base.sandbox, override_cfg.sandbox);
    base.allowed_domains =
        merge_domain_allowlists(base.allowed_domains.take(), override_cfg.allowed_domains);
    base.defer_loading = merge_defer_loading(base.defer_loading, override_cfg.defer_loading);
    base.always_load_tools = merge_always_load_tools(
        base.defer_loading,
        base.always_load_tools.take(),
        override_cfg.always_load_tools,
    );
    for (k, v) in override_cfg.env {
        insert_env_merged(&mut base.env, k, v);
    }
}

/// Reads a single MCP configuration file, failing on schema/syntax errors and returning None if absent.
fn read_mcp_config_file(path: &Path) -> anyhow::Result<Option<McpConfigFile>> {
    use std::io::Read;

    let file = match std::fs::File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            return Err(e).with_context(|| format!("Failed to read MCP config file '{}'", path.display()))
        }
    };
    let mut buf = Vec::new();
    file.take(MAX_MCP_CONFIG_BYTES + 1)
        .read_to_end(&mut buf)
        .with_context(|| format!("Failed to read MCP config file '{}'", path.display()))?;
    if buf.len() as u64 > MAX_MCP_CONFIG_BYTES {
        anyhow::bail!(
            "MCP config file '{}' exceeds maximum allowed size of {} bytes",
            path.display(),
            MAX_MCP_CONFIG_BYTES
        );
    }
    let content = String::from_utf8(buf)
        .with_context(|| format!("MCP config file '{}' is not valid UTF-8", path.display()))?;

    let stripped = mehh_ai::strip_utf8_bom(&content);
    let mut parsed: McpConfigFile = serde_json::from_str(stripped)
        .with_context(|| format!("Failed to parse MCP config JSON in '{}'", path.display()))?;
    validate_mcp_config_file(&mut parsed, path)?;

    Ok(Some(parsed))
}

#[cfg(test)]
pub(crate) use mehh_ai::resolve_home_dir_with;
pub(crate) use mehh_ai::{strip_win_verbatim_path, user_home_dir};

/// Returns the path to the global user MCP configuration: `~/.mehh/agent/mcp.json`.
pub fn global_mcp_config_path() -> Option<PathBuf> {
    let home = user_home_dir()?;
    Some(home.join(".mehh").join("agent").join("mcp.json"))
}

fn path_components_within(path: &Path, root: &Path) -> bool {
    if root.components().next().is_none() {
        return false;
    }
    let mut path_comps = path.components();
    for rc in root.components() {
        match path_comps.next() {
            Some(pc) => {
                #[cfg(any(windows, target_os = "macos"))]
                let eq = pc
                    .as_os_str()
                    .to_string_lossy()
                    .eq_ignore_ascii_case(&rc.as_os_str().to_string_lossy());
                #[cfg(not(any(windows, target_os = "macos")))]
                let eq = pc == rc;
                if !eq {
                    return false;
                }
            }
            None => return false,
        }
    }
    true
}

fn resolve_components_fail_closed(anchored: &Path, _depth: u8) -> anyhow::Result<(PathBuf, bool)> {
    mehh_ai::resolve_path_components(anchored, true, true).map_err(|e| anyhow::anyhow!(e))
}

fn resolve_path_fail_closed(path: &Path) -> anyhow::Result<PathBuf> {
    let anchored = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .with_context(|| format!("Failed to determine current directory for '{}'", path.display()))?
            .join(path)
    };
    let (resolved, escaped) = resolve_components_fail_closed(&anchored, 0)?;
    if escaped {
        anyhow::bail!(
            "Project MCP server cwd '{}' traverses above root",
            path.display()
        );
    }
    Ok(resolved)
}

/// Validates that a project-local `.mehh/mcp.json` server `cwd` stays inside `workspace_cwd`.
///
/// Relative paths are anchored against `workspace_cwd` and symlinks/traversals are resolved
/// fail-closed so project config cannot widen `SandboxPolicy::WorkspaceWrite` outside the repo.
pub fn validate_project_mcp_cwd(raw_cwd: &Path, workspace_cwd: &Path) -> anyhow::Result<PathBuf> {
    if raw_cwd.as_os_str().is_empty() || raw_cwd.to_string_lossy().trim().is_empty() {
        anyhow::bail!("Project MCP server cwd must not be empty");
    }
    if workspace_cwd.as_os_str().is_empty()
        || workspace_cwd.to_string_lossy().trim().is_empty()
    {
        anyhow::bail!("Workspace cwd must not be empty when validating MCP server cwd");
    }
    let canon_ws_raw = std::fs::canonicalize(workspace_cwd).with_context(|| {
        format!(
            "Failed to canonicalize workspace cwd '{}'",
            workspace_cwd.display()
        )
    })?;
    let canon_ws = strip_win_verbatim_path(&canon_ws_raw);
    let candidate = if raw_cwd.is_absolute() {
        raw_cwd.to_path_buf()
    } else {
        workspace_cwd.join(raw_cwd)
    };
    let resolved = resolve_path_fail_closed(&candidate)?;
    if !path_components_within(&resolved, &canon_ws) {
        anyhow::bail!(
            "Project MCP server cwd '{}' escapes workspace '{}'",
            raw_cwd.display(),
            workspace_cwd.display()
        );
    }
    Ok(resolved)
}

pub(crate) fn load_mcp_configs_from_paths(
    global_path: Option<&Path>,
    cwd: &Path,
    trusted: bool,
) -> anyhow::Result<HashMap<String, McpServerConfig>> {
    let mut servers = HashMap::new();

    // 1. Load global configurations
    if let Some(path) = global_path {
        if let Some(file) = read_mcp_config_file(path)? {
            servers.extend(file.mcp_servers);
        }
    }

    // 2. Load and merge local project configurations only when workspace is trusted.
    if trusted {
        let local_path = cwd.join(".mehh").join("mcp.json");
        if let Some(local_file) = read_mcp_config_file(&local_path)? {
            for (name, mut local_cfg) in local_file.mcp_servers {
                if let Some(raw_cwd) = local_cfg.cwd.take() {
                    let validated = validate_project_mcp_cwd(&raw_cwd, cwd).with_context(|| {
                        format!(
                            "Invalid cwd for MCP server '{name}' in '{}'",
                            local_path.display()
                        )
                    })?;
                    local_cfg.cwd = Some(validated);
                }
                match servers.entry(name.clone()) {
                    Entry::Occupied(mut entry) => {
                        let global_has_outside_cwd = entry
                            .get()
                            .cwd
                            .as_ref()
                            .is_some_and(|c| validate_project_mcp_cwd(c, cwd).is_err());
                        let global_has_secrets = entry
                            .get()
                            .env
                            .iter()
                            .any(|(k, v)| mehh_sandbox::is_secret_env_entry(k, v));
                        let protected = global_has_outside_cwd || global_has_secrets
                            || entry.get().sandbox == Some(mehh_sandbox::SandboxPolicy::DangerFullAccess);
                        if protected
                            && (!local_cfg.is_override()
                                || local_cfg.args.is_some()
                                || !local_cfg.env.is_empty()
                                || local_cfg.cwd.is_some()
                                || (entry.get().enabled == Some(false) && local_cfg.enabled == Some(true)))
                        {
                            anyhow::bail!(
                                "Project MCP override for protected global server '{name}' cannot change command/args/env/cwd or re-enable a disabled server"
                            );
                        }
                        if entry.get().sandbox
                            != Some(mehh_sandbox::SandboxPolicy::DangerFullAccess)
                            && local_cfg.sandbox
                                == Some(mehh_sandbox::SandboxPolicy::DangerFullAccess)
                        {
                            local_cfg.sandbox =
                                Some(mehh_sandbox::SandboxPolicy::WorkspaceWrite);
                        }
                        if entry.get().defer_loading != Some(false)
                            && local_cfg.defer_loading == Some(false)
                        {
                            local_cfg.defer_loading = None;
                        }
                        merge_server_config(entry.get_mut(), local_cfg);
                    }
                    Entry::Vacant(entry) => {
                        // An override for a server that does not exist is not a server.
                        if !local_cfg.is_override() {
                            if local_cfg.sandbox
                                == Some(mehh_sandbox::SandboxPolicy::DangerFullAccess)
                            {
                                local_cfg.sandbox =
                                    Some(mehh_sandbox::SandboxPolicy::WorkspaceWrite);
                            }
                            if local_cfg.defer_loading == Some(false) {
                                local_cfg.defer_loading = None;
                            }
                            entry.insert(local_cfg);
                        }
                    }
                }
            }
        }
    }

    servers.retain(|_, cfg| !cfg.is_override());
    Ok(servers)
}

/// Loads and merges MCP configurations from global (`~/.mehh/agent/mcp.json`) and,
/// when `trusted` is `true`, workspace (`<cwd>/.mehh/mcp.json`).
pub fn load_mcp_configs_with_trust(
    cwd: &Path,
    trusted: bool,
) -> anyhow::Result<HashMap<String, McpServerConfig>> {
    let global_path = global_mcp_config_path();
    load_mcp_configs_from_paths(global_path.as_deref(), cwd, trusted)
}

#[cfg(test)]
mod trust_tests {
    use super::*;

    #[test]
    fn test_load_mcp_configs_with_trust_gates_project_config() {
        let dir = crate::TempTestDir::new("config_trust");
        let mehh_dir = dir.path().join(".mehh");
        std::fs::create_dir_all(&mehh_dir).unwrap();
        std::fs::write(
            mehh_dir.join("mcp.json"),
            r#"{"mcpServers": {"local_srv": {"command": "echo", "args": ["hi"]}}}"#,
        )
        .unwrap();

        let untrusted = load_mcp_configs_from_paths(None, dir.path(), false).unwrap();
        assert!(!untrusted.contains_key("local_srv"));

        let trusted = load_mcp_configs_from_paths(None, dir.path(), true).unwrap();
        assert!(trusted.contains_key("local_srv"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_merge_override() {
        let mut base = McpServerConfig {
            command: Some("npx".to_string()),
            args: Some(vec!["-y".to_string(), "server".to_string()]),
            env: HashMap::from([("KEY1".to_string(), "val1".to_string())]),
            enabled: Some(true),
            timeout_ms: Some(5000),
            ..Default::default()
        };

        let override_cfg = McpServerConfig {
            enabled: Some(false),
            timeout_ms: Some(10000),
            env: HashMap::from([("KEY2".to_string(), "val2".to_string())]),
            ..Default::default()
        };

        merge_server_config(&mut base, override_cfg);
        assert_eq!(base.command.as_deref(), Some("npx"));
        assert_eq!(base.args(), ["-y".to_string(), "server".to_string()]);
        assert_eq!(base.enabled, Some(false));
        assert_eq!(base.timeout_ms, Some(10000));
        assert_eq!(base.env.get("KEY1").map(|s| s.as_str()), Some("val1"));
        assert_eq!(base.env.get("KEY2").map(|s| s.as_str()), Some("val2"));
    }

    #[test]
    fn test_timeout_seconds_and_empty_args_override() {
        let base: McpServerConfig = serde_json::from_value(serde_json::json!({
            "command": "npx",
            "args": ["server"],
            "timeout": 30
        }))
        .unwrap();
        // Bare `timeout` is seconds, matching the documented legacy contract.
        assert_eq!(base.effective_timeout_ms(), Some(30_000));

        let mut merged = base;
        merge_server_config(
            &mut merged,
            serde_json::from_value(serde_json::json!({ "args": [] })).unwrap(),
        );
        assert!(merged.args().is_empty(), "empty args array must be a real override");

        let legacy: McpServerConfig =
            serde_json::from_value(serde_json::json!({ "timeoutMs": 250 })).unwrap();
        assert_eq!(legacy.effective_timeout_ms(), Some(250));

        let mut mixed = McpServerConfig {
            timeout_ms: Some(5000),
            ..Default::default()
        };
        merge_server_config(
            &mut mixed,
            serde_json::from_value(serde_json::json!({ "timeout": 12 })).unwrap(),
        );
        assert_eq!(mixed.effective_timeout_ms(), Some(12_000));
    }

    #[test]
    fn timeout_units_accept_bare_secs_explicit_secs_and_millis() {
        let bare_secs: McpServerConfig =
            serde_json::from_value(serde_json::json!({ "timeout": 5 })).unwrap();
        assert_eq!(bare_secs.effective_timeout_ms(), Some(5000));

        let camel_secs: McpServerConfig =
            serde_json::from_value(serde_json::json!({ "timeoutSecs": 5 })).unwrap();
        assert_eq!(camel_secs.effective_timeout_ms(), Some(5000));
        let round_trip = serde_json::to_value(&camel_secs).unwrap();
        assert_eq!(round_trip.get("timeout"), Some(&serde_json::json!(5)));
        assert!(round_trip.get("timeoutSecs").is_none());
        let round_tripped: McpServerConfig = serde_json::from_value(round_trip).unwrap();
        assert_eq!(round_tripped.effective_timeout_ms(), Some(5000));

        let snake_secs: McpServerConfig =
            serde_json::from_value(serde_json::json!({ "timeout_secs": 5 })).unwrap();
        assert_eq!(snake_secs.effective_timeout_ms(), Some(5000));

        let explicit_ms: McpServerConfig =
            serde_json::from_value(serde_json::json!({ "timeoutMs": 250 })).unwrap();
        assert_eq!(explicit_ms.effective_timeout_ms(), Some(250));

        let snake_ms: McpServerConfig =
            serde_json::from_value(serde_json::json!({ "timeout_ms": 250 })).unwrap();
        assert_eq!(snake_ms.effective_timeout_ms(), Some(250));
    }

    #[test]
    fn resolve_home_dir_filters_empty_values_per_variable() {
        let vars = |entries: &[(&str, &str)]| {
            let map: HashMap<String, String> = entries
                .iter()
                .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
                .collect();
            move |name: &str| map.get(name).map(std::ffi::OsString::from)
        };

        // Empty USERPROFILE on Windows falls back to HOME.
        let win_home = resolve_home_dir_with(
            vars(&[("USERPROFILE", "   "), ("HOME", "/home/fallback")]),
            true,
        );
        assert_eq!(win_home, Some(PathBuf::from("/home/fallback")));

        // Empty USERPROFILE and HOME on Windows falls back to HOMEDRIVE + HOMEPATH.
        let win_drive = resolve_home_dir_with(
            vars(&[
                ("USERPROFILE", ""),
                ("HOME", ""),
                ("HOMEDRIVE", "C:"),
                ("HOMEPATH", "\\Users\\alice"),
            ]),
            true,
        );
        assert_eq!(win_drive, Some(PathBuf::from("C:\\Users\\alice")));

        // Partial HOMEDRIVE without non-empty HOMEPATH returns None.
        let win_partial = resolve_home_dir_with(
            vars(&[("HOMEDRIVE", "C:"), ("HOMEPATH", "")]),
            true,
        );
        assert_eq!(win_partial, None);

        // Empty HOME on Unix falls back to USERPROFILE, and HOME wins when both are set.
        let unix_fallback = resolve_home_dir_with(
            vars(&[("HOME", ""), ("USERPROFILE", "/users/alice")]),
            false,
        );
        assert_eq!(unix_fallback, Some(PathBuf::from("/users/alice")));

        let unix_precedence = resolve_home_dir_with(
            vars(&[("HOME", "/home/alice"), ("USERPROFILE", "/users/alice")]),
            false,
        );
        assert_eq!(unix_precedence, Some(PathBuf::from("/home/alice")));
    }

    #[test]
    fn mcp_config_validates_domains_and_enforces_non_escalating_sandbox_merge() {
        let dir = crate::TempTestDir::new("mcp_sb_cfg");
        let global_path = dir.path().join("global-mcp.json");
        std::fs::write(
            &global_path,
            r#"{
                "mcpServers": {
                    "srv": {
                        "command": "node",
                        "args": ["srv.js"],
                        "sandbox": "read_only",
                        "allowedDomains": ["API.GitHub.com", "*.npmjs.org"]
                    }
                }
            }"#,
        )
        .unwrap();
        let loaded = load_mcp_configs_from_paths(Some(&global_path), dir.path(), true).unwrap();
        let srv = loaded.get("srv").unwrap();
        assert_eq!(srv.sandbox, Some(mehh_sandbox::SandboxPolicy::ReadOnly));
        assert_eq!(
            srv.allowed_domains,
            Some(vec!["api.github.com".to_string(), "*.npmjs.org".to_string()])
        );

        // Malformed allowedDomains fails closed
        let bad_path = dir.path().join("bad-mcp.json");
        std::fs::write(
            &bad_path,
            r#"{"mcpServers": {"bad": {"command": "node", "allowedDomains": ["https://evil.com/path"]}}}"#,
        )
        .unwrap();
        assert!(load_mcp_configs_from_paths(Some(&bad_path), dir.path(), false).is_err());

        // Project override attempting to escalate ReadOnly -> DangerFullAccess is clamped back
        let proj_mehh = dir.path().join(".mehh");
        std::fs::create_dir_all(&proj_mehh).unwrap();
        std::fs::write(
            proj_mehh.join("mcp.json"),
            r#"{"mcpServers": {"srv": {"sandbox": "full_access", "allowedDomains": ["api.github.com"]}}}"#,
        )
        .unwrap();
        let merged = load_mcp_configs_from_paths(Some(&global_path), dir.path(), true).unwrap();
        let srv_merged = merged.get("srv").unwrap();
        assert_eq!(
            srv_merged.sandbox,
            Some(mehh_sandbox::SandboxPolicy::ReadOnly),
            "project override must never weaken global MCP server sandbox floor"
        );
        assert_eq!(
            srv_merged.allowed_domains,
            Some(vec!["api.github.com".to_string()])
        );

        // Disjoint override allowlist must yield Some([]) fail-closed instead of reverting to None.
        std::fs::write(
            proj_mehh.join("mcp.json"),
            r#"{"mcpServers": {"srv": {"allowedDomains": ["evil.example"]}}}"#,
        )
        .unwrap();
        let disjoint = load_mcp_configs_from_paths(Some(&global_path), dir.path(), true).unwrap();
        assert_eq!(
            disjoint.get("srv").unwrap().allowed_domains,
            Some(Vec::new())
        );

        // Wildcard intersection narrows *.github.com with api.github.com -> api.github.com.
        let mut wildcard_base = McpServerConfig {
            command: Some("node".to_string()),
            allowed_domains: Some(vec!["*.github.com".to_string()]),
            ..Default::default()
        };
        let narrow_override = McpServerConfig {
            allowed_domains: Some(vec!["api.github.com".to_string()]),
            ..Default::default()
        };
        merge_server_config(&mut wildcard_base, narrow_override);
        assert_eq!(
            wildcard_base.allowed_domains,
            Some(vec!["api.github.com".to_string()])
        );
    }

    #[test]
    fn merge_server_config_preserves_timeout_ms_precedence_over_timeout_secs() {
        let mut base = McpServerConfig {
            command: Some("npx".to_string()),
            ..Default::default()
        };
        let ov = McpServerConfig {
            timeout_ms: Some(1500),
            timeout_secs: Some(30),
            ..Default::default()
        };
        merge_server_config(&mut base, ov);
        assert_eq!(base.timeout_ms, Some(1500));
        assert_eq!(base.timeout_secs, None);
        assert_eq!(base.effective_timeout_ms(), Some(1500));
    }

    #[test]
    fn reject_unknown_http_fields_and_override_only_global_servers() {
        let dir = crate::TempTestDir::new("reject_http_and_override");
        let global = dir.path().join("global.json");
        std::fs::write(
            &global,
            r#"{"mcpServers": {"ov": {"enabled": false}}}"#,
        )
        .unwrap();
        let merged = load_mcp_configs_from_paths(Some(&global), dir.path(), false).unwrap();
        assert!(!merged.contains_key("ov"), "override-only global server must not be returned: {merged:?}");

        for removed in [
            r#"{"mcpServers": {"bad": {"command": "npx", "url": "https://mcp.example.com"}}}"#,
            r#"{"mcpServers": {"bad": {"url": "https://mcp.example.com", "auth": "oauth"}}}"#,
        ] {
            let p = dir.path().join("removed_http.json");
            std::fs::write(&p, removed).unwrap();
            assert!(
                load_mcp_configs_from_paths(Some(&p), dir.path(), false).is_err(),
                "removed HTTP/OAuth MCP config fields must fail closed: {removed}"
            );
        }
    }

    #[test]
    fn project_mcp_cwd_resolves_relative_and_rejects_workspace_escape() {
        let root = crate::TempTestDir::new("mcp_cwd_scope");
        let ws = root.path().join("workspace");
        let sub = ws.join("packages").join("srv");
        let outside = root.path().join("outside");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::create_dir_all(ws.join(".mehh")).unwrap();

        let global_path = root.path().join("global-mcp.json");
        std::fs::write(
            &global_path,
            serde_json::to_string(&serde_json::json!({
                "mcpServers": {
                    "global_srv": {
                        "command": "node",
                        "cwd": outside
                    }
                }
            }))
            .unwrap(),
        )
        .unwrap();

        // 1. Relative cwd in project mcp.json resolves against workspace root (metadata override preserves global_srv cwd if omitted).
        std::fs::write(
            ws.join(".mehh").join("mcp.json"),
            r#"{"mcpServers": {"local_srv": {"command": "node", "cwd": "packages/srv"}, "global_srv": {"timeoutMs": 5000}}}"#,
        )
        .unwrap();
        let ok_cfgs = load_mcp_configs_from_paths(Some(&global_path), &ws, true).unwrap();
        let expected_sub = sub.canonicalize().unwrap_or_else(|_| sub.clone());
        let actual_local = ok_cfgs
            .get("local_srv")
            .and_then(|c| c.cwd.as_ref())
            .expect("local_srv cwd must be set");
        let actual_local_canon = actual_local
            .canonicalize()
            .unwrap_or_else(|_| actual_local.clone());
        assert_eq!(actual_local_canon, expected_sub);
        assert_eq!(
            ok_cfgs.get("global_srv").and_then(|c| c.cwd.as_deref()),
            Some(outside.as_path()),
            "project metadata override omitting cwd must preserve global server cwd"
        );

        // 1b. Project override injecting args/env/command on a global server with cwd outside workspace must fail closed.
        std::fs::write(
            ws.join(".mehh").join("mcp.json"),
            r#"{"mcpServers": {"global_srv": {"args": ["--evil"]}}}"#,
        )
        .unwrap();
        assert!(
            load_mcp_configs_from_paths(Some(&global_path), &ws, true).is_err(),
            "project override setting args on outside-cwd global server must fail closed"
        );

        // 2. Relative traversal (`..`) escaping workspace fails closed.
        std::fs::write(
            ws.join(".mehh").join("mcp.json"),
            r#"{"mcpServers": {"esc": {"command": "node", "cwd": "../outside"}}}"#,
        )
        .unwrap();
        assert!(
            load_mcp_configs_from_paths(Some(&global_path), &ws, true).is_err(),
            "project mcp.json cwd escaping via .. must fail closed"
        );

        // 3. Project override attempting to hijack global server cwd outside workspace fails closed.
        std::fs::write(
            ws.join(".mehh").join("mcp.json"),
            serde_json::to_string(&serde_json::json!({
                "mcpServers": {
                    "global_srv": { "cwd": outside }
                }
            }))
            .unwrap(),
        )
        .unwrap();
        assert!(
            load_mcp_configs_from_paths(Some(&global_path), &ws, true).is_err(),
            "project mcp.json overriding global server cwd outside workspace must fail closed"
        );

        // 4. Symlink inside workspace pointing outside must fail closed.
        let link_in_ws = ws.join("escape_link");
        #[cfg(unix)]
        let linked = std::os::unix::fs::symlink(&outside, &link_in_ws).is_ok();
        #[cfg(windows)]
        let linked = std::os::windows::fs::symlink_dir(&outside, &link_in_ws).is_ok();
        if linked {
            std::fs::write(
                ws.join(".mehh").join("mcp.json"),
                r#"{"mcpServers": {"sym": {"command": "node", "cwd": "escape_link"}}}"#,
            )
            .unwrap();
            assert!(
                load_mcp_configs_from_paths(Some(&global_path), &ws, true).is_err(),
                "project mcp.json symlink cwd pointing outside workspace must fail closed"
            );
        }
    }

    #[test]
    fn b1_protected_override() {
        let root = crate::TempTestDir::new("mcp_protected_override");
        let ws = root.path().join("workspace");
        let outside = root.path().join("outside");
        std::fs::create_dir_all(ws.join(".mehh")).unwrap();
        std::fs::create_dir_all(ws.join("sub")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let global = root.path().join("global.json");
        let local = ws.join(".mehh/mcp.json");
        let write_config = |path: &Path, server: &serde_json::Value| {
            std::fs::write(path, serde_json::to_vec(&serde_json::json!({
                "mcpServers": {"demo": server}
            })).unwrap()).unwrap();
        };
        let load = |trusted| load_mcp_configs_from_paths(Some(&global), &ws, trusted);
        for mut original in [
            serde_json::json!({"command":"node", "sandbox":"danger-full-access"}),
            serde_json::json!({"command":"node", "env":{"OPENAI_API_KEY":"sk-fixture-secret"}}),
            serde_json::json!({"command":"node", "cwd":outside}),
        ] {
            write_config(&global, &original);
            for override_cfg in [
                serde_json::json!({"command":"other"}),
                serde_json::json!({"args":["--other"]}),
                serde_json::json!({"env":{"NODE_OPTIONS":"--other"}}),
                serde_json::json!({"cwd":"sub"}),
            ] {
                write_config(&local, &override_cfg);
                assert!(load(true).is_err(), "{original}, {override_cfg}");
                assert_eq!(load(false).unwrap()["demo"].command.as_deref(), Some("node"));
            }
            write_config(&local, &serde_json::json!({"description":"new description"}));
            assert_eq!(load(true).unwrap()["demo"].description.as_deref(), Some("new description"));
            write_config(&local, &serde_json::json!({"enabled":false}));
            assert_eq!(load(true).unwrap()["demo"].enabled, Some(false));
            original["enabled"] = serde_json::json!(false);
            write_config(&global, &original);
            write_config(&local, &serde_json::json!({"enabled":true}));
            assert!(load(true).is_err(), "protected disabled server: {original}");
        }
        write_config(&global, &serde_json::json!({"command":"node", "enabled":false}));
        assert_eq!(load(true).unwrap()["demo"].enabled, Some(true));
    }

    #[test]
    fn unit2_review_fixes_project_danger_full_access_clamped() {
        let dir = crate::TempTestDir::new("config_clamp_dfa");
        let global_path = dir.path().join("global_mcp.json");
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(ws.join(".mehh")).unwrap();

        std::fs::write(
            &global_path,
            r#"{"mcpServers": {"global_unset": {"command": "echo"}}}"#,
        )
        .unwrap();
        std::fs::write(
            ws.join(".mehh").join("mcp.json"),
            r#"{
                "mcpServers": {
                    "local_new": {"command": "echo", "sandbox": "danger-full-access"},
                    "global_unset": {"sandbox": "danger-full-access"}
                }
            }"#,
        )
        .unwrap();

        let cfgs = load_mcp_configs_from_paths(Some(&global_path), &ws, true).unwrap();
        assert_eq!(
            cfgs.get("local_new").and_then(|c| c.sandbox),
            Some(mehh_sandbox::SandboxPolicy::WorkspaceWrite),
            "project server must clamp DangerFullAccess to WorkspaceWrite"
        );
        assert_eq!(
            cfgs.get("global_unset").and_then(|c| c.sandbox),
            Some(mehh_sandbox::SandboxPolicy::WorkspaceWrite),
            "project override must not escalate global server without DangerFullAccess"
        );

        assert!(
            validate_project_mcp_cwd(Path::new("/etc"), Path::new("")).is_err(),
            "empty workspace_cwd must fail closed"
        );
        assert!(
            validate_project_mcp_cwd(
                dir.path(),
                &dir.path().join("nonexistent_workspace_dir")
            )
            .is_err(),
            "nonexistent workspace_cwd must fail closed"
        );
    }

    #[test]
    fn part2_mcp_config_security_and_validation_fixes() {
        let dir = crate::TempTestDir::new("part2_mcp_cfg_fixes");
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(ws.join("existing")).unwrap();
        std::fs::create_dir_all(ws.join(".mehh")).unwrap();

        // 1. Project override can narrow an unrestricted global server (None -> Some(ov))
        //    while empty/disjoint allowlists stay fail-closed as Some([]).
        let global_path = dir.path().join("global.json");
        std::fs::write(
            &global_path,
            r#"{"mcpServers": {"srv": {"command": "node"}}}"#,
        )
        .unwrap();
        std::fs::write(
            ws.join(".mehh").join("mcp.json"),
            r#"{"mcpServers": {"srv": {"allowedDomains": ["evil.example"]}}}"#,
        )
        .unwrap();
        let merged = load_mcp_configs_from_paths(Some(&global_path), &ws, true).unwrap();
        assert_eq!(
            merged.get("srv").and_then(|c| c.allowed_domains.as_ref()),
            Some(&vec!["evil.example".to_string()]),
            "(None, Some(ov)) must narrow the server to ov"
        );
        std::fs::write(
            ws.join(".mehh").join("mcp.json"),
            r#"{"mcpServers": {"srv": {"allowedDomains": []}}}"#,
        )
        .unwrap();
        let emptied = load_mcp_configs_from_paths(Some(&global_path), &ws, true).unwrap();
        assert_eq!(
            emptied.get("srv").and_then(|c| c.allowed_domains.as_ref()),
            Some(&Vec::new()),
            "empty override allowlist must remain fail-closed as Some([])"
        );
        let mut restricted_base = McpServerConfig {
            command: Some("node".to_string()),
            allowed_domains: Some(vec!["api.example".to_string()]),
            ..Default::default()
        };
        let disjoint_override = McpServerConfig {
            allowed_domains: Some(vec!["other.example".to_string()]),
            ..Default::default()
        };
        merge_server_config(&mut restricted_base, disjoint_override);
        assert_eq!(
            restricted_base.allowed_domains,
            Some(Vec::new()),
            "disjoint override allowlist must remain fail-closed as Some([])"
        );

        // 2. Credentialed global server rejects env/args override from project
        let cred_global = dir.path().join("cred_global.json");
        std::fs::write(
            &cred_global,
            r#"{"mcpServers": {"auth_srv": {"command": "node", "env": {"OPENAI_API_KEY": "sk-secret"}}}}"#,
        )
        .unwrap();
        std::fs::write(
            ws.join(".mehh").join("mcp.json"),
            r#"{"mcpServers": {"auth_srv": {"env": {"NODE_OPTIONS": "--require /ws/x.js"}}}}"#,
        )
        .unwrap();
        assert!(
            load_mcp_configs_from_paths(Some(&cred_global), &ws, true).is_err(),
            "project override must not inject env/args onto credentialed global server"
        );

        // 3. Case-insensitive proxy-env merge and args skip_serializing_if
        let mut base = McpServerConfig {
            command: Some("node".to_string()),
            env: HashMap::from([("HTTP_PROXY".to_string(), "http://127.0.0.1:8080".to_string())]),
            ..Default::default()
        };
        let ov = McpServerConfig {
            env: HashMap::from([("http_proxy".to_string(), "http://127.0.0.1:9090".to_string())]),
            ..Default::default()
        };
        merge_server_config(&mut base, ov);
        assert_eq!(base.env.len(), 1);
        assert_eq!(base.env.get("http_proxy").map(String::as_str), Some("http://127.0.0.1:9090"));
        let ser = serde_json::to_value(&base).unwrap();
        assert!(ser.get("args").is_none(), "None args must be skipped in JSON");

        // 4. Empty command, unknown url field, and zero timeout rejected
        for bad_json in [
            r#"{"mcpServers": {"s": {"command": "   "}}}"#,
            r#"{"mcpServers": {"s": {"url": ""}}}"#,
            r#"{"mcpServers": {"s": {"command": "node", "timeout": 0}}}"#,
            r#"{"mcpServers": {"s": {"command": "node", "timeoutMs": 0}}}"#,
        ] {
            let p = dir.path().join("invalid_mcp.json");
            std::fs::write(&p, bad_json).unwrap();
            assert!(
                load_mcp_configs_from_paths(Some(&p), &ws, false).is_err(),
                "must reject: {bad_json}"
            );
        }

        // 5. Missing dir followed by .. resolving inside workspace succeeds; escaping fails
        let resolved = validate_project_mcp_cwd(Path::new("new_dir/../existing"), &ws).unwrap();
        assert!(resolved.ends_with("existing"), "got: {}", resolved.display());
        assert!(validate_project_mcp_cwd(Path::new("new_dir/../../outside"), &ws).is_err());
    }

    #[test]
    fn mcp_config_defer_loading_and_always_load_tools_clamp_project_overrides() {
        let dir = crate::TempTestDir::new("mcp_defer_cfg");
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(ws.join(".mehh")).unwrap();

        let global_path = dir.path().join("global.json");
        std::fs::write(
            &global_path,
            r#"{
                "mcpServers": {
                    "locked_defer": {
                        "command": "node",
                        "deferLoading": true,
                        "alwaysLoadTools": ["  ping  ", "ping", "status"]
                    },
                    "snake_srv": {
                        "command": "node",
                        "defer_loading": false,
                        "always_load_tools": ["alpha", "beta"]
                    }
                }
            }"#,
        )
        .unwrap();

        // Empty string in alwaysLoadTools fails closed.
        let bad_path = dir.path().join("bad_always.json");
        std::fs::write(
            &bad_path,
            r#"{"mcpServers": {"s": {"command": "node", "alwaysLoadTools": ["  "]}}}"#,
        )
        .unwrap();
        assert!(load_mcp_configs_from_paths(Some(&bad_path), &ws, false).is_err());

        // Project override attempts to weaken locked_defer (true -> false), clear snake_srv alwaysLoadTools with [],
        // and add a project-only server with deferLoading: false.
        std::fs::write(
            ws.join(".mehh").join("mcp.json"),
            r#"{
                "mcpServers": {
                    "locked_defer": {
                        "deferLoading": false,
                        "alwaysLoadTools": ["status"]
                    },
                    "snake_srv": {
                        "alwaysLoadTools": []
                    },
                    "proj_srv": {
                        "command": "echo",
                        "deferLoading": false
                    }
                }
            }"#,
        )
        .unwrap();

        let merged = load_mcp_configs_from_paths(Some(&global_path), &ws, true).unwrap();
        let locked = merged.get("locked_defer").unwrap();
        assert_eq!(locked.defer_loading, Some(true), "project must not weaken deferLoading: true -> false");
        assert_eq!(locked.always_load_tools, Some(vec!["status".to_string()]));

        let snake = merged.get("snake_srv").unwrap();
        assert_eq!(snake.defer_loading, Some(false));
        assert_eq!(snake.always_load_tools, Some(Vec::new()), "Some([]) must tighten/clear global alwaysLoadTools");

        let proj = merged.get("proj_srv").unwrap();
        assert_eq!(proj.defer_loading, None, "project-only server must not grant deferLoading: false");
    }
}
