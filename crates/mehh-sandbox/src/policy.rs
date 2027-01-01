use serde::{Deserialize, Serialize};
use std::net::IpAddr;
use std::path::PathBuf;
use std::str::FromStr;

/// Access level granted to a spawned command.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SandboxPolicy {
    /// Read workspace and system, no writes, no network.
    #[serde(alias = "read-only", alias = "readonly", alias = "ro")]
    ReadOnly,
    /// Write only inside `cwd` (plus its own temp area), no network by default.
    #[serde(alias = "workspace-write", alias = "workspacewrite", alias = "workspace", alias = "ws")]
    WorkspaceWrite,
    /// Explicitly opted out. No kernel restrictions are applied.
    #[serde(
        rename = "full_access",
        alias = "danger_full_access",
        alias = "danger-full-access",
        alias = "full-access",
        alias = "fullaccess",
        alias = "full",
        alias = "off"
    )]
    DangerFullAccess,
}

impl SandboxPolicy {
    pub const CLI_HELP: &'static str =
        "Filesystem sandbox policy: full-access, workspace-write, or read-only";

    /// Strictness rank from most restricted (`0`) to unrestricted (`2`).
    pub fn strictness_rank(self) -> u8 {
        match self {
            SandboxPolicy::ReadOnly => 0,
            SandboxPolicy::WorkspaceWrite => 1,
            SandboxPolicy::DangerFullAccess => 2,
        }
    }

    /// Returns whichever policy is strictly more restrictive.
    pub fn stricter(self, other: Self) -> Self {
        if self.strictness_rank() <= other.strictness_rank() {
            self
        } else {
            other
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            SandboxPolicy::ReadOnly => "read_only",
            SandboxPolicy::WorkspaceWrite => "workspace_write",
            SandboxPolicy::DangerFullAccess => "full_access",
        }
    }
}

impl std::fmt::Display for SandboxPolicy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for SandboxPolicy {
    type Err = String;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw.trim().to_ascii_lowercase().replace('-', "_").as_str() {
            "read_only" | "readonly" | "ro" => Ok(SandboxPolicy::ReadOnly),
            "workspace_write" | "workspacewrite" | "workspace" | "ws" => {
                Ok(SandboxPolicy::WorkspaceWrite)
            }
            "full_access" | "fullaccess" | "danger_full_access" | "full" | "off" => {
                Ok(SandboxPolicy::DangerFullAccess)
            }
            other => Err(format!(
                "Invalid sandbox policy '{other}'. Choose: read_only, workspace_write, full_access"
            )),
        }
    }
}

/// Outbound network mode enforced by the sandbox.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NetworkMode {
    /// Outbound network disabled for sandboxed children.
    #[default]
    #[serde(alias = "none", alias = "disabled")]
    Off,
    /// Outbound network routed through the host allowlist + anti-SSRF proxy.
    #[serde(alias = "allow", alias = "proxy", alias = "restricted")]
    Allowlist,
    /// Outbound network allowed without domain filtering.
    #[serde(alias = "on", alias = "open")]
    Full,
}

impl NetworkMode {
    pub const CLI_HELP: &'static str =
        "Network access mode inside sandbox: off, allowlist, or full";

    /// Strictness rank from most restricted (`0`) to unrestricted (`2`).
    pub fn strictness_rank(self) -> u8 {
        match self {
            NetworkMode::Off => 0,
            NetworkMode::Allowlist => 1,
            NetworkMode::Full => 2,
        }
    }

    /// Returns whichever network mode is strictly more restrictive.
    pub fn stricter(self, other: Self) -> Self {
        if self.strictness_rank() <= other.strictness_rank() {
            self
        } else {
            other
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            NetworkMode::Off => "off",
            NetworkMode::Allowlist => "allowlist",
            NetworkMode::Full => "full",
        }
    }
}

impl std::fmt::Display for NetworkMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for NetworkMode {
    type Err = String;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw.trim().to_ascii_lowercase().replace('-', "_").as_str() {
            "off" | "none" | "disabled" => Ok(NetworkMode::Off),
            "allowlist" | "allow" | "proxy" | "restricted" => Ok(NetworkMode::Allowlist),
            "full" | "on" | "open" => Ok(NetworkMode::Full),
            other => Err(format!(
                "Invalid sandbox network mode '{other}'. Choose: off, allowlist, full"
            )),
        }
    }
}

/// Preferred sandbox execution backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SandboxBackendPreference {
    /// Select the strongest native backend available on the current OS.
    #[default]
    Auto,
    /// Require the native OS backend.
    Native,
    /// Disable backend wrapping (only useful with `DangerFullAccess`).
    None,
}

impl SandboxBackendPreference {
    pub const CLI_HELP: &'static str = "Select OS sandbox backend: auto, native, or none";

    /// Strictness rank from disabled (`0`) to required native (`2`).
    pub fn strictness_rank(self) -> u8 {
        match self {
            SandboxBackendPreference::None => 0,
            SandboxBackendPreference::Auto => 1,
            SandboxBackendPreference::Native => 2,
        }
    }

    /// Returns whichever backend preference is strictly more restrictive.
    pub fn stricter(self, other: Self) -> Self {
        if self.strictness_rank() >= other.strictness_rank() {
            self
        } else {
            other
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            SandboxBackendPreference::Auto => "auto",
            SandboxBackendPreference::Native => "native",
            SandboxBackendPreference::None => "none",
        }
    }
}

impl std::fmt::Display for SandboxBackendPreference {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for SandboxBackendPreference {
    type Err = String;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw.trim().to_ascii_lowercase().replace('-', "_").as_str() {
            "auto" | "default" => Ok(SandboxBackendPreference::Auto),
            "native" | "os" | "strict" => Ok(SandboxBackendPreference::Native),
            "none" | "off" | "disabled" => Ok(SandboxBackendPreference::None),
            other => Err(format!(
                "Invalid sandbox backend '{other}'. Choose: auto, native, none"
            )),
        }
    }
}

/// Complete sandbox configuration shared across runtime tools, MCP stdio servers, and UI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct SandboxConfig {
    pub policy: SandboxPolicy,
    pub network: NetworkMode,
    pub allowed_domains: Vec<String>,
    pub denied_domains: Vec<String>,
    pub extra_writable_roots: Vec<PathBuf>,
    pub strict: bool,
    pub redact_secrets: bool,
    pub audit_log: bool,
    pub backend: SandboxBackendPreference,
}

impl Default for SandboxConfig {
    fn default() -> Self {
        Self {
            policy: SandboxPolicy::WorkspaceWrite,
            network: NetworkMode::Off,
            allowed_domains: Vec::new(),
            denied_domains: Vec::new(),
            extra_writable_roots: Vec::new(),
            strict: false,
            redact_secrets: true,
            audit_log: true,
            backend: SandboxBackendPreference::Auto,
        }
    }
}

/// What isolation is really in force for a spawn.
#[must_use]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SandboxStatus {
    Active { backend: String },
    Partial { backend: String, limitation: String },
    Degraded { reason: String },
}

impl SandboxStatus {
    pub fn active(backend: impl Into<String>) -> Self {
        Self::Active {
            backend: backend.into(),
        }
    }

    pub fn partial(backend: impl Into<String>, limitation: impl Into<String>) -> Self {
        Self::Partial {
            backend: backend.into(),
            limitation: limitation.into(),
        }
    }

    pub fn degraded(reason: impl Into<String>) -> Self {
        Self::Degraded {
            reason: reason.into(),
        }
    }

    pub fn degraded_reason(&self) -> Option<&str> {
        match self {
            SandboxStatus::Active { .. } | SandboxStatus::Partial { .. } => None,
            SandboxStatus::Degraded { reason } => Some(reason.as_str()),
        }
    }

    pub fn limitation(&self) -> Option<&str> {
        match self {
            SandboxStatus::Partial { limitation, .. } => Some(limitation.as_str()),
            SandboxStatus::Active { .. } | SandboxStatus::Degraded { .. } => None,
        }
    }

    pub fn backend_name(&self) -> Option<&str> {
        match self {
            SandboxStatus::Active { backend } | SandboxStatus::Partial { backend, .. } => {
                Some(backend.as_str())
            }
            SandboxStatus::Degraded { .. } => None,
        }
    }

    pub fn is_active(&self) -> bool {
        matches!(self, SandboxStatus::Active { .. })
    }

    pub fn is_enforced(&self) -> bool {
        matches!(
            self,
            SandboxStatus::Active { .. } | SandboxStatus::Partial { .. }
        )
    }
}

pub(crate) fn is_numeric_or_hex_ip_like(host: &str) -> bool {
    let trimmed = host.trim().trim_end_matches('.');
    let last = trimmed.rsplit('.').next().unwrap_or(trimmed);
    if last.is_empty() {
        return false;
    }
    if last.bytes().all(|b| b.is_ascii_digit()) {
        return true;
    }
    if let Some(hex) = last.strip_prefix("0x").or_else(|| last.strip_prefix("0X")) {
        return !hex.is_empty() && hex.bytes().all(|b| b.is_ascii_hexdigit());
    }
    false
}

/// Validates and normalizes an allowlist domain pattern (`example.com` or `*.example.com`).
///
/// Rejects schemes, paths, ports, bare wildcards, multi-wildcards, and raw IP literals.
pub fn normalize_domain_pattern(raw: &str) -> Result<String, String> {
    let raw_trimmed = raw.trim();
    let single_dot_stripped = raw_trimmed.strip_suffix('.').unwrap_or(raw_trimmed);
    let trimmed = single_dot_stripped.to_ascii_lowercase();
    if trimmed.is_empty() {
        return Err("Domain pattern must not be empty".to_string());
    }
    if trimmed.len() > 253 {
        return Err(format!(
            "Invalid domain pattern '{raw}': hostname exceeds 253 characters"
        ));
    }
    if trimmed.contains("://")
        || trimmed.contains('/')
        || trimmed.contains('?')
        || trimmed.contains('#')
        || trimmed.contains(':')
        || trimmed.chars().any(char::is_whitespace)
    {
        return Err(format!(
            "Invalid domain pattern '{raw}': specify only a hostname or '*.domain' without scheme, port, or path"
        ));
    }

    if trimmed.parse::<IpAddr>().is_ok() || is_numeric_or_hex_ip_like(&trimmed) {
        return Err(format!(
            "Invalid domain pattern '{raw}': raw IP addresses are not allowed"
        ));
    }

    let (wildcard, host_part) = if let Some(rest) = trimmed.strip_prefix("*.") {
        (true, rest)
    } else if trimmed.contains('*') {
        return Err(format!(
            "Invalid domain pattern '{raw}': '*' is only permitted as a single leading '*.' label"
        ));
    } else {
        (false, trimmed.as_str())
    };

    if host_part.contains('*') {
        return Err(format!(
            "Invalid domain pattern '{raw}': multiple wildcards are not allowed"
        ));
    }

    let labels: Vec<&str> = host_part.split('.').collect();
    if wildcard && labels.len() < 2 {
        return Err(format!(
            "Invalid wildcard domain '{raw}': require at least two domain labels after '*.'"
        ));
    }
    if labels.len() < 2 || labels.last() == Some(&"localhost") {
        // Reject single-label hostnames and `.localhost` subdomains; both bypass public DNS scoping.
        return Err(format!(
            "Invalid domain pattern '{raw}': must be a qualified hostname"
        ));
    }

    for label in &labels {
        if label.is_empty()
            || label.len() > 63
            || label.starts_with('-')
            || label.ends_with('-')
            || !label
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        {
            return Err(format!(
                "Invalid hostname label '{label}' in domain pattern '{raw}'"
            ));
        }
    }

    Ok(trimmed)
}

/// Checks whether a normalized or raw hostname matches a normalized allowlist/denylist pattern.
pub fn domain_matches_pattern(host: &str, pattern: &str) -> bool {
    let raw_host = host
        .trim()
        .trim_start_matches('[')
        .trim_end_matches(']');
    let norm_host = raw_host
        .strip_suffix('.')
        .unwrap_or(raw_host)
        .to_ascii_lowercase();
    let raw_pat = pattern.trim();
    let norm_pat = raw_pat
        .strip_suffix('.')
        .unwrap_or(raw_pat)
        .to_ascii_lowercase();
    if norm_host.is_empty()
        || norm_pat.is_empty()
        || norm_host.starts_with('.')
        || norm_host.ends_with('.')
        || norm_host.contains("..")
        || !norm_host
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'.' || b == b'-')
    {
        return false;
    }
    if let Some(suffix) = norm_pat.strip_prefix("*.") {
        if !suffix.contains('.') || norm_host.len() <= suffix.len() {
            return false;
        }
        norm_host.ends_with(suffix)
            && norm_host.as_bytes()[norm_host.len() - suffix.len() - 1] == b'.'
    } else {
        norm_host == norm_pat
    }
}

/// Evaluates whether `host` is permitted by `allowed` after enforcing `denied` overrides.
pub fn domain_is_allowed(host: &str, allowed: &[String], denied: &[String]) -> bool {
    if denied.iter().any(|pat| domain_matches_pattern(host, pat)) {
        return false;
    }
    allowed.iter().any(|pat| domain_matches_pattern(host, pat))
}

/// Evaluates whether an outbound host request is permitted under `cfg`.
///
/// When `explicit_network_off` is `false`, `NetworkMode::Off` applies only to
/// sandboxed subprocesses while host-side requests remain allowed unless the target
/// host matches `cfg.denied_domains`.
pub fn check_host_network_policy(
    cfg: &SandboxConfig,
    explicit_network_off: bool,
    host: Option<&str>,
    label: &str,
) -> Result<(), String> {
    if cfg.policy == SandboxPolicy::DangerFullAccess {
        return Ok(());
    }
    let host_unbracketed = host
        .map(|h| h.trim().trim_start_matches('[').trim_end_matches(']'))
        .filter(|h| !h.is_empty());
    let is_denied = |h: &str| {
        cfg.denied_domains
            .iter()
            .any(|pat| domain_matches_pattern(h, pat))
    };

    match cfg.network {
        NetworkMode::Off => {
            if explicit_network_off {
                return Err(format!("{label} blocked by sandbox network policy (network=off)"));
            }
            if let Some(h) = host_unbracketed {
                if is_denied(h) {
                    return Err(format!(
                        "{label} host '{h}' is blocked by sandbox denied_domains"
                    ));
                }
            }
            Ok(())
        }
        NetworkMode::Full => {
            if let Some(h) = host_unbracketed {
                if is_denied(h) {
                    return Err(format!(
                        "{label} host '{h}' is blocked by sandbox denied_domains"
                    ));
                }
            }
            Ok(())
        }
        NetworkMode::Allowlist => {
            let Some(h) = host_unbracketed else {
                if cfg.allowed_domains.is_empty() {
                    return Err(format!(
                        "{label} blocked by empty sandbox domain allowlist"
                    ));
                }
                return Ok(());
            };
            if is_denied(h) {
                return Err(format!(
                    "{label} host '{h}' is blocked by sandbox denied_domains"
                ));
            }
            if h.parse::<IpAddr>().is_ok() || is_numeric_or_hex_ip_like(h) {
                return Err(format!(
                    "Direct IP {label} access to '{h}' is blocked by sandbox allowlist"
                ));
            }
            if !domain_is_allowed(h, &cfg.allowed_domains, &cfg.denied_domains) {
                return Err(format!(
                    "{label} host '{h}' is not allowed (not in the sandbox domain allowlist)"
                ));
            }
            Ok(())
        }
    }
}

/// Computes the symmetric intersection of two domain pattern lists (`*.github.com` ∩ `api.github.com` -> `api.github.com`).
pub fn intersect_domain_allowlists(a: &[String], b: &[String]) -> Vec<String> {
    let norm_a: Vec<String> = a
        .iter()
        .filter_map(|s| normalize_domain_pattern(s).ok())
        .collect();
    let norm_b: Vec<String> = b
        .iter()
        .filter_map(|s| normalize_domain_pattern(s).ok())
        .collect();
    let mut out = Vec::new();
    for da in &norm_a {
        for db in &norm_b {
            let narrowed = if da == db {
                Some(da)
            } else if let (Some(sa), Some(sb)) = (da.strip_prefix("*."), db.strip_prefix("*.")) {
                if sa.len() > sb.len()
                    && sa.ends_with(sb)
                    && sa.as_bytes()[sa.len() - sb.len() - 1] == b'.'
                {
                    Some(da)
                } else if sb.len() > sa.len()
                    && sb.ends_with(sa)
                    && sb.as_bytes()[sb.len() - sa.len() - 1] == b'.'
                {
                    Some(db)
                } else {
                    None
                }
            } else if domain_matches_pattern(da, db) {
                Some(da)
            } else if domain_matches_pattern(db, da) {
                Some(db)
            } else {
                None
            };
            if let Some(entry) = narrowed {
                if !out.contains(entry) {
                    out.push(entry.clone());
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn is_numeric_or_hex_ip_like_classifies_obfuscated_ips_and_domains() {
        for ip_like in [
            "2130706433",
            "2130706433.",
            "127.0.0.1",
            "0177.0.0.1",
            "017700000001",
            "0x7f000001",
            "0x7f000001.",
            "0X7F.0.0.1",
            "127.0x1",
            "127.1",
            "127.0.1",
            "127.1.",
        ] {
            assert!(
                is_numeric_or_hex_ip_like(ip_like),
                "expected '{ip_like}' to be treated as numeric/hex IP-like"
            );
        }

        for domain in [
            "example.com",
            "example.com.",
            "api.github.com",
            "0xdeadbeef.example.com",
            "123.example.com",
            "a.b123",
            "",
            ".",
        ] {
            assert!(
                !is_numeric_or_hex_ip_like(domain),
                "expected '{domain}' not to be treated as numeric/hex IP-like"
            );
        }

        let cfg = SandboxConfig {
            network: NetworkMode::Allowlist,
            allowed_domains: vec!["0x7f000001".to_string(), "2130706433".to_string()],
            ..Default::default()
        };
        for host in ["0x7f000001", "2130706433"] {
            let err = check_host_network_policy(&cfg, false, Some(host), "Web").unwrap_err();
            assert!(
                err.contains("Direct IP"),
                "expected direct IP block for {host}, got: {err}"
            );
        }
    }
}
