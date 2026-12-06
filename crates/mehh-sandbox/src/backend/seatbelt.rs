#[cfg(target_os = "macos")]
use std::path::{Path, PathBuf};
#[cfg(not(target_os = "macos"))]
#[cfg(test)]
use std::path::{Path, PathBuf};
#[cfg(any(target_os = "macos", test))]
use std::sync::atomic::{AtomicU64, Ordering};

#[cfg(any(target_os = "macos", test))]
use crate::backend::{cwd_access, CwdAccess};
#[cfg(any(target_os = "macos", test))]
use crate::policy::NetworkMode;
#[cfg(any(target_os = "macos", test))]
use crate::prepare::{PreparedSandbox, SandboxPlan};

#[cfg(target_os = "macos")]
pub(crate) const PROFILE_STALE_AGE: std::time::Duration = std::time::Duration::from_secs(600);

#[cfg(any(target_os = "macos", test))]
pub(crate) fn prune_stale_seatbelt_profiles(dir: &std::path::Path, max_age: std::time::Duration) {
    let my_pid = std::process::id();
    let Some(cutoff) = std::time::SystemTime::now().checked_sub(max_age) else {
        return;
    };
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        let (is_profile, rest) = if let Some(r) = name_str
            .strip_prefix("mehh-sandbox-")
            .and_then(|s| s.strip_suffix(".sbp"))
        {
            (true, r)
        } else if let Some(r) = name_str.strip_prefix("mehh-sb-tmp-") {
            (false, r)
        } else {
            continue;
        };
        let Some((pid_str, _counter)) = rest.split_once('-') else {
            continue;
        };
        let Ok(pid) = pid_str.parse::<u32>() else {
            continue;
        };
        if pid == my_pid {
            continue;
        }
        let path = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if is_profile {
            if !meta.file_type().is_file() {
                continue;
            }
            if meta.modified().is_ok_and(|m| m <= cutoff) {
                let _ = std::fs::remove_file(&path);
            }
        } else if meta.file_type().is_dir() && meta.modified().is_ok_and(|m| m <= cutoff) {
            let _ = std::fs::remove_dir_all(&path);
        }
    }
}

#[cfg(any(target_os = "macos", test))]
static PROFILE_COUNTER: AtomicU64 = AtomicU64::new(0);

#[cfg(any(target_os = "macos", test))]
#[allow(dead_code)]
pub(crate) struct ProfileGuard(pub(crate) PathBuf);

#[cfg(any(target_os = "macos", test))]
impl Drop for ProfileGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

#[cfg(target_os = "macos")]
pub(crate) fn create_private_seatbelt_tmpdir() -> Result<PathBuf, crate::prepare::SandboxError> {
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher, Hasher};
    use std::os::unix::fs::DirBuilderExt;

    let pid = std::process::id();
    let base = std::env::temp_dir();
    for _ in 0..16 {
        let id = PROFILE_COUNTER.fetch_add(1, Ordering::Relaxed);
        let nonce = RandomState::new().build_hasher().finish();
        let candidate = base.join(format!("mehh-sb-tmp-{pid}-{id}-{nonce:016x}"));
        match std::fs::DirBuilder::new().mode(0o700).create(&candidate) {
            Ok(()) => {
                return candidate.canonicalize().map_err(|e| {
                    let _ = std::fs::remove_dir_all(&candidate);
                    crate::prepare::SandboxError::new(format!(
                        "cannot canonicalize private sandbox tmpdir: {e}"
                    ))
                });
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => {
                return Err(crate::prepare::SandboxError::new(format!(
                    "cannot create private sandbox tmpdir: {e}"
                )));
            }
        }
    }
    Err(crate::prepare::SandboxError::new(
        "exhausted unique paths creating private sandbox tmpdir",
    ))
}

/// Each call gets its own path so concurrent spawns cannot swap allowlists.
#[cfg(any(target_os = "macos", test))]
pub(crate) fn seatbelt_profile_path() -> PathBuf {
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher, Hasher};

    let id = PROFILE_COUNTER.fetch_add(1, Ordering::Relaxed);
    let nonce = RandomState::new().build_hasher().finish();
    std::env::temp_dir().join(format!(
        "mehh-sandbox-{}-{id}-{nonce:016x}.sbp",
        std::process::id()
    ))
}

/// Escape a value for a quoted SBPL string literal. Seatbelt uses C-style
/// escapes; an unescaped quote, backslash, or control character in a path
/// could close the literal or corrupt the profile.
#[cfg(any(target_os = "macos", test))]
pub(crate) fn escape_sbpl_string(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\0' => out.push_str("\\0"),
            c => out.push(c),
        }
    }
    out
}

#[cfg(any(target_os = "macos", test))]
fn escape_posix_ere(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 8);
    for ch in value.chars() {
        if matches!(ch, '\n' | '\r' | '\0') {
            continue;
        }
        if matches!(
            ch,
            '\\' | '.'
                | '^'
                | '$'
                | '*'
                | '+'
                | '?'
                | '('
                | ')'
                | '['
                | ']'
                | '{'
                | '}'
                | '|'
                | '"'
        ) {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

#[cfg(any(target_os = "macos", test))]
pub(crate) fn resolve_seatbelt_home_toolchain_paths(home: &Path) -> Vec<PathBuf> {
    let canon_home = home.canonicalize().unwrap_or_else(|_| home.to_path_buf());
    [
        ".cargo",
        ".rustup",
        ".nvm",
        ".local/bin",
        ".local/lib",
        ".pyenv",
        ".volta",
        "Library/Developer",
        "Library/Python",
        "Library/Caches/pip",
    ]
    .into_iter()
    .map(|rel| {
        let p = canon_home.join(rel);
        p.canonicalize().unwrap_or(p)
    })
    .collect()
}

#[cfg(any(target_os = "macos", test))]
pub(crate) fn seatbelt_profile(plan: &SandboxPlan, prepared: &PreparedSandbox) -> String {
    let cwd_s = escape_sbpl_string(&prepared.cwd().to_string_lossy());
    let mut profile = String::from(
        "(version 1)\n(deny default)\n(allow process-exec)\n(allow process-fork)\n\
         (allow sysctl-read)\n\
         (allow signal (target self))\n\
         (allow signal (target same-sandbox))\n\
         (allow process-info* (target same-sandbox))\n\
         (allow mach-lookup \
           (global-name \"com.apple.system.opendirectoryd.libinfo\") \
           (global-name \"com.apple.system.DirectoryService.libinfo_v1\") \
           (global-name \"com.apple.system.opendirectoryd.membership\") \
           (global-name \"com.apple.system.logger\") \
           (global-name \"com.apple.trustd\") \
           (global-name \"com.apple.trustd.agent\"))\n\
         (allow file-read-metadata)\n\
         (allow file-read* (literal \"/\"))\n\
         (allow file-read* (literal \"/tmp\") (literal \"/etc\") (literal \"/var\"))\n\
         (allow file-read* (subpath \"/private/var/select\") \
           (literal \"/private/var/db/xcode_select_link\") \
           (subpath \"/private/var/db/timezone\") \
           (subpath \"/private/var/db\") \
           (subpath \"/var/db\") \
           (literal \"/private/var/run/resolv.conf\"))\n\
         (allow file-read* (subpath \"/usr\") (subpath \"/System\") \
         (subpath \"/bin\") (subpath \"/sbin\") (subpath \"/dev\") \
         (subpath \"/Library\") (subpath \"/Applications\") (subpath \"/nix\") \
         (subpath \"/private/etc\") (subpath \"/opt/homebrew\"))\n\
         (allow file-map-executable (subpath \"/System\") (subpath \"/usr\") \
           (subpath \"/bin\") (subpath \"/sbin\") (subpath \"/Library\") \
           (subpath \"/Applications\") (subpath \"/nix\") (subpath \"/opt/homebrew\") \
           (subpath \"/private/var/db\"))\n\
         (allow file-write* (literal \"/dev/null\") (literal \"/dev/zero\"))\n\
         (allow file-write* (literal \"/dev/tty\") (literal \"/dev/dtracehelper\"))\n\
         (allow file-write-data (regex #\"^/dev/fd/(1|2)$\"))\n\
         (allow file-ioctl (literal \"/dev/dtracehelper\") (literal \"/dev/null\") (literal \"/dev/zero\") (regex #\"^/dev/ttys[0-9]+$\"))\n",
    );
    if let Some(home) = crate::prepare::home_dir() {
        for p in resolve_seatbelt_home_toolchain_paths(&home) {
            let escaped = escape_sbpl_string(&p.to_string_lossy());
            profile.push_str("(allow file-read* (subpath \"");
            profile.push_str(&escaped);
            profile.push_str("\"))\n(allow file-map-executable (subpath \"");
            profile.push_str(&escaped);
            profile.push_str("\"))\n");
        }
    }
    profile.push_str("(allow file-read* (subpath \"");
    profile.push_str(&cwd_s);
    profile.push_str("\"))\n(allow file-map-executable (subpath \"");
    profile.push_str(&cwd_s);
    profile.push_str("\"))\n");
    if cwd_access(plan.policy) == CwdAccess::Writable {
        profile.push_str("(allow file-write* (subpath \"");
        profile.push_str(&cwd_s);
        profile.push_str("\"))\n");
        if let Some(tmpdir) = plan.sandbox_tmpdir.as_deref() {
            let tmp_s = escape_sbpl_string(&tmpdir.to_string_lossy());
            profile.push_str("(allow file-read* (subpath \"");
            profile.push_str(&tmp_s);
            profile.push_str("\"))\n(allow file-write* (subpath \"");
            profile.push_str(&tmp_s);
            profile.push_str("\"))\n");
        }
        for root in prepared.extra_writable_roots() {
            let root_s = escape_sbpl_string(&root.to_string_lossy());
            profile.push_str("(allow file-read* (subpath \"");
            profile.push_str(&root_s);
            profile.push_str("\"))\n(allow file-map-executable (subpath \"");
            profile.push_str(&root_s);
            profile.push_str("\"))\n(allow file-write* (subpath \"");
            profile.push_str(&root_s);
            profile.push_str("\"))\n");
        }
    }
    match plan.effective_network_mode() {
        NetworkMode::Full => {
            profile.push_str("(allow network*)\n");
            profile.push_str(
                "(allow mach-lookup (global-name \"com.apple.mDNSResponder\") (global-name \"com.apple.SystemConfiguration.DNSConfiguration\"))\n",
            );
        }
        NetworkMode::Allowlist => {
            if let Some(port) = plan.proxy_port {
                profile.push_str(&format!(
                    "(allow network-outbound (remote ip \"localhost:{port}\"))\n"
                ));
            }
        }
        NetworkMode::Off => {}
    }
    if cwd_access(plan.policy) == CwdAccess::Writable {
        let mut protected_ancestors = std::collections::BTreeSet::new();
        let private_tmp = std::path::Path::new("/private/tmp");
        let tmp_anc_root = plan.sandbox_tmpdir.as_deref().unwrap_or(private_tmp);
        for root in std::iter::once(prepared.cwd())
            .chain(prepared.extra_writable_roots().iter().map(PathBuf::as_path))
            .chain(plan.sandbox_tmpdir.as_deref())
        {
            for target in prepared
                .protected_paths()
                .iter()
                .chain(prepared.deny_read_paths().iter())
            {
                if target.starts_with(root) && target != root {
                    let mut cur = target.parent();
                    while let Some(anc) = cur {
                        if anc == root || !anc.starts_with(root) {
                            break;
                        }
                        protected_ancestors.insert(anc.to_path_buf());
                        cur = anc.parent();
                    }
                }
            }
        }
        if plan.sandbox_tmpdir.is_some()
            || prepared.cwd().starts_with(private_tmp)
            || prepared
                .extra_writable_roots()
                .iter()
                .any(|r| r.starts_with(private_tmp))
        {
            for writable_target in std::iter::once(prepared.cwd())
                .chain(prepared.extra_writable_roots().iter().map(PathBuf::as_path))
            {
                if writable_target.starts_with(tmp_anc_root) && writable_target != tmp_anc_root {
                    let mut cur = Some(writable_target);
                    while let Some(anc) = cur {
                        if anc == tmp_anc_root || !anc.starts_with(tmp_anc_root) {
                            break;
                        }
                        protected_ancestors.insert(anc.to_path_buf());
                        cur = anc.parent();
                    }
                }
            }
            if tmp_anc_root == private_tmp && prepared.cwd().starts_with(private_tmp) {
                protected_ancestors.insert(prepared.cwd().to_path_buf());
            }
        }
        for anc in protected_ancestors {
            let escaped = escape_sbpl_string(&anc.to_string_lossy());
            profile.push_str("(deny file-write-unlink (literal \"");
            profile.push_str(&escaped);
            profile.push_str("\"))\n");
        }
    }
    let writable_cwd = cwd_access(plan.policy) == CwdAccess::Writable;
    let extra_roots: Vec<&std::path::Path> = if writable_cwd {
        prepared.extra_writable_roots().iter().map(PathBuf::as_path).collect()
    } else {
        Vec::new()
    };
    for root in std::iter::once(prepared.cwd()).chain(extra_roots) {
        let root_str = root.to_string_lossy();
        let trimmed = root_str.trim_end_matches('/');
        let re_root = escape_posix_ere(trimmed);
        let deny_rule = format!(r#"^{re_root}(/.*)?/(\.[eE][nN][vV](\.[^/]+)?|[^/]+\.[eE][nN][vV]|\.[eE][nN][vV][rR][cC])$"#);
        let allow_rule = format!(
            r#"^{re_root}(/.*)?/\.[eE][nN][vV]\.([eE][xX][aA][mM][pP][lL][eE]|[sS][aA][mM][pP][lL][eE]|[tT][eE][mM][pP][lL][aA][tT][eE])$"#
        );
        profile.push_str("(deny file-read* (regex #\"");
        profile.push_str(&deny_rule);
        profile.push_str("\"))\n(allow file-read* (regex #\"");
        profile.push_str(&allow_rule);
        profile.push_str("\"))\n");
        if writable_cwd {
            profile.push_str("(deny file-write* (regex #\"");
            profile.push_str(&deny_rule);
            profile.push_str("\"))\n(allow file-write* (regex #\"");
            profile.push_str(&allow_rule);
            profile.push_str("\"))\n");
        }
    }
    for path in prepared.protected_paths() {
        let escaped = escape_sbpl_string(&path.to_string_lossy());
        profile.push_str("(deny file-write* (subpath \"");
        profile.push_str(&escaped);
        profile.push_str("\"))\n");
    }
    for path in prepared.deny_read_paths() {
        let escaped = escape_sbpl_string(&path.to_string_lossy());
        profile.push_str("(deny file-read* (subpath \"");
        profile.push_str(&escaped);
        profile.push_str("\"))\n(deny file-map-executable (subpath \"");
        profile.push_str(&escaped);
        profile.push_str("\"))\n(deny file-write* (subpath \"");
        profile.push_str(&escaped);
        profile.push_str("\"))\n");
    }
    profile
}
