#[cfg(any(target_os = "macos", test))]
use std::path::PathBuf;
#[cfg(any(target_os = "macos", test))]
use std::sync::atomic::{AtomicU64, Ordering};
#[cfg(target_os = "macos")]
use std::sync::Mutex;

#[cfg(any(target_os = "macos", test))]
use crate::backend::{cwd_access, CwdAccess};
#[cfg(any(target_os = "macos", test))]
use crate::policy::NetworkMode;
#[cfg(any(target_os = "macos", test))]
use crate::prepare::{PreparedSandbox, SandboxPlan};

#[cfg(target_os = "macos")]
pub(crate) const PROFILE_RETAIN: std::time::Duration = std::time::Duration::from_secs(60);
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
        let Some(rest) = name_str
            .strip_prefix("mehh-sandbox-")
            .and_then(|s| s.strip_suffix(".sbp"))
        else {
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
        if !meta.file_type().is_file() {
            continue;
        }
        if meta.modified().is_ok_and(|m| m <= cutoff) {
            let _ = std::fs::remove_file(&path);
        }
    }
}

#[cfg(any(target_os = "macos", test))]
static PROFILE_COUNTER: AtomicU64 = AtomicU64::new(0);
#[cfg(target_os = "macos")]
pub(crate) static PROFILE_GUARDS: Mutex<Vec<(std::time::Instant, ProfileGuard)>> = Mutex::new(Vec::new());

#[cfg(any(target_os = "macos", test))]
pub(crate) struct ProfileGuard(pub(crate) PathBuf);

#[cfg(any(target_os = "macos", test))]
impl Drop for ProfileGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Each call gets its own path so concurrent spawns cannot swap allowlists.
#[cfg(any(target_os = "macos", test))]
pub(crate) fn seatbelt_profile_path() -> PathBuf {
    let id = PROFILE_COUNTER.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!("mehh-sandbox-{}-{id}.sbp", std::process::id()))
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
           (global-name \"com.apple.trustd.agent\") \
           (global-name \"com.apple.mDNSResponder\") \
           (global-name \"com.apple.SystemConfiguration.DNSConfiguration\"))\n\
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
         (subpath \"/private/etc\") (subpath \"/private/tmp\") (subpath \"/opt/homebrew\"))\n\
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
        for rel in [".cargo", ".rustup", ".nvm", ".local", ".pyenv", ".volta", "Library"] {
            let p = home.join(rel);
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
        profile.push_str("\") (subpath \"/private/tmp\"))\n");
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
        NetworkMode::Full => profile.push_str("(allow network*)\n"),
        NetworkMode::Allowlist => {
            if let Some(port) = plan.proxy_port {
                profile.push_str(&format!(
                    "(allow network-outbound (remote ip \"localhost:{port}\"))\n"
                ));
            }
        }
        NetworkMode::Off => {}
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
