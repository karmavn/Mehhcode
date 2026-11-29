use std::collections::VecDeque;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

use crate::policy::{NetworkMode, SandboxBackendPreference, SandboxPolicy, SandboxStatus};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SandboxError {
    Message(String),
    StrictUnavailable(String),
    ProxyFailed(String),
}

impl SandboxError {
    pub fn new(msg: impl Into<String>) -> Self {
        Self::Message(msg.into())
    }

    pub fn strict_unavailable(msg: impl Into<String>) -> Self {
        Self::StrictUnavailable(msg.into())
    }

    pub fn proxy_failed(msg: impl Into<String>) -> Self {
        Self::ProxyFailed(msg.into())
    }
}

impl std::fmt::Display for SandboxError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SandboxError::Message(m)
            | SandboxError::StrictUnavailable(m)
            | SandboxError::ProxyFailed(m) => f.write_str(m),
        }
    }
}

impl std::error::Error for SandboxError {}

/// A spawn after policy has been applied to it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxInvocation {
    pub program: String,
    pub args: Vec<String>,
    pub status: SandboxStatus,
}

/// Complete execution plan passed to an OS backend before spawning a child process.
#[derive(Debug, Clone)]
pub struct SandboxPlan {
    pub policy: SandboxPolicy,
    pub cwd: PathBuf,
    /// Paths mounted read-only or masked even when they do not exist yet.
    pub protected_paths: Vec<PathBuf>,
    /// Paths whose contents must never be readable by the child.
    pub deny_read_paths: Vec<PathBuf>,
    /// Legacy boolean network toggle kept in sync with `network_mode == NetworkMode::Full`.
    pub network: bool,
    /// Tri-state network mode (`Off`, `Allowlist`, `Full`).
    pub network_mode: NetworkMode,
    /// Normalized domain allowlist used when `network_mode == NetworkMode::Allowlist`.
    pub allowed_domains: Vec<String>,
    /// Additional writable roots (currently only used when explicitly configured).
    pub extra_writable_roots: Vec<PathBuf>,
    /// Fail closed if the OS backend cannot enforce full sandbox isolation.
    pub strict: bool,
    /// Backend selection policy (`Auto`, `Native`, or `None`).
    pub backend: SandboxBackendPreference,
    /// Host loopback proxy port for macOS/Windows `NetworkMode::Allowlist`.
    pub proxy_port: Option<u16>,
    /// Host Unix domain socket path for Linux `bwrap --unshare-net` proxy bridging.
    pub proxy_uds_path: Option<PathBuf>,
    /// Binary path used to run the Linux UDS bridge (`mehh --__mehh-sandbox-bridge`).
    pub bridge_exe: Option<PathBuf>,
    /// Extra environment variables injected for the sandboxed child (e.g., proxy URLs).
    pub extra_env: Vec<(String, String)>,
}

pub(crate) const PROTECTED_NAMES: &[&str] = &[".git", ".mehh", ".agents", ".codex"];
const SKIP_SCAN_DIR_NAMES: &[&str] = &["target", "node_modules", ".git", ".venv", "dist", "build"];
const MAX_ENV_FILES: usize = 256;
const MAX_WALK_DEPTH: usize = 6;

fn strip_verbatim_for_cmp(path: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        let s = path.to_string_lossy();
        let bytes = s.as_bytes();
        let normalized = if bytes.len() >= 8 && bytes[..8].eq_ignore_ascii_case(br"\\?\UNC\") {
            format!(r"\\{}", &s[8..])
        } else if let Some(rest) = s.strip_prefix(r"\\?\") {
            rest.to_string()
        } else {
            s.into_owned()
        };
        PathBuf::from(normalized.to_ascii_lowercase())
    }
    #[cfg(not(windows))]
    {
        path.to_path_buf()
    }
}

#[cfg(windows)]
fn component_eq_win(a: std::path::Component<'_>, b: std::path::Component<'_>) -> bool {
    let sa = a.as_os_str().to_string_lossy();
    let sb = b.as_os_str().to_string_lossy();
    if sa.is_ascii() && sb.is_ascii() {
        sa.eq_ignore_ascii_case(&sb)
    } else {
        sa.to_lowercase() == sb.to_lowercase()
    }
}

fn path_starts_with_norm(path: &Path, norm_root: &Path) -> bool {
    #[cfg(windows)]
    {
        let raw = path.to_string_lossy();
        let bytes = raw.as_bytes();
        let stripped: std::borrow::Cow<'_, str> =
            if bytes.len() >= 8 && bytes[..8].eq_ignore_ascii_case(br"\\?\UNC\") {
                std::borrow::Cow::Owned(format!(r"\\{}", &raw[8..]))
            } else if let Some(rest) = raw.strip_prefix(r"\\?\") {
                match raw {
                    std::borrow::Cow::Borrowed(b) => std::borrow::Cow::Borrowed(&b[4..]),
                    std::borrow::Cow::Owned(_) => std::borrow::Cow::Owned(rest.to_string()),
                }
            } else {
                raw
            };
        let mut p_comps = Path::new(stripped.as_ref()).components();
        for rc in norm_root.components() {
            match p_comps.next() {
                Some(pc) if component_eq_win(pc, rc) => {}
                _ => return false,
            }
        }
        true
    }
    #[cfg(not(windows))]
    {
        path.starts_with(norm_root)
    }
}

impl SandboxPlan {
    pub fn new(policy: SandboxPolicy, cwd: impl Into<PathBuf>) -> Self {
        let cwd = cwd.into();
        let mut protected_paths: Vec<PathBuf> = PROTECTED_NAMES
            .iter()
            .map(|name| cwd.join(name))
            .collect();
        let mut deny_read_paths = Vec::new();

        if let Some(home) = home_dir() {
            deny_read_paths.push(home.join(".ssh"));
            deny_read_paths.push(home.join(".aws"));
            deny_read_paths.push(home.join(".mehh").join("agent").join("auth.json"));
            deny_read_paths.push(home.join(".mehh").join("agent").join("mcp-auth.json"));
            protected_paths.push(home.join(".mehh").join("agent").join("permissions.json"));
            protected_paths.push(home.join(".mehh").join("agent").join("trust.json"));
        }
        if policy != SandboxPolicy::DangerFullAccess {
            deny_read_paths.extend(find_env_files(&cwd));
        }

        let network_mode = if matches!(policy, SandboxPolicy::DangerFullAccess) {
            NetworkMode::Full
        } else {
            NetworkMode::Off
        };

        Self {
            policy,
            cwd,
            protected_paths,
            deny_read_paths,
            network: network_mode == NetworkMode::Full,
            network_mode,
            allowed_domains: Vec::new(),
            extra_writable_roots: Vec::new(),
            strict: false,
            backend: SandboxBackendPreference::Auto,
            proxy_port: None,
            proxy_uds_path: None,
            bridge_exe: None,
            extra_env: Vec::new(),
        }
    }

    /// Resolves the effective network mode, honoring both legacy `network: true` and `network_mode`.
    pub fn effective_network_mode(&self) -> NetworkMode {
        if self.policy == SandboxPolicy::DangerFullAccess || self.network {
            NetworkMode::Full
        } else {
            self.network_mode
        }
    }

    /// Fail-closed check before any ACL or mount is handed to a child.
    pub fn prepare(&self) -> Result<PreparedSandbox, SandboxError> {
        let cwd = self
            .cwd
            .canonicalize()
            .map_err(|e| SandboxError::new(format!("cannot canonicalize cwd: {e}")))?;
        if !cwd.is_dir() {
            return Err(SandboxError::new("cwd is not a directory"));
        }
        let mut extra_writable_roots = Vec::new();
        let mut protected_inputs = self.protected_paths.clone();
        let mut deny_read_inputs = self.deny_read_paths.clone();
        if crate::backend::cwd_access(self.policy) == crate::backend::CwdAccess::Writable {
            for raw_root in &self.extra_writable_roots {
                let canon_root = raw_root.canonicalize().map_err(|e| {
                    SandboxError::new(format!(
                        "cannot canonicalize writable root {}: {e}",
                        raw_root.display()
                    ))
                })?;
                if !canon_root.is_dir() {
                    return Err(SandboxError::new(format!(
                        "writable root {} is not a directory",
                        raw_root.display()
                    )));
                }
                let (hop, resolved_root) =
                    path_through_writable_symlink_and_resolve(&canon_root, &canon_root)?;
                if hop || resolved_root != canon_root {
                    return Err(SandboxError::new(format!(
                        "refusing sandbox: writable root {} traverses an unsafe symlink",
                        raw_root.display()
                    )));
                }
                if canon_root != cwd && !extra_writable_roots.contains(&canon_root) {
                    for name in PROTECTED_NAMES {
                        protected_inputs.push(canon_root.join(name));
                    }
                    deny_read_inputs.extend(find_env_files(&canon_root));
                    extra_writable_roots.push(canon_root);
                }
            }
        }

        let writable_roots_for_check = std::iter::once(&cwd)
            .chain(extra_writable_roots.iter())
            .cloned()
            .collect::<Vec<_>>();
        let check_protected_list = |inputs: &[PathBuf], label: &str| -> Result<Vec<PathBuf>, SandboxError> {
            let mut resolved_out = Vec::with_capacity(inputs.len());
            for path in inputs {
                let reanchored = if self.cwd != cwd {
                    path.strip_prefix(&self.cwd)
                        .ok()
                        .map(|rel| cwd.join(rel))
                } else {
                    None
                };
                let check_path = reanchored.as_deref().unwrap_or(path);
                let mut chosen: Option<PathBuf> = None;
                for root in &writable_roots_for_check {
                    let (through_symlink, resolved) =
                        path_through_writable_symlink_and_resolve(check_path, root)?;
                    if through_symlink {
                        return Err(SandboxError::new(format!(
                            "refusing sandbox: {label} {} is reachable through a writable symlink",
                            path.display()
                        )));
                    }
                    if chosen.is_none() {
                        chosen = Some(resolved);
                    }
                }
                if let Some(res) = chosen {
                    if !resolved_out.contains(&res) {
                        resolved_out.push(res);
                    }
                }
            }
            Ok(resolved_out)
        };
        let protected_paths = check_protected_list(&protected_inputs, "protected path")?;
        let deny_read_paths = check_protected_list(&deny_read_inputs, "protected path")?;

        for p in std::iter::once(&cwd)
            .chain(extra_writable_roots.iter())
            .chain(protected_paths.iter())
            .chain(deny_read_paths.iter())
        {
            #[cfg(any(target_os = "macos", target_os = "linux"))]
            {
                let Some(s) = p.to_str() else {
                    return Err(SandboxError::new(format!(
                        "refusing sandbox: non-UTF-8 path {}",
                        p.display()
                    )));
                };
                if s.contains('\0') {
                    return Err(SandboxError::new("refusing sandbox: path contains NUL byte"));
                }
            }
            #[cfg(windows)]
            {
                use std::os::windows::ffi::OsStrExt;
                if p.as_os_str().encode_wide().any(|u| u == 0) {
                    return Err(SandboxError::new("refusing sandbox: path contains NUL byte"));
                }
            }
        }
        Ok(PreparedSandbox {
            cwd,
            extra_writable_roots,
            protected_paths,
            deny_read_paths,
        })
    }
}

pub struct PreparedSandbox {
    cwd: PathBuf,
    extra_writable_roots: Vec<PathBuf>,
    protected_paths: Vec<PathBuf>,
    deny_read_paths: Vec<PathBuf>,
}

impl PreparedSandbox {
    pub fn cwd(&self) -> &Path {
        &self.cwd
    }
    pub fn extra_writable_roots(&self) -> &[PathBuf] {
        &self.extra_writable_roots
    }
    pub fn protected_paths(&self) -> &[PathBuf] {
        &self.protected_paths
    }
    pub fn deny_read_paths(&self) -> &[PathBuf] {
        &self.deny_read_paths
    }
}

pub(crate) fn home_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        std::env::var_os("USERPROFILE")
            .filter(|s| !s.is_empty())
            .or_else(|| std::env::var_os("HOME").filter(|s| !s.is_empty()))
            .map(PathBuf::from)
    }
    #[cfg(not(windows))]
    {
        std::env::var_os("HOME")
            .filter(|s| !s.is_empty())
            .or_else(|| std::env::var_os("USERPROFILE").filter(|s| !s.is_empty()))
            .map(PathBuf::from)
    }
}

#[inline]
fn starts_with_ignore_ascii_case(s: &str, prefix: &str) -> bool {
    let sb = s.as_bytes();
    let pb = prefix.as_bytes();
    sb.len() >= pb.len() && sb[..pb.len()].eq_ignore_ascii_case(pb)
}

#[inline]
fn ends_with_ignore_ascii_case(s: &str, suffix: &str) -> bool {
    let sb = s.as_bytes();
    let xb = suffix.as_bytes();
    sb.len() >= xb.len() && sb[sb.len() - xb.len()..].eq_ignore_ascii_case(xb)
}

/// Walk a bounded tree for `.env` files. Bounded depth and match count keep
/// startup predictable on large repositories.
pub(crate) fn find_env_files(root: &Path) -> Vec<PathBuf> {
    fn visit(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) {
        if depth > MAX_WALK_DEPTH || out.len() >= MAX_ENV_FILES {
            return;
        }
        let entries = match std::fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(_) => return,
        };
        for entry in entries.flatten() {
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            let name = entry.file_name();
            let name_s = name.to_string_lossy();
            let is_env = name_s.eq_ignore_ascii_case(".env")
                || starts_with_ignore_ascii_case(&name_s, ".env.")
                || ends_with_ignore_ascii_case(&name_s, ".env");
            let should_recurse = ft.is_dir()
                && !ft.is_symlink()
                && !SKIP_SCAN_DIR_NAMES
                    .iter()
                    .any(|skip| name_s.eq_ignore_ascii_case(skip));
            if !is_env && !should_recurse {
                continue;
            }
            let path = entry.path();
            if should_recurse {
                if is_env {
                    out.push(path.clone());
                    if out.len() >= MAX_ENV_FILES {
                        return;
                    }
                }
                visit(&path, depth + 1, out);
            } else if is_env {
                out.push(path);
                if out.len() >= MAX_ENV_FILES {
                    return;
                }
            }
        }
    }
    let mut out = Vec::new();
    visit(root, 0, &mut out);
    out
}

/// A protected path that crosses a symlink located inside the writable root
/// (or an external symlink pointing into or hopping through the writable root)
/// can be redirected by the child after policy evaluation (TOCTTOU).
fn path_through_writable_symlink_and_resolve(
    path: &Path,
    writable_root: &Path,
) -> Result<(bool, PathBuf), SandboxError> {
    const MAX_SYMLINK_HOPS: usize = 40;

    enum WalkStep {
        Prefix(OsString),
        RootDir,
        ParentDir,
        Normal(OsString),
        ExitSymlink,
    }

    fn collect_steps(p: &Path) -> Vec<WalkStep> {
        let mut steps = Vec::new();
        for comp in p.components() {
            match comp {
                std::path::Component::Prefix(prefix) => {
                    steps.push(WalkStep::Prefix(prefix.as_os_str().to_os_string()));
                }
                std::path::Component::RootDir => steps.push(WalkStep::RootDir),
                std::path::Component::CurDir => {}
                std::path::Component::ParentDir => steps.push(WalkStep::ParentDir),
                std::path::Component::Normal(seg) => {
                    steps.push(WalkStep::Normal(seg.to_os_string()));
                }
            }
        }
        steps
    }

    let anchored = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .map_err(|e| SandboxError::new(format!("cannot resolve cwd: {e}")))?
    };

    let norm_root = strip_verbatim_for_cmp(writable_root);

    let mut pending: VecDeque<WalkStep> = collect_steps(&anchored).into();
    let mut cur = PathBuf::new();
    let mut missing = false;
    let mut symlink_hops = 0usize;
    let mut active_symlink_depth = 0usize;

    while let Some(step) = pending.pop_front() {
        match step {
            WalkStep::Prefix(p) => cur.push(p),
            WalkStep::RootDir => {
                cur.push(std::path::Component::RootDir.as_os_str());
                if let Ok(canon) = cur.canonicalize() {
                    cur = canon;
                }
            }
            WalkStep::ParentDir => {
                cur.pop();
                if cur.exists() {
                    if let Ok(canon) = cur.canonicalize() {
                        cur = canon;
                        missing = false;
                    }
                }
                if active_symlink_depth > 0 && path_starts_with_norm(&cur, &norm_root) {
                    return Ok((true, cur));
                }
            }
            WalkStep::ExitSymlink => {
                if active_symlink_depth > 0 && path_starts_with_norm(&cur, &norm_root) {
                    return Ok((true, cur));
                }
                active_symlink_depth = active_symlink_depth.saturating_sub(1);
            }
            WalkStep::Normal(seg) => {
                let next = cur.join(&seg);
                if active_symlink_depth > 0 && path_starts_with_norm(&next, &norm_root) {
                    return Ok((true, next));
                }
                if missing {
                    cur = next;
                    continue;
                }
                match std::fs::symlink_metadata(&next) {
                    Ok(meta) if meta.file_type().is_symlink() => {
                        if path_starts_with_norm(&cur, &norm_root)
                            || path_starts_with_norm(&next, &norm_root)
                        {
                            return Ok((true, next));
                        }
                        symlink_hops += 1;
                        if symlink_hops > MAX_SYMLINK_HOPS {
                            return Err(SandboxError::new(format!(
                                "refusing sandbox: symlink loop or excessive depth at {}",
                                next.display()
                            )));
                        }
                        let target = std::fs::read_link(&next).map_err(|e| {
                            SandboxError::new(format!("cannot read symlink {}: {e}", next.display()))
                        })?;
                        let mut target_steps = collect_steps(&target);
                        if target.is_absolute() || target.has_root() {
                            cur = PathBuf::new();
                            missing = false;
                        }
                        pending.push_front(WalkStep::ExitSymlink);
                        while let Some(s) = target_steps.pop() {
                            pending.push_front(s);
                        }
                        active_symlink_depth += 1;
                    }
                    Ok(_) => {
                        if path_starts_with_norm(&cur, &norm_root) {
                            cur = next;
                        } else {
                            cur = next.canonicalize().unwrap_or(next);
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                        missing = true;
                        cur = next;
                    }
                    Err(e) => {
                        return Err(SandboxError::new(format!(
                            "cannot inspect {}: {e}",
                            next.display()
                        )));
                    }
                }
            }
        }
    }
    Ok((false, cur))
}

/// Keys matching the denylist are removed before a child is spawned so build
/// scripts and `npm test` cannot exfiltrate the agent's credentials.
pub fn is_secret_env_key(key: &str) -> bool {
    const SUFFIXES: &[&str] = &[
        "_API_KEY",
        "_APIKEY",
        "_SECRET",
        "_SECRET_KEY",
        "_ACCESS_KEY",
        "_STORAGE_KEY",
        "_TOKEN",
        "_PASSWORD",
        "_PASSWD",
        "_PRIVATE_KEY",
        "_CREDENTIALS",
        "_DATABASE_URL",
        "_REDIS_URL",
        "_CONNECTION_STRING",
        "_DSN",
    ];
    const EXACT: &[&str] = &[
        "API_KEY",
        "APIKEY",
        "SECRET",
        "TOKEN",
        "PASSWORD",
        "PASSWD",
        "PRIVATE_KEY",
        "DATABASE_URL",
        "REDIS_URL",
        "GOOGLE_APPLICATION_CREDENTIALS",
        "CONNECTION_STRING",
        "DSN",
        "SSH_AUTH_SOCK",
        "GPG_AGENT_INFO",
        "WSL_INTEROP",
        "DOCKER_AUTH_CONFIG",
    ];

    starts_with_ignore_ascii_case(key, "AWS_")
        || SUFFIXES
            .iter()
            .any(|suffix| ends_with_ignore_ascii_case(key, suffix))
        || EXACT.iter().any(|exact| key.eq_ignore_ascii_case(exact))
}

/// Probes the best available sandbox enforcement status for a given configuration.
pub fn probe_status_for_config(policy: SandboxPolicy) -> SandboxStatus {
    if policy == SandboxPolicy::DangerFullAccess {
        return SandboxStatus::degraded("DangerFullAccess: sandbox disabled by user");
    }
    #[cfg(target_os = "linux")]
    {
        if crate::backend::bwrap::find_in_path("bwrap").is_some() {
            return SandboxStatus::active("bwrap");
        }
        return SandboxStatus::degraded("bwrap binary not found on PATH");
    }
    #[cfg(target_os = "macos")]
    {
        if Path::new("/usr/bin/sandbox-exec").exists() {
            return SandboxStatus::active("seatbelt");
        }
        return SandboxStatus::degraded("/usr/bin/sandbox-exec unavailable");
    }
    #[cfg(target_os = "windows")]
    {
        SandboxStatus::partial(
            "windows-restricted-token",
            "Restricted token + hardened Job Object active; full FS/net namespaces require Linux/macOS",
        )
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    {
        SandboxStatus::degraded("no OS sandbox backend available")
    }
}
