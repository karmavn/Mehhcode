use std::collections::VecDeque;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

use crate::policy::{
    NetworkMode, SandboxBackendPreference, SandboxConfig, SandboxPolicy, SandboxStatus,
};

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

/// RAII guard retaining per-invocation sandbox artifacts (e.g. Seatbelt `.sbp` profiles and
/// private temp directories) until the child process finishes.
#[derive(Debug, Clone)]
pub struct SandboxCleanupGuard(#[allow(dead_code)] std::sync::Arc<SandboxCleanupInner>);

#[derive(Debug)]
struct SandboxCleanupInner {
    files: Vec<PathBuf>,
    dirs: Vec<PathBuf>,
}

impl Drop for SandboxCleanupInner {
    fn drop(&mut self) {
        for f in &self.files {
            let _ = std::fs::remove_file(f);
        }
        for d in &self.dirs {
            let _ = std::fs::remove_dir_all(d);
        }
    }
}

impl SandboxCleanupGuard {
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub(crate) fn new(files: Vec<PathBuf>, dirs: Vec<PathBuf>) -> Self {
        Self(std::sync::Arc::new(SandboxCleanupInner { files, dirs }))
    }
}

/// A spawn after policy has been applied to it.
#[derive(Debug, Clone)]
pub struct SandboxInvocation {
    pub program: String,
    pub args: Vec<String>,
    pub extra_env: Vec<(String, String)>,
    pub cwd: PathBuf,
    pub status: SandboxStatus,
    cleanup_guard: Option<SandboxCleanupGuard>,
}

impl PartialEq for SandboxInvocation {
    fn eq(&self, other: &Self) -> bool {
        self.program == other.program
            && self.args == other.args
            && self.extra_env == other.extra_env
            && self.cwd == other.cwd
            && self.status == other.status
    }
}

impl Eq for SandboxInvocation {}

impl SandboxInvocation {
    pub(crate) fn new(
        program: String,
        args: Vec<String>,
        extra_env: Vec<(String, String)>,
        cwd: PathBuf,
        status: SandboxStatus,
    ) -> Self {
        Self {
            program,
            args,
            extra_env,
            cwd,
            status,
            cleanup_guard: None,
        }
    }

    /// Detaches the cleanup guard so the caller controls when per-spawn temp files/dirs are deleted.
    pub fn take_cleanup_guard(&mut self) -> Option<SandboxCleanupGuard> {
        self.cleanup_guard.take()
    }

    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub(crate) fn with_cleanup_guard(mut self, guard: SandboxCleanupGuard) -> Self {
        self.cleanup_guard = Some(guard);
        self
    }
}

/// Complete execution plan passed to an OS backend before spawning a child process.
#[derive(Debug, Clone)]
pub struct SandboxPlan {
    pub policy: SandboxPolicy,
    pub cwd: PathBuf,
    /// Paths protected from writes: macOS Seatbelt denies writes even before paths exist;
    /// Linux `bwrap` mounts existing paths (and existing intermediate ancestors inside writable
    /// roots) read-only without mutating host directories.
    pub protected_paths: Vec<PathBuf>,
    /// Paths whose contents must never be readable by the child.
    pub deny_read_paths: Vec<PathBuf>,
    /// Tri-state network mode (`Off`, `Allowlist`, `Full`).
    pub network_mode: NetworkMode,
    /// Normalized domain allowlist used when `network_mode == NetworkMode::Allowlist`.
    pub allowed_domains: Vec<String>,
    /// Normalized domain denylist overriding `allowed_domains` when `network_mode == NetworkMode::Allowlist`.
    pub denied_domains: Vec<String>,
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
    /// Optional per-sandbox private temp directory (used by macOS Seatbelt).
    pub sandbox_tmpdir: Option<PathBuf>,
    /// Extra environment variables injected for the sandboxed child (e.g., proxy URLs).
    pub extra_env: Vec<(String, String)>,
    pub(crate) env_scan_truncated: bool,
}

pub(crate) const PROTECTED_NAMES: &[&str] = &[".git", ".mehh", ".agents", ".codex"];
const SKIP_SCAN_DIR_NAMES: &[&str] = &[
    "target",
    "node_modules",
    ".git",
    ".venv",
    "dist",
    "build",
];
const MAX_ENV_FILES: usize = 512;
const MAX_WALK_DEPTH: usize = 12;
const MAX_WALK_DIRS: usize = 2048;

#[cfg(windows)]
pub(crate) fn strip_verbatim_prefix(path: &Path) -> std::borrow::Cow<'_, Path> {
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    let wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    const VERBATIM_PREFIX: &[u16] = &[b'\\' as u16, b'\\' as u16, b'?' as u16, b'\\' as u16];
    let Some(rest) = wide.strip_prefix(VERBATIM_PREFIX) else {
        return std::borrow::Cow::Borrowed(path);
    };
    let is_unc = rest.len() >= 4
        && (rest[0] == b'U' as u16 || rest[0] == b'u' as u16)
        && (rest[1] == b'N' as u16 || rest[1] == b'n' as u16)
        && (rest[2] == b'C' as u16 || rest[2] == b'c' as u16)
        && rest[3] == b'\\' as u16;
    let stripped = if is_unc {
        let mut unc = vec![b'\\' as u16, b'\\' as u16];
        unc.extend_from_slice(&rest[4..]);
        OsString::from_wide(&unc)
    } else {
        OsString::from_wide(rest)
    };
    std::borrow::Cow::Owned(PathBuf::from(stripped))
}

fn strip_verbatim_for_cmp(path: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        PathBuf::from(strip_verbatim_prefix(path).to_string_lossy().to_ascii_lowercase())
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
            deny_read_paths.push(home.join(".cargo").join("credentials"));
            deny_read_paths.push(home.join(".cargo").join("credentials.toml"));
            deny_read_paths.push(home.join(".gnupg"));
            deny_read_paths.push(home.join(".kube").join("config"));
            deny_read_paths.push(home.join(".docker").join("config.json"));
            deny_read_paths.push(home.join(".config").join("gh").join("hosts.yml"));
            deny_read_paths.push(home.join(".config").join("gcloud"));
            deny_read_paths.push(home.join(".azure"));
            deny_read_paths.push(home.join(".config").join("hub"));
            deny_read_paths.push(home.join(".config").join("pip").join("pip.conf"));
            deny_read_paths.push(home.join(".netrc"));
            deny_read_paths.push(home.join(".npmrc"));
            deny_read_paths.push(home.join(".pypirc"));
            deny_read_paths.push(home.join(".git-credentials"));
            deny_read_paths.push(home.join(".pgpass"));
            deny_read_paths.push(home.join(".my.cnf"));
            deny_read_paths.push(home.join(".vault-token"));
            deny_read_paths.push(home.join(".yarnrc"));
            deny_read_paths.push(home.join(".yarnrc.yml"));
            deny_read_paths.push(home.join(".gem").join("credentials"));
            deny_read_paths.push(home.join(".m2").join("settings.xml"));
            deny_read_paths.push(home.join(".nuget").join("NuGet").join("NuGet.Config"));
            deny_read_paths.push(home.join(".mehh").join("agent").join("auth.json"));
            deny_read_paths.push(home.join(".mehh").join("agent").join("mcp-auth.json"));
            protected_paths.push(home.join(".mehh").join("agent").join("permissions.json"));
            protected_paths.push(home.join(".mehh").join("agent").join("trust.json"));
        }
        let mut env_scan_truncated = false;
        if policy != SandboxPolicy::DangerFullAccess && !is_forbidden_writable_root(&cwd) {
            let (env_files, nested_protected, truncated) = find_env_and_protected_bounded(&cwd);
            deny_read_paths.extend(env_files);
            protected_paths.extend(nested_protected);
            env_scan_truncated = truncated;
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
            network_mode,
            allowed_domains: Vec::new(),
            denied_domains: Vec::new(),
            extra_writable_roots: Vec::new(),
            strict: false,
            backend: SandboxBackendPreference::Auto,
            proxy_port: None,
            proxy_uds_path: None,
            bridge_exe: None,
            sandbox_tmpdir: None,
            extra_env: Vec::new(),
            env_scan_truncated,
        }
    }

    /// Resolves the effective network mode (`DangerFullAccess` always implies `NetworkMode::Full`).
    pub fn effective_network_mode(&self) -> NetworkMode {
        if self.policy == SandboxPolicy::DangerFullAccess {
            NetworkMode::Full
        } else {
            self.network_mode
        }
    }

    /// Fail-closed check before any ACL or mount is handed to a child.
    pub fn prepare(&self) -> Result<PreparedSandbox, SandboxError> {
        if self.env_scan_truncated {
            return Err(SandboxError::new(
                "refusing sandbox: workspace .env/protected scan exceeded safety limit",
            ));
        }
        let cwd = self
            .cwd
            .canonicalize()
            .map_err(|e| SandboxError::new(format!("cannot canonicalize cwd: {e}")))?;
        if !cwd.is_dir() {
            return Err(SandboxError::new("cwd is not a directory"));
        }
        if self.policy == SandboxPolicy::WorkspaceWrite && is_forbidden_writable_root(&cwd) {
            return Err(SandboxError::new(format!(
                "refusing sandbox: system directory '{}' cannot be a writable cwd",
                cwd.display()
            )));
        }
        let mut extra_writable_roots = Vec::new();
        let mut protected_inputs = self.protected_paths.clone();
        let mut deny_read_inputs = self.deny_read_paths.clone();
        if crate::backend::cwd_access(self.policy) == crate::backend::CwdAccess::Writable {
            for raw_root in &self.extra_writable_roots {
                let anchored_raw = if raw_root.is_absolute() {
                    if self.cwd != cwd {
                        raw_root
                            .strip_prefix(&self.cwd)
                            .ok()
                            .map_or_else(|| raw_root.clone(), |rel| cwd.join(rel))
                    } else {
                        raw_root.clone()
                    }
                } else {
                    cwd.join(raw_root)
                };
                let canon_root = anchored_raw.canonicalize().map_err(|e| {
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
                if is_forbidden_writable_root(&canon_root) {
                    return Err(SandboxError::new(format!(
                        "refusing sandbox: system directory '{}' cannot be an extra writable root",
                        canon_root.display()
                    )));
                }
                let check_roots: Vec<PathBuf> = std::iter::once(&cwd)
                    .chain(extra_writable_roots.iter())
                    .map(|r| strip_verbatim_for_cmp(r))
                    .collect();
                let (hop, resolved_root, _) =
                    path_through_writable_symlink_and_resolve(&anchored_raw, &check_roots)?;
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
                    let (env_files, nested_protected, truncated) =
                        find_env_and_protected_bounded(&canon_root);
                    if truncated {
                        return Err(SandboxError::new(format!(
                            "refusing sandbox: .env/protected scan in writable root '{}' exceeded safety limit",
                            canon_root.display()
                        )));
                    }
                    deny_read_inputs.extend(env_files);
                    protected_inputs.extend(nested_protected);
                    extra_writable_roots.push(canon_root);
                }
            }
        }

        let writable_cwd = crate::backend::cwd_access(self.policy) == crate::backend::CwdAccess::Writable;
        let writable_roots_for_check = if writable_cwd {
            std::iter::once(&cwd)
                .chain(extra_writable_roots.iter())
                .cloned()
                .collect::<Vec<_>>()
        } else {
            Vec::new()
        };
        let norm_writable_roots: Vec<PathBuf> = writable_roots_for_check
            .iter()
            .map(|r| strip_verbatim_for_cmp(r))
            .collect();
        let norm_cwds: Vec<PathBuf> = std::iter::once(&cwd)
            .chain(extra_writable_roots.iter())
            .map(|r| strip_verbatim_for_cmp(r))
            .collect();
        let push_unique = |out: &mut Vec<PathBuf>, p: PathBuf| {
            if !out.contains(&p) {
                out.push(p);
            }
        };
        #[cfg(any(target_os = "linux", test))]
        let mut deny_read_symlinks: Vec<(PathBuf, DenyReadSymlinkState)> = Vec::new();
        #[cfg(any(target_os = "linux", test))]
        let mut record_deny_read_symlink =
            |link_path: &Path, resolved_target: &Path, writable_roots: &[PathBuf]| {
                if deny_read_symlinks.iter().any(|(l, _)| l == link_path) {
                    return;
                }
                match std::fs::canonicalize(link_path) {
                    Ok(canon) => {
                        deny_read_symlinks
                            .push((link_path.to_path_buf(), DenyReadSymlinkState::Live(canon)));
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                        let norm_resolved = strip_verbatim_for_cmp(resolved_target);
                        let target_in_writable = writable_roots
                            .iter()
                            .any(|root| path_starts_with_norm(&norm_resolved, root));
                        if !target_in_writable {
                            if let Ok(raw_target) = std::fs::read_link(link_path) {
                                deny_read_symlinks.push((
                                    link_path.to_path_buf(),
                                    DenyReadSymlinkState::Dangling(raw_target),
                                ));
                            }
                        }
                    }
                    Err(_) => {}
                }
            };
        #[cfg_attr(not(any(target_os = "linux", test)), allow(unused_mut))]
        let mut check_protected_list = |inputs: &[PathBuf],
                                        label: &str,
                                        relax_workspace_symlinks: bool,
                                        record_symlinks: bool|
         -> Result<Vec<PathBuf>, SandboxError> {
            #[cfg(not(any(target_os = "linux", test)))]
            let _ = record_symlinks;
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
                let is_relaxed_monorepo_entry = relax_workspace_symlinks && {
                    check_path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(is_env_file_name)
                        && norm_cwds
                            .iter()
                            .any(|root| path_starts_with_norm(&strip_verbatim_for_cmp(check_path), root))
                };
                let (through_symlink, resolved, leaf_is_symlink) =
                    path_through_writable_symlink_and_resolve(check_path, &norm_writable_roots)?;
                if through_symlink {
                    if !is_relaxed_monorepo_entry {
                        return Err(SandboxError::new(format!(
                            "refusing sandbox: {label} {} is reachable through a writable symlink",
                            path.display()
                        )));
                    }
                    // For monorepo symlinked `.env*` entries in WorkspaceWrite,
                    // mask both the symlink path and its canonical resolved target without failing setup.
                    let (_, resolved_target, resolved_leaf_is_symlink) =
                        path_through_writable_symlink_and_resolve(check_path, &[])?;
                    if resolved_leaf_is_symlink {
                        #[cfg(any(target_os = "linux", test))]
                        if record_symlinks {
                            record_deny_read_symlink(
                                check_path,
                                &resolved_target,
                                &norm_writable_roots,
                            );
                        }
                        push_unique(&mut resolved_out, check_path.to_path_buf());
                    } else if std::fs::symlink_metadata(check_path).is_ok() {
                        push_unique(&mut resolved_out, check_path.to_path_buf());
                    }
                    push_unique(&mut resolved_out, resolved_target);
                    continue;
                }
                // In ReadOnly mode, also include an existing symlink path itself alongside its
                // resolved target so neither the link nor the target can be accessed.
                // Note: ReadOnly symlink state is recorded here (relaxed monorepo `.env*`
                // entries in WorkspaceWrite are recorded above); bwrap re-checks by path,
                // leaving a residual path-based TOCTTOU window between validation and exec.
                if norm_writable_roots.is_empty() && leaf_is_symlink {
                    #[cfg(any(target_os = "linux", test))]
                    if record_symlinks {
                        record_deny_read_symlink(check_path, &resolved, &norm_writable_roots);
                    }
                    push_unique(&mut resolved_out, check_path.to_path_buf());
                }
                push_unique(&mut resolved_out, resolved);
            }
            Ok(resolved_out)
        };
        let protected_paths =
            check_protected_list(&protected_inputs, "protected path", writable_cwd, false)?;
        let deny_read_paths =
            check_protected_list(&deny_read_inputs, "protected path", writable_cwd, true)?;
        let missing_protected_paths = protected_paths
            .iter()
            .filter(|p| !p.exists())
            .cloned()
            .collect();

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
            missing_protected_paths,
            deny_read_paths,
            #[cfg(any(target_os = "linux", test))]
            deny_read_symlinks,
        })
    }
}

fn is_forbidden_writable_root(canon: &Path) -> bool {
    #[cfg(not(windows))]
    {
        const FORBIDDEN: &[&str] = &[
            "/",
            "/dev",
            "/proc",
            "/sys",
            "/etc",
            "/usr",
            "/bin",
            "/sbin",
            "/lib",
            "/lib64",
            "/boot",
            "/System",
            "/Library",
            "/private/etc",
            "/private/var/db",
        ];
        if FORBIDDEN.iter().any(|p| canon == Path::new(p)) {
            return true;
        }
        canon.starts_with("/dev") || canon.starts_with("/proc") || canon.starts_with("/sys")
    }
    #[cfg(windows)]
    {
        let norm = strip_verbatim_for_cmp(canon);
        let mut comps = norm.components();
        let has_only_drive_root = matches!(comps.next(), Some(std::path::Component::Prefix(_)))
            && match comps.next() {
                None => true,
                Some(std::path::Component::RootDir) => comps.next().is_none(),
                Some(_) => false,
            };
        if has_only_drive_root {
            return true;
        }
        let sys_root = std::env::var_os("SystemRoot")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
        let norm_sys = strip_verbatim_for_cmp(&sys_root);
        path_starts_with_norm(&norm, &norm_sys)
    }
}

#[cfg(any(target_os = "linux", test))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DenyReadSymlinkState {
    Live(PathBuf),
    Dangling(PathBuf),
}

pub struct PreparedSandbox {
    cwd: PathBuf,
    extra_writable_roots: Vec<PathBuf>,
    protected_paths: Vec<PathBuf>,
    missing_protected_paths: Vec<PathBuf>,
    deny_read_paths: Vec<PathBuf>,
    #[cfg(any(target_os = "linux", test))]
    deny_read_symlinks: Vec<(PathBuf, DenyReadSymlinkState)>,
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
    pub fn missing_protected_paths(&self) -> &[PathBuf] {
        &self.missing_protected_paths
    }
    pub fn deny_read_paths(&self) -> &[PathBuf] {
        &self.deny_read_paths
    }
    #[cfg(any(target_os = "linux", test))]
    pub(crate) fn deny_read_symlink_state(&self, path: &Path) -> Option<&DenyReadSymlinkState> {
        self.deny_read_symlinks
            .iter()
            .find(|(link, _)| link == path)
            .map(|(_, state)| state)
    }
    #[cfg(test)]
    pub(crate) fn for_test_with_cwd(cwd: PathBuf) -> Self {
        Self::for_test_with_roots(cwd, Vec::new())
    }

    #[cfg(test)]
    pub(crate) fn for_test_with_roots(cwd: PathBuf, extra_writable_roots: Vec<PathBuf>) -> Self {
        Self {
            cwd,
            extra_writable_roots,
            protected_paths: Vec::new(),
            missing_protected_paths: Vec::new(),
            deny_read_paths: Vec::new(),
            deny_read_symlinks: Vec::new(),
        }
    }
}

pub(crate) fn home_dir() -> Option<PathBuf> {
    let non_empty_env = |name: &str| {
        std::env::var_os(name).filter(|v| !v.to_string_lossy().trim().is_empty())
    };
    #[cfg(windows)]
    {
        non_empty_env("USERPROFILE")
            .or_else(|| non_empty_env("HOME"))
            .or_else(|| {
                let drive = non_empty_env("HOMEDRIVE")?;
                let path = non_empty_env("HOMEPATH")?;
                let mut combined = drive;
                combined.push(path);
                Some(combined)
            })
            .map(PathBuf::from)
    }
    #[cfg(not(windows))]
    {
        non_empty_env("HOME")
            .or_else(|| non_empty_env("USERPROFILE"))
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

#[inline]
pub fn is_public_env_template_name(name_s: &str) -> bool {
    name_s.eq_ignore_ascii_case(".env.example")
        || name_s.eq_ignore_ascii_case(".env.sample")
        || name_s.eq_ignore_ascii_case(".env.template")
}

#[inline]
pub(crate) fn is_env_file_name(name_s: &str) -> bool {
    !is_public_env_template_name(name_s)
        && (name_s.eq_ignore_ascii_case(".env")
            || name_s.eq_ignore_ascii_case(".envrc")
            || starts_with_ignore_ascii_case(name_s, ".env.")
            || ends_with_ignore_ascii_case(name_s, ".env"))
}

const MAX_PROTECTED_DIRS: usize = 256;

/// Walk a bounded tree for `.env` files and nested protected directories/files
/// (`.git`, `.mehh`, `.agents`, `.codex`). Single pass keeps startup predictable.
pub(crate) fn find_env_and_protected_bounded(root: &Path) -> (Vec<PathBuf>, Vec<PathBuf>, bool) {
    fn visit(
        dir: &Path,
        depth: usize,
        inside_protected: bool,
        dirs_visited: &mut usize,
        env_out: &mut Vec<PathBuf>,
        protected_out: &mut Vec<PathBuf>,
        truncated: &mut bool,
    ) {
        if depth > MAX_WALK_DEPTH {
            if std::fs::read_dir(dir).is_ok_and(|mut it| it.next().is_some()) {
                *truncated = true;
            }
            return;
        }
        if *dirs_visited >= MAX_WALK_DIRS
            || env_out.len() >= MAX_ENV_FILES
            || protected_out.len() >= MAX_PROTECTED_DIRS
        {
            *truncated = true;
            return;
        }
        *dirs_visited += 1;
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
            let is_protected = depth > 0
                && !inside_protected
                && PROTECTED_NAMES
                    .iter()
                    .any(|p| name_s.eq_ignore_ascii_case(p));
            if is_protected {
                if protected_out.len() >= MAX_PROTECTED_DIRS {
                    *truncated = true;
                    return;
                }
                let path = entry.path();
                protected_out.push(path.clone());
                // Recurse into non-.git protected dirs (.mehh, .agents, .codex) so nested .env*
                // files remain read-denied on Linux bwrap, matching root-level behavior.
                if ft.is_dir() && !ft.is_symlink() && !name_s.eq_ignore_ascii_case(".git") {
                    visit(
                        &path,
                        depth + 1,
                        true,
                        dirs_visited,
                        env_out,
                        protected_out,
                        truncated,
                    );
                    if *truncated {
                        return;
                    }
                }
                continue;
            }
            let is_env = is_env_file_name(&name_s);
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
                    if env_out.len() >= MAX_ENV_FILES {
                        *truncated = true;
                        return;
                    }
                    env_out.push(path.clone());
                }
                visit(
                    &path,
                    depth + 1,
                    inside_protected,
                    dirs_visited,
                    env_out,
                    protected_out,
                    truncated,
                );
                if *truncated {
                    return;
                }
            } else if is_env {
                if env_out.len() >= MAX_ENV_FILES {
                    *truncated = true;
                    return;
                }
                env_out.push(path);
            }
        }
    }
    let mut env_out = Vec::new();
    let mut protected_out = Vec::new();
    let mut dirs_visited = 0usize;
    let mut truncated = false;
    visit(
        root,
        0,
        false,
        &mut dirs_visited,
        &mut env_out,
        &mut protected_out,
        &mut truncated,
    );
    (env_out, protected_out, truncated)
}

#[cfg(test)]
pub(crate) fn find_env_files_bounded(root: &Path) -> (Vec<PathBuf>, bool) {
    let (env_files, _protected, truncated) = find_env_and_protected_bounded(root);
    (env_files, truncated)
}

#[cfg(test)]
pub(crate) fn find_env_files(root: &Path) -> Vec<PathBuf> {
    find_env_files_bounded(root).0
}

/// A protected path that crosses a symlink located inside a writable root
/// (or an external symlink pointing into or hopping through a writable root)
/// can be redirected by the child after policy evaluation (TOCTTOU).
fn path_through_writable_symlink_and_resolve(
    path: &Path,
    norm_writable_roots: &[PathBuf],
) -> Result<(bool, PathBuf, bool), SandboxError> {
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

    let in_writable = |p: &Path| -> bool {
        if norm_writable_roots.is_empty() {
            return false;
        }
        let norm_p = strip_verbatim_for_cmp(p);
        norm_writable_roots
            .iter()
            .any(|root| path_starts_with_norm(&norm_p, root))
    };

    let anchored = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .map_err(|e| SandboxError::new(format!("cannot resolve cwd: {e}")))?
    };

    let mut pending: VecDeque<WalkStep> = collect_steps(&anchored).into();
    let mut cur = PathBuf::new();
    let mut missing = false;
    let mut symlink_hops = 0usize;
    let mut active_symlink_depth = 0usize;
    let mut leaf_is_symlink = false;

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
                if active_symlink_depth > 0 && in_writable(&cur) {
                    return Ok((true, cur, false));
                }
            }
            WalkStep::ExitSymlink => {
                if active_symlink_depth > 0 && in_writable(&cur) {
                    return Ok((true, cur, false));
                }
                active_symlink_depth = active_symlink_depth.saturating_sub(1);
            }
            WalkStep::Normal(seg) => {
                let next = cur.join(&seg);
                if active_symlink_depth > 0 && in_writable(&next) {
                    return Ok((true, next, false));
                }
                if missing {
                    cur = next;
                    continue;
                }
                match std::fs::symlink_metadata(&next) {
                    Ok(meta) if meta.file_type().is_symlink() => {
                        if in_writable(&cur) || in_writable(&next) {
                            return Ok((true, next, false));
                        }
                        if active_symlink_depth == 0 && pending.is_empty() {
                            leaf_is_symlink = true;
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
                        if target.is_absolute() {
                            cur = PathBuf::new();
                            missing = false;
                        } else if target.has_root() {
                            // Preserve drive prefix (e.g. `C:`) on Windows drive-relative targets like `\foo\bar`.
                            cur = cur
                                .components()
                                .next()
                                .and_then(|c| {
                                    matches!(c, std::path::Component::Prefix(_))
                                        .then(|| PathBuf::from(c.as_os_str()))
                                })
                                .unwrap_or_default();
                            missing = false;
                        }
                        pending.push_front(WalkStep::ExitSymlink);
                        while let Some(s) = target_steps.pop() {
                            pending.push_front(s);
                        }
                        active_symlink_depth += 1;
                    }
                    Ok(_) => {
                        if in_writable(&cur) {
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
    Ok((false, cur, leaf_is_symlink))
}

pub(crate) fn is_non_secret_aws_config_key(key: &str) -> bool {
    const NON_SECRET_AWS: &[&str] = &[
        "AWS_REGION",
        "AWS_DEFAULT_REGION",
        "AWS_PROFILE",
        "AWS_DEFAULT_PROFILE",
        "AWS_STS_REGIONAL_ENDPOINTS",
        "AWS_SDK_LOAD_CONFIG",
        "AWS_CONFIG_FILE",
        "AWS_SHARED_CREDENTIALS_FILE",
        "AWS_EC2_METADATA_DISABLED",
        "AWS_MAX_ATTEMPTS",
        "AWS_RETRY_MODE",
    ];
    NON_SECRET_AWS
        .iter()
        .any(|allowed| key.eq_ignore_ascii_case(allowed))
}

/// Keys matching the denylist are removed before a child is spawned so build
/// scripts and `npm test` cannot exfiltrate the agent's credentials.
pub fn is_secret_env_key(key: &str) -> bool {
    if is_non_secret_aws_config_key(key) {
        return false;
    }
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
        "_CREDENTIAL",
        "_CREDENTIALS",
        "_AUTH",
        "_AUTH_HEADER",
        "_PRIVATE_KEY_PEM",
        "_KEY_PEM",
        "_CLIENT_KEY",
        "_TLS_KEY",
        "_SSL_KEY",
        "_SIGNING_KEY",
        "_ENCRYPTION_KEY",
        "_MASTER_KEY",
        "_DATABASE_URL",
        "_REDIS_URL",
        "_CONNECTION_STRING",
        "_DSN",
        "_MONGODB_URI",
        "_MONGO_URI",
        "_POSTGRES_URL",
        "_POSTGRESQL_URL",
        "_MYSQL_URL",
        "_AMQP_URL",
        "_BROKER_URL",
        "_WEBHOOK_URL",
        "_BEARER",
        "_BASIC_AUTH",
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
        "PGPASSWORD",
        "MYSQL_PWD",
        "KUBECONFIG",
        "NETRC",
        "GIT_ASKPASS",
        "SSH_ASKPASS",
        "MONGODB_URI",
        "MONGO_URI",
        "POSTGRES_URL",
        "POSTGRESQL_URL",
        "MYSQL_URL",
        "AMQP_URL",
        "CREDENTIAL",
        "CREDENTIALS",
        "AUTH",
        "VAULT_TOKEN",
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

/// Checks both the environment variable name and whether its value embeds URL userinfo credentials
/// (`scheme://user:pass@host` or token-as-username `scheme://token@host`), e.g.
/// `HTTP_PROXY=http://user:pass@proxy:8080` or `GIT_URL=https://ghp_xxx@github.com/org/repo`.
pub fn is_secret_env_entry(key: &str, value: &str) -> bool {
    if is_secret_env_key(key) {
        return true;
    }
    for (idx, _) in value.match_indices("://") {
        let rest = &value[idx + 3..];
        let authority_end = rest
            .find(|c: char| c.is_whitespace() || matches!(c, '/' | '?' | '#' | ',' | ';' | '"' | '\''))
            .unwrap_or(rest.len());
        let authority = &rest[..authority_end];
        if let Some((userinfo, host)) = authority.rsplit_once('@') {
            if host.is_empty() || userinfo.is_empty() {
                continue;
            }
            let (user, has_pass) = match userinfo.split_once(':') {
                Some((u, p)) => (u, !p.is_empty()),
                None => (userinfo, false),
            };
            if has_pass
                || (!user.is_empty()
                    && !matches!(user.to_ascii_lowercase().as_str(), "git" | "anonymous"))
            {
                return true;
            }
        }
    }
    false
}

/// Probes the best available sandbox enforcement status for a given policy.
///
/// Note: on Windows this reports `Partial` because native spawning uses
/// `backend::windows::spawn_windows_sandboxed`, whereas `wrap()` (an argv wrapper)
/// returns `Degraded` on Windows.
pub fn probe_status_for_config(policy: SandboxPolicy) -> SandboxStatus {
    if policy == SandboxPolicy::DangerFullAccess {
        return SandboxStatus::degraded("DangerFullAccess: sandbox disabled by user");
    }
    #[cfg(target_os = "linux")]
    {
        match crate::backend::bwrap::find_usable_bwrap() {
            Ok(_) => SandboxStatus::active("bwrap"),
            Err(reason) => SandboxStatus::degraded(reason),
        }
    }
    #[cfg(target_os = "macos")]
    {
        if Path::new("/usr/bin/sandbox-exec").exists() {
            return SandboxStatus::active("seatbelt");
        }
        SandboxStatus::degraded("/usr/bin/sandbox-exec unavailable")
    }
    #[cfg(target_os = "windows")]
    {
        SandboxStatus::partial(
            "windows-restricted-token",
            "Restricted token + hardened Job Object active; user-owned files (including .ssh/.aws/.env/auth.json) remain readable; full FS/net isolation requires Linux/macOS",
        )
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    {
        SandboxStatus::degraded("no OS sandbox backend available")
    }
}

/// Probes sandbox enforcement status while accounting for configured backend preference.
pub fn probe_status_for_sandbox_config(cfg: &SandboxConfig) -> SandboxStatus {
    if cfg.policy == SandboxPolicy::DangerFullAccess {
        return SandboxStatus::degraded("DangerFullAccess: sandbox disabled by user");
    }
    if cfg.backend == SandboxBackendPreference::None {
        return SandboxStatus::degraded("sandbox backend disabled by configuration");
    }
    let status = probe_status_for_config(cfg.policy);
    if cfg.backend == SandboxBackendPreference::Native && !status.is_enforced() {
        let base_reason = status
            .degraded_reason()
            .unwrap_or("native enforcement is unavailable");
        return SandboxStatus::degraded(format!(
            "native OS sandbox backend required ({base_reason})"
        ));
    }
    status
}

/// Host proxy endpoints and environment variables injected into a sandbox plan.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProxyPlanArgs {
    pub port: Option<u16>,
    pub env: Vec<(String, String)>,
    pub uds_path: Option<PathBuf>,
}

impl ProxyPlanArgs {
    /// Extracts proxy wiring inputs from an active host allowlist proxy.
    pub fn from_proxy(proxy: Option<&crate::net_proxy::SandboxNetworkProxy>) -> Self {
        let Some(proxy) = proxy else {
            return Self::default();
        };
        Self {
            port: proxy.bind_addr().map(|a| a.port()),
            env: proxy.proxy_env_vars(),
            uds_path: proxy.uds_path().map(Path::to_path_buf),
        }
    }
}

fn apply_sandbox_tmpdir_env(
    plan: &mut SandboxPlan,
    config: &SandboxConfig,
    cwd: &Path,
    _is_macos: bool,
    is_linux: bool,
) {
    if config.policy == SandboxPolicy::DangerFullAccess
        || config.backend == SandboxBackendPreference::None
        || plan.extra_env.iter().any(|(k, _)| k == "TMPDIR")
    {
        return;
    }
    if is_linux {
        let writable_cwd = config.policy == SandboxPolicy::WorkspaceWrite;
        let extra_has_tmp = writable_cwd
            && config
                .extra_writable_roots
                .iter()
                .any(|r| r == Path::new("/tmp"));
        if cwd != Path::new("/tmp") && !extra_has_tmp {
            plan.extra_env
                .push(("TMPDIR".to_string(), "/tmp".to_string()));
        }
    }
}

/// Builds a [`SandboxPlan`] for `config` and `cwd`, applying proxy settings and
/// platform temporary-directory overrides without clobbering prior environment entries.
pub fn build_sandbox_plan(
    config: &SandboxConfig,
    cwd: &Path,
    proxy: ProxyPlanArgs,
) -> SandboxPlan {
    build_sandbox_plan_for_os(
        config,
        cwd,
        proxy,
        cfg!(target_os = "macos"),
        cfg!(target_os = "linux"),
    )
}

/// OS-parameterized variant of [`build_sandbox_plan`] for cross-platform plan testing.
pub fn build_sandbox_plan_for_os(
    config: &SandboxConfig,
    cwd: &Path,
    proxy: ProxyPlanArgs,
    is_macos: bool,
    is_linux: bool,
) -> SandboxPlan {
    let mut plan = SandboxPlan::new(config.policy, cwd);
    let eff_net = if config.policy == SandboxPolicy::DangerFullAccess {
        NetworkMode::Full
    } else {
        config.network
    };
    plan.network_mode = eff_net;
    plan.allowed_domains = config.allowed_domains.clone();
    plan.denied_domains = config.denied_domains.clone();
    plan.extra_writable_roots = config.extra_writable_roots.clone();
    plan.strict = config.strict;
    plan.backend = config.backend;
    if let Some(port) = proxy.port {
        plan.proxy_port = Some(port);
    }
    if !proxy.env.is_empty() {
        plan.extra_env.extend(proxy.env);
    }
    if let Some(uds) = proxy.uds_path {
        plan.proxy_uds_path = Some(uds);
        plan.bridge_exe = crate::bridge::resolved_bridge_exe();
    }
    apply_sandbox_tmpdir_env(&mut plan, config, cwd, is_macos, is_linux);
    plan
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_sandbox_plan_preserves_tmpdir_alongside_proxy_env() {
        let cfg = SandboxConfig {
            policy: SandboxPolicy::ReadOnly,
            network: NetworkMode::Allowlist,
            allowed_domains: vec!["example.com".to_string()],
            extra_writable_roots: vec![PathBuf::from("/tmp")],
            ..Default::default()
        };
        let cwd = Path::new("/work/repo");
        let proxy = ProxyPlanArgs {
            port: Some(12345),
            env: vec![(
                "HTTP_PROXY".to_string(),
                "http://127.0.0.1:12345".to_string(),
            )],
            uds_path: None,
        };
        let mac_plan = build_sandbox_plan_for_os(&cfg, cwd, proxy.clone(), true, false);
        assert!(
            !mac_plan.extra_env.iter().any(|(k, _)| k == "TMPDIR"),
            "macOS build_sandbox_plan must not expose global /private/tmp via TMPDIR: {:?}",
            mac_plan.extra_env
        );
        assert!(mac_plan
            .extra_env
            .iter()
            .any(|(k, v)| k == "HTTP_PROXY" && v == "http://127.0.0.1:12345"));

        let linux_plan = build_sandbox_plan_for_os(&cfg, cwd, proxy, false, true);
        assert_eq!(
            linux_plan.extra_env.iter().filter(|(k, _)| k == "TMPDIR").count(),
            1
        );
        assert!(linux_plan
            .extra_env
            .iter()
            .any(|(k, v)| k == "HTTP_PROXY" && v == "http://127.0.0.1:12345"));
        assert!(linux_plan
            .extra_env
            .iter()
            .any(|(k, v)| k == "TMPDIR" && v == "/tmp"));

        let mut no_backend_cfg = SandboxConfig {
            policy: SandboxPolicy::WorkspaceWrite,
            backend: SandboxBackendPreference::None,
            ..Default::default()
        };
        let mac_no_backend =
            build_sandbox_plan_for_os(&no_backend_cfg, cwd, ProxyPlanArgs::default(), true, false);
        assert!(
            !mac_no_backend.extra_env.iter().any(|(k, _)| k == "TMPDIR"),
            "backend=None must not override TMPDIR on macOS: {:?}",
            mac_no_backend.extra_env
        );
        no_backend_cfg.network = NetworkMode::Allowlist;
        let linux_no_backend =
            build_sandbox_plan_for_os(&no_backend_cfg, cwd, ProxyPlanArgs::default(), false, true);
        assert!(
            !linux_no_backend.extra_env.iter().any(|(k, _)| k == "TMPDIR"),
            "backend=None must not override TMPDIR on Linux: {:?}",
            linux_no_backend.extra_env
        );
    }

    #[test]
    fn find_env_files_scans_vendor_and_third_party() {
        let root = std::env::temp_dir().join(format!(
            "sandbox_env_vendor_scan_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&root);
        for rel in [
            "vendor/.env",
            "third_party/.env.local",
            "target/.env",
            "node_modules/.env",
        ] {
            let p = root.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, b"SECRET=1").unwrap();
        }
        let (found, truncated) = find_env_files_bounded(&root);
        let _ = std::fs::remove_dir_all(&root);
        assert!(!truncated);
        let rels: Vec<String> = found
            .iter()
            .map(|p| {
                p.strip_prefix(&root)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/")
            })
            .collect();
        assert!(rels.iter().any(|r| r == "vendor/.env"), "rels: {rels:?}");
        assert!(
            rels.iter().any(|r| r == "third_party/.env.local"),
            "rels: {rels:?}"
        );
        assert!(!rels.iter().any(|r| r == "target/.env"), "rels: {rels:?}");
        assert!(
            !rels.iter().any(|r| r == "node_modules/.env"),
            "rels: {rels:?}"
        );
    }

    #[test]
    fn find_env_files_bounded_marks_truncated_on_non_empty_dir_past_max_depth() {
        let base = std::env::temp_dir().join(format!(
            "sandbox_env_depth_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let mut cur = base.clone();
        for i in 1..=(MAX_WALK_DEPTH + 1) {
            cur = cur.join(format!("d{i}"));
        }
        std::fs::create_dir_all(&cur).unwrap();

        // Empty directory at depth 13 must not report truncation.
        let (_, empty_truncated) = find_env_files_bounded(&base);
        assert!(!empty_truncated, "empty dir at depth 13 must not truncate");

        // Non-empty directory at depth 13 must report truncation and omit deeper .env.
        let deep_env = cur.join(".env");
        std::fs::write(&deep_env, b"SECRET=1").unwrap();
        let (found, truncated) = find_env_files_bounded(&base);
        let _ = std::fs::remove_dir_all(&base);
        assert!(truncated, "non-empty dir at depth 13 must set truncated = true");
        assert!(
            !found.iter().any(|p| p == &deep_env),
            "depth-13 .env should not be traversed: {found:?}"
        );
    }

    #[test]
    fn nested_protected_dirs_are_collected_in_cwd_and_extra_roots() {
        let base = std::env::temp_dir().join(format!(
            "sandbox_nested_prot_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let cwd = base.join("ws");
        let extra = base.join("extra");
        let sub_git = cwd.join("packages").join("subrepo").join(".git");
        let sub_agents = cwd.join("packages").join("subrepo").join(".agents");
        let sub_mehh_env = cwd.join("packages").join("subrepo").join(".mehh").join(".env");
        let sub_gitfile_dir = cwd.join("packages").join("worktree");
        let extra_git = extra.join("nested").join(".git");
        std::fs::create_dir_all(&sub_git).unwrap();
        std::fs::create_dir_all(&sub_agents).unwrap();
        std::fs::create_dir_all(sub_mehh_env.parent().unwrap()).unwrap();
        std::fs::write(&sub_mehh_env, b"SECRET=1").unwrap();
        std::fs::create_dir_all(&sub_gitfile_dir).unwrap();
        std::fs::write(sub_gitfile_dir.join(".git"), b"gitdir: /elsewhere").unwrap();
        std::fs::create_dir_all(&extra_git).unwrap();

        let mut plan = SandboxPlan::new(SandboxPolicy::WorkspaceWrite, &cwd);
        plan.extra_writable_roots.push(extra.clone());
        let prepared = plan.prepare().unwrap();
        let protected = prepared.protected_paths();
        let deny_read = prepared.deny_read_paths();
        let _ = std::fs::remove_dir_all(&base);
        assert!(
            protected.iter().any(|p| p.ends_with(std::path::Path::new("packages/subrepo/.git"))),
            "nested .git missing: {protected:?}"
        );
        assert!(
            protected.iter().any(|p| p.ends_with(std::path::Path::new("packages/subrepo/.agents"))),
            "nested .agents missing: {protected:?}"
        );
        assert!(
            protected.iter().any(|p| p.ends_with(std::path::Path::new("packages/worktree/.git"))),
            "nested .git gitfile missing: {protected:?}"
        );
        assert!(
            deny_read.iter().any(|p| p.ends_with(std::path::Path::new("packages/subrepo/.mehh/.env"))),
            "nested .mehh/.env missing from deny_read: {deny_read:?}"
        );
        assert!(
            protected.iter().any(|p| p.ends_with(std::path::Path::new("nested/.git"))),
            "nested extra .git missing: {protected:?}"
        );
    }

    #[test]
    fn is_secret_env_entry_checks_all_urls_and_token_usernames() {
        assert!(is_secret_env_entry(
            "URLS",
            "https://public.example.com https://user:pass@secret.example.com/api"
        ));
        assert!(is_secret_env_entry(
            "URLS",
            "https://public.example.com,https://ghp_1234567890@github.com/org/repo"
        ));
        assert!(is_secret_env_entry(
            "GIT_URL",
            "https://ghp_1234567890@github.com/org/repo.git"
        ));
        assert!(is_secret_env_entry(
            "GIT_URL",
            "https://ghp_1234567890:@github.com/org/repo.git"
        ));
        assert!(is_secret_env_entry(
            "API_URL",
            "https://user:p@ss@example.com/v1"
        ));
        assert!(!is_secret_env_entry(
            "URLS",
            "https://public.example.com https://cdn.example.com/asset.js"
        ));
        assert!(!is_secret_env_entry(
            "GIT_URL",
            "ssh://git@github.com/org/repo.git"
        ));
        assert!(!is_secret_env_entry(
            "FTP_URL",
            "ftp://anonymous@ftp.example.com/pub"
        ));
        assert!(!is_secret_env_entry(
            "NOTE",
            "https://example.com contact user@example.com"
        ));
    }
}
