//! MCP configuration loading, schema definition, and override merging.

use std::collections::{hash_map::Entry, HashMap};
use std::path::{Path, PathBuf};
use serde::{Deserialize, Serialize};
use anyhow::Context;

/// Configuration defining an MCP server (either local stdio process or remote HTTP endpoint).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct McpServerConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    /// `None` means "not declared"; `Some(vec![])` explicitly overrides with an empty list.
    #[serde(default)]
    pub args: Option<Vec<String>>,
    #[serde(default)]
    pub env: HashMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default)]
    pub headers: HashMap<String, String>,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth: Option<String>,
    #[serde(default, rename = "oauthTokenEndpoint", alias = "oauth_token_endpoint", skip_serializing_if = "Option::is_none")]
    pub oauth_token_endpoint: Option<String>,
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

    /// Whether this entry is an override (has no command or url specified).
    pub fn is_override(&self) -> bool {
        self.command.is_none() && self.url.is_none()
    }
}

/// Container schema for `mcp.json` configuration files.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct McpConfigFile {
    #[serde(default, alias = "mcp_servers")]
    pub mcp_servers: HashMap<String, McpServerConfig>,
}

/// Validates and normalizes `allowed_domains` for each server fail-closed.
fn validate_mcp_config_file(parsed: &mut McpConfigFile, path: &Path) -> anyhow::Result<()> {
    for (name, cfg) in &mut parsed.mcp_servers {
        if cfg.command.is_some() && cfg.url.is_some() {
            anyhow::bail!(
                "MCP server '{name}' in '{}' cannot specify both 'command' and 'url'",
                path.display()
            );
        }
        let Some(ref mut domains) = cfg.allowed_domains else {
            continue;
        };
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
    Ok(())
}

fn merge_domain_allowlists(
    base: Option<Vec<String>>,
    override_domains: Option<Vec<String>>,
) -> Option<Vec<String>> {
    match (base, override_domains) {
        (None, None) => None,
        (Some(b), None) => Some(b),
        (None, Some(ov)) => Some(ov),
        (Some(b), Some(ov)) => Some(mehh_sandbox::intersect_domain_allowlists(&b, &ov)),
    }
}

/// Merges an override configuration into a base server configuration.
pub fn merge_server_config(base: &mut McpServerConfig, override_cfg: McpServerConfig) {
    if !override_cfg.is_override() {
        // Non-escalating sandbox floor if base configured a stricter policy.
        let prev_sandbox = base.sandbox;
        let prev_domains = base.allowed_domains.take();
        *base = override_cfg;
        if let Some(prev) = prev_sandbox {
            base.sandbox = Some(match base.sandbox {
                Some(ov) => prev.stricter(ov),
                None => prev,
            });
        }
        base.allowed_domains = merge_domain_allowlists(prev_domains, base.allowed_domains.take());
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
    if let Some(auth) = override_cfg.auth {
        base.auth = Some(auth);
    }
    if let Some(endpoint) = override_cfg.oauth_token_endpoint {
        base.oauth_token_endpoint = Some(endpoint);
    }
    if let Some(args) = override_cfg.args {
        base.args = Some(args);
    }
    if override_cfg.cwd.is_some() {
        base.cwd = override_cfg.cwd;
    }
    if let Some(sb) = override_cfg.sandbox {
        base.sandbox = Some(match base.sandbox {
            Some(prev) => prev.stricter(sb),
            None => sb,
        });
    }
    base.allowed_domains =
        merge_domain_allowlists(base.allowed_domains.take(), override_cfg.allowed_domains);
    for (k, v) in override_cfg.env {
        base.env.insert(k, v);
    }
    for (k, v) in override_cfg.headers {
        base.headers.insert(k, v);
    }
}

/// Reads a single MCP configuration file, failing on schema/syntax errors and returning None if absent.
fn read_mcp_config_file(path: &Path) -> anyhow::Result<Option<McpConfigFile>> {
    let content = match std::fs::read_to_string(path) {
        Ok(c) => c,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            return Err(e).with_context(|| format!("Failed to read MCP config file '{}'", path.display()))
        }
    };

    let stripped = content.strip_prefix('\u{feff}').unwrap_or(&content);
    let mut parsed: McpConfigFile = serde_json::from_str(stripped)
        .with_context(|| format!("Failed to parse MCP config JSON in '{}'", path.display()))?;
    validate_mcp_config_file(&mut parsed, path)?;

    Ok(Some(parsed))
}

fn non_empty_env_os_from<F>(name: &str, mut get_var: F) -> Option<std::ffi::OsString>
where
    F: FnMut(&str) -> Option<std::ffi::OsString>,
{
    get_var(name).filter(|v| !v.to_string_lossy().trim().is_empty())
}

pub(crate) fn resolve_home_dir_with<F>(mut get_var: F, windows_precedence: bool) -> Option<PathBuf>
where
    F: FnMut(&str) -> Option<std::ffi::OsString>,
{
    let home = if windows_precedence {
        non_empty_env_os_from("USERPROFILE", &mut get_var)
            .or_else(|| non_empty_env_os_from("HOME", &mut get_var))
            .or_else(|| {
                let drive = non_empty_env_os_from("HOMEDRIVE", &mut get_var)?;
                let path = non_empty_env_os_from("HOMEPATH", &mut get_var)?;
                let mut combined = drive;
                combined.push(path);
                Some(combined)
            })
    } else {
        non_empty_env_os_from("HOME", &mut get_var)
            .or_else(|| non_empty_env_os_from("USERPROFILE", &mut get_var))
    };
    home.map(PathBuf::from)
}

/// Resolves the user home directory consistently with environment precedence.
pub(crate) fn user_home_dir() -> Option<PathBuf> {
    resolve_home_dir_with(|k| std::env::var_os(k), cfg!(windows))
}

/// Returns the path to the global user MCP configuration: `~/.mehh/agent/mcp.json`.
pub fn global_mcp_config_path() -> Option<PathBuf> {
    let home = user_home_dir()?;
    Some(home.join(".mehh").join("agent").join("mcp.json"))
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
            for (name, local_cfg) in local_file.mcp_servers {
                match servers.entry(name) {
                    Entry::Occupied(mut entry) => {
                        merge_server_config(entry.get_mut(), local_cfg);
                    }
                    Entry::Vacant(entry) => {
                        // An override for a server that does not exist is not a server.
                        if !local_cfg.is_override() {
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

/// Loads MCP configurations in fail-closed mode (global only, project config skipped).
/// Prefer [`load_mcp_configs_with_trust`] when workspace trust has been evaluated.
pub fn load_mcp_configs(cwd: &Path) -> anyhow::Result<HashMap<String, McpServerConfig>> {
    load_mcp_configs_with_trust(cwd, false)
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
    fn reject_both_command_and_url_and_override_only_global_servers() {
        let dir = crate::TempTestDir::new("reject_both_and_override");
        let global = dir.path().join("global.json");
        std::fs::write(
            &global,
            r#"{"mcpServers": {"ov": {"enabled": false}}}"#,
        )
        .unwrap();
        let merged = load_mcp_configs_from_paths(Some(&global), dir.path(), false).unwrap();
        assert!(!merged.contains_key("ov"), "override-only global server must not be returned: {merged:?}");

        let both = dir.path().join("both.json");
        std::fs::write(
            &both,
            r#"{"mcpServers": {"bad": {"command": "npx", "url": "https://mcp.example.com"}}}"#,
        )
        .unwrap();
        assert!(
            load_mcp_configs_from_paths(Some(&both), dir.path(), false).is_err(),
            "config with both command and url must fail validation"
        );
    }
}
