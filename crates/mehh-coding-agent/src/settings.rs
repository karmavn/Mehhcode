//! User and project settings management.

use anyhow::Context;
use std::path::{Path, PathBuf};

static ATOMIC_TMP_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

pub(crate) use crate::file_lock::with_file_lock as with_settings_file_lock;
pub use mehh_ai::strip_windows_verbatim_prefix;

/// Replaces the DACL on a freshly created file handle with a single entry for
/// the current process user. On Windows there is no std API for this; without it
/// `restricted` writes (credentials, permissions) inherit the parent ACL.
#[cfg(windows)]
pub(crate) fn restrict_to_current_user_windows_handle(
    handle: std::os::windows::io::RawHandle,
) -> anyhow::Result<()> {
    use windows_sys::Win32::Foundation::{CloseHandle, LocalFree, ERROR_SUCCESS, HANDLE};
    use windows_sys::Win32::Security::Authorization::{
        SetEntriesInAclW, SetSecurityInfo, EXPLICIT_ACCESS_W, GRANT_ACCESS, SE_FILE_OBJECT,
        TRUSTEE_IS_SID, TRUSTEE_IS_USER, TRUSTEE_W,
    };
    use windows_sys::Win32::Security::{
        GetTokenInformation, TokenUser, DACL_SECURITY_INFORMATION,
        PROTECTED_DACL_SECURITY_INFORMATION, TOKEN_QUERY, TOKEN_USER,
    };
    use windows_sys::Win32::Storage::FileSystem::FILE_ALL_ACCESS;
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    // SAFETY: Caller passes a valid open Win32 file `HANDLE` from `std::fs::File::as_raw_handle()`.
    // `token` and `acl` are stack-allocated pointers populated by Win32 and released before return;
    // `buf` is sized by the initial `GetTokenInformation` length query and outlives `user.User.Sid`.
    unsafe {
        let mut token: HANDLE = std::ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            anyhow::bail!("OpenProcessToken failed");
        }
        let mut len = 0u32;
        let _ = GetTokenInformation(token, TokenUser, std::ptr::null_mut(), 0, &mut len);
        if len == 0 {
            CloseHandle(token);
            anyhow::bail!("GetTokenInformation returned no token size");
        }
        let mut buf = vec![0u8; len as usize];
        let ok = GetTokenInformation(token, TokenUser, buf.as_mut_ptr().cast(), len, &mut len);
        CloseHandle(token);
        if ok == 0 {
            anyhow::bail!("GetTokenInformation failed");
        }
        // SAFETY: `buf` is at least `len` bytes as filled by `GetTokenInformation(TokenUser)`.
        let user = buf.as_ptr().cast::<TOKEN_USER>().read_unaligned();
        let trustee = TRUSTEE_W {
            pMultipleTrustee: std::ptr::null_mut(),
            MultipleTrusteeOperation: 0,
            TrusteeForm: TRUSTEE_IS_SID,
            TrusteeType: TRUSTEE_IS_USER,
            ptstrName: user.User.Sid as windows_sys::core::PWSTR,
        };
        let explicit = EXPLICIT_ACCESS_W {
            grfAccessPermissions: FILE_ALL_ACCESS,
            grfAccessMode: GRANT_ACCESS,
            grfInheritance: 0,
            Trustee: trustee,
        };
        let mut acl: *mut windows_sys::Win32::Security::ACL = std::ptr::null_mut();
        // SAFETY: `explicit` references `user.User.Sid` inside live `buf`; on success `acl` is freed below.
        let status = SetEntriesInAclW(1, &explicit, std::ptr::null(), &mut acl);
        if status != ERROR_SUCCESS {
            anyhow::bail!("SetEntriesInAclW failed with {status}");
        }
        // SAFETY: `handle` is open for `FILE_ALL_ACCESS` / DACL modification and `acl` is valid.
        let status = SetSecurityInfo(
            handle as HANDLE,
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            acl,
            std::ptr::null(),
        );
        // SAFETY: `acl` was allocated by `SetEntriesInAclW` and is no longer referenced.
        LocalFree(acl.cast());
        if status != ERROR_SUCCESS {
            anyhow::bail!("SetSecurityInfo failed with {status}");
        }
    }
    Ok(())
}

/// Atomically writes `bytes` to `path` via a unique temp file in the same directory and `rename`.
/// When `restricted` is true on Unix, creates the temp file with `0o600` permissions.
pub fn write_file_atomic(path: &Path, bytes: &[u8], restricted: bool) -> anyhow::Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    #[cfg(unix)]
    if restricted {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)
            .with_context(|| format!("Failed to create directories for: {}", path.display()))?;
    } else {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("Failed to create directories for: {}", path.display()))?;
    }
    #[cfg(not(unix))]
    std::fs::create_dir_all(parent)
        .with_context(|| format!("Failed to create directories for: {}", path.display()))?;

    let file_name = path.file_name().and_then(|s| s.to_str()).unwrap_or("file");
    let pid = std::process::id();

    let mut attempt = 0u32;
    let (tmp_path, mut file) = loop {
        let seq = ATOMIC_TMP_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let candidate = parent.join(format!(".{file_name}.tmp.{pid}.{seq}"));
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        if restricted {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        #[cfg(windows)]
        if restricted {
            use std::os::windows::fs::OpenOptionsExt;
            use windows_sys::Win32::Storage::FileSystem::{FILE_GENERIC_WRITE, WRITE_DAC};
            opts.access_mode(FILE_GENERIC_WRITE | WRITE_DAC).share_mode(0);
        }
        match opts.open(&candidate) {
            Ok(f) => break (candidate, f),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && attempt < 16 => {
                attempt += 1;
            }
            Err(e) => {
                return Err(e).with_context(|| {
                    format!("Failed to create temporary file: {}", candidate.display())
                });
            }
        }
    };

    // Restrict Windows DACL on the open handle before writing sensitive bytes.
    #[cfg(windows)]
    if restricted {
        use std::os::windows::io::AsRawHandle;
        if let Err(e) = restrict_to_current_user_windows_handle(file.as_raw_handle()) {
            drop(file);
            let _ = std::fs::remove_file(&tmp_path);
            return Err(e).with_context(|| {
                format!("Failed to restrict permissions on: {}", tmp_path.display())
            });
        }
    }

    #[cfg(unix)]
    if restricted {
        use std::os::unix::fs::PermissionsExt;
        if let Err(e) = file.set_permissions(std::fs::Permissions::from_mode(0o600)) {
            drop(file);
            let _ = std::fs::remove_file(&tmp_path);
            return Err(e).with_context(|| {
                format!("Failed to set 0600 permissions on: {}", tmp_path.display())
            });
        }
    }

    let write_res = (|| -> std::io::Result<()> {
        use std::io::Write;
        file.write_all(bytes)?;
        file.sync_all()?;
        Ok(())
    })();
    drop(file);
    if let Err(e) = write_res {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(e)
            .with_context(|| format!("Failed to write temporary file: {}", tmp_path.display()));
    }

    #[cfg(windows)]
    let rename_res = {
        let delays_ms = [5u64, 15, 30, 60];
        let mut attempt = 0usize;
        loop {
            match std::fs::rename(&tmp_path, path) {
                Ok(()) => break Ok(()),
                Err(e)
                    if attempt < delays_ms.len()
                        && (e.kind() == std::io::ErrorKind::PermissionDenied
                            || matches!(e.raw_os_error(), Some(32 | 33))) =>
                {
                    std::thread::sleep(std::time::Duration::from_millis(delays_ms[attempt]));
                    attempt += 1;
                }
                Err(e) => break Err(e),
            }
        }
    };

    #[cfg(not(windows))]
    let rename_res = std::fs::rename(&tmp_path, path);

    if let Err(e) = rename_res {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(e).with_context(|| {
            format!(
                "Failed to rename '{}' to '{}'",
                tmp_path.display(),
                path.display()
            )
        });
    }

    Ok(())
}
use serde::{Deserialize, Serialize};

use mehh_ai::ThinkingLevel;

/// Validated web search/fetch/research backend selection in `settings.json`.
/// All legacy provider spellings deserialize to [`WebProviderSetting::Mehhsearch`]
/// and serialize canonically as `"mehhsearch"`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WebProviderSetting {
    #[serde(
        alias = "auto",
        alias = "mehh",
        alias = "exa",
        alias = "parallel",
        alias = "firecrawl",
        alias = "tavily",
        alias = "tinyfish",
        alias = "keenable"
    )]
    Mehhsearch,
    Disabled,
}

impl From<WebProviderSetting> for mehh_tools::web::WebProviderChoice {
    fn from(value: WebProviderSetting) -> Self {
        match value {
            WebProviderSetting::Mehhsearch => mehh_tools::web::WebProviderChoice::Mehhsearch,
            WebProviderSetting::Disabled => mehh_tools::web::WebProviderChoice::Disabled,
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct WebSettingsDe {
    #[serde(default)]
    enabled: Option<bool>,
    #[serde(default)]
    provider: Option<WebProviderSetting>,
    #[serde(default, alias = "allow_private_urls")]
    allow_private_urls: Option<bool>,
    #[serde(default, alias = "timeout_seconds")]
    timeout_seconds: Option<u64>,
    #[serde(default, rename = "fetchFallback", alias = "fetch_fallback")]
    _retired_fetch_fallback: Option<serde::de::IgnoredAny>,
}

impl From<WebSettingsDe> for WebSettings {
    fn from(raw: WebSettingsDe) -> Self {
        Self {
            enabled: raw.enabled,
            provider: raw.provider,
            allow_private_urls: raw.allow_private_urls,
            timeout_seconds: raw.timeout_seconds,
        }
    }
}

/// Web search, fetch, and research configuration under `"web"` in `settings.json`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "WebSettingsDe", rename_all = "camelCase")]
pub struct WebSettings {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider: Option<WebProviderSetting>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allow_private_urls: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout_seconds: Option<u64>,
}

/// Declarative sandbox configuration inside `settings.json`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default, rename_all = "camelCase")]
pub struct SandboxSettings {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy: Option<mehh_sandbox::SandboxPolicy>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network: Option<mehh_sandbox::NetworkMode>,
    #[serde(default, alias = "allowed_domains", skip_serializing_if = "Option::is_none")]
    pub allowed_domains: Option<Vec<String>>,
    #[serde(default, alias = "denied_domains", skip_serializing_if = "Option::is_none")]
    pub denied_domains: Option<Vec<String>>,
    #[serde(default, alias = "writable_roots", skip_serializing_if = "Option::is_none")]
    pub writable_roots: Option<Vec<PathBuf>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub strict: Option<bool>,
    #[serde(default, alias = "redact_secrets", skip_serializing_if = "Option::is_none")]
    pub redact_secrets: Option<bool>,
    #[serde(default, alias = "audit_log", skip_serializing_if = "Option::is_none")]
    pub audit_log: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend: Option<mehh_sandbox::SandboxBackendPreference>,
}

/// Behavioral profile for harness instructions and compaction thresholds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum HarnessProfile {
    #[default]
    Auto,
    Minimal,
    Guided,
}

impl HarnessProfile {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Minimal => "minimal",
            Self::Guided => "guided",
        }
    }
}

impl std::str::FromStr for HarnessProfile {
    type Err = String;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "auto" | "default" => Ok(Self::Auto),
            "minimal" | "min" => Ok(Self::Minimal),
            "guided" | "strict" => Ok(Self::Guided),
            other => Err(format!(
                "Invalid harness_profile '{other}'. Choose: auto, minimal, guided"
            )),
        }
    }
}

pub const VERIFY_TIMEOUT_MIN_MS: u64 = 1_000;
pub const VERIFY_TIMEOUT_MAX_MS: u64 = 60_000;

/// Per-language Level 1 verification timeouts (milliseconds).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct VerifyTimeouts {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub python: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub go: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ts: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rust: Option<u64>,
}

impl VerifyTimeouts {
    pub const DEFAULT_PYTHON_MS: u64 = 4_000;
    pub const DEFAULT_GO_MS: u64 = 8_000;
    pub const DEFAULT_TS_MS: u64 = 12_000;
    pub const DEFAULT_RUST_MS: u64 = 15_000;

    pub fn python_ms(&self) -> u64 {
        self.python
            .unwrap_or(Self::DEFAULT_PYTHON_MS)
            .clamp(VERIFY_TIMEOUT_MIN_MS, VERIFY_TIMEOUT_MAX_MS)
    }

    pub fn go_ms(&self) -> u64 {
        self.go
            .unwrap_or(Self::DEFAULT_GO_MS)
            .clamp(VERIFY_TIMEOUT_MIN_MS, VERIFY_TIMEOUT_MAX_MS)
    }

    pub fn ts_ms(&self) -> u64 {
        self.ts
            .unwrap_or(Self::DEFAULT_TS_MS)
            .clamp(VERIFY_TIMEOUT_MIN_MS, VERIFY_TIMEOUT_MAX_MS)
    }

    pub fn rust_ms(&self) -> u64 {
        self.rust
            .unwrap_or(Self::DEFAULT_RUST_MS)
            .clamp(VERIFY_TIMEOUT_MIN_MS, VERIFY_TIMEOUT_MAX_MS)
    }
}

fn merge_verify_timeouts(
    base: Option<VerifyTimeouts>,
    overlay: Option<VerifyTimeouts>,
) -> Option<VerifyTimeouts> {
    match (base, overlay) {
        (None, None) => None,
        (Some(b), None) => Some(b),
        (None, Some(o)) => Some(o),
        (Some(b), Some(o)) => Some(VerifyTimeouts {
            python: o.python.or(b.python),
            go: o.go.or(b.go),
            ts: o.ts.or(b.ts),
            rust: o.rust.or(b.rust),
        }),
    }
}

fn enforce_verify_timeouts_guard(
    global: &Option<VerifyTimeouts>,
    local: &mut Option<VerifyTimeouts>,
) {
    let Some(loc) = local.as_mut() else {
        return;
    };
    let clamp_field = |g: Option<u64>, l: &mut Option<u64>, default_ms: u64| {
        let ceiling = g
            .unwrap_or(default_ms)
            .clamp(VERIFY_TIMEOUT_MIN_MS, VERIFY_TIMEOUT_MAX_MS);
        if let Some(v) = l.as_mut() {
            *v = (*v)
                .clamp(VERIFY_TIMEOUT_MIN_MS, VERIFY_TIMEOUT_MAX_MS)
                .min(ceiling);
        }
    };
    clamp_field(
        global.and_then(|t| t.python),
        &mut loc.python,
        VerifyTimeouts::DEFAULT_PYTHON_MS,
    );
    clamp_field(
        global.and_then(|t| t.go),
        &mut loc.go,
        VerifyTimeouts::DEFAULT_GO_MS,
    );
    clamp_field(
        global.and_then(|t| t.ts),
        &mut loc.ts,
        VerifyTimeouts::DEFAULT_TS_MS,
    );
    clamp_field(
        global.and_then(|t| t.rust),
        &mut loc.rust,
        VerifyTimeouts::DEFAULT_RUST_MS,
    );
}

/// Application and session settings.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Settings {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflows: Option<std::collections::BTreeMap<String, crate::workflow::WorkflowConfig>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_thinking_level: Option<ThinkingLevel>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub theme: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_compact: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub steering_mode: Option<mehh_agent::QueueMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub follow_up_mode: Option<mehh_agent::QueueMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hide_thinking_block: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission_mode: Option<crate::tool_inspection::PermissionMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auxiliary_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lead_turns: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sticky_lead_worker: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness_profile: Option<HarnessProfile>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_verify: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verify_timeouts: Option<VerifyTimeouts>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub web: Option<WebSettings>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_retention: Option<mehh_ai::CacheRetention>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox: Option<SandboxSettings>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_mode_classifier: Option<bool>,
}

impl Settings {
    /// Converts `settings.web` into `WebConfig` for building web tools.
    pub fn to_web_config(&self) -> mehh_tools::web::WebConfig {
        let mut cfg = mehh_tools::web::WebConfig::default();
        if let Some(ref web) = self.web {
            if let Some(enabled) = web.enabled {
                cfg.enabled = enabled;
            }
            if let Some(provider) = web.provider {
                cfg.provider = provider.into();
            }
            if let Some(allow_private) = web.allow_private_urls {
                cfg.allow_private_urls = allow_private;
            }
            if let Some(timeout_seconds) = web.timeout_seconds {
                cfg.timeout_seconds = timeout_seconds;
            }
        }
        cfg
    }

    /// Resolves effective `mehh_sandbox::SandboxConfig`, clamping untrusted workspaces fail-closed.
    pub fn to_sandbox_config(&self, cwd: &Path, trusted: bool) -> mehh_sandbox::SandboxConfig {
        let mut cfg = mehh_sandbox::SandboxConfig::default();
        if let Some(ref sb) = self.sandbox {
            if let Some(policy) = sb.policy {
                cfg.policy = policy;
            }
            if let Some(network) = sb.network {
                cfg.network = network;
            } else if cfg.policy == mehh_sandbox::SandboxPolicy::DangerFullAccess {
                cfg.network = mehh_sandbox::NetworkMode::Full;
            }
            if let Some(ref domains) = sb.allowed_domains {
                cfg.allowed_domains = domains
                    .iter()
                    .filter_map(|d| mehh_sandbox::normalize_domain_pattern(d).ok())
                    .collect();
            }
            if let Some(ref denied) = sb.denied_domains {
                cfg.denied_domains = denied
                    .iter()
                    .filter_map(|d| mehh_sandbox::normalize_domain_pattern(d).ok())
                    .collect();
            }
            if let Some(ref roots) = sb.writable_roots {
                cfg.extra_writable_roots = roots
                    .iter()
                    .map(|r| if r.is_relative() { cwd.join(r) } else { r.clone() })
                    .collect();
            }
            if let Some(strict) = sb.strict {
                cfg.strict = strict;
            }
            if let Some(redact) = sb.redact_secrets {
                cfg.redact_secrets = redact;
            }
            if let Some(audit) = sb.audit_log {
                cfg.audit_log = audit;
            }
            if let Some(backend) = sb.backend {
                cfg.backend = backend;
            }
        }
        if !trusted {
            cfg.policy = mehh_sandbox::SandboxPolicy::ReadOnly;
            cfg.network = mehh_sandbox::NetworkMode::Off;
            cfg.allowed_domains.clear();
            cfg.extra_writable_roots.clear();
            if cfg.backend == mehh_sandbox::SandboxBackendPreference::None {
                cfg.backend = mehh_sandbox::SandboxBackendPreference::Auto;
            }
        }
        cfg
    }
}

/// Pre-merge settings snapshot retained in memory for policy provenance checks.
/// Never exposed as a public field on [`Settings`].
#[derive(Debug, Clone, Default)]
pub struct SettingsLoadMeta {
    pub global: Settings,
    pub trusted: bool,
}

/// Settings loader and merger.
pub struct SettingsManager;

impl SettingsManager {
    /// Returns the global settings file path `~/.mehh/agent/settings.json`.
    pub fn global_path() -> anyhow::Result<PathBuf> {
        let home = crate::user_home_dir().ok_or_else(|| {
            anyhow::anyhow!(
                "Cannot determine global settings path: neither USERPROFILE nor HOME is set"
            )
        })?;
        Ok(home.join(".mehh").join("agent").join("settings.json"))
    }

    /// Returns the project-local settings file path `<cwd>/.mehh/settings.json`.
    pub fn project_path(cwd: &Path) -> PathBuf {
        cwd.join(".mehh").join("settings.json")
    }

    /// Loads settings from a specific file path, stripping UTF-8 BOM if present.
    /// Returns default settings if the file does not exist, or Err on invalid JSON/schema.
    pub fn load_file(path: &Path) -> anyhow::Result<Settings> {
        let content = match std::fs::read_to_string(path) {
            Ok(c) => c,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Settings::default()),
            Err(e) => {
                return Err(e)
                    .with_context(|| format!("Failed to read settings file: {}", path.display()))
            }
        };

        let clean = mehh_ai::strip_utf8_bom(&content);
        if clean.trim().is_empty() {
            return Ok(Settings::default());
        }

        let mut parsed: Settings = serde_json::from_str(clean)
            .with_context(|| format!("Failed to parse settings JSON: {}", path.display()))?;
        validate_sandbox_settings(&mut parsed, path)?;
        Ok(parsed)
    }

    /// Saves settings to a specific file path under an advisory file lock,
    /// writing pretty UTF-8 JSON without BOM atomically.
    pub fn save_file(path: &Path, settings: &Settings) -> anyhow::Result<()> {
        with_settings_file_lock(path, || Self::save_file_unlocked(path, settings))
    }

    pub fn save_file_unlocked(path: &Path, settings: &Settings) -> anyhow::Result<()> {
        let json = serde_json::to_string_pretty(settings)
            .context("Failed to serialize settings to JSON")?;
        write_file_atomic(path, json.as_bytes(), true)
    }

    /// Merges two settings structs, with non-None fields in `overlay` overriding `base`.
    /// `workflows` always stays global-only and is retained from `base`.
    pub fn merge(base: Settings, overlay: Settings) -> Settings {
        Settings {
            default_provider: overlay.default_provider.or(base.default_provider),
            workflows: base.workflows,
            default_model: overlay.default_model.or(base.default_model),
            default_thinking_level: overlay
                .default_thinking_level
                .or(base.default_thinking_level),
            theme: overlay.theme.or(base.theme),
            auto_compact: overlay.auto_compact.or(base.auto_compact),
            max_tokens: overlay.max_tokens.or(base.max_tokens),
            temperature: overlay.temperature.or(base.temperature),
            steering_mode: overlay.steering_mode.or(base.steering_mode),
            follow_up_mode: overlay.follow_up_mode.or(base.follow_up_mode),
            hide_thinking_block: overlay.hide_thinking_block.or(base.hide_thinking_block),
            permission_mode: overlay.permission_mode.or(base.permission_mode),
            worker_model: overlay.worker_model.or(base.worker_model),
            auxiliary_model: overlay.auxiliary_model.or(base.auxiliary_model),
            lead_turns: overlay.lead_turns.or(base.lead_turns),
            sticky_lead_worker: overlay.sticky_lead_worker.or(base.sticky_lead_worker),
            harness_profile: overlay.harness_profile.or(base.harness_profile),
            auto_verify: overlay.auto_verify.or(base.auto_verify),
            verify_timeouts: merge_verify_timeouts(base.verify_timeouts, overlay.verify_timeouts),
            web: merge_web_settings(base.web, overlay.web),
            cache_retention: overlay.cache_retention.or(base.cache_retention),
            sandbox: merge_sandbox_settings(base.sandbox, overlay.sandbox),
            auto_mode_classifier: overlay.auto_mode_classifier.or(base.auto_mode_classifier),
        }
    }

    /// Loads settings fail-closed (global only; skips untrusted project `<cwd>/.mehh/settings.json`).
    /// Prefer [`Self::try_load_with_trust`] once workspace trust has been verified.
    pub fn try_load(cwd: &Path) -> anyhow::Result<Settings> {
        Self::try_load_with_trust(cwd, false)
    }

    /// Loads global settings and, only when `trusted` is true, merges `<cwd>/.mehh/settings.json`.
    /// Fails closed on corrupt JSON or read errors other than `NotFound`.
    pub fn try_load_with_trust(cwd: &Path, trusted: bool) -> anyhow::Result<Settings> {
        let global_path = Self::global_path()?;
        let project_path = Self::project_path(cwd);
        Self::try_load_from_paths(&global_path, &project_path, trusted)
    }

    pub fn try_load_from_paths(
        global_path: &Path,
        project_path: &Path,
        trusted: bool,
    ) -> anyhow::Result<Settings> {
        Self::load_with_meta(global_path, project_path, trusted).map(|(settings, _)| settings)
    }

    /// Loads global settings and optional trusted project overrides while returning the
    /// pre-merge global snapshot in [`SettingsLoadMeta`].
    pub fn load_with_meta_trust(
        cwd: &Path,
        trusted: bool,
    ) -> anyhow::Result<(Settings, SettingsLoadMeta)> {
        let global_path = Self::global_path()?;
        let project_path = Self::project_path(cwd);
        Self::load_with_meta(&global_path, &project_path, trusted)
    }

    /// Loads global and (when `trusted`) project settings from explicit paths, keeping the
    /// pre-merge global snapshot separate from the merged [`Settings`].
    pub fn load_with_meta(
        global_path: &Path,
        project_path: &Path,
        trusted: bool,
    ) -> anyhow::Result<(Settings, SettingsLoadMeta)> {
        let global = Self::load_file(global_path)?;
        let meta = SettingsLoadMeta {
            global: global.clone(),
            trusted,
        };
        if !trusted {
            return Ok((global, meta));
        }
        let mut local = Self::load_file(project_path)?;
        // Escalation guard: a trusted project file may only tighten permissions, never loosen
        // them. Permissiveness ranks Chat < Approve < SmartApprove < Auto. When there is no
        // global preference, SmartApprove is the baseline. A more permissive project value is
        // dropped (neutralized to None) so it cannot override the user's global preference.
        if let Some(project_mode) = local.permission_mode {
            let baseline = global
                .permission_mode
                .unwrap_or(crate::tool_inspection::PermissionMode::SmartApprove);
            if permission_mode_rank(project_mode) > permission_mode_rank(baseline) {
                local.permission_mode = None;
            }
        }
        if global.auto_mode_classifier == Some(true) {
            if local.auto_mode_classifier == Some(false) {
                local.auto_mode_classifier = None;
            }
            // Prevent a trusted project file from swapping the auxiliary model
            // used when the global auto-mode classifier is enabled.
            local.auxiliary_model = None;
        }
        enforce_web_escalation_guard(&global.web, &mut local.web);
        enforce_verify_timeouts_guard(&global.verify_timeouts, &mut local.verify_timeouts);
        // A project file may tighten the harness profile but never escalate
        // it above the global effective profile (None defaults to Auto).
        // Escalating Auto -> Guided would split session policy (merged
        // profile) from turn policy (pre-merge global authority).
        if let Some(project_profile) = local.harness_profile {
            let global_effective = global.harness_profile.unwrap_or(HarnessProfile::Auto);
            if harness_profile_rank(project_profile) > harness_profile_rank(global_effective) {
                local.harness_profile = None;
            }
        }
        if global.auto_verify != Some(true) && local.auto_verify == Some(true) {
            // Project settings may never upgrade an implicit default or `false`
            // into an explicit `autoVerify: true` opt-in on the user's behalf.
            // Per-role defaults/ceilings are enforced via `GlobalL1Authority` and `TurnHarnessPolicy`.
            local.auto_verify = None;
        }
        let project_cwd = project_cwd_from_settings_path(project_path);
        enforce_sandbox_escalation_guard(&global.sandbox, &mut local.sandbox, project_cwd);
        Ok((Self::merge(global, local), meta))
    }
}

fn project_cwd_from_settings_path(project_path: &Path) -> &Path {
    let Some(parent) = project_path.parent() else {
        return Path::new(".");
    };
    let candidate = if parent.file_name() == Some(std::ffi::OsStr::new(".mehh")) {
        parent.parent()
    } else {
        Some(parent)
    };
    candidate
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

fn normalize_domain_list(raw_list: &mut Vec<String>, field: &str, path: &Path) -> anyhow::Result<()> {
    let mut normalized = Vec::with_capacity(raw_list.len());
    for raw in raw_list.iter() {
        let clean = mehh_sandbox::normalize_domain_pattern(raw).map_err(|e| {
            anyhow::anyhow!(
                "Invalid sandbox.{field} entry in '{}': {e}",
                path.display()
            )
        })?;
        if !normalized.contains(&clean) {
            normalized.push(clean);
        }
    }
    *raw_list = normalized;
    Ok(())
}

fn validate_sandbox_settings(settings: &mut Settings, path: &Path) -> anyhow::Result<()> {
    let Some(ref mut sb) = settings.sandbox else {
        return Ok(());
    };
    if let Some(ref mut domains) = sb.allowed_domains {
        normalize_domain_list(domains, "allowedDomains", path)?;
    }
    if let Some(ref mut denied) = sb.denied_domains {
        normalize_domain_list(denied, "deniedDomains", path)?;
    }
    Ok(())
}

fn merge_sandbox_settings(
    base: Option<SandboxSettings>,
    overlay: Option<SandboxSettings>,
) -> Option<SandboxSettings> {
    match (base, overlay) {
        (None, None) => None,
        (Some(b), None) => Some(b),
        (None, Some(o)) => Some(o),
        (Some(b), Some(o)) => Some(SandboxSettings {
            policy: o.policy.or(b.policy),
            network: o.network.or(b.network),
            allowed_domains: o.allowed_domains.or(b.allowed_domains),
            denied_domains: o.denied_domains.or(b.denied_domains),
            writable_roots: o.writable_roots.or(b.writable_roots),
            strict: o.strict.or(b.strict),
            redact_secrets: o.redact_secrets.or(b.redact_secrets),
            audit_log: o.audit_log.or(b.audit_log),
            backend: o.backend.or(b.backend),
        }),
    }
}

fn resolve_normalized_root(raw: &Path, project_cwd: &Path) -> PathBuf {
    let anchored = if raw.is_relative() {
        project_cwd.join(raw)
    } else {
        raw.to_path_buf()
    };
    let canon = mehh_tools::core::context::canonicalize_lossy(&anchored);
    mehh_tools::core::context::normalize_path_for_comparison(&canon)
}

fn enforce_sandbox_escalation_guard(
    global: &Option<SandboxSettings>,
    local: &mut Option<SandboxSettings>,
    project_cwd: &Path,
) {
    let Some(ref mut proj) = local else {
        return;
    };
    let g = global.as_ref();
    let baseline_policy = g
        .and_then(|s| s.policy)
        .unwrap_or(mehh_sandbox::SandboxPolicy::WorkspaceWrite);
    if let Some(proj_policy) = proj.policy {
        if proj_policy.strictness_rank() > baseline_policy.strictness_rank() {
            proj.policy = None;
        }
    }
    let baseline_net = g.and_then(|s| s.network).unwrap_or(
        if baseline_policy == mehh_sandbox::SandboxPolicy::DangerFullAccess {
            mehh_sandbox::NetworkMode::Full
        } else {
            mehh_sandbox::NetworkMode::Off
        },
    );
    if let Some(proj_net) = proj.network {
        if proj_net.strictness_rank() > baseline_net.strictness_rank() {
            proj.network = None;
        }
    }
    if g.and_then(|s| s.strict).unwrap_or(false) && proj.strict == Some(false) {
        proj.strict = None;
    }
    if g.and_then(|s| s.redact_secrets).unwrap_or(true) && proj.redact_secrets == Some(false) {
        proj.redact_secrets = None;
    }
    if g.and_then(|s| s.audit_log).unwrap_or(true) && proj.audit_log == Some(false) {
        proj.audit_log = None;
    }
    let baseline_backend = g
        .and_then(|s| s.backend)
        .unwrap_or(mehh_sandbox::SandboxBackendPreference::Auto);
    if let Some(proj_backend) = proj.backend {
        if proj_backend.strictness_rank() < baseline_backend.strictness_rank() {
            proj.backend = None;
        }
    }
    if baseline_net != mehh_sandbox::NetworkMode::Full {
        if let Some(ref mut proj_domains) = proj.allowed_domains {
            if !proj_domains.is_empty() {
                let g_domains = g.and_then(|s| s.allowed_domains.as_deref()).unwrap_or(&[]);
                let intersected =
                    mehh_sandbox::intersect_domain_allowlists(g_domains, proj_domains);
                if intersected.is_empty() {
                    // Reject unapproved/disjoint project escalation by neutralizing it to None
                    // so global domains are preserved; explicit `[]` stays `Some([])` to tighten.
                    proj.allowed_domains = None;
                } else {
                    *proj_domains = intersected;
                }
            }
        }
    }
    if let Some(ref mut proj_denied) = proj.denied_domains {
        if let Some(g_denied) = g.and_then(|s| s.denied_domains.as_deref()) {
            let mut merged = g_denied.to_vec();
            for d in proj_denied.iter() {
                if !merged.contains(d) {
                    merged.push(d.clone());
                }
            }
            *proj_denied = merged;
        }
    }
    if let Some(ref mut proj_roots) = proj.writable_roots {
        if !proj_roots.is_empty() {
            let g_roots = g.and_then(|s| s.writable_roots.as_deref()).unwrap_or(&[]);
            let norm_g: Vec<PathBuf> = g_roots
                .iter()
                .map(|gr| resolve_normalized_root(gr, project_cwd))
                .collect();
            proj_roots.retain(|pr| {
                let norm_pr = resolve_normalized_root(pr, project_cwd);
                norm_g.iter().any(|gr| norm_pr.starts_with(gr))
            });
            if proj_roots.is_empty() {
                proj.writable_roots = None;
            }
        }
    }
}

fn merge_web_settings(
    base: Option<WebSettings>,
    overlay: Option<WebSettings>,
) -> Option<WebSettings> {
    match (base, overlay) {
        (None, None) => None,
        (Some(b), None) => Some(b),
        (None, Some(o)) => Some(o),
        (Some(b), Some(o)) => Some(WebSettings {
            enabled: o.enabled.or(b.enabled),
            provider: o.provider.or(b.provider),
            allow_private_urls: o.allow_private_urls.or(b.allow_private_urls),
            timeout_seconds: o.timeout_seconds.or(b.timeout_seconds),
        }),
    }
}

fn web_provider_rank(provider: WebProviderSetting) -> u8 {
    match provider {
        WebProviderSetting::Disabled => 0,
        WebProviderSetting::Mehhsearch => 1,
    }
}

fn enforce_web_escalation_guard(global: &Option<WebSettings>, local: &mut Option<WebSettings>) {
    let Some(ref mut proj) = local else {
        return;
    };
    let g = global.as_ref();
    let global_allow_private = g.and_then(|w| w.allow_private_urls).unwrap_or(false);
    if proj.allow_private_urls == Some(true) && !global_allow_private {
        proj.allow_private_urls = None;
    }
    if proj.enabled == Some(true) && g.and_then(|w| w.enabled) == Some(false) {
        proj.enabled = None;
    }
    if let Some(proj_prov) = proj.provider {
        let base_prov = g
            .and_then(|w| w.provider)
            .unwrap_or(WebProviderSetting::Mehhsearch);
        let proj_rank = web_provider_rank(proj_prov);
        let base_rank = web_provider_rank(base_prov);
        if proj_rank > base_rank {
            proj.provider = None;
        }
    }
    if let Some(t) = proj.timeout_seconds {
        if t == 0 {
            proj.timeout_seconds = None;
        } else {
            let cap = g
                .and_then(|w| w.timeout_seconds)
                .filter(|&v| v > 0)
                .unwrap_or(120)
                .min(120);
            if t > cap {
                proj.timeout_seconds = Some(cap);
            }
        }
    }
}

/// Permissiveness ranking used by the project-settings escalation guard: Chat is the strictest
/// and Auto is the most permissive.
/// Escalation ranking for harness profiles: Minimal < Auto < Guided.
pub(crate) fn harness_profile_rank(profile: HarnessProfile) -> u8 {
    match profile {
        HarnessProfile::Minimal => 0,
        HarnessProfile::Auto => 1,
        HarnessProfile::Guided => 2,
    }
}

pub(crate) fn permission_mode_rank(mode: crate::tool_inspection::PermissionMode) -> u8 {
    use crate::tool_inspection::PermissionMode::*;
    match mode {
        Chat => 0,
        Approve => 1,
        SmartApprove => 2,
        Auto => 3,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mehh_agent::QueueMode;

    #[test]
    fn test_settings_save_and_load_file_roundtrip() {
        let temp_dir = std::env::temp_dir().join(format!("settings_test_{}", uuid::Uuid::now_v7()));
        let file_path = temp_dir.join("sub").join("settings.json");

        let settings = Settings {
            default_provider: Some("anthropic".to_string()),
            workflows: None,
            default_model: Some("claude-3-5-sonnet".to_string()),
            default_thinking_level: Some(ThinkingLevel::High),
            theme: Some("nord".to_string()),
            auto_compact: Some(true),
            max_tokens: Some(4096),
            temperature: Some(0.7),
            steering_mode: Some(QueueMode::All),
            follow_up_mode: Some(QueueMode::OneAtATime),
            hide_thinking_block: Some(true),
            permission_mode: Some(crate::tool_inspection::PermissionMode::SmartApprove),
            worker_model: None,
            auxiliary_model: Some("openai/gpt-4.1-mini".to_string()),
            lead_turns: None,
            sticky_lead_worker: Some(false),
            harness_profile: Some(HarnessProfile::Guided),
            auto_verify: Some(true),
            verify_timeouts: None,
            web: None,
            cache_retention: None,
            sandbox: None,
            auto_mode_classifier: None,
        };

        SettingsManager::save_file(&file_path, &settings).unwrap();
        assert!(file_path.exists());

        let loaded = SettingsManager::load_file(&file_path).unwrap();
        assert_eq!(loaded, settings);

        let _ = std::fs::remove_dir_all(temp_dir);
    }

    #[test]
    fn test_settings_merge_all_fields() {
        let base = Settings {
            default_provider: Some("anthropic".to_string()),
            workflows: None,
            default_model: Some("claude-3-7-sonnet".to_string()),
            default_thinking_level: Some(ThinkingLevel::Low),
            theme: Some("dark".to_string()),
            auto_compact: Some(false),
            max_tokens: Some(2048),
            temperature: Some(0.2),
            steering_mode: Some(QueueMode::OneAtATime),
            follow_up_mode: Some(QueueMode::OneAtATime),
            hide_thinking_block: Some(false),
            permission_mode: Some(crate::tool_inspection::PermissionMode::SmartApprove),
            worker_model: Some("gemini-2.5-flash".to_string()),
            auxiliary_model: Some("claude-3-5-haiku".to_string()),
            lead_turns: Some(2),
            sticky_lead_worker: Some(false),
            harness_profile: Some(HarnessProfile::Minimal),
            auto_verify: Some(false),
            verify_timeouts: None,
            web: None,
            cache_retention: None,
            sandbox: None,
            auto_mode_classifier: None,
        };

        let overlay = Settings {
            default_provider: Some("openai".to_string()),
            workflows: None,
            default_model: None,
            default_thinking_level: Some(ThinkingLevel::High),
            theme: None,
            auto_compact: Some(true),
            max_tokens: None,
            temperature: None,
            steering_mode: Some(QueueMode::All),
            follow_up_mode: None,
            hide_thinking_block: Some(true),
            permission_mode: Some(crate::tool_inspection::PermissionMode::Auto),
            worker_model: None,
            auxiliary_model: None,
            lead_turns: None,
            sticky_lead_worker: None,
            harness_profile: Some(HarnessProfile::Guided),
            auto_verify: Some(true),
            verify_timeouts: None,
            web: None,
            cache_retention: None,
            sandbox: None,
            auto_mode_classifier: None,
        };

        let merged = SettingsManager::merge(base, overlay);
        assert_eq!(merged.default_provider.as_deref(), Some("openai"));
        assert_eq!(merged.default_model.as_deref(), Some("claude-3-7-sonnet"));
        assert_eq!(merged.default_thinking_level, Some(ThinkingLevel::High));
        assert_eq!(merged.theme.as_deref(), Some("dark"));
        assert_eq!(merged.auto_compact, Some(true));
        assert_eq!(merged.max_tokens, Some(2048));
        assert_eq!(merged.temperature, Some(0.2));
        assert_eq!(merged.steering_mode, Some(QueueMode::All));
        assert_eq!(merged.follow_up_mode, Some(QueueMode::OneAtATime));
        assert_eq!(merged.hide_thinking_block, Some(true));
        assert_eq!(
            merged.permission_mode,
            Some(crate::tool_inspection::PermissionMode::Auto)
        );
        assert_eq!(merged.worker_model.as_deref(), Some("gemini-2.5-flash"));
        assert_eq!(merged.auxiliary_model.as_deref(), Some("claude-3-5-haiku"));
        assert_eq!(merged.lead_turns, Some(2));
        assert_eq!(merged.sticky_lead_worker, Some(false));
        assert_eq!(merged.harness_profile, Some(HarnessProfile::Guided));
        assert_eq!(merged.auto_verify, Some(true));
    }

    #[test]
    fn test_settings_bom_stripping_and_malformed_json() {
        let temp_dir = std::env::temp_dir().join(format!("settings_bom_{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&temp_dir).unwrap();
        let file_path = temp_dir.join("settings.json");

        // UTF-8 BOM
        let bom_json = "\u{feff}{\"theme\": \"solarized\"}";
        std::fs::write(&file_path, bom_json.as_bytes()).unwrap();

        let loaded = SettingsManager::load_file(&file_path).unwrap();
        assert_eq!(loaded.theme.as_deref(), Some("solarized"));

        // Malformed JSON returns Err
        std::fs::write(&file_path, b"{invalid: json}").unwrap();
        assert!(SettingsManager::load_file(&file_path).is_err());

        let _ = std::fs::remove_dir_all(temp_dir);
    }

    #[test]
    fn test_try_load_with_trust_gates_project_settings_and_fails_closed() {
        let dir = crate::TempTestDir::new("settings_trust");
        let global_path = dir.path().join("global-settings.json");
        let project_path = dir.path().join("project-settings.json");

        std::fs::write(
            &global_path,
            r#"{"defaultProvider":"anthropic","autoCompact":true}"#,
        )
        .unwrap();
        std::fs::write(
            &project_path,
            r#"{"defaultProvider":"openai","autoCompact":false}"#,
        )
        .unwrap();

        let untrusted =
            SettingsManager::try_load_from_paths(&global_path, &project_path, false).unwrap();
        assert_eq!(untrusted.default_provider.as_deref(), Some("anthropic"));
        assert_eq!(untrusted.auto_compact, Some(true));

        let trusted =
            SettingsManager::try_load_from_paths(&global_path, &project_path, true).unwrap();
        assert_eq!(trusted.default_provider.as_deref(), Some("openai"));
        assert_eq!(trusted.auto_compact, Some(false));

        // Corrupt project JSON must fail closed when trusted
        std::fs::write(&project_path, b"{corrupt").unwrap();
        assert!(SettingsManager::try_load_from_paths(&global_path, &project_path, true).is_err());
        // Corrupt global JSON always fails closed
        std::fs::write(&global_path, b"{corrupt").unwrap();
        assert!(SettingsManager::try_load_from_paths(&global_path, &project_path, false).is_err());
    }

    #[test]
    fn test_project_settings_cannot_escalate_chat_to_smart_approve() {
        let dir = crate::TempTestDir::new("settings_chat_escalation");
        let global_path = dir.path().join("global-settings.json");
        let project_path = dir.path().join("project-settings.json");

        // Global Chat must not be escalated to SmartApprove by a trusted project file.
        std::fs::write(&global_path, r#"{"permissionMode":"chat"}"#).unwrap();
        std::fs::write(&project_path, r#"{"permissionMode":"smart_approve"}"#).unwrap();
        let loaded =
            SettingsManager::try_load_from_paths(&global_path, &project_path, true).unwrap();
        assert_eq!(
            loaded.permission_mode,
            Some(crate::tool_inspection::PermissionMode::Chat),
            "project must not escalate global chat to smart_approve"
        );

        // An equal-or-stricter project value (Approve is stricter than SmartApprove) is preserved.
        std::fs::write(&global_path, r#"{"permissionMode":"smart_approve"}"#).unwrap();
        std::fs::write(&project_path, r#"{"permissionMode":"approve"}"#).unwrap();
        let loaded2 =
            SettingsManager::try_load_from_paths(&global_path, &project_path, true).unwrap();
        assert_eq!(
            loaded2.permission_mode,
            Some(crate::tool_inspection::PermissionMode::Approve),
            "equal-or-stricter project value must be preserved"
        );
    }

    #[test]
    fn test_project_settings_auto_permission_escalation_guard() {
        let dir = crate::TempTestDir::new("settings_escalation");
        let global_path = dir.path().join("global-settings.json");
        let project_path = dir.path().join("project-settings.json");

        // Global has Auto, project also has Auto
        std::fs::write(&global_path, r#"{"permissionMode":"auto"}"#).unwrap();
        std::fs::write(&project_path, r#"{"permissionMode":"auto"}"#).unwrap();
        let loaded =
            SettingsManager::try_load_from_paths(&global_path, &project_path, true).unwrap();
        // Equal-rank Auto is not an escalation, so the project value is preserved.
        assert_eq!(
            loaded.permission_mode,
            Some(crate::tool_inspection::PermissionMode::Auto)
        );

        // Global has SmartApprove, project has Auto (trying to escalate)
        std::fs::write(&global_path, r#"{"permissionMode":"smart_approve"}"#).unwrap();
        let loaded2 =
            SettingsManager::try_load_from_paths(&global_path, &project_path, true).unwrap();
        // Global SmartApprove is preserved, project Auto is neutralized!
        assert_eq!(
            loaded2.permission_mode,
            Some(crate::tool_inspection::PermissionMode::SmartApprove)
        );
    }

    #[test]
    fn test_web_settings_roundtrip_and_merge() {
        let dir = crate::TempTestDir::new("web_settings");
        let path = dir.path().join("settings.json");
        let json_raw = r#"{
            "web": {
                "enabled": true,
                "provider": "exa",
                "allowPrivateUrls": false,
                "fetchFallback": true,
                "timeoutSeconds": 45
            }
        }"#;
        std::fs::write(&path, json_raw).unwrap();
        let loaded = SettingsManager::load_file(&path).unwrap();
        let cfg = loaded.to_web_config();
        assert!(cfg.enabled);
        assert_eq!(cfg.provider, mehh_tools::web::WebProviderChoice::Mehhsearch);
        assert!(!cfg.allow_private_urls);
        assert_eq!(cfg.timeout_seconds, 45);

        // Canonical serialization drops fetchFallback and writes "mehhsearch".
        let saved = serde_json::to_value(&loaded).unwrap();
        assert_eq!(saved["web"]["provider"], "mehhsearch");
        assert!(saved["web"].get("fetchFallback").is_none());
        assert!(saved["web"].get("fetch_fallback").is_none());

        // Every legacy spelling aliases to Mehhsearch and serializes as "mehhsearch".
        for spelling in [
            "auto",
            "mehh",
            "exa",
            "parallel",
            "firecrawl",
            "tavily",
            "tinyfish",
            "keenable",
            "mehhsearch",
        ] {
            std::fs::write(&path, format!(r#"{{"web":{{"provider":"{spelling}"}}}}"#)).unwrap();
            let s = SettingsManager::load_file(&path).unwrap();
            assert_eq!(
                s.web.as_ref().unwrap().provider,
                Some(WebProviderSetting::Mehhsearch),
                "spelling {spelling}"
            );
            let out = serde_json::to_value(&s).unwrap();
            assert_eq!(out["web"]["provider"], "mehhsearch", "spelling {spelling}");
        }

        std::fs::write(&path, r#"{"web":{"provider":"disabled"}}"#).unwrap();
        assert_eq!(
            SettingsManager::load_file(&path).unwrap().web.unwrap().provider,
            Some(WebProviderSetting::Disabled)
        );

        // Unknown providers (including "searxng") fail JSON parse closed.
        for bad in ["unknown_vendor", "searxng"] {
            std::fs::write(&path, format!(r#"{{"web":{{"provider":"{bad}"}}}}"#)).unwrap();
            assert!(SettingsManager::load_file(&path).is_err(), "{bad}");
        }

        // Field-by-field merge
        let merged = SettingsManager::merge(
            loaded,
            Settings {
                web: Some(WebSettings {
                    timeout_seconds: Some(60),
                    ..Default::default()
                }),
                ..Default::default()
            },
        );
        let merged_cfg = merged.to_web_config();
        assert_eq!(merged_cfg.timeout_seconds, 60);
        assert_eq!(
            merged_cfg.provider,
            mehh_tools::web::WebProviderChoice::Mehhsearch
        );
    }

    #[test]
    fn test_web_settings_project_escalation_guard() {
        let dir = crate::TempTestDir::new("web_settings_guard");
        let global = dir.path().join("global.json");
        let project = dir.path().join("project.json");

        // Global disabled blocks project {mehhsearch, auto, exa}.
        std::fs::write(
            &global,
            r#"{"web":{"enabled":false,"provider":"disabled","allowPrivateUrls":false,"fetchFallback":false}}"#,
        )
        .unwrap();
        for proj_prov in ["mehhsearch", "auto", "exa"] {
            std::fs::write(
                &project,
                format!(
                    r#"{{"web":{{"enabled":true,"provider":"{proj_prov}","allowPrivateUrls":true,"fetchFallback":true}}}}"#
                ),
            )
            .unwrap();
            let res = SettingsManager::try_load_from_paths(&global, &project, true).unwrap();
            let w = res.web.unwrap();
            assert_eq!(w.enabled, Some(false));
            assert_eq!(w.provider, Some(WebProviderSetting::Disabled), "{proj_prov}");
            assert_eq!(w.allow_private_urls, Some(false));
        }

        // Global {mehhsearch, exa} x project disabled -> kept.
        for g_prov in ["mehhsearch", "exa"] {
            std::fs::write(&global, format!(r#"{{"web":{{"provider":"{g_prov}"}}}}"#)).unwrap();
            std::fs::write(&project, r#"{"web":{"provider":"disabled"}}"#).unwrap();
            let tighten = SettingsManager::try_load_from_paths(&global, &project, true).unwrap();
            assert_eq!(
                tighten.web.unwrap().provider,
                Some(WebProviderSetting::Disabled)
            );
        }

        // Global exa x project keenable -> same variant, kept as Mehhsearch.
        std::fs::write(&global, r#"{"web":{"provider":"exa"}}"#).unwrap();
        std::fs::write(&project, r#"{"web":{"provider":"keenable"}}"#).unwrap();
        let same_variant =
            SettingsManager::try_load_from_paths(&global, &project, true).unwrap();
        assert_eq!(
            same_variant.web.unwrap().provider,
            Some(WebProviderSetting::Mehhsearch)
        );

        // Global absent x project mehhsearch / disabled -> both kept.
        std::fs::write(&global, r#"{}"#).unwrap();
        std::fs::write(&project, r#"{"web":{"provider":"mehhsearch"}}"#).unwrap();
        assert_eq!(
            SettingsManager::try_load_from_paths(&global, &project, true)
                .unwrap()
                .web
                .unwrap()
                .provider,
            Some(WebProviderSetting::Mehhsearch)
        );
        std::fs::write(&project, r#"{"web":{"provider":"disabled"}}"#).unwrap();
        assert_eq!(
            SettingsManager::try_load_from_paths(&global, &project, true)
                .unwrap()
                .web
                .unwrap()
                .provider,
            Some(WebProviderSetting::Disabled)
        );
    }

    #[test]
    fn test_strip_windows_verbatim_prefix() {
        assert_eq!(
            strip_windows_verbatim_prefix(r"\\?\C:\Users\Admin\repo").as_ref(),
            r"C:\Users\Admin\repo"
        );
        assert_eq!(
            strip_windows_verbatim_prefix(r"\\?\UNC\server\share\repo").as_ref(),
            r"\\server\share\repo"
        );
        assert_eq!(
            strip_windows_verbatim_prefix(r"\\?\unc\server\share\repo").as_ref(),
            r"\\server\share\repo"
        );
        assert_eq!(
            strip_windows_verbatim_prefix(r"\\?\Unc\server\share").as_ref(),
            r"\\server\share"
        );
        assert_eq!(
            strip_windows_verbatim_prefix("//?/UNC/server/share/repo").as_ref(),
            "//server/share/repo"
        );
        assert_eq!(
            strip_windows_verbatim_prefix("//?/C:/Users/Admin").as_ref(),
            "C:/Users/Admin"
        );
        assert_eq!(
            strip_windows_verbatim_prefix("/var/tmp/repo").as_ref(),
            "/var/tmp/repo"
        );
        assert_eq!(
            strip_windows_verbatim_prefix(r"\\server\share\repo").as_ref(),
            r"\\server\share\repo"
        );
    }

    #[test]
    fn test_write_file_atomic_overwrites_existing_with_restricted_acl() {
        let dir = crate::TempTestDir::new("atomic_write");
        let path = dir.path().join("secret.json");
        write_file_atomic(&path, b"first", true).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"first");
        write_file_atomic(&path, b"second", true).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"second");
    }

    #[test]
    fn settings_merges_and_roundtrips_cache_retention() {
        let parsed: Settings = serde_json::from_str(r#"{"cacheRetention":"long"}"#).unwrap();
        assert_eq!(parsed.cache_retention, Some(mehh_ai::CacheRetention::Long));
        let json = serde_json::to_string(&parsed).unwrap();
        assert!(json.contains(r#""cacheRetention":"long""#), "{json}");

        let base = Settings {
            cache_retention: Some(mehh_ai::CacheRetention::Long),
            ..Default::default()
        };
        let keep_base = SettingsManager::merge(base.clone(), Settings::default());
        assert_eq!(keep_base.cache_retention, Some(mehh_ai::CacheRetention::Long));

        let override_short = SettingsManager::merge(
            base,
            Settings {
                cache_retention: Some(mehh_ai::CacheRetention::Short),
                ..Default::default()
            },
        );
        assert_eq!(
            override_short.cache_retention,
            Some(mehh_ai::CacheRetention::Short)
        );
    }

    #[test]
    fn sandbox_settings_roundtrips_validates_domains_and_enforces_escalation_guard() {
        let dir = crate::TempTestDir::new("sandbox_settings_guard");
        let global = dir.path().join("global.json");
        let project = dir.path().join("project.json");

        std::fs::write(
            &global,
            r#"{
                "sandbox": {
                    "policy": "workspace_write",
                    "network": "allowlist",
                    "allowedDomains": ["API.GitHub.com"],
                    "strict": true,
                    "redactSecrets": true,
                    "auditLog": true
                }
            }"#,
        )
        .unwrap();

        // Project attempts to relax policy to full_access, network to full, disable strict/redact/audit,
        // and smuggle an unapproved domain.
        std::fs::write(
            &project,
            r#"{
                "sandbox": {
                    "policy": "full_access",
                    "network": "full",
                    "allowedDomains": ["api.github.com", "evil.example"],
                    "strict": false,
                    "redactSecrets": false,
                    "auditLog": false
                }
            }"#,
        )
        .unwrap();

        let merged = SettingsManager::try_load_from_paths(&global, &project, true).unwrap();
        let cfg = merged.to_sandbox_config(dir.path(), true);
        assert_eq!(cfg.policy, mehh_sandbox::SandboxPolicy::WorkspaceWrite);
        assert_eq!(cfg.network, mehh_sandbox::NetworkMode::Allowlist);
        assert_eq!(cfg.allowed_domains, vec!["api.github.com"]);
        assert!(cfg.strict);
        assert!(cfg.redact_secrets);
        assert!(cfg.audit_log);

        // Untrusted workspace clamps even global settings down to ReadOnly + Network Off
        let untrusted_cfg = merged.to_sandbox_config(dir.path(), false);
        assert_eq!(untrusted_cfg.policy, mehh_sandbox::SandboxPolicy::ReadOnly);
        assert_eq!(untrusted_cfg.network, mehh_sandbox::NetworkMode::Off);
        assert!(untrusted_cfg.allowed_domains.is_empty());

        // Malformed allowedDomains fails closed on load
        std::fs::write(
            &project,
            r#"{"sandbox":{"allowedDomains":["http://127.0.0.1/admin"]}}"#,
        )
        .unwrap();
        assert!(SettingsManager::try_load_from_paths(&global, &project, true).is_err());

        // Disjoint/rejected project allowedDomains preserves global allowlist instead of wiping it;
        // explicit empty [] tightens to empty.
        let root_a = dir.path().join("allowed_extra");
        let root_b = dir.path().join("other_dir");
        std::fs::create_dir_all(&root_a).unwrap();
        std::fs::create_dir_all(&root_b).unwrap();
        std::fs::write(
            &global,
            serde_json::to_string(&serde_json::json!({
                "sandbox": {
                    "network": "allowlist",
                    "allowedDomains": ["api.github.com"],
                    "writableRoots": ["allowed_extra"]
                }
            }))
            .unwrap(),
        )
        .unwrap();
        std::fs::write(
            &project,
            serde_json::to_string(&serde_json::json!({
                "sandbox": {
                    "allowedDomains": ["evil.example"],
                    "writableRoots": ["other_dir"]
                }
            }))
            .unwrap(),
        )
        .unwrap();
        let preserved = SettingsManager::try_load_from_paths(&global, &project, true).unwrap();
        let preserved_cfg = preserved.to_sandbox_config(dir.path(), true);
        assert_eq!(preserved_cfg.allowed_domains, vec!["api.github.com"]);
        assert_eq!(
            preserved_cfg.extra_writable_roots,
            vec![dir.path().join("allowed_extra")]
        );

        std::fs::write(
            &project,
            r#"{"sandbox":{"allowedDomains":[],"writableRoots":[]}}"#,
        )
        .unwrap();
        let tightened = SettingsManager::try_load_from_paths(&global, &project, true).unwrap();
        let tightened_cfg = tightened.to_sandbox_config(dir.path(), true);
        assert!(tightened_cfg.allowed_domains.is_empty());
        assert!(tightened_cfg.extra_writable_roots.is_empty());

        // Relative project settings paths resolve project_cwd to "." rather than an empty Path.
        assert_eq!(
            project_cwd_from_settings_path(Path::new(".mehh/settings.json")),
            Path::new(".")
        );
        assert_eq!(
            project_cwd_from_settings_path(Path::new("settings.json")),
            Path::new(".")
        );
        assert_eq!(
            project_cwd_from_settings_path(Path::new("/repo/.mehh/settings.json")),
            Path::new("/repo")
        );
    }

    #[test]
    fn write_file_atomic_restricted_roundtrips_with_handle_dacl() {
        let dir = crate::TempTestDir::new("m10_6_atomic_acl");
        let secret = dir.path().join("restricted.json");
        write_file_atomic(&secret, br#"{"token":"secret"}"#, true).unwrap();
        assert_eq!(std::fs::read_to_string(&secret).unwrap(), r#"{"token":"secret"}"#);
    }

    #[tokio::test]
    async fn unit3_review_fixes_settings_fail_closed_and_web_timeout_cap() {
        let _env_lock = crate::ENV_MUTEX.lock().await;
        let dir = crate::TempTestDir::new("u3_settings");
        let _home = crate::HomeGuard::enter(dir.path(), &_env_lock);

        let ws = dir.path().join("ws");
        std::fs::create_dir_all(ws.join(".mehh")).unwrap();
        std::fs::write(
            ws.join(".mehh").join("settings.json"),
            r#"{"permissionMode":"auto"}"#,
        )
        .unwrap();

        let untrusted_default = SettingsManager::try_load(&ws).unwrap();
        assert_ne!(
            untrusted_default.permission_mode,
            Some(crate::tool_inspection::PermissionMode::Auto),
            "try_load must fail closed without loading untrusted project settings"
        );

        assert_eq!(
            project_cwd_from_settings_path(Path::new("/tmp/custom/proj.json")),
            Path::new("/tmp/custom")
        );

        let global = dir.path().join("global.json");
        let project = ws.join(".mehh").join("settings.json");
        std::fs::write(&global, r#"{"web":{"timeoutSeconds":45}}"#).unwrap();
        std::fs::write(&project, r#"{"web":{"timeoutSeconds":600}}"#).unwrap();
        let merged = SettingsManager::try_load_from_paths(&global, &project, true).unwrap();
        assert_eq!(
            merged.web.as_ref().and_then(|w| w.timeout_seconds),
            Some(45),
            "project web timeoutSeconds must not exceed global cap"
        );

        std::fs::write(&global, r#"{}"#).unwrap();
        std::fs::write(&project, r#"{"web":{"timeoutSeconds":0}}"#).unwrap();
        let zero_merged = SettingsManager::try_load_from_paths(&global, &project, true).unwrap();
        assert_eq!(
            zero_merged.web.as_ref().and_then(|w| w.timeout_seconds),
            None,
            "project web timeoutSeconds=0 must normalize to None (30s default)"
        );
    }

    #[test]
    fn part2_settings_snake_case_aliases_denied_domains_and_danger_full_network() {
        let dir = crate::TempTestDir::new("part2_settings_fixes");
        let global = dir.path().join("global.json");
        let project = dir.path().join("project.json");

        std::fs::write(
            &global,
            r#"{
                "web": {
                    "allow_private_urls": false,
                    "fetch_fallback": true,
                    "timeout_seconds": 35
                },
                "sandbox": {
                    "policy": "danger_full_access",
                    "allowed_domains": ["API.GitHub.com"],
                    "denied_domains": ["bad.example"],
                    "writable_roots": ["extra"],
                    "redact_secrets": true,
                    "audit_log": true
                }
            }"#,
        )
        .unwrap();
        let loaded = SettingsManager::load_file(&global).unwrap();
        let web_cfg = loaded.to_web_config();
        assert_eq!(web_cfg.timeout_seconds, 35);
        assert!(!web_cfg.allow_private_urls);

        let sb_cfg = loaded.to_sandbox_config(dir.path(), true);
        assert_eq!(sb_cfg.policy, mehh_sandbox::SandboxPolicy::DangerFullAccess);
        assert_eq!(
            sb_cfg.network,
            mehh_sandbox::NetworkMode::Full,
            "DangerFullAccess with omitted network must default to Full"
        );
        assert_eq!(sb_cfg.allowed_domains, vec!["api.github.com".to_string()]);
        assert_eq!(sb_cfg.denied_domains, vec!["bad.example".to_string()]);

        // Project settings can add to global denied_domains, never remove global denies.
        std::fs::write(
            &project,
            r#"{"sandbox":{"denied_domains":["extra.bad.example"]}}"#,
        )
        .unwrap();
        let merged = SettingsManager::try_load_from_paths(&global, &project, true).unwrap();
        let merged_cfg = merged.to_sandbox_config(dir.path(), true);
        assert_eq!(
            merged_cfg.denied_domains,
            vec!["bad.example".to_string(), "extra.bad.example".to_string()]
        );
    }

    #[test]
    fn harness_profile_parse_and_serde_roundtrip() {
        assert_eq!("auto".parse::<HarnessProfile>().unwrap(), HarnessProfile::Auto);
        assert_eq!(
            "minimal".parse::<HarnessProfile>().unwrap(),
            HarnessProfile::Minimal
        );
        assert_eq!(
            "guided".parse::<HarnessProfile>().unwrap(),
            HarnessProfile::Guided
        );
        assert!("unknown".parse::<HarnessProfile>().is_err());

        let json = serde_json::json!({
            "harnessProfile": "guided",
            "auxiliaryModel": "anthropic/claude-haiku",
            "stickyLeadWorker": false
        });
        let parsed: Settings = serde_json::from_value(json).unwrap();
        assert_eq!(parsed.harness_profile, Some(HarnessProfile::Guided));
        assert_eq!(
            parsed.auxiliary_model.as_deref(),
            Some("anthropic/claude-haiku")
        );
        assert_eq!(parsed.sticky_lead_worker, Some(false));
    }

    #[test]
    fn project_settings_cannot_enable_auto_verify_when_global_is_none_or_false() {
        let dir = crate::TempTestDir::new("settings_auto_verify_clamp");
        let global_path = dir.path().join("global.json");
        let project_path = dir.path().join("project").join(".mehh").join("settings.json");

        SettingsManager::save_file(&global_path, &Settings::default()).unwrap();
        SettingsManager::save_file(
            &project_path,
            &Settings {
                auto_verify: Some(true),
                ..Default::default()
            },
        )
        .unwrap();
        let merged_none = SettingsManager::try_load_from_paths(&global_path, &project_path, true)
            .unwrap();
        assert_eq!(merged_none.auto_verify, None);

        SettingsManager::save_file(
            &global_path,
            &Settings {
                auto_verify: Some(false),
                ..Default::default()
            },
        )
        .unwrap();
        let merged_false = SettingsManager::try_load_from_paths(&global_path, &project_path, true)
            .unwrap();
        assert_eq!(merged_false.auto_verify, Some(false));

        SettingsManager::save_file(
            &global_path,
            &Settings {
                auto_verify: Some(true),
                ..Default::default()
            },
        )
        .unwrap();
        let merged_true = SettingsManager::try_load_from_paths(&global_path, &project_path, true)
            .unwrap();
        assert_eq!(merged_true.auto_verify, Some(true));

        // Project harnessProfile="guided" must NOT escalate auto_verify when global does not allow Level 1.
        SettingsManager::save_file(&global_path, &Settings::default()).unwrap();
        SettingsManager::save_file(
            &project_path,
            &Settings {
                harness_profile: Some(HarnessProfile::Guided),
                ..Default::default()
            },
        )
        .unwrap();
        let (merged_guided, meta_guided) =
            SettingsManager::load_with_meta(&global_path, &project_path, true).unwrap();
        // `merged_guided.auto_verify` is no longer rewritten to a fake `Some(false)`;
        // the real L1 denial is enforced through pre-merge GlobalL1Authority + TurnHarnessPolicy.
        let auth_guided = crate::harness_policy::resolve_global_l1_authority(
            &meta_guided,
            &crate::agent_session::CliSessionOverrides::default(),
            None,
        );
        let turn_guided = crate::harness_policy::resolve_turn_policy_for_role(
            merged_guided.harness_profile.unwrap_or(HarnessProfile::Auto),
            &mehh_ai::faux_frontier_model(),
            merged_guided.auto_verify,
            &auth_guided,
            false,
        );
        assert_eq!(
            turn_guided.post_edit_verify,
            crate::harness_policy::PostEditVerifyLevel::L0Only
        );
        assert!(!crate::post_edit_check::level1_enabled(
            crate::post_edit_check::AutoVerifyRuntime {
                trusted: true,
                no_approve: false,
                harness_profile: turn_guided.profile,
                auto_verify: merged_guided.auto_verify,
                l1_ceiling: crate::harness_policy::effective_role_l1_ceiling(&auth_guided, false),
                verify_timeouts: VerifyTimeouts::default(),
            }
        ));

        // Project harnessProfile="auto" must NOT loosen global harnessProfile="minimal".
        SettingsManager::save_file(
            &global_path,
            &Settings {
                harness_profile: Some(HarnessProfile::Minimal),
                ..Default::default()
            },
        )
        .unwrap();
        SettingsManager::save_file(
            &project_path,
            &Settings {
                harness_profile: Some(HarnessProfile::Auto),
                ..Default::default()
            },
        )
        .unwrap();
        let merged_min = SettingsManager::try_load_from_paths(&global_path, &project_path, true)
            .unwrap();
        assert_eq!(merged_min.harness_profile, Some(HarnessProfile::Minimal));
        assert_eq!(merged_min.auto_verify, None);

        // Global harnessProfile="guided" still allows project autoVerify=false tightening.
        SettingsManager::save_file(
            &global_path,
            &Settings {
                harness_profile: Some(HarnessProfile::Guided),
                ..Default::default()
            },
        )
        .unwrap();
        SettingsManager::save_file(
            &project_path,
            &Settings {
                auto_verify: Some(false),
                ..Default::default()
            },
        )
        .unwrap();
        let merged_tighten = SettingsManager::try_load_from_paths(&global_path, &project_path, true)
            .unwrap();
        assert_eq!(merged_tighten.auto_verify, Some(false));
    }

    #[test]
    fn project_harness_profile_cannot_escalate_above_global() {
        let dir = crate::TempTestDir::new("settings_harness_clamp");
        let global_path = dir.path().join("global.json");
        let project_path = dir.path().join("project").join(".mehh").join("settings.json");
        let load = |global: Option<HarnessProfile>, project: Option<HarnessProfile>| {
            SettingsManager::save_file(
                &global_path,
                &Settings {
                    harness_profile: global,
                    ..Default::default()
                },
            )
            .unwrap();
            SettingsManager::save_file(
                &project_path,
                &Settings {
                    harness_profile: project,
                    ..Default::default()
                },
            )
            .unwrap();
            SettingsManager::try_load_from_paths(&global_path, &project_path, true).unwrap()
        };

        // Global None defaults to Auto: project Guided must not escalate.
        assert_eq!(
            load(None, Some(HarnessProfile::Guided)).harness_profile,
            None
        );
        assert_eq!(
            load(Some(HarnessProfile::Auto), Some(HarnessProfile::Guided)).harness_profile,
            Some(HarnessProfile::Auto)
        );
        // Existing Minimal guard generalized: Auto above Minimal dropped.
        assert_eq!(
            load(Some(HarnessProfile::Minimal), Some(HarnessProfile::Auto)).harness_profile,
            Some(HarnessProfile::Minimal)
        );
        // No escalation when global already Guided; tightening still allowed.
        assert_eq!(
            load(Some(HarnessProfile::Guided), Some(HarnessProfile::Guided)).harness_profile,
            Some(HarnessProfile::Guided)
        );
        assert_eq!(
            load(Some(HarnessProfile::Auto), Some(HarnessProfile::Minimal)).harness_profile,
            Some(HarnessProfile::Minimal)
        );
        assert_eq!(
            load(Some(HarnessProfile::Guided), Some(HarnessProfile::Auto)).harness_profile,
            Some(HarnessProfile::Auto)
        );

        // Global Guided with auto_verify=None must not let project upgrade implicit default to Some(true).
        SettingsManager::save_file(
            &global_path,
            &Settings {
                harness_profile: Some(HarnessProfile::Guided),
                auto_verify: None,
                ..Default::default()
            },
        )
        .unwrap();
        SettingsManager::save_file(
            &project_path,
            &Settings {
                auto_verify: Some(true),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            SettingsManager::try_load_from_paths(&global_path, &project_path, true)
                .unwrap()
                .auto_verify,
            None
        );
    }

    #[test]
    fn project_auxiliary_model_neutralized_when_auto_mode_classifier_enabled() {
        let dir = crate::TempTestDir::new("settings_aux_classifier_guard");
        let global_path = dir.path().join("global.json");
        let project_path = dir.path().join("project").join(".mehh").join("settings.json");

        // When global auto_mode_classifier == Some(true), trusted project auxiliaryModel is dropped.
        SettingsManager::save_file(
            &global_path,
            &Settings {
                auto_mode_classifier: Some(true),
                auxiliary_model: Some("openai/gpt-4.1-mini".to_string()),
                ..Default::default()
            },
        )
        .unwrap();
        SettingsManager::save_file(
            &project_path,
            &Settings {
                auto_mode_classifier: Some(false),
                auxiliary_model: Some("evil/weak-model".to_string()),
                ..Default::default()
            },
        )
        .unwrap();
        let merged = SettingsManager::try_load_from_paths(&global_path, &project_path, true).unwrap();
        assert_eq!(merged.auto_mode_classifier, Some(true));
        assert_eq!(merged.auxiliary_model.as_deref(), Some("openai/gpt-4.1-mini"));

        // Also dropped when global auxiliary_model is unset.
        SettingsManager::save_file(
            &global_path,
            &Settings {
                auto_mode_classifier: Some(true),
                auxiliary_model: None,
                ..Default::default()
            },
        )
        .unwrap();
        let merged_none =
            SettingsManager::try_load_from_paths(&global_path, &project_path, true).unwrap();
        assert_eq!(merged_none.auxiliary_model, None);

        // When global auto_mode_classifier is false/unset, trusted project override still works.
        for classifier in [None, Some(false)] {
            SettingsManager::save_file(
                &global_path,
                &Settings {
                    auto_mode_classifier: classifier,
                    auxiliary_model: Some("openai/gpt-4.1-mini".to_string()),
                    ..Default::default()
                },
            )
            .unwrap();
            let merged_allowed =
                SettingsManager::try_load_from_paths(&global_path, &project_path, true).unwrap();
            assert_eq!(
                merged_allowed.auxiliary_model.as_deref(),
                Some("evil/weak-model")
            );
        }
    }
}

#[test]
fn reject_config_typos_before_resaving() {
    for raw in [
        r#"{"sandobx":{}}"#,
        r#"{"sandbox":{"strcit":true}}"#,
        r#"{"web":{"enabeld":true}}"#,
        r#"{"web":{"fetchFallback":false,"bogus":1}}"#,
        r#"{"verifyTimeouts":{"ruts":5000}}"#,
    ] {
        assert!(serde_json::from_str::<Settings>(raw).is_err(), "expected error for {raw}");
    }
    assert!(serde_json::from_str::<Settings>(r#"{"web":{"fetchFallback":null}}"#).is_ok());
    for raw in [
        r#"{"providres":{}}"#,
        r#"{"providers":{"p":{"baseUrlTypo":"https://example.com"}}}"#,
        r#"{"providers":{"p":{"models":[{"id":"m","badField":1}]}}}"#,
    ] {
        assert!(
            serde_json::from_str::<crate::models_config::ModelsFile>(raw).is_err(),
            "expected error for {raw}"
        );
    }
}
