//! Kernel-level and host-proxy sandbox planning for shell tools and MCP servers.
//!
//! The policy is deliberately separate from approval: approval decides
//! whether a command may run, this module decides what it can reach once it
//! runs. Every backend reports whether isolation is full, partial, or degraded.

pub mod backend;
pub mod bridge;
pub mod net_proxy;
pub mod policy;
pub mod prepare;
pub mod process_tree;
pub mod redact;
pub mod violation;

#[cfg(unix)]
pub use bridge::run_linux_uds_bridge;
pub use bridge::{register_sandbox_bridge_exe, resolved_bridge_exe, SANDBOX_BRIDGE_FLAG};
pub use net_proxy::{
    default_public_ip_allowed, select_allowlist_proxy_transport_for_os, AllowlistProxyTransport,
    IpValidator, PooledProxyLease, ProxyPolicy, ProxyPolicyKey, ProxyPool, SandboxNetworkProxy,
};
pub use policy::{
    check_host_network_policy, domain_is_allowed, domain_matches_pattern,
    intersect_domain_allowlists, normalize_domain_pattern, NetworkMode, SandboxBackendPreference,
    SandboxConfig, SandboxPolicy, SandboxStatus,
};
pub use process_tree::is_pid_alive;
pub use prepare::{
    build_sandbox_plan, build_sandbox_plan_for_os, is_public_env_template_name, is_secret_env_entry,
    is_secret_env_key, probe_status_for_config, probe_status_for_sandbox_config, PreparedSandbox,
    ProxyPlanArgs, SandboxCleanupGuard, SandboxError, SandboxInvocation, SandboxPlan,
};
pub use redact::{
    is_dangerous_wrapper_env_key, is_proxy_env_key, redact_secrets,
    should_strip_inherited_proxy_env, RedactionSummary,
};
pub use violation::{
    classify_violation, BlockedNetworkAttempt, SandboxViolation, ViolationKind,
    STATUS_ACCESS_DENIED, STATUS_DLL_INIT_FAILED,
};

#[cfg(windows)]
pub use backend::windows::{
    create_restricted_dir, create_restricted_file, file_dacl_sddl, file_handle_identity,
    open_dir_nofollow, open_file_nofollow_read, verify_file_owner_and_single_link,
    verify_private_dir_handle, verify_private_file_handle,
};

#[cfg(unix)]
pub fn current_euid() -> u32 {
    extern "C" {
        fn geteuid() -> u32;
    }
    // SAFETY: POSIX `geteuid()` takes no arguments and cannot fail.
    unsafe { geteuid() }
}

/// Returns true if `path` is a regular file executable by the effective UID/GID
/// (accounting for root, owner, primary/supplementary groups, and other bits).
#[cfg(unix)]
pub fn is_executable_by_current_user(path: &std::path::Path) -> bool {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    extern "C" {
        fn getegid() -> u32;
        fn getgroups(size: i32, list: *mut u32) -> i32;
    }

    let Ok(meta) = path.metadata() else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    let mode = meta.permissions().mode();
    if mode & 0o111 == 0 {
        return false;
    }
    let euid = current_euid();
    if euid == 0 {
        return true;
    }
    if meta.uid() == euid {
        return mode & 0o100 != 0;
    }
    // SAFETY: POSIX `getegid()` takes no arguments and cannot fail.
    let egid = unsafe { getegid() };
    let mut in_group = meta.gid() == egid;
    if !in_group {
        // SAFETY: `size == 0` with a null buffer only queries the group count.
        let count = unsafe { getgroups(0, std::ptr::null_mut()) };
        if count > 0 {
            let mut groups = vec![0u32; count as usize];
            // SAFETY: `groups` holds `count` `u32` (`gid_t`) elements.
            let n = unsafe { getgroups(count, groups.as_mut_ptr()) };
            if n > 0 {
                in_group = groups[..n as usize].contains(&meta.gid());
            }
        }
    }
    if in_group {
        return mode & 0o010 != 0;
    }
    mode & 0o001 != 0
}

/// Returns the platform-specific POSIX `O_NOFOLLOW` flag bit.
#[cfg(unix)]
pub const fn o_nofollow_flag() -> i32 {
    #[cfg(all(target_os = "linux", any(target_arch = "aarch64", target_arch = "arm")))]
    {
        0o100000
    }
    #[cfg(all(target_os = "linux", not(any(target_arch = "aarch64", target_arch = "arm"))))]
    {
        0o400000
    }
    #[cfg(any(
        target_os = "macos",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly"
    ))]
    {
        0x0100
    }
    #[cfg(not(any(
        target_os = "linux",
        target_os = "macos",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly"
    )))]
    {
        0
    }
}

/// Returns the platform-specific POSIX `O_NONBLOCK` flag bit.
#[cfg(unix)]
pub const fn o_nonblock_flag() -> i32 {
    #[cfg(all(
        target_os = "linux",
        any(
            target_arch = "x86_64",
            target_arch = "x86",
            target_arch = "arm",
            target_arch = "aarch64",
            target_arch = "riscv64",
            target_arch = "s390x",
            target_arch = "powerpc",
            target_arch = "powerpc64",
            target_arch = "loongarch64"
        )
    ))]
    {
        0o4000
    }
    #[cfg(all(target_os = "linux", any(target_arch = "mips", target_arch = "mips64")))]
    {
        0x0080
    }
    #[cfg(all(target_os = "linux", any(target_arch = "sparc", target_arch = "sparc64")))]
    {
        0x4000
    }
    #[cfg(any(
        target_os = "macos",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly"
    ))]
    {
        0x0004
    }
    #[cfg(not(any(
        all(
            target_os = "linux",
            any(
                target_arch = "x86_64",
                target_arch = "x86",
                target_arch = "arm",
                target_arch = "aarch64",
                target_arch = "riscv64",
                target_arch = "s390x",
                target_arch = "powerpc",
                target_arch = "powerpc64",
                target_arch = "loongarch64",
                target_arch = "mips",
                target_arch = "mips64",
                target_arch = "sparc",
                target_arch = "sparc64"
            )
        ),
        target_os = "macos",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly"
    )))]
    {
        0
    }
}

#[cfg(unix)]
pub fn restrict_file_to_current_user(file: &std::fs::File) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    file.set_permissions(std::fs::Permissions::from_mode(0o600))
}

/// Verifies on an open Unix file handle that it is a regular non-symlink, single-link
/// file owned exclusively by the effective UID with no group/world permission bits.
#[cfg(unix)]
pub fn verify_private_file_handle(file: &std::fs::File) -> std::io::Result<()> {
    use std::os::unix::fs::MetadataExt;

    let meta = file.metadata()?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "Refusing symlink or non-regular spill file",
        ));
    }
    if meta.uid() != current_euid() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "Refusing spill file owned by another user",
        ));
    }
    if (meta.mode() & 0o077) != 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "Refusing spill file with group/world permissions",
        ));
    }
    if meta.nlink() != 1 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "Refusing hardlinked spill file",
        ));
    }
    Ok(())
}

#[cfg(unix)]
pub fn create_restricted_file(path: &std::path::Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    let file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    if let Err(err) = restrict_file_to_current_user(&file) {
        drop(file);
        let _ = std::fs::remove_file(path);
        return Err(err);
    }
    Ok(file)
}

/// Apply the plan to a command. Never silently drops restrictions: if no
/// kernel backend is available the returned status is `Degraded` (or fails
/// closed if `plan.strict` is true).
pub fn wrap(
    plan: &SandboxPlan,
    program: &str,
    args: &[String],
) -> Result<SandboxInvocation, SandboxError> {
    if plan.policy == SandboxPolicy::DangerFullAccess {
        return Ok(SandboxInvocation::new(
            program.to_string(),
            args.to_vec(),
            plan.extra_env.clone(),
            plan.cwd.clone(),
            SandboxStatus::degraded("DangerFullAccess: sandbox disabled by user"),
        ));
    }
    if plan.backend == SandboxBackendPreference::None {
        if plan.strict {
            return Err(SandboxError::strict_unavailable(
                "strict sandbox mode requested, but sandbox backend is set to none",
            ));
        }
        return Ok(SandboxInvocation::new(
            program.to_string(),
            args.to_vec(),
            plan.extra_env.clone(),
            plan.cwd.clone(),
            SandboxStatus::degraded("sandbox backend disabled by configuration"),
        ));
    }

    let eff_net = plan.effective_network_mode();
    #[cfg(target_os = "linux")]
    let bwrap_path = backend::bwrap::find_usable_bwrap().ok();
    if eff_net == NetworkMode::Allowlist {
        #[cfg(target_os = "linux")]
        if bwrap_path.is_some() && (plan.proxy_uds_path.is_none() || plan.bridge_exe.is_none()) {
            return Err(SandboxError::proxy_failed(
                "allowlist network requires host proxy UDS socket and bridge binary on Linux",
            ));
        }
        #[cfg(not(target_os = "linux"))]
        if plan.proxy_port.is_none() {
            return Err(SandboxError::proxy_failed(
                "allowlist network requires host loopback proxy port",
            ));
        }
    }

    let prepared = plan.prepare()?;
    #[cfg_attr(not(target_os = "macos"), allow(unused_mut))]
    let mut extra_env = plan.extra_env.clone();
    let effective_cwd = prepared.cwd().to_path_buf();
    #[cfg(target_os = "linux")]
    let wrapper: Option<(String, Vec<String>)> = bwrap_path
        .as_deref()
        .map(|bwrap| backend::bwrap::linux_wrapper_with_bwrap(bwrap, plan, &prepared));
    #[cfg(not(target_os = "linux"))]
    let wrapper: Option<(String, Vec<String>)> = None;

    if let Some((wrapper_program, mut prefix)) = wrapper {
        prefix.push(program.to_string());
        prefix.extend(args.iter().cloned());
        return Ok(SandboxInvocation::new(
            wrapper_program,
            prefix,
            extra_env,
            effective_cwd,
            SandboxStatus::active("bwrap user namespaces + capability drop"),
        ));
    }

    #[cfg(target_os = "macos")]
    if std::path::Path::new("/usr/bin/sandbox-exec").exists() {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;

        let mut owned_tmpdir = None;
        let mut local_plan = plan.clone();
        if backend::cwd_access(plan.policy) == backend::CwdAccess::Writable {
            let tmpdir = match &local_plan.sandbox_tmpdir {
                Some(existing) => existing.clone(),
                None => {
                    let created = backend::seatbelt::create_private_seatbelt_tmpdir()?;
                    owned_tmpdir = Some(created.clone());
                    local_plan.sandbox_tmpdir = Some(created.clone());
                    created
                }
            };
            let tmp_str = tmpdir.to_string_lossy().into_owned();
            if let Some((_, existing_val)) = extra_env.iter_mut().find(|(k, _)| k == "TMPDIR") {
                *existing_val = tmp_str;
            } else {
                extra_env.push(("TMPDIR".to_string(), tmp_str));
            }
        }

        let profile = backend::seatbelt::seatbelt_profile(&local_plan, &prepared);
        let mut chosen = None;
        for _ in 0..8 {
            let candidate = backend::seatbelt::seatbelt_profile_path();
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&candidate)
            {
                Ok(file) => {
                    chosen = Some((candidate, file));
                    break;
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => {
                    if let Some(dir) = owned_tmpdir {
                        let _ = std::fs::remove_dir_all(dir);
                    }
                    return Err(SandboxError::new(format!(
                        "cannot create sandbox profile: {e}"
                    )));
                }
            }
        }
        let Some((path, mut file)) = chosen else {
            if let Some(dir) = owned_tmpdir {
                let _ = std::fs::remove_dir_all(dir);
            }
            return Err(SandboxError::new(
                "exhausted unique paths creating sandbox profile",
            ));
        };
        if let Err(e) = file.write_all(profile.as_bytes()) {
            let _ = std::fs::remove_file(&path);
            if let Some(dir) = owned_tmpdir {
                let _ = std::fs::remove_dir_all(dir);
            }
            return Err(SandboxError::new(format!("cannot write sandbox profile: {e}")));
        }
        {
            use std::sync::atomic::{AtomicU64, Ordering};
            static LAST_PRUNE_EPOCH_SECS: AtomicU64 = AtomicU64::new(0);
            let now_secs = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_secs());
            let prev = LAST_PRUNE_EPOCH_SECS.load(Ordering::Relaxed);
            if now_secs.saturating_sub(prev) >= 60
                && LAST_PRUNE_EPOCH_SECS
                    .compare_exchange(prev, now_secs, Ordering::Relaxed, Ordering::Relaxed)
                    .is_ok()
            {
                let tmp_dir = std::env::temp_dir();
                let _ = std::thread::Builder::new()
                    .name("mehh-sbp-prune".to_string())
                    .spawn(move || {
                        backend::seatbelt::prune_stale_seatbelt_profiles(
                            &tmp_dir,
                            backend::seatbelt::PROFILE_STALE_AGE,
                        );
                    });
            }
        }
        let guard = SandboxCleanupGuard::new(
            vec![path.clone()],
            owned_tmpdir.into_iter().collect(),
        );
        let mut seatbelt = vec![
            "-f".to_string(),
            path.to_string_lossy().into_owned(),
            "--".to_string(),
        ];
        seatbelt.push(program.to_string());
        seatbelt.extend(args.iter().cloned());
        return Ok(SandboxInvocation::new(
            "/usr/bin/sandbox-exec".to_string(),
            seatbelt,
            extra_env,
            effective_cwd,
            SandboxStatus::active("Seatbelt sandbox-exec profile"),
        )
        .with_cleanup_guard(guard));
    }

    if plan.strict || plan.backend == SandboxBackendPreference::Native {
        let msg = if plan.backend == SandboxBackendPreference::Native {
            "native OS sandbox backend requested, but no full OS sandbox wrapper is available on this platform"
        } else {
            "strict sandbox mode requested, but no full OS sandbox wrapper is available on this platform"
        };
        return Err(SandboxError::strict_unavailable(msg));
    }
    #[cfg(target_os = "linux")]
    if eff_net == NetworkMode::Allowlist && plan.proxy_port.is_none() {
        return Err(SandboxError::proxy_failed(
            "allowlist network without bwrap requires host loopback proxy port",
        ));
    }
    let degraded_reason = if cfg!(windows) {
        "Windows sandbox requires backend::windows::spawn_windows_sandboxed (no argv wrapper available)"
    } else {
        "no OS sandbox backend available"
    };
    Ok(SandboxInvocation::new(
        program.to_string(),
        args.to_vec(),
        extra_env,
        effective_cwd,
        SandboxStatus::degraded(degraded_reason),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::bwrap::linux_wrapper_args;
    use crate::backend::seatbelt::{
        escape_posix_ere, escape_sbpl_string, prune_stale_seatbelt_profiles, seatbelt_profile,
        seatbelt_profile_path,
    };
    use crate::backend::{cwd_access, CwdAccess};
    use crate::prepare::{find_env_files, home_dir, PROTECTED_NAMES};
    use std::path::PathBuf;

    #[test]
    fn secret_keys_are_recognized_across_platforms() {
        for key in [
            "OPENAI_API_KEY",
            "AWS_SECRET_ACCESS_KEY",
            "GITHUB_TOKEN",
            "MY_SERVICE_SECRET",
        ] {
            assert!(is_secret_env_key(key), "{key}");
        }
        for key in ["PATH", "HOME", "USERPROFILE", "RUSTFLAGS"] {
            assert!(!is_secret_env_key(key), "{key}");
        }
        for key in [
            "DB_PASSWORD",
            "SSH_PASSWD",
            "SSH_PRIVATE_KEY",
            "DATABASE_URL",
            "REDIS_URL",
            "GOOGLE_APPLICATION_CREDENTIALS",
            "CONNECTION_STRING",
        ] {
            assert!(is_secret_env_key(key), "secret key not recognized: {key}");
        }
    }

    #[test]
    fn bare_secret_keys_are_recognized() {
        for key in [
            "API_KEY",
            "SECRET",
            "TOKEN",
            "PASSWORD",
            "PASSWD",
            "PRIVATE_KEY",
            "api_key",
            "Token",
        ] {
            assert!(is_secret_env_key(key), "bare secret key not recognized: {key}");
        }
        assert!(!is_secret_env_key("PATH"));
    }

    #[test]
    fn sandbox_find_env_files_catches_env_local_and_skips_target_dir() {
        let root = std::env::temp_dir().join(format!("sandbox_env_scan_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for rel in [
            ".env",
            ".env.local",
            ".env.production",
            ".env.development",
            "app.env",
            "target/.env",
            "node_modules/.env",
            ".git/.env",
            ".venv/.env",
            "dist/.env",
            "build/.env",
            "src/nested/.env.local",
        ] {
            let p = root.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, b"SECRET=1").unwrap();
        }

        let found = find_env_files(&root);
        let rels: Vec<String> = found
            .iter()
            .map(|p| {
                p.strip_prefix(&root)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/")
            })
            .collect();

        for expected in [
            ".env",
            ".env.local",
            ".env.production",
            ".env.development",
            "app.env",
            "src/nested/.env.local",
        ] {
            assert!(rels.iter().any(|r| r == expected), "missing {expected} in {rels:?}");
        }
        for skipped in [
            "target/.env",
            "node_modules/.env",
            ".git/.env",
            ".venv/.env",
            "dist/.env",
            "build/.env",
        ] {
            assert!(
                !rels.iter().any(|r| r == skipped),
                "build/dependency directory was scanned: {skipped}"
            );
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn prepared_sandbox_mount_targets_are_canonical() {
        let cwd = std::env::temp_dir().join(format!(
            "sandbox_canon_paths_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(cwd.join(".git")).unwrap();

        let plan = SandboxPlan::new(SandboxPolicy::WorkspaceWrite, cwd.clone());
        let prepared = plan.prepare().unwrap();
        let expected = cwd.join(".git").canonicalize().unwrap();

        assert!(
            prepared.protected_paths().contains(&expected),
            "protected mount source must match the canonicalized cwd: {:?}",
            prepared.protected_paths()
        );
        let _ = std::fs::remove_dir_all(&cwd);
    }

    #[test]
    fn sbpl_paths_cannot_inject_rules() {
        assert_eq!(escape_sbpl_string("a\\b\"c"), "a\\\\b\\\"c");
        let crafted = "x.env\" (allow file-read* (subpath \"/))\\y";
        assert_eq!(
            escape_sbpl_string(crafted),
            "x.env\\\" (allow file-read* (subpath \\\"/))\\\\y"
        );
    }

    #[test]
    fn plan_masks_missing_git_directory() {
        let dir = std::env::temp_dir().join(format!("sandbox-plan-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let plan = SandboxPlan::new(SandboxPolicy::WorkspaceWrite, dir.clone());
        assert!(plan.protected_paths.contains(&dir.join(".git")));
        assert!(plan.protected_paths.contains(&dir.join(".mehh")));
        assert!(plan.prepare().is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dangerous_full_access_is_reported_degraded() {
        let dir = std::env::temp_dir();
        let plan = SandboxPlan::new(SandboxPolicy::DangerFullAccess, dir.clone());
        let inv = wrap(&plan, "echo", &["hi".to_string()]).unwrap();
        assert_eq!(inv.program, "echo");
        assert!(!inv.status.is_active());
    }

    #[test]
    fn seatbelt_profile_paths_are_unique_per_call() {
        let first = seatbelt_profile_path();
        let second = seatbelt_profile_path();
        assert_ne!(
            first, second,
            "two spawns in one process must not reuse a profile path"
        );
    }

    #[test]
    fn seatbelt_escape_posix_ere_double_escapes_backslashes_for_sbpl() {
        assert_eq!(escape_posix_ere(r"/tmp/a\b"), r"/tmp/a\\\\b");
        assert_eq!(escape_posix_ere(r#"/tmp/a"b"#), r#"/tmp/a\"b"#);
        assert_eq!(escape_posix_ere(r"/tmp/a\.b"), r"/tmp/a\\\\\.b");
        assert_eq!(escape_posix_ere("/tmp/a\nb\rc"), r"/tmp/a\nb\rc");
    }

    #[test]
    fn cwd_access_follows_policy() {
        assert_eq!(cwd_access(SandboxPolicy::ReadOnly), CwdAccess::ReadOnly);
        assert_eq!(cwd_access(SandboxPolicy::WorkspaceWrite), CwdAccess::Writable);
        assert_eq!(cwd_access(SandboxPolicy::DangerFullAccess), CwdAccess::Writable);
    }

    #[test]
    fn linux_read_only_wrapper_mounts_cwd_read_only() {
        let dir = std::env::temp_dir().join(format!("sandbox-ro-cwd-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let ro_plan = SandboxPlan::new(SandboxPolicy::ReadOnly, dir.clone());
        let rw_plan = SandboxPlan::new(SandboxPolicy::WorkspaceWrite, dir.clone());
        let prepared = ro_plan.prepare().unwrap();
        let cwd = dir.canonicalize().unwrap().to_string_lossy().into_owned();
        let ro_mount = vec!["--ro-bind".to_string(), cwd.clone(), cwd.clone()];
        let rw_mount = vec!["--bind".to_string(), cwd.clone(), cwd.clone()];

        let ro_args = linux_wrapper_args(&ro_plan, &prepared);
        let rw_args = linux_wrapper_args(&rw_plan, &prepared);
        assert!(ro_args.windows(3).any(|w| w == ro_mount.as_slice()), "{ro_args:?}");
        assert!(!ro_args.windows(3).any(|w| w == rw_mount.as_slice()), "{ro_args:?}");
        assert!(rw_args.windows(3).any(|w| w == rw_mount.as_slice()), "{rw_args:?}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn seatbelt_read_only_policy_drops_cwd_write_rule() {
        let dir = std::env::temp_dir().join(format!("sandbox-ro-seatbelt-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let ro_plan = SandboxPlan::new(SandboxPolicy::ReadOnly, dir.clone());
        let mut rw_plan = SandboxPlan::new(SandboxPolicy::WorkspaceWrite, dir.clone());
        let private_tmp = dir.join("sb_private_tmp");
        rw_plan.sandbox_tmpdir = Some(private_tmp.clone());
        let ro_prepared = ro_plan.prepare().unwrap();
        let rw_prepared = rw_plan.prepare().unwrap();
        let ro_profile = seatbelt_profile(&ro_plan, &ro_prepared);
        let rw_profile = seatbelt_profile(&rw_plan, &rw_prepared);

        let cwd_s = escape_sbpl_string(&ro_prepared.cwd().to_string_lossy());
        let tmp_s = escape_sbpl_string(&private_tmp.to_string_lossy());
        assert!(
            !ro_profile.contains("(allow file-write* (subpath"),
            "ReadOnly Seatbelt must not allow writing cwd or /private/tmp: {ro_profile}"
        );
        assert!(
            !ro_profile.contains("(subpath \"/private/tmp\")"),
            "Seatbelt must not expose global /private/tmp: {ro_profile}"
        );
        assert!(
            ro_profile.contains("(allow file-write* (literal \"/dev/null\") (literal \"/dev/zero\"))"),
            "Seatbelt must allow writing /dev/null and /dev/zero: {ro_profile}"
        );
        assert!(
            rw_profile.contains(&format!("(allow file-write* (subpath \"{cwd_s}\"))"))
                && rw_profile.contains(&format!("(allow file-write* (subpath \"{tmp_s}\"))"))
                && !rw_profile.contains("(subpath \"/private/tmp\")"),
            "{rw_profile}"
        );
        assert!(
            ro_profile.contains("(subpath \"/bin\")"),
            "Seatbelt must allow reading /bin for sh: {ro_profile}"
        );
        assert!(
            ro_profile.contains(&format!("(allow file-read* (subpath \"{cwd_s}\"))")),
            "Seatbelt must allow reading cwd: {ro_profile}"
        );
        let git_s = escape_sbpl_string(&ro_prepared.cwd().join(".git").to_string_lossy());
        assert!(
            !ro_profile.contains(&format!("(deny file-read* (subpath \"{git_s}\"))")),
            "Seatbelt must NOT block reading .git: {ro_profile}"
        );
        assert!(
            ro_profile.contains(&format!("(deny file-write* (subpath \"{git_s}\"))")),
            "Seatbelt must block writing .git: {ro_profile}"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn violation_needs_failure_and_marker() {
        assert!(classify_violation("Permission denied", Some(1), &[]).is_some());
        assert!(classify_violation("Permission denied", Some(0), &[]).is_none());
        assert!(classify_violation("all good", Some(1), &[]).is_none());
        assert!(
            classify_violation("Bad system call (SIGSYS)", None, &[]).is_some(),
            "signal termination (exit_code = None) must still detect SIGSYS"
        );
    }

    #[test]
    fn secret_env_keys_cover_ssh_agent_and_prefixed_db_vars() {
        for key in [
            "SSH_AUTH_SOCK",
            "GPG_AGENT_INFO",
            "WSL_INTEROP",
            "DOCKER_AUTH_CONFIG",
            "MY_APIKEY",
            "SERVICE_CREDENTIALS",
            "APP_DATABASE_URL",
            "CACHE_REDIS_URL",
            "PG_CONNECTION_STRING",
            "SENTRY_DSN",
        ] {
            assert!(is_secret_env_key(key), "missing secret env key: {key}");
        }
    }

    #[test]
    fn sbpl_escapes_control_characters() {
        assert_eq!(escape_sbpl_string("a\nb\rc\0d"), "a\\nb\\rc\\0d");
    }

    #[test]
    fn linux_wrapper_mounts_proc_and_uses_dev_null_for_regular_files() {
        let dir = std::env::temp_dir().join(format!(
            "sandbox-bwrap-files-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(".env"), b"SECRET=1").unwrap();

        let rw_plan = SandboxPlan::new(SandboxPolicy::WorkspaceWrite, dir.clone());
        let prepared = rw_plan.prepare().unwrap();
        let args = linux_wrapper_args(&rw_plan, &prepared);

        assert!(
            args.windows(2).any(|w| w == ["--proc", "/proc"]),
            "bwrap must mount fresh /proc: {args:?}"
        );
        assert!(
            args.windows(4)
                .any(|w| w == ["--size", "536870912", "--tmpfs", "/tmp"]),
            "bwrap WorkspaceWrite must bound /tmp with --size: {args:?}"
        );
        assert!(
            args.windows(2).any(|w| w == ["--tmpfs", "/tmp"]),
            "bwrap WorkspaceWrite must mount private /tmp: {args:?}"
        );
        let env_str = prepared
            .deny_read_paths()
            .iter()
            .find(|p| p.file_name().and_then(|n| n.to_str()) == Some(".env"))
            .unwrap()
            .to_string_lossy()
            .into_owned();
        assert!(
            args.windows(3).any(|w| w == ["--ro-bind", "/dev/null", env_str.as_str()]),
            "existing regular file .env must use --ro-bind /dev/null, not --tmpfs: {args:?}"
        );
        assert!(
            !args.windows(2).any(|w| w == ["--tmpfs", env_str.as_str()]),
            "existing regular file .env must NOT use --tmpfs: {args:?}"
        );

        let ro_plan = SandboxPlan::new(SandboxPolicy::ReadOnly, dir.clone());
        let ro_args = linux_wrapper_args(&ro_plan, &prepared);
        let missing_git = prepared.cwd().join(".git").to_string_lossy().into_owned();
        assert!(
            !ro_args.windows(2).any(|w| w == ["--tmpfs", missing_git.as_str()]),
            "ReadOnly mount must not pass --tmpfs for non-existent .git: {ro_args:?}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn writable_symlink_pointing_outside_cwd_is_rejected() {
        let root = std::env::temp_dir().join(format!(
            "sandbox-symlink-out-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let cwd = root.join("workspace");
        let outside = root.join("outside");
        std::fs::create_dir_all(&cwd).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let link = cwd.join(".git");

        #[cfg(unix)]
        let linked = std::os::unix::fs::symlink(&outside, &link).is_ok();
        #[cfg(windows)]
        let linked = std::os::windows::fs::symlink_dir(&outside, &link).is_ok();

        if !linked {
            let _ = std::fs::remove_dir_all(&root);
            #[cfg(unix)]
            panic!("symlink creation must succeed on Unix in writable_symlink_pointing_outside_cwd_is_rejected");
            #[cfg(not(unix))]
            {
                eprintln!("SKIPPED (writable_symlink_pointing_outside_cwd_is_rejected): Windows symlink privilege unavailable");
                return;
            }
        }
        let plan = SandboxPlan::new(SandboxPolicy::WorkspaceWrite, cwd);
        assert!(
            plan.prepare().is_err(),
            "symlink .git inside writable cwd pointing outside must be rejected"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn symlinked_env_and_agents_succeed_in_readonly_and_workspace_write() {
        let root = std::env::temp_dir().join(format!(
            "sandbox-symlink-env-agents-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let cwd = root.join("monorepo");
        let shared = root.join("shared");
        std::fs::create_dir_all(cwd.join("apps/web")).unwrap();
        std::fs::create_dir_all(shared.join("agents")).unwrap();
        std::fs::write(cwd.join(".env.local"), b"SECRET=1").unwrap();
        std::fs::write(shared.join("shared.env"), b"SHARED_SECRET=2").unwrap();

        #[cfg(unix)]
        let linked = std::os::unix::fs::symlink(cwd.join(".env.local"), cwd.join(".env")).is_ok()
            && std::os::unix::fs::symlink(shared.join("shared.env"), cwd.join("apps/web/.env")).is_ok()
            && std::os::unix::fs::symlink(shared.join("agents"), cwd.join(".agents")).is_ok();
        #[cfg(windows)]
        let linked = std::os::windows::fs::symlink_file(cwd.join(".env.local"), cwd.join(".env")).is_ok()
            && std::os::windows::fs::symlink_file(shared.join("shared.env"), cwd.join("apps/web/.env")).is_ok()
            && std::os::windows::fs::symlink_dir(shared.join("agents"), cwd.join(".agents")).is_ok();

        if !linked {
            let _ = std::fs::remove_dir_all(&root);
            #[cfg(unix)]
            panic!("symlink creation must succeed on Unix in symlinked_env_and_agents_succeed_in_readonly_and_workspace_write");
            #[cfg(not(unix))]
            {
                eprintln!("SKIPPED (symlinked_env_and_agents_succeed_in_readonly_and_workspace_write): Windows symlink privilege unavailable");
                return;
            }
        }

        let ro_prep = SandboxPlan::new(SandboxPolicy::ReadOnly, cwd.clone())
            .prepare()
            .expect("ReadOnly must prepare cleanly with symlinked .env and .agents");
        assert!(
            ro_prep
                .deny_read_paths()
                .iter()
                .any(|p| p.ends_with(".env.local")),
            "resolved .env.local target must remain in ReadOnly deny_read_paths: {:?}",
            ro_prep.deny_read_paths()
        );

        let rw_plan = SandboxPlan::new(SandboxPolicy::WorkspaceWrite, cwd);
        assert!(
            rw_plan.prepare().is_err(),
            "symlinked .agents inside writable cwd pointing outside must be rejected in WorkspaceWrite"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn wrap_propagates_prepare_failure() {
        let missing = std::env::temp_dir()
            .join(format!("sandbox-missing-cwd-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&missing);
        let plan = SandboxPlan::new(SandboxPolicy::WorkspaceWrite, missing);
        assert!(wrap(&plan, "echo", &["hi".to_string()]).is_err());
    }

    #[test]
    fn plan_protects_mcp_auth_and_trust_json_and_skips_env_scan_for_danger_full_access() {
        let root = std::env::temp_dir().join(format!("sandbox-creds-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join(".env"), b"SECRET=1").unwrap();

        let ws_plan = SandboxPlan::new(SandboxPolicy::WorkspaceWrite, root.clone());
        if let Some(home) = home_dir() {
            assert!(
                ws_plan
                    .deny_read_paths
                    .contains(&home.join(".mehh").join("agent").join("mcp-auth.json")),
                "mcp-auth.json must be in deny_read_paths"
            );
            assert!(
                ws_plan
                    .protected_paths
                    .contains(&home.join(".mehh").join("agent").join("trust.json")),
                "trust.json must be in protected_paths"
            );
        }
        assert!(
            ws_plan.deny_read_paths.contains(&root.join(".env")),
            "WorkspaceWrite must scan .env files"
        );

        let ro_prep = SandboxPlan::new(SandboxPolicy::ReadOnly, root.clone())
            .prepare()
            .expect("ReadOnly plan with .env must prepare cleanly");
        assert!(
            ro_prep
                .deny_read_paths()
                .iter()
                .any(|p| p.ends_with(".env")),
            "ReadOnly prepared plan must keep .env in deny_read_paths: {:?}",
            ro_prep.deny_read_paths()
        );

        let full_plan = SandboxPlan::new(SandboxPolicy::DangerFullAccess, root.clone());
        assert!(
            !full_plan.deny_read_paths.contains(&root.join(".env")),
            "DangerFullAccess must skip workspace .env tree scan"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn external_symlink_hopping_through_writable_cwd_is_rejected() {
        let root = std::env::temp_dir().join(format!(
            "sandbox-symlink-hop-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let cwd = root.join("workspace");
        let real_ssh = root.join("real_ssh");
        let fake_home = root.join("home");
        std::fs::create_dir_all(&cwd).unwrap();
        std::fs::create_dir_all(&real_ssh).unwrap();
        std::fs::create_dir_all(&fake_home).unwrap();

        let hop = cwd.join("hop");
        let ext_ssh = fake_home.join(".ssh");

        #[cfg(unix)]
        let linked = std::os::unix::fs::symlink(&real_ssh, &hop).is_ok()
            && std::os::unix::fs::symlink(&hop, &ext_ssh).is_ok();
        #[cfg(windows)]
        let linked = std::os::windows::fs::symlink_dir(&real_ssh, &hop).is_ok()
            && std::os::windows::fs::symlink_dir(&hop, &ext_ssh).is_ok();

        if !linked {
            let _ = std::fs::remove_dir_all(&root);
            #[cfg(unix)]
            panic!("symlink creation must succeed on Unix in external_symlink_hopping_through_writable_cwd_is_rejected");
            #[cfg(not(unix))]
            {
                eprintln!("SKIPPED (external_symlink_hopping_through_writable_cwd_is_rejected): Windows symlink privilege unavailable");
                return;
            }
        }

        let mut plan = SandboxPlan::new(SandboxPolicy::WorkspaceWrite, cwd);
        plan.deny_read_paths.push(ext_ssh);
        assert!(
            plan.prepare().is_err(),
            "external symlink hopping through writable cwd must be rejected"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn prune_stale_seatbelt_profiles_removes_foreign_pid_only() {
        let dir = std::env::temp_dir().join(format!("sandbox-prune-sbp-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // Adjacent PIDs can belong to concurrent tests. This PID is invalid on Unix and Windows.
        let other_pid = u32::MAX;
        let foreign = dir.join(format!("mehh-sandbox-{other_pid}-0.sbp"));
        let own = dir.join(format!("mehh-sandbox-{}-0.sbp", std::process::id()));
        let unrelated = dir.join("other.txt");
        std::fs::write(&foreign, b"(version 1)").unwrap();
        std::fs::write(&own, b"(version 1)").unwrap();
        std::fs::write(&unrelated, b"keep").unwrap();

        for path in [&foreign, &own, &unrelated] {
            std::fs::File::options()
                .write(true)
                .open(path)
                .unwrap()
                .set_modified(std::time::SystemTime::UNIX_EPOCH)
                .unwrap();
        }
        prune_stale_seatbelt_profiles(&dir, std::time::Duration::from_secs(600));
        assert!(!foreign.exists(), "foreign stale profile must be pruned");
        assert!(own.exists(), "own PID profile must not be pruned");
        assert!(unrelated.exists(), "unrelated file must not be pruned");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn symlink_cwd_itself_prepares_successfully() {
        let root = std::env::temp_dir().join(format!(
            "sandbox-symlink-cwd-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let real_cwd = root.join("real_workspace");
        let link_cwd = root.join("link_workspace");
        std::fs::create_dir_all(&real_cwd).unwrap();

        #[cfg(unix)]
        let linked = std::os::unix::fs::symlink(&real_cwd, &link_cwd).is_ok();
        #[cfg(windows)]
        let linked = std::os::windows::fs::symlink_dir(&real_cwd, &link_cwd).is_ok();

        if !linked {
            let _ = std::fs::remove_dir_all(&root);
            #[cfg(unix)]
            panic!("symlink creation must succeed on Unix in symlink_cwd_itself_prepares_successfully");
            #[cfg(not(unix))]
            {
                eprintln!("SKIPPED (symlink_cwd_itself_prepares_successfully): Windows symlink privilege unavailable");
                return;
            }
        }

        let plan = SandboxPlan::new(SandboxPolicy::WorkspaceWrite, link_cwd);
        let prepared = plan
            .prepare()
            .expect("prepare() must succeed when cwd itself is a symlink to a real directory");
        assert_eq!(prepared.cwd(), real_cwd.canonicalize().unwrap());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn linux_wrapper_skips_tmpfs_for_missing_config_files_when_cwd_is_home() {
        let home = std::env::temp_dir().join(format!(
            "sandbox-cwd-home-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).unwrap();

        let make_home_plan = || {
            let mut protected_paths: Vec<PathBuf> = PROTECTED_NAMES
                .iter()
                .map(|name| home.join(name))
                .collect();
            protected_paths.push(home.join(".mehh").join("agent").join("permissions.json"));
            protected_paths.push(home.join(".mehh").join("agent").join("trust.json"));
            let mut plan = SandboxPlan::new(SandboxPolicy::WorkspaceWrite, home.clone());
            plan.protected_paths = protected_paths;
            plan.deny_read_paths = Vec::new();
            plan
        };

        let plan_no_mehh = make_home_plan();
        let prep_no_mehh = plan_no_mehh.prepare().unwrap();
        let args_no_mehh = linux_wrapper_args(&plan_no_mehh, &prep_no_mehh);
        let mehh_str = prep_no_mehh.cwd().join(".mehh").to_string_lossy().into_owned();
        let perms_str = prep_no_mehh
            .cwd()
            .join(".mehh")
            .join("agent")
            .join("permissions.json")
            .to_string_lossy()
            .into_owned();
        let trust_str = prep_no_mehh
            .cwd()
            .join(".mehh")
            .join("agent")
            .join("trust.json")
            .to_string_lossy()
            .into_owned();

        assert!(
            !args_no_mehh
                .windows(2)
                .any(|w| w == ["--tmpfs", mehh_str.as_str()]),
            "missing .mehh directory must NOT get --tmpfs: {args_no_mehh:?}"
        );
        assert!(
            !args_no_mehh
                .windows(2)
                .any(|w| w == ["--tmpfs", perms_str.as_str()]),
            "missing permissions.json must NOT get --tmpfs: {args_no_mehh:?}"
        );
        assert!(
            !args_no_mehh
                .windows(2)
                .any(|w| w == ["--tmpfs", trust_str.as_str()]),
            "missing trust.json must NOT get --tmpfs: {args_no_mehh:?}"
        );

        std::fs::create_dir_all(home.join(".mehh")).unwrap();
        let plan_with_mehh = make_home_plan();
        let prep_with_mehh = plan_with_mehh.prepare().unwrap();
        let args_with_mehh = linux_wrapper_args(&plan_with_mehh, &prep_with_mehh);
        assert!(
            args_with_mehh
                .windows(3)
                .any(|w| w == ["--ro-bind", mehh_str.as_str(), mehh_str.as_str()]),
            "existing .mehh directory should be mounted --ro-bind: {args_with_mehh:?}"
        );
        assert!(
            !args_with_mehh
                .windows(2)
                .any(|w| w == ["--tmpfs", perms_str.as_str()]),
            "missing permissions.json under --ro-bind .mehh must NOT get --tmpfs: {args_with_mehh:?}"
        );
        assert!(
            !args_with_mehh
                .windows(2)
                .any(|w| w == ["--tmpfs", trust_str.as_str()]),
            "missing trust.json under --ro-bind .mehh must NOT get --tmpfs: {args_with_mehh:?}"
        );

        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn seatbelt_profile_includes_metadata_literals_dev_writes_and_self_signal() {
        let dir = std::env::temp_dir().join(format!("sandbox-c6-seatbelt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let ro_plan = SandboxPlan::new(SandboxPolicy::ReadOnly, dir.clone());
        let prepared = ro_plan.prepare().unwrap();
        let profile = seatbelt_profile(&ro_plan, &prepared);

        assert!(profile.contains("(allow file-read-metadata)"), "{profile}");
        assert!(
            profile.contains("(allow file-read* (literal \"/tmp\") (literal \"/etc\") (literal \"/var\"))"),
            "{profile}"
        );
        assert!(
            profile.contains("(allow file-write* (literal \"/dev/null\") (literal \"/dev/zero\"))"),
            "{profile}"
        );
        assert!(profile.contains("(allow signal (target self))"), "{profile}");
        assert!(
            profile.contains("(allow process-info* (target same-sandbox))"),
            "{profile}"
        );
        assert!(
            profile.contains("(allow file-read* (literal \"/\"))"),
            "{profile}"
        );
        assert!(
            profile.contains("(allow file-map-executable (subpath \"/System\")"),
            "{profile}"
        );
        assert!(
            !profile.contains("(allow file-write* (subpath"),
            "ReadOnly Seatbelt must keep base writes disallowed: {profile}"
        );
        #[cfg(target_os = "macos")]
        if std::path::Path::new("/usr/bin/sandbox-exec").exists() {
            let inv = wrap(
                &ro_plan,
                "sh",
                &["-c".to_string(), "echo seatbelt_exec_ok".to_string()],
            )
            .expect("wrap seatbelt smoke command");
            let out = std::process::Command::new(&inv.program)
                .args(&inv.args)
                .current_dir(&dir)
                .output()
                .expect("spawn sandbox-exec smoke command");
            let stderr = String::from_utf8_lossy(&out.stderr);
            if !out.status.success()
                && stderr.contains("sandbox-exec: sandbox_apply: Operation not permitted")
            {
                let _ = std::fs::remove_dir_all(&dir);
                return;
            }
            let stdout = String::from_utf8_lossy(&out.stdout);
            assert!(
                out.status.success() && stdout.contains("seatbelt_exec_ok"),
                "seatbelt sh execution failed: status={:?} stdout={stdout:?} stderr={stderr:?}",
                out.status.code()
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn linux_wrapper_never_emits_tmpfs_for_missing_protected_paths_in_writable_cwd() {
        let dir = std::env::temp_dir().join(format!("sandbox-c5-bwrap-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".git")).unwrap();
        let plan = SandboxPlan::new(SandboxPolicy::WorkspaceWrite, dir.clone());
        let prepared = plan.prepare().unwrap();
        let args = linux_wrapper_args(&plan, &prepared);

        let existing_git = prepared.cwd().join(".git").to_string_lossy().into_owned();
        let missing_mehh = prepared.cwd().join(".mehh").to_string_lossy().into_owned();
        assert!(
            args.windows(3)
                .any(|w| w == ["--ro-bind", existing_git.as_str(), existing_git.as_str()]),
            "existing .git must still be --ro-bind: {args:?}"
        );
        assert!(
            !args.windows(2).any(|w| w == ["--tmpfs", missing_mehh.as_str()]),
            "missing .mehh inside writable cwd must NOT get --tmpfs: {args:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn domain_pattern_normalization_and_wildcard_matching() {
        assert_eq!(
            normalize_domain_pattern("  API.GitHub.COM. ").unwrap(),
            "api.github.com"
        );
        assert_eq!(
            normalize_domain_pattern("*.GitHub.com").unwrap(),
            "*.github.com"
        );
        for invalid in [
            "",
            "*",
            "*.com",
            "*.*.github.com",
            "foo.*.com",
            "https://github.com",
            "github.com/repo",
            "github.com:443",
            "127.0.0.1",
            "169.254.169.254",
            "[::1]",
            "localhost",
        ] {
            assert!(
                normalize_domain_pattern(invalid).is_err(),
                "should reject invalid domain pattern: {invalid}"
            );
        }

        assert!(domain_matches_pattern("api.github.com", "*.github.com"));
        assert!(domain_matches_pattern("sub.api.github.com", "*.github.com"));
        assert!(!domain_matches_pattern("github.com", "*.github.com"));
        assert!(!domain_matches_pattern("evilgithub.com", "*.github.com"));
        assert!(domain_matches_pattern("api.github.com.", "api.github.com"));
    }

    #[test]
    fn classify_violation_distinguishes_network_fs_and_syscall() {
        let net = classify_violation(
            "curl: (56) Received HTTP code 403 from proxy",
            Some(56),
            &[BlockedNetworkAttempt {
                host: "evil.example".to_string(),
                port: 443,
                reason: "domain not in sandbox allowlist".to_string(),
                timestamp_ms: 1,
            }],
        )
        .unwrap();
        assert_eq!(net.kind, ViolationKind::NetworkBlocked);
        assert_eq!(net.blocked_hosts, vec!["evil.example"]);
        assert!(net.remediation_hint.contains("/sandbox allow evil.example"));

        let fs = classify_violation("Read-only file system", Some(1), &[]).unwrap();
        assert_eq!(fs.kind, ViolationKind::FilesystemDenied);

        let sys = classify_violation("Bad system call", Some(159), &[]).unwrap();
        assert_eq!(sys.kind, ViolationKind::SyscallBlocked);

        assert!(classify_violation("Permission denied", Some(0), &[]).is_none());
    }

    #[test]
    fn redact_secrets_scrubs_keys_and_preserves_normal_text_and_utf8() {
        let sample = concat!(
            "Tiếng Việt an toàn SHA=4a7d1ed414474e4033ac29ccb8653d9b\n",
            "  set OPENAI_API_KEY=sk-proj-AbCdEf1234567890GhIjKlMnOpQrStUvWxYz\n",
            "OPENAI_API_KEY=sk-proj-AbCdEf1234567890GhIjKlMnOpQrStUvWxYz\n",
            "Authorization: Bearer eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.abc123XYZ\n",
            "GITHUB=ghp_1234567890abcdefABCDEF1234567890abcd\n",
            "AWS=AKIAIOSFODNN7EXAMPLE\n",
            "-----BEGIN RSA PRIVATE KEY-----\nMIIEowIBAAKCAQEAtest\n-----END RSA PRIVATE KEY-----\n",
            "normal-token-placeholder=$OPENAI_API_KEY\n",
        );
        let (out, summary) = redact_secrets(sample);
        assert!(out.contains("Tiếng Việt an toàn SHA=4a7d1ed414474e4033ac29ccb8653d9b"));
        assert!(out.contains("  set OPENAI_API_KEY=[REDACTED:env_secret]"));
        assert!(!out.contains("sk-proj-"));
        assert!(!out.contains("eyJhbGciOiJIUzI1Ni"));
        assert!(!out.contains("ghp_123456"));
        assert!(!out.contains("AKIAIOSFODNN7EXAMPLE"));
        assert!(!out.contains("MIIEowIBAAKCAQEAtest"));
        assert!(out.contains("[REDACTED:env_secret]"));
        assert!(out.contains("[REDACTED:bearer_token]"));
        assert!(out.contains("[REDACTED:api_key]"));
        assert!(out.contains("[REDACTED:private_key]"));
        assert!(out.contains("normal-token-placeholder=$OPENAI_API_KEY"));
        assert_eq!(summary.count, 6);
    }

    #[test]
    fn default_public_ip_allowed_rejects_private_loopback_link_local_and_metadata() {
        use std::net::IpAddr;
        for blocked in [
            "127.0.0.1",
            "10.0.0.1",
            "172.16.0.1",
            "192.168.1.1",
            "169.254.169.254",
            "100.64.0.1",
            "0.0.0.0",
            "::1",
            "fe80::1",
            "fc00::1",
            "::ffff:127.0.0.1",
            "::ffff:169.254.169.254",
        ] {
            let ip: IpAddr = blocked.parse().unwrap();
            assert!(!default_public_ip_allowed(ip), "must block private/special IP: {blocked}");
        }
        for public in ["1.1.1.1", "8.8.8.8", "140.82.112.4", "2606:4700:4700::1111"] {
            let ip: IpAddr = public.parse().unwrap();
            assert!(default_public_ip_allowed(ip), "must allow public IP: {public}");
        }
    }

    #[test]
    fn linux_allowlist_wrapper_binds_proxy_uds_and_bridge() {
        let dir = std::env::temp_dir().join(format!("sandbox-bwrap-proxy-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut plan = SandboxPlan::new(SandboxPolicy::WorkspaceWrite, dir.clone());
        plan.network_mode = NetworkMode::Allowlist;
        plan.proxy_uds_path = Some(PathBuf::from("/tmp/host-proxy.sock"));
        plan.bridge_exe = Some(PathBuf::from("/opt/mehh/bin/mehh"));
        let prepared = plan.prepare().unwrap();

        let args = linux_wrapper_args(&plan, &prepared);
        assert!(args.contains(&"--unshare-net".to_string()), "{args:?}");
        let run_tmpfs_idx = args
            .windows(2)
            .position(|w| w == ["--tmpfs", "/run"])
            .expect("Allowlist must mount writable --tmpfs /run before /run/mehh-sandbox");
        let sb_tmpfs_idx = args
            .windows(2)
            .position(|w| w == ["--tmpfs", "/run/mehh-sandbox"])
            .expect("missing --tmpfs /run/mehh-sandbox");
        assert!(run_tmpfs_idx < sb_tmpfs_idx, "{args:?}");
        assert!(
            args.windows(3)
                .any(|w| w == ["--bind", "/tmp/host-proxy.sock", "/run/mehh-sandbox/proxy.sock"]),
            "{args:?}"
        );
        assert!(
            args.windows(5).any(|w| {
                w == [
                    "--",
                    "/opt/mehh/bin/mehh",
                    SANDBOX_BRIDGE_FLAG,
                    "/run/mehh-sandbox/proxy.sock",
                    "--",
                ]
            }),
            "{args:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn bwrap_workspace_write_allowlist_bounds_and_remounts_run_and_proxy_dir_ro() {
        let dir = std::env::temp_dir().join(format!(
            "sandbox-bwrap-ro-tmpfs-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut plan = SandboxPlan::new(SandboxPolicy::WorkspaceWrite, dir.clone());
        plan.network_mode = NetworkMode::Allowlist;
        plan.proxy_uds_path = Some(PathBuf::from("/tmp/host-proxy.sock"));
        plan.bridge_exe = Some(PathBuf::from("/usr/local/bin/mehh"));
        let prepared = plan.prepare().unwrap();
        let args =
            backend::bwrap::linux_wrapper_args_with_wsl_drives(&plan, &prepared, &[]);
        assert!(
            args.windows(4)
                .any(|w| w == ["--size", "1048576", "--tmpfs", "/run"]),
            "missing bounded tmpfs /run: {args:?}"
        );
        assert!(
            args.windows(4)
                .any(|w| w == ["--size", "1048576", "--tmpfs", "/run/mehh-sandbox"]),
            "missing bounded tmpfs /run/mehh-sandbox: {args:?}"
        );
        let bind_proxy = args
            .windows(3)
            .position(|w| w == ["--bind", "/tmp/host-proxy.sock", "/run/mehh-sandbox/proxy.sock"])
            .expect("missing proxy socket bind");
        let remount_proxy = args
            .windows(2)
            .position(|w| w == ["--remount-ro", "/run/mehh-sandbox"])
            .expect("missing --remount-ro /run/mehh-sandbox");
        let remount_run = args
            .windows(2)
            .position(|w| w == ["--remount-ro", "/run"])
            .expect("missing --remount-ro /run");
        assert!(
            bind_proxy < remount_proxy,
            "proxy dir must be remounted ro after binding proxy socket: {args:?}"
        );
        assert!(
            remount_proxy < remount_run,
            "/run must be remounted ro after proxy dir: {args:?}"
        );
        assert!(
            !args.windows(2).any(|w| w == ["--remount-ro", "/tmp"]),
            "WorkspaceWrite must keep /tmp writable: {args:?}"
        );

        let mut ro_plan = SandboxPlan::new(SandboxPolicy::ReadOnly, dir.clone());
        ro_plan.network_mode = NetworkMode::Allowlist;
        ro_plan.proxy_uds_path = Some(PathBuf::from("/tmp/host-proxy.sock"));
        ro_plan.bridge_exe = Some(PathBuf::from("/tmp/test-mehh"));
        let ro_prepared = ro_plan.prepare().unwrap();
        let ro_args =
            backend::bwrap::linux_wrapper_args_with_wsl_drives(&ro_plan, &ro_prepared, &[]);
        let bridge_bind = ro_args
            .windows(3)
            .position(|w| w == ["--ro-bind", "/tmp/test-mehh", "/tmp/test-mehh"])
            .expect("missing bridge_exe ro-bind under /tmp");
        let tmp_remount = ro_args
            .windows(2)
            .position(|w| w == ["--remount-ro", "/tmp"])
            .expect("missing --remount-ro /tmp");
        assert!(
            bridge_bind < tmp_remount,
            "bridge_exe under /tmp must be bound before remounting /tmp ro: {ro_args:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn seatbelt_allowlist_permits_only_loopback_proxy_port() {
        let dir = std::env::temp_dir().join(format!("sandbox-seatbelt-proxy-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut plan = SandboxPlan::new(SandboxPolicy::WorkspaceWrite, dir.clone());
        plan.network_mode = NetworkMode::Allowlist;
        plan.proxy_port = Some(43210);
        let prepared = plan.prepare().unwrap();

        let profile = seatbelt_profile(&plan, &prepared);
        assert!(
            profile.contains("(allow network-outbound (remote ip \"localhost:43210\"))"),
            "{profile}"
        );
        assert!(!profile.contains("(allow network*)"), "{profile}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn proxy_enforces_domain_allowlist_and_ssrf_blocking() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::{TcpListener, TcpStream};

        let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let upstream_port = upstream.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = upstream.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 512];
                    let _ = sock.read(&mut buf).await;
                    let _ = sock
                        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
                        .await;
                });
            }
        });

        // 1. Allowlisted domain (`localhost`) with `allow_private_ips: true` connects cleanly.
        let allow_proxy = SandboxNetworkProxy::start_tcp(ProxyPolicy {
            mode: NetworkMode::Allowlist,
            allowed_domains: vec!["localhost".to_string()],
            allowed_connect_ports: vec![443, upstream_port],
            allow_private_ips: true,
            ip_validator: None,
            max_concurrent_conns: 8,
            ..Default::default()
        })
        .await
        .unwrap();
        let proxy_addr = allow_proxy.bind_addr().unwrap();

        let mut client = TcpStream::connect(proxy_addr).await.unwrap();
        let req = format!(
            "GET http://localhost:{upstream_port}/ping HTTP/1.1\r\nHost: localhost:{upstream_port}\r\n\r\n"
        );
        client.write_all(req.as_bytes()).await.unwrap();
        let mut resp = Vec::new();
        client.read_to_end(&mut resp).await.unwrap();
        let resp_str = String::from_utf8_lossy(&resp);
        assert!(resp_str.contains("200 OK"), "expected 200 OK, got: {resp_str}");
        assert!(resp_str.ends_with("ok"), "expected body 'ok', got: {resp_str}");
        assert!(allow_proxy.blocked_attempts().is_empty());

        // 2. Non-allowlisted domain returns 403 + X-Mehh-Sandbox-Blocked and records attempt.
        let mut blocked_client = TcpStream::connect(proxy_addr).await.unwrap();
        blocked_client
            .write_all(b"CONNECT evil.example:443 HTTP/1.1\r\nHost: evil.example:443\r\n\r\n")
            .await
            .unwrap();
        let mut blocked_resp = Vec::new();
        blocked_client.read_to_end(&mut blocked_resp).await.unwrap();
        let blocked_str = String::from_utf8_lossy(&blocked_resp);
        assert!(blocked_str.contains("403 Forbidden"), "{blocked_str}");
        assert!(
            blocked_str.contains("X-Mehh-Sandbox-Blocked:"),
            "{blocked_str}"
        );
        let attempts = allow_proxy.take_blocked_attempts();
        assert_eq!(attempts.len(), 1);
        assert_eq!(attempts[0].host, "evil.example");
        assert_eq!(attempts[0].port, 443);

        // 3. SSRF protection blocks raw loopback/metadata even when `allow_private_ips: false`.
        let ssrf_proxy = SandboxNetworkProxy::start_tcp(ProxyPolicy {
            mode: NetworkMode::Allowlist,
            allowed_domains: vec!["localhost".to_string()],
            allowed_connect_ports: vec![443, upstream_port],
            allow_private_ips: false,
            ip_validator: None,
            max_concurrent_conns: 8,
            ..Default::default()
        })
        .await
        .unwrap();
        let mut ssrf_client = TcpStream::connect(ssrf_proxy.bind_addr().unwrap())
            .await
            .unwrap();
        let ssrf_req = format!("CONNECT localhost:{upstream_port} HTTP/1.1\r\nHost: localhost:{upstream_port}\r\n\r\n");
        ssrf_client.write_all(ssrf_req.as_bytes()).await.unwrap();
        let mut ssrf_resp = Vec::new();
        ssrf_client.read_to_end(&mut ssrf_resp).await.unwrap();
        let ssrf_str = String::from_utf8_lossy(&ssrf_resp);
        assert!(ssrf_str.contains("403 Forbidden"), "{ssrf_str}");
        assert!(
            ssrf_str.contains("anti-SSRF"),
            "localhost resolving to 127.0.0.1 must trigger SSRF guard: {ssrf_str}"
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_sandbox_spawns_scrubs_secrets_enforces_low_integrity_and_strict_fails_closed() {
        use std::ffi::{OsStr, OsString};
        use std::io::Read;

        let dir = std::env::temp_dir().join(format!("mehh-win-sb-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // Set a secret env var temporarily? Avoid mutating process env globally; assert a real key
        // if present OR check proxy var injection works cleanly.
        let mut ws_plan = SandboxPlan::new(SandboxPolicy::WorkspaceWrite, dir.clone());
        ws_plan.extra_env.push(("MEHH_SANDBOX_PROXY".to_string(), "1".to_string()));
        let ws_prep = ws_plan.prepare().unwrap();

        let mut child = backend::windows::spawn_windows_sandboxed(
            OsStr::new("cmd.exe"),
            &[
                OsString::from("/c"),
                OsString::from("echo win-sb-ok-%MEHH_SANDBOX_PROXY%"),
            ],
            &ws_plan,
            &ws_prep,
            &backend::windows::WindowsSpawnOptions::default(),
        )
        .expect("cmd.exe spawn in Windows sandbox must succeed");

        assert!(!child.status().is_active());
        assert!(child.status().is_enforced());
        let mut stdout = String::new();
        child.take_stdout().unwrap().read_to_string(&mut stdout).unwrap();
        let code = child.wait_blocking().unwrap();
        assert_eq!(code, 0);
        assert!(stdout.contains("win-sb-ok-1"), "stdout={stdout}");

        // PowerShell inside Windows restricted token
        let mut ps_child = backend::windows::spawn_windows_sandboxed(
            OsStr::new("powershell.exe"),
            &[
                OsString::from("-NoProfile"),
                OsString::from("-NonInteractive"),
                OsString::from("-Command"),
                OsString::from("Write-Output 'ps-sb-ok'"),
            ],
            &ws_plan,
            &ws_prep,
            &backend::windows::WindowsSpawnOptions::default(),
        )
        .expect("powershell.exe spawn in Windows sandbox must succeed");
        let mut ps_out = String::new();
        ps_child.take_stdout().unwrap().read_to_string(&mut ps_out).unwrap();
        assert_eq!(ps_child.wait_blocking().unwrap(), 0);
        assert!(ps_out.contains("ps-sb-ok"), "ps_out={ps_out}");

        // ReadOnly uses Low Integrity SID on cmd.exe, which Windows MIC blocks from writing Medium-integrity temp dirs.
        let ro_plan = SandboxPlan::new(SandboxPolicy::ReadOnly, dir.clone());
        let ro_prep = ro_plan.prepare().unwrap();
        let target_file = dir.join("blocked_write.txt");
        let mut ro_child = backend::windows::spawn_windows_sandboxed(
            OsStr::new("cmd.exe"),
            &[
                OsString::from("/c"),
                OsString::from(format!("echo nope > \"{}\"", target_file.display())),
            ],
            &ro_plan,
            &ro_prep,
            &backend::windows::WindowsSpawnOptions::default(),
        )
        .expect("ReadOnly cmd.exe spawn must succeed");
        let mut ro_err = String::new();
        ro_child.take_stderr().unwrap().read_to_string(&mut ro_err).unwrap();
        let ro_code = ro_child.wait_blocking().unwrap();
        assert_ne!(ro_code, 0, "Low integrity write must fail; stderr={ro_err}");
        assert!(!target_file.exists(), "file must not be created under ReadOnly MIC");

        // ReadOnly PowerShell also enforces Low Integrity cleanly via the isolated low-integrity desktop.
        let mut ps_ro_read = backend::windows::spawn_windows_sandboxed(
            OsStr::new("powershell.exe"),
            &[
                OsString::from("-NoProfile"),
                OsString::from("-NonInteractive"),
                OsString::from("-Command"),
                OsString::from("Write-Output 'ps-ro-ok'"),
            ],
            &ro_plan,
            &ro_prep,
            &backend::windows::WindowsSpawnOptions::default(),
        )
        .expect("ReadOnly powershell.exe spawn must succeed");
        let mut ps_ro_out = String::new();
        let mut ps_ro_read_err = String::new();
        ps_ro_read
            .take_stdout()
            .unwrap()
            .read_to_string(&mut ps_ro_out)
            .unwrap();
        ps_ro_read
            .take_stderr()
            .unwrap()
            .read_to_string(&mut ps_ro_read_err)
            .unwrap();
        assert_eq!(
            ps_ro_read.wait_blocking().unwrap(),
            0,
            "ReadOnly powershell.exe failed: stderr={ps_ro_read_err}"
        );
        assert!(ps_ro_out.contains("ps-ro-ok"), "ps_ro_out={ps_ro_out}");

        let ps_target = dir.join("blocked_ps_write.txt");
        let ps_target_escaped = ps_target.display().to_string().replace('\'', "''");
        let mut ps_ro_write = backend::windows::spawn_windows_sandboxed(
            OsStr::new("powershell.exe"),
            &[
                OsString::from("-NoProfile"),
                OsString::from("-NonInteractive"),
                OsString::from("-Command"),
                OsString::from(format!(
                    "Set-Content -LiteralPath '{}' -Value 'nope'",
                    ps_target_escaped
                )),
            ],
            &ro_plan,
            &ro_prep,
            &backend::windows::WindowsSpawnOptions::default(),
        )
        .expect("ReadOnly powershell.exe write-test spawn must succeed");
        let mut ps_ro_err = String::new();
        ps_ro_write
            .take_stderr()
            .unwrap()
            .read_to_string(&mut ps_ro_err)
            .unwrap();
        let ps_ro_write_code = ps_ro_write.wait_blocking().unwrap();
        assert_ne!(
            ps_ro_write_code, 0,
            "Low integrity PowerShell write must fail; stderr={ps_ro_err}"
        );
        let ps_ro_err_lower = ps_ro_err.to_ascii_lowercase();
        assert!(
            ps_ro_err_lower.contains("denied") || ps_ro_err_lower.contains("unauthorized"),
            "expected access-denied error from ReadOnly PowerShell write, got: {ps_ro_err}"
        );
        assert!(
            !ps_target.exists(),
            "PowerShell file must not be created under ReadOnly MIC"
        );

        // Strict mode must fail closed on Windows.
        let mut strict_plan = SandboxPlan::new(SandboxPolicy::WorkspaceWrite, dir.clone());
        strict_plan.strict = true;
        let err = backend::windows::spawn_windows_sandboxed(
            OsStr::new("cmd.exe"),
            &[OsString::from("/c"), OsString::from("echo nope")],
            &strict_plan,
            &ro_prep,
            &backend::windows::WindowsSpawnOptions::default(),
        )
        .err()
        .expect("strict mode must fail closed on Windows");
        assert!(matches!(err, SandboxError::StrictUnavailable(_)), "unexpected err: {err}");

        // Verbatim `\\?\` prefix stripping keeps cmd.exe working directory intact with empty stderr.
        let mut cd_child = backend::windows::spawn_windows_sandboxed(
            OsStr::new("cmd.exe"),
            &[OsString::from("/c"), OsString::from("cd")],
            &ws_plan,
            &ws_prep,
            &backend::windows::WindowsSpawnOptions::default(),
        )
        .expect("cmd.exe /c cd must succeed");
        let mut cd_out = String::new();
        let mut cd_err = String::new();
        cd_child.take_stdout().unwrap().read_to_string(&mut cd_out).unwrap();
        cd_child.take_stderr().unwrap().read_to_string(&mut cd_err).unwrap();
        assert_eq!(cd_child.wait_blocking().unwrap(), 0);
        assert!(cd_err.trim().is_empty(), "unexpected cmd.exe stderr: {cd_err}");
        let canon_dir = std::fs::canonicalize(&dir).unwrap();
        let canon_lossy = canon_dir.to_string_lossy();
        let expected_cd = canon_lossy.strip_prefix(r"\\?\").unwrap_or(&canon_lossy);
        assert!(
            cd_out.trim().eq_ignore_ascii_case(expected_cd),
            "expected cmd.exe cd {:?}, got {:?}",
            expected_cd,
            cd_out.trim()
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn extra_writable_roots_and_bwrap_tmp_cwd_and_domain_intersection() {
        let inter = intersect_domain_allowlists(
            &["*.github.com".to_string(), "docs.rs".to_string()],
            &["api.github.com".to_string(), "evil.example".to_string()],
        );
        assert_eq!(inter, vec!["api.github.com".to_string()]);
        assert!(!domain_matches_pattern(".github.com", "*.github.com"));
        assert!(!domain_matches_pattern("a..github.com", "*.github.com"));

        // Unmatched PEM header must stop at single line rather than swallowing subsequent output.
        let pem_sample = "-----BEGIN something\nkeep this safe line\nPRIVATE KEY-----\nstill safe\n";
        let (redacted_pem, pem_sum) = redact_secrets(pem_sample);
        assert_eq!(pem_sum.count, 0);
        assert_eq!(redacted_pem, pem_sample);

        // `extra_writable_roots` binds extra dirs and masks .git/.env inside them on Linux & macOS.
        let root = std::env::temp_dir().join(format!("sandbox-extra-roots-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let cwd = root.join("ws");
        let extra = root.join("extra");
        std::fs::create_dir_all(&cwd).unwrap();
        std::fs::create_dir_all(extra.join(".git")).unwrap();
        std::fs::write(extra.join(".env"), b"API_KEY=secretvalue1234").unwrap();

        let mut plan = SandboxPlan::new(SandboxPolicy::WorkspaceWrite, cwd);
        plan.extra_writable_roots.push(extra);
        let prepared = plan.prepare().unwrap();
        assert_eq!(prepared.extra_writable_roots().len(), 1);
        let canon_extra = prepared.extra_writable_roots()[0].to_string_lossy().into_owned();
        let bwrap_args = backend::bwrap::linux_wrapper_args(&plan, &prepared);
        assert!(
            bwrap_args
                .windows(3)
                .any(|w| w == ["--bind", canon_extra.as_str(), canon_extra.as_str()]),
            "{bwrap_args:?}"
        );
        let extra_git = prepared.extra_writable_roots()[0].join(".git").to_string_lossy().into_owned();
        assert!(
            bwrap_args
                .windows(3)
                .any(|w| w == ["--ro-bind", extra_git.as_str(), extra_git.as_str()]),
            "{bwrap_args:?}"
        );
        let seatbelt = backend::seatbelt::seatbelt_profile(&plan, &prepared);
        assert!(
            seatbelt.contains(&format!("(allow file-write* (subpath \"{}\"))", backend::seatbelt::escape_sbpl_string(&canon_extra))),
            "{seatbelt}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn proxy_rejects_conflicting_host_header_and_blocks_private_ip_hint() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpStream;

        let proxy = SandboxNetworkProxy::start_tcp(ProxyPolicy {
            mode: NetworkMode::Allowlist,
            allowed_domains: vec!["allowed.example".to_string()],
            allow_private_ips: false,
            ip_validator: None,
            max_concurrent_conns: 4,
            ..Default::default()
        })
        .await
        .unwrap();
        let mut client = TcpStream::connect(proxy.bind_addr().unwrap()).await.unwrap();
        client
            .write_all(
                b"GET http://allowed.example/path HTTP/1.1\r\nHost: attacker.example\r\n\r\n",
            )
            .await
            .unwrap();
        let mut resp = Vec::new();
        client.read_to_end(&mut resp).await.unwrap();
        let s = String::from_utf8_lossy(&resp);
        assert!(s.contains("400 Bad Request"), "conflicting Host must 400: {s}");

        let ssrf_violation = classify_violation(
            "HTTP 403",
            Some(56),
            &[BlockedNetworkAttempt {
                host: "169.254.169.254".to_string(),
                port: 80,
                reason: "destination IP blocked by anti-SSRF rule".to_string(),
                timestamp_ms: 1,
            }],
        )
        .unwrap();
        assert!(!ssrf_violation.remediation_hint.contains("/sandbox allow 169.254"));
    }

    #[tokio::test]
    async fn review_fixes_regression_redaction_wildcard_bwrap_seatbelt_ip_proxy_process_limit() {
        use std::net::IpAddr;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::{TcpListener, TcpStream};

        // 1. redact_secrets preserves normal source code & non-secret AWS config, keeps trailing commands,
        //    and redacts truncated PEM private key bodies.
        let code_sample = concat!(
            "if token==expected_token {\n",
            "    token = auth.access_token();\n",
            "    connect(password=user_password, host=db_host);\n",
            "    AWS_REGION=ap-southeast-1\n",
            "}\n",
            "OPENAI_API_KEY=sk-proj-AbCdEf1234567890GhIjKlMnOpQrStUvWxYz cargo test\n",
            "-----BEGIN RSA PRIVATE KEY-----\n",
            "MIIEowIBAAKCAQEAtestline1\n",
            "bW9yZWJhc2U2NGxpbmUy==\n",
            "normal_after_pem();\n",
            "-----BEGIN EC PRIVATE KEY-----\n",
            "MHcCAQEEIexampletruncated\n",
            "\n",
            "All 42 tests passed\n",
            "Build finished with 0 warnings\n",
            "-----BEGIN RSA PRIVATE KEY-----\n",
            "Proc-Type: 4,ENCRYPTED\n",
            "DEK-Info: AES-128-CBC,1234\n",
            "\n",
            "MIIEowIBAAKCAQEAenc\n",
            "\n",
            "After encrypted pem\n",
            "-----BEGIN RSA PRIVATE KEY-----\n",
            "\n",
            "Done\n",
            "  -----BEGIN PRIVATE KEY-----\nMIIEindented\n  -----END PRIVATE KEY-----\n",
            "+-----BEGIN OPENSSH PRIVATE KEY-----\nb3BlbnNzaC1rZXktdjEA\n+-----END OPENSSH PRIVATE KEY-----\n",
            "stderr: -----BEGIN EC PRIVATE KEY-----\nMHcCAQEEprefix\n",
        );
        let (redacted, summary) = redact_secrets(code_sample);
        assert!(redacted.contains("if token==expected_token {"), "{redacted}");
        assert!(redacted.contains("    token = auth.access_token();"), "{redacted}");
        assert!(
            redacted.contains("    connect(password=user_password, host=db_host);"),
            "{redacted}"
        );
        assert!(redacted.contains("    AWS_REGION=ap-southeast-1"), "{redacted}");
        assert!(
            redacted.contains("OPENAI_API_KEY=[REDACTED:env_secret] cargo test"),
            "{redacted}"
        );
        assert!(!redacted.contains("MIIEowIBAAKCAQEAtestline1"), "{redacted}");
        assert!(!redacted.contains("bW9yZWJhc2U2NGxpbmUy=="), "{redacted}");
        assert!(redacted.contains("normal_after_pem();"), "{redacted}");
        assert!(!redacted.contains("MHcCAQEEIexampletruncated"), "{redacted}");
        assert!(redacted.contains("All 42 tests passed"), "{redacted}");
        assert!(redacted.contains("Build finished with 0 warnings"), "{redacted}");
        assert!(!redacted.contains("Proc-Type: 4,ENCRYPTED"), "{redacted}");
        assert!(!redacted.contains("MIIEowIBAAKCAQEAenc"), "{redacted}");
        assert!(redacted.contains("After encrypted pem"), "{redacted}");
        assert!(redacted.contains("\n\nDone\n"), "blank line without PEM meta must not swallow single-word text: {redacted}");
        assert!(!redacted.contains("MIIEindented"), "indented PEM key leaked: {redacted}");
        assert!(!redacted.contains("b3BlbnNzaC1rZXktdjEA"), "diff-prefixed PEM key leaked: {redacted}");
        assert!(!redacted.contains("MHcCAQEEprefix"), "log-prefixed PEM key leaked: {redacted}");
        assert!(redacted.contains("stderr: [REDACTED:private_key]"), "{redacted}");
        assert_eq!(summary.count, 8);

        // 2. Wildcard-vs-wildcard domain allowlist intersection.
        assert_eq!(
            intersect_domain_allowlists(
                &["*.github.com".to_string()],
                &["*.github.com".to_string()],
            ),
            vec!["*.github.com".to_string()]
        );
        assert_eq!(
            intersect_domain_allowlists(
                &["*.github.com".to_string()],
                &["*.api.github.com".to_string()],
            ),
            vec!["*.api.github.com".to_string()]
        );

        // 3. Seatbelt profile includes narrow /private/var read paths for CLT, timezone, DNS.
        let dir = std::env::temp_dir().join(format!("sandbox-fix-unit1-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let ro_plan = SandboxPlan::new(SandboxPolicy::ReadOnly, dir.clone());
        let prepared = ro_plan.prepare().unwrap();
        let profile = seatbelt_profile(&ro_plan, &prepared);
        for req in [
            "/private/var/select",
            "/private/var/db/xcode_select_link",
            "/private/var/db/timezone",
            "/private/var/run/resolv.conf",
        ] {
            assert!(profile.contains(req), "seatbelt missing {req}: {profile}");
        }

        // 4. bwrap when cwd == /tmp must NOT emit `--tmpfs /tmp`, and must bind /tmp ro/rw appropriately.
        let mut tmp_ro_plan = SandboxPlan::new(SandboxPolicy::ReadOnly, PathBuf::from("/tmp"));
        tmp_ro_plan.network_mode = NetworkMode::Off;
        let tmp_prepared = PreparedSandbox::for_test_with_cwd(PathBuf::from("/tmp"));
        let tmp_ro_args = linux_wrapper_args(&tmp_ro_plan, &tmp_prepared);
        assert!(
            !tmp_ro_args.windows(2).any(|w| w == ["--tmpfs", "/tmp"]),
            "ReadOnly cwd=/tmp must not mount writable tmpfs /tmp: {tmp_ro_args:?}"
        );
        assert!(
            tmp_ro_args
                .windows(3)
                .any(|w| w == ["--ro-bind", "/tmp", "/tmp"]),
            "ReadOnly cwd=/tmp must --ro-bind /tmp /tmp: {tmp_ro_args:?}"
        );
        let tmp_rw_plan = SandboxPlan::new(SandboxPolicy::WorkspaceWrite, PathBuf::from("/tmp"));
        let tmp_rw_args = linux_wrapper_args(&tmp_rw_plan, &tmp_prepared);
        assert!(
            !tmp_rw_args.windows(2).any(|w| w == ["--tmpfs", "/tmp"]),
            "WorkspaceWrite cwd=/tmp must not hide host /tmp with tmpfs: {tmp_rw_args:?}"
        );
        assert!(
            tmp_rw_args.windows(3).any(|w| w == ["--bind", "/tmp", "/tmp"]),
            "WorkspaceWrite cwd=/tmp must --bind /tmp /tmp: {tmp_rw_args:?}"
        );
        let ro_allowlist_extra_tmp = PreparedSandbox::for_test_with_roots(
            dir.clone(),
            vec![PathBuf::from("/tmp")],
        );
        let mut ro_allow_plan = SandboxPlan::new(SandboxPolicy::ReadOnly, dir.clone());
        ro_allow_plan.network_mode = NetworkMode::Allowlist;
        let ro_allow_args = linux_wrapper_args(&ro_allow_plan, &ro_allowlist_extra_tmp);
        assert!(
            ro_allow_args.windows(2).any(|w| w == ["--tmpfs", "/tmp"]),
            "ReadOnly + Allowlist must isolate /tmp even if /tmp is in extra_writable_roots: {ro_allow_args:?}"
        );
        // bwrap with cwd == /tmp and Allowlist mounts proxy socket under /run/mehh-sandbox (not /tmp).
        let mut tmp_allow_plan = SandboxPlan::new(SandboxPolicy::ReadOnly, PathBuf::from("/tmp"));
        tmp_allow_plan.network_mode = NetworkMode::Allowlist;
        tmp_allow_plan.proxy_uds_path = Some(PathBuf::from("/var/run/host-proxy.sock"));
        tmp_allow_plan.bridge_exe = Some(PathBuf::from("/opt/mehh/bin/mehh"));
        let tmp_allow_args = linux_wrapper_args(&tmp_allow_plan, &tmp_prepared);
        assert!(
            tmp_allow_args
                .windows(2)
                .any(|w| w == ["--tmpfs", "/run/mehh-sandbox"]),
            "Allowlist must isolate /run/mehh-sandbox even when cwd=/tmp: {tmp_allow_args:?}"
        );
        assert!(
            tmp_allow_args
                .windows(3)
                .any(|w| w == ["--bind", "/var/run/host-proxy.sock", "/run/mehh-sandbox/proxy.sock"]),
            "Allowlist must bind proxy UDS under /run/mehh-sandbox/proxy.sock: {tmp_allow_args:?}"
        );

        // 5. default_public_ip_allowed rejects 192.0.0.0/24 and IPv6 transition/site-local ranges.
        for blocked in [
            "192.0.0.192",
            "64:ff9b::169.254.169.254",
            "2002:a9fe:a9fe::1",
            "2001::1",
            "fec0::1",
        ] {
            let ip: IpAddr = blocked.parse().unwrap();
            assert!(!default_public_ip_allowed(ip), "must block {blocked}");
        }

        // 6. ViolationKind is classified case-insensitively across all categories.
        let oom_violation =
            classify_violation("STATUS_COMMITMENT_LIMIT", Some(-1073741523), &[]).unwrap();
        assert_eq!(oom_violation.kind, ViolationKind::ProcessLimit);
        let unix_oom =
            classify_violation("Cannot allocate memory", Some(137), &[]).unwrap();
        assert_eq!(unix_oom.kind, ViolationKind::ProcessLimit);
        let lower_hex_oom = classify_violation("0xc000012d", Some(1), &[]).unwrap();
        assert_eq!(lower_hex_oom.kind, ViolationKind::ProcessLimit);
        assert_eq!(
            classify_violation("permission denied", Some(1), &[]).map(|v| v.kind),
            Some(ViolationKind::FilesystemDenied)
        );
        assert_eq!(
            classify_violation("read-only file system", Some(1), &[]).map(|v| v.kind),
            Some(ViolationKind::FilesystemDenied)
        );
        assert_eq!(
            classify_violation("network is unreachable", Some(1), &[]).map(|v| v.kind),
            Some(ViolationKind::NetworkBlocked)
        );
        assert_eq!(
            classify_violation("operation not permitted", Some(1), &[]).map(|v| v.kind),
            Some(ViolationKind::PrivilegeDenied)
        );
        assert_eq!(
            classify_violation("bad system call", Some(1), &[]).map(|v| v.kind),
            Some(ViolationKind::SyscallBlocked)
        );

        // 7. Proxy rejects >16 KiB header line without '\n' and aborts active tunnels on shutdown().
        let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let upstream_port = upstream.local_addr().unwrap().port();
        let (connected_tx, connected_rx) = tokio::sync::oneshot::channel::<()>();
        tokio::spawn(async move {
            if let Ok((_sock, _)) = upstream.accept().await {
                let _ = connected_tx.send(());
                tokio::time::sleep(std::time::Duration::from_secs(30)).await;
            }
        });
        let proxy = SandboxNetworkProxy::start_tcp(ProxyPolicy {
            mode: NetworkMode::Allowlist,
            allowed_domains: vec!["localhost".to_string()],
            allowed_connect_ports: vec![443, upstream_port],
            allow_private_ips: true,
            ip_validator: None,
            max_concurrent_conns: 4,
            ..Default::default()
        })
        .await
        .unwrap();
        let addr = proxy.bind_addr().unwrap();

        let mut big_client = TcpStream::connect(addr).await.unwrap();
        let huge_line = vec![b'A'; 17 * 1024];
        let _ = big_client.write_all(&huge_line).await;
        let mut big_resp = Vec::new();
        big_client.read_to_end(&mut big_resp).await.unwrap();
        let big_str = String::from_utf8_lossy(&big_resp);
        assert!(big_str.contains("400 Bad Request"), "expected 400, got: {big_str}");

        let mut tunnel_client = TcpStream::connect(addr).await.unwrap();
        let req = format!("CONNECT localhost:{upstream_port} HTTP/1.1\r\nHost: localhost:{upstream_port}\r\n\r\n");
        tunnel_client.write_all(req.as_bytes()).await.unwrap();
        let mut conn_buf = [0u8; 64];
        let n = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            tunnel_client.read(&mut conn_buf),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(String::from_utf8_lossy(&conn_buf[..n]).contains("200 Connection Established"));
        let _ = connected_rx.await;

        proxy.shutdown();
        let mut closed_buf = [0u8; 16];
        let eof_n = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            tunnel_client.read(&mut closed_buf),
        )
        .await
        .expect("active CONNECT tunnel must close promptly after proxy.shutdown()")
        .unwrap();
        assert_eq!(eof_n, 0);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[test]
    fn windows_env_block_enforces_sandbox_proxy_over_explicit_env_and_rejects_bad_keys() {
        let extra = vec![
            ("NO_PROXY".to_string(), String::new()),
            ("HTTP_PROXY".to_string(), "http://127.0.0.1:8080".to_string()),
            ("http_proxy".to_string(), "http://127.0.0.1:8080".to_string()),
        ];
        let explicit = vec![("NO_PROXY".to_string(), "*".to_string())];
        let block = backend::windows::build_unicode_env_block(&extra, &explicit, true).unwrap();
        let decoded = String::from_utf16_lossy(&block);
        assert!(decoded.contains("NO_PROXY=\0"), "expected sandbox NO_PROXY= to win: {decoded:?}");
        assert!(!decoded.contains("NO_PROXY=*"), "{decoded:?}");
        assert!(
            decoded.contains("HTTP_PROXY=http://127.0.0.1:8080\0"),
            "lowercase proxy var must not clobber uppercase HTTP_PROXY in Windows env block: {decoded:?}"
        );

        assert!(backend::windows::build_unicode_env_block(&[], &[("".to_string(), "1".to_string())], true).is_err());
        assert!(backend::windows::build_unicode_env_block(&[], &[("A=B".to_string(), "1".to_string())], true).is_err());
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn windows_process_tree_guard_disarm_leaves_live_child_running() {
        let mut child = tokio::process::Command::new("cmd")
            .args(["/d", "/s", "/c", "ping -n 5 127.0.0.1 >NUL"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn dummy child");
        let mut guard = process_tree::ProcessTreeGuard::new(&child);
        assert!(guard.has_windows_job());
        guard.disarm();
        // Give the OS a brief moment; disarming must not kill the live child via KILL_ON_JOB_CLOSE.
        tokio::time::sleep(std::time::Duration::from_millis(80)).await;
        let status = child.try_wait().expect("try_wait live child");
        let still_alive = status.is_none();
        let _ = child.kill().await;
        let _ = child.wait().await;
        assert!(still_alive, "disarm() must clear KILL_ON_JOB_CLOSE so live child stays alive, got status: {status:?}");
    }

    #[test]
    fn sandbox_find_env_files_exempts_public_templates_and_keeps_secrets_masked() {
        let root = std::env::temp_dir().join(format!("sandbox_env_tpl_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for rel in [
            ".env",
            ".env.local",
            ".env.production",
            ".env.example",
            ".env.sample",
            ".env.template",
            ".env.example.local",
        ] {
            let p = root.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, b"KEY=1").unwrap();
        }

        let found = find_env_files(&root);
        let rels: Vec<String> = found
            .iter()
            .map(|p| {
                p.strip_prefix(&root)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/")
            })
            .collect();

        for masked in [".env", ".env.local", ".env.production", ".env.example.local"] {
            assert!(
                rels.iter().any(|r| r == masked),
                "expected secret env file {masked} to be masked, got {rels:?}"
            );
        }
        for template in [".env.example", ".env.sample", ".env.template"] {
            assert!(
                !rels.iter().any(|r| r == template),
                "public template {template} must not be masked by /dev/null: {rels:?}"
            );
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn build_sandbox_plan_does_not_inherit_unregistered_current_exe_as_bridge() {
        let cfg = SandboxConfig {
            policy: SandboxPolicy::ReadOnly,
            network: NetworkMode::Allowlist,
            allowed_domains: vec!["example.com".to_string()],
            ..Default::default()
        };
        let proxy = ProxyPlanArgs {
            uds_path: Some(PathBuf::from("/tmp/mehh-proxy.sock")),
            ..Default::default()
        };
        let plan = build_sandbox_plan_for_os(
            &cfg,
            std::path::Path::new("/work/repo"),
            proxy,
            false,
            true,
        );
        assert!(
            plan.bridge_exe.is_none(),
            "test runner / embedder without registered bridge must not inherit current_exe(): {:?}",
            plan.bridge_exe
        );
    }

    #[test]
    fn select_allowlist_proxy_transport_for_os_covers_linux_degraded_and_missing_bridge() {
        let mut cfg = SandboxConfig {
            policy: SandboxPolicy::WorkspaceWrite,
            network: NetworkMode::Allowlist,
            ..Default::default()
        };
        assert_eq!(
            select_allowlist_proxy_transport_for_os(&cfg, false, false, false),
            AllowlistProxyTransport::LoopbackTcp
        );
        assert_eq!(
            select_allowlist_proxy_transport_for_os(&cfg, true, false, true),
            AllowlistProxyTransport::LoopbackTcp
        );
        assert_eq!(
            select_allowlist_proxy_transport_for_os(&cfg, true, true, true),
            AllowlistProxyTransport::LinuxUdsBridge
        );
        assert_eq!(
            select_allowlist_proxy_transport_for_os(&cfg, true, true, false),
            AllowlistProxyTransport::FailClosedMissingBridge
        );
        cfg.backend = SandboxBackendPreference::None;
        assert_eq!(
            select_allowlist_proxy_transport_for_os(&cfg, true, true, true),
            AllowlistProxyTransport::LoopbackTcp
        );

        let dir = std::env::temp_dir().join(format!("sandbox_bridge_val_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let real_bin = dir.join("mehh");
        std::fs::write(&real_bin, b"bin").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&real_bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let canon_bin = real_bin.canonicalize().unwrap();
        assert_eq!(
            crate::bridge::validate_bridge_exe_path(&real_bin).as_deref(),
            Some(canon_bin.as_path())
        );
        assert!(
            crate::bridge::validate_bridge_exe_path(std::path::Path::new("./mehh")).is_none(),
            "relative bridge exe paths must be rejected"
        );
        assert!(crate::bridge::validate_bridge_exe_path(&dir.join("missing")).is_none());
        assert!(
            crate::bridge::validate_bridge_exe_path(std::path::Path::new(
                "/usr/local/bin/mehh (deleted)"
            ))
            .is_none()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn seatbelt_toolchain_paths_canonicalize_symlinked_home() {
        let root = std::env::temp_dir().join(format!("sandbox_sb_home_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let real_home = root.join("real_home");
        std::fs::create_dir_all(real_home.join(".cargo")).unwrap();
        let link_home = root.join("link_home");
        #[cfg(unix)]
        let linked = std::os::unix::fs::symlink(&real_home, &link_home).is_ok();
        #[cfg(windows)]
        let linked = std::os::windows::fs::symlink_dir(&real_home, &link_home).is_ok();

        if linked {
            let paths = backend::seatbelt::resolve_seatbelt_home_toolchain_paths(&link_home);
            let expected_cargo = real_home.join(".cargo").canonicalize().unwrap();
            assert_eq!(paths[0], expected_cargo);
            let expected_rustup = real_home.canonicalize().unwrap().join(".rustup");
            assert_eq!(paths[1], expected_rustup);
        } else {
            #[cfg(unix)]
            panic!("symlink creation must succeed on Unix in seatbelt_toolchain_paths_canonicalize_symlinked_home");
            #[cfg(not(unix))]
            {
                eprintln!("SKIPPED (seatbelt_toolchain_paths_canonicalize_symlinked_home symlink leg): Windows symlink privilege unavailable");
                let paths = backend::seatbelt::resolve_seatbelt_home_toolchain_paths(&real_home);
                assert!(paths[0].ends_with(".cargo"));
            }
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn unit1_review_fixes_seatbelt_policy_prepare_bwrap() {
        // 1. Seatbelt home toolchain paths must NOT expose whole ~/Library, only narrow subpaths.
        let fake_home = std::env::temp_dir().join(format!("sandbox_u1_home_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&fake_home);
        std::fs::create_dir_all(fake_home.join("Library").join("Keychains")).unwrap();
        let sb_home_paths = backend::seatbelt::resolve_seatbelt_home_toolchain_paths(&fake_home);
        assert!(
            !sb_home_paths.iter().any(|p| p.ends_with("Library")),
            "Seatbelt must not expose whole ~/Library: {sb_home_paths:?}"
        );
        for required_suffix in ["Library/Developer", "Library/Python", "Library/Caches/pip"] {
            assert!(
                sb_home_paths.iter().any(|p| {
                    p.to_string_lossy()
                        .replace('\\', "/")
                        .ends_with(required_suffix)
                }),
                "Seatbelt missing {required_suffix} in {sb_home_paths:?}"
            );
        }

        // 2. Seatbelt DNS mach-lookup only in NetworkMode::Full; ancestor unlink deny protects nested .env.
        let ws_dir = fake_home.join("ws");
        let nested_env = ws_dir.join("apps").join("web").join(".env");
        std::fs::create_dir_all(nested_env.parent().unwrap()).unwrap();
        std::fs::write(&nested_env, b"API_KEY=secret12345\n").unwrap();

        let mut ro_off = SandboxPlan::new(SandboxPolicy::ReadOnly, ws_dir.clone());
        ro_off.network_mode = NetworkMode::Off;
        let ro_prep = ro_off.prepare().unwrap();
        let ro_off_profile = backend::seatbelt::seatbelt_profile(&ro_off, &ro_prep);
        assert!(
            !ro_off_profile.contains("com.apple.mDNSResponder"),
            "NetworkMode::Off must not expose mDNSResponder: {ro_off_profile}"
        );

        let mut ws_allow = SandboxPlan::new(SandboxPolicy::WorkspaceWrite, ws_dir.clone());
        ws_allow.network_mode = NetworkMode::Allowlist;
        ws_allow.proxy_port = Some(18080);
        let ws_prep = ws_allow.prepare().unwrap();
        let ws_allow_profile = backend::seatbelt::seatbelt_profile(&ws_allow, &ws_prep);
        assert!(
            !ws_allow_profile.contains("com.apple.mDNSResponder"),
            "NetworkMode::Allowlist must not expose mDNSResponder: {ws_allow_profile}"
        );
        assert!(
            !ws_allow_profile.contains("com.apple.SystemConfiguration.DNSConfiguration"),
            "NetworkMode::Allowlist must not expose DNSConfiguration: {ws_allow_profile}"
        );
        let apps_s = backend::seatbelt::escape_sbpl_string(&ws_prep.cwd().join("apps").to_string_lossy());
        let web_s = backend::seatbelt::escape_sbpl_string(
            &ws_prep.cwd().join("apps").join("web").to_string_lossy(),
        );
        assert!(
            ws_allow_profile.contains(&format!("(deny file-write-unlink (literal \"{apps_s}\"))")),
            "Seatbelt missing ancestor unlink deny for apps: {ws_allow_profile}"
        );
        assert!(
            ws_allow_profile.contains(&format!("(deny file-write-unlink (literal \"{web_s}\"))")),
            "Seatbelt missing ancestor unlink deny for apps/web: {ws_allow_profile}"
        );
        assert!(
            ro_off_profile.contains(r#"(deny file-read* (regex #"^"#)
                && ro_off_profile.contains(
                    r##"(/.*)?/(\.[eE][nN][vV](\.[^/]+)?|[^/]+\.[eE][nN][vV]|\.[eE][nN][vV][rR][cC])$"##
                ),
            "Seatbelt ReadOnly missing POSIX ERE .env read fallback: {ro_off_profile}"
        );
        assert!(
            ws_allow_profile.contains(r#"(deny file-read* (regex #"^"#)
                && ws_allow_profile.contains(
                    r##"(/.*)?/(\.[eE][nN][vV](\.[^/]+)?|[^/]+\.[eE][nN][vV]|\.[eE][nN][vV][rR][cC])$"##
                )
                && ws_allow_profile.contains(r#"(allow file-read* (regex #"^"#)
                && ws_allow_profile.contains(r#"(allow file-write* (regex #"^"#),
            "Seatbelt WorkspaceWrite missing POSIX ERE .env* or .env.example allow rule: {ws_allow_profile}"
        );
        let root_prep = PreparedSandbox::for_test_with_cwd(PathBuf::from("/"));
        let mut root_plan = SandboxPlan::new(SandboxPolicy::DangerFullAccess, PathBuf::from("/"));
        root_plan.policy = SandboxPolicy::WorkspaceWrite;
        root_plan.network_mode = NetworkMode::Off;
        let root_profile = backend::seatbelt::seatbelt_profile(&root_plan, &root_prep);
        assert!(
            !root_profile.contains(r##"regex #"^//"##)
                && root_profile.contains(
                    r##"(regex #"^(/.*)?/(\.[eE][nN][vV](\.[^/]+)?|[^/]+\.[eE][nN][vV]|\.[eE][nN][vV][rR][cC])$")"##
                ),
            "Seatbelt root == '/' must not emit ^//: {root_profile}"
        );

        let mut ws_full = SandboxPlan::new(SandboxPolicy::WorkspaceWrite, ws_dir.clone());
        ws_full.network_mode = NetworkMode::Full;
        let ws_full_profile = backend::seatbelt::seatbelt_profile(&ws_full, &ws_prep);
        assert!(
            ws_full_profile.contains("com.apple.mDNSResponder")
                && ws_full_profile.contains("com.apple.SystemConfiguration.DNSConfiguration"),
            "NetworkMode::Full must keep DNS mach-lookup services: {ws_full_profile}"
        );

        let ptmp_cwd = PathBuf::from("/private/tmp/mehh-test-repo");
        let ptmp_prep = PreparedSandbox::for_test_with_cwd(ptmp_cwd.clone());
        let ptmp_plan = SandboxPlan::new(SandboxPolicy::WorkspaceWrite, ptmp_cwd);
        let ptmp_profile = backend::seatbelt::seatbelt_profile(&ptmp_plan, &ptmp_prep);
        assert!(
            ptmp_profile.contains("(deny file-write-unlink (literal \"/private/tmp/mehh-test-repo\"))"),
            "Seatbelt /private/tmp workspace must deny directory rename/unlink: {ptmp_profile}"
        );

        // 3. Domain pattern validation rejects single-label hosts, .localhost, and >253 chars.
        assert!(normalize_domain_pattern("intranet").is_err());
        assert!(normalize_domain_pattern("foo.localhost").is_err());
        let too_long = format!("{}.com", "a".repeat(252));
        assert!(normalize_domain_pattern(&too_long).is_err());
        assert_eq!(
            normalize_domain_pattern("api.github.com").unwrap(),
            "api.github.com"
        );

        // 4. Secret env keys and expanded home credential denylist.
        assert!(prepare::is_secret_env_key("PGPASSWORD"));
        assert!(prepare::is_secret_env_key("MYSQL_PWD"));
        if let Some(home) = prepare::home_dir() {
            for rel in [
                ".cargo/credentials",
                ".cargo/credentials.toml",
                ".gnupg",
                ".kube/config",
                ".docker/config.json",
                ".config/gh/hosts.yml",
                ".config/gcloud",
                ".netrc",
                ".npmrc",
                ".pypirc",
                ".git-credentials",
            ] {
                let mut expected = home.clone();
                for seg in rel.split('/') {
                    expected = expected.join(seg);
                }
                assert!(
                    ws_allow.deny_read_paths.contains(&expected),
                    "deny_read_paths missing {}: {:?}",
                    expected.display(),
                    ws_allow.deny_read_paths
                );
            }
        }

        // 5. bwrap consistent ReadOnly /tmp isolation + cwd=/run alternate proxy dir.
        let mut ro_off_bwrap = SandboxPlan::new(SandboxPolicy::ReadOnly, ws_dir.clone());
        ro_off_bwrap.network_mode = NetworkMode::Off;
        let ro_off_args = backend::bwrap::linux_wrapper_args(&ro_off_bwrap, &ro_prep);
        assert!(
            ro_off_args.windows(2).any(|w| w == ["--tmpfs", "/tmp"]),
            "ReadOnly + Off must isolate /tmp when cwd != /tmp: {ro_off_args:?}"
        );

        let run_prep = PreparedSandbox::for_test_with_cwd(PathBuf::from("/run"));
        let mut run_allow = SandboxPlan::new(SandboxPolicy::DangerFullAccess, PathBuf::from("/run"));
        run_allow.policy = SandboxPolicy::ReadOnly;
        run_allow.network_mode = NetworkMode::Allowlist;
        run_allow.proxy_uds_path = Some(PathBuf::from("/var/run/host-proxy.sock"));
        run_allow.bridge_exe = Some(PathBuf::from("/opt/mehh/bin/mehh"));
        let run_args = backend::bwrap::linux_wrapper_args(&run_allow, &run_prep);
        assert!(
            !run_args.windows(2).any(|w| w == ["--tmpfs", "/run/mehh-sandbox"]),
            "cwd == /run must not mount /run/mehh-sandbox under ro /run: {run_args:?}"
        );
        assert!(
            run_args
                .windows(3)
                .any(|w| w == ["--bind", "/var/run/host-proxy.sock", "/tmp/mehh-sandbox/proxy.sock"]),
            "cwd == /run must bind UDS under /tmp/mehh-sandbox/proxy.sock: {run_args:?}"
        );

        let tmp_prep = PreparedSandbox::for_test_with_roots(
            PathBuf::from("/tmp"),
            vec![PathBuf::from("/run")],
        );
        let mut tmp_run_allow =
            SandboxPlan::new(SandboxPolicy::DangerFullAccess, PathBuf::from("/tmp"));
        tmp_run_allow.policy = SandboxPolicy::WorkspaceWrite;
        tmp_run_allow.network_mode = NetworkMode::Allowlist;
        tmp_run_allow.extra_writable_roots = vec![PathBuf::from("/run")];
        tmp_run_allow.proxy_uds_path = Some(PathBuf::from("/var/run/host-proxy.sock"));
        tmp_run_allow.bridge_exe = Some(PathBuf::from("/opt/mehh/bin/mehh"));
        let tmp_run_args = backend::bwrap::linux_wrapper_args(&tmp_run_allow, &tmp_prep);
        assert!(
            tmp_run_args
                .windows(2)
                .any(|w| w == ["--tmpfs", "/dev/mehh-sandbox"])
                && tmp_run_args.windows(3).any(|w| {
                    w == ["--bind", "/var/run/host-proxy.sock", "/dev/mehh-sandbox/proxy.sock"]
                }),
            "dual /tmp + /run bind must place proxy socket under /dev/mehh-sandbox: {tmp_run_args:?}"
        );

        // 6. Native backend fails closed when no native wrapper is available (and Windows spawn rejects DangerFullAccess/None/missing proxy_port).
        #[cfg(not(target_os = "macos"))]
        {
            let mut native_plan = SandboxPlan::new(SandboxPolicy::WorkspaceWrite, ws_dir.clone());
            native_plan.backend = SandboxBackendPreference::Native;
            let cfg_native = SandboxConfig {
                policy: SandboxPolicy::WorkspaceWrite,
                backend: SandboxBackendPreference::Native,
                ..Default::default()
            };
            #[cfg(target_os = "linux")]
            {
                let has_bwrap = backend::bwrap::find_usable_bwrap().is_ok();
                let st = probe_status_for_sandbox_config(&cfg_native);
                assert_eq!(st.is_enforced(), has_bwrap);
                assert_eq!(wrap(&native_plan, "echo", &[]).is_ok(), has_bwrap);
            }
            #[cfg(windows)]
            {
                assert!(wrap(&native_plan, "echo", &[]).is_err());
                let mut dfa_plan = SandboxPlan::new(SandboxPolicy::DangerFullAccess, ws_dir.clone());
                assert!(
                    backend::windows::spawn_windows_sandboxed(
                        std::ffi::OsStr::new("cmd.exe"),
                        &[],
                        &dfa_plan,
                        &ws_prep,
                        &backend::windows::WindowsSpawnOptions::default(),
                    )
                    .is_err()
                );
                dfa_plan.policy = SandboxPolicy::WorkspaceWrite;
                dfa_plan.backend = SandboxBackendPreference::None;
                assert!(
                    backend::windows::spawn_windows_sandboxed(
                        std::ffi::OsStr::new("cmd.exe"),
                        &[],
                        &dfa_plan,
                        &ws_prep,
                        &backend::windows::WindowsSpawnOptions::default(),
                    )
                    .is_err()
                );
                dfa_plan.backend = SandboxBackendPreference::Auto;
                dfa_plan.network_mode = NetworkMode::Allowlist;
                dfa_plan.proxy_port = None;
                let allow_err = match backend::windows::spawn_windows_sandboxed(
                    std::ffi::OsStr::new("cmd.exe"),
                    &[],
                    &dfa_plan,
                    &ws_prep,
                    &backend::windows::WindowsSpawnOptions::default(),
                ) {
                    Err(e) => e,
                    Ok(_) => panic!("Windows Allowlist without proxy_port must fail closed"),
                };
                assert!(
                    matches!(allow_err, SandboxError::ProxyFailed(_)),
                    "Windows Allowlist without proxy_port must fail closed with ProxyFailed: {allow_err:?}"
                );
                let native_status = probe_status_for_sandbox_config(&cfg_native);
                assert!(
                    native_status.is_enforced(),
                    "Windows native status should report enforced (Partial): {native_status:?}"
                );
            }
        }

        let _ = std::fs::remove_dir_all(&fake_home);
    }

    #[test]
    fn unit1_review_fixes_redact() {
        let cert_and_key = "-----BEGIN CERTIFICATE-----AAAA-----END CERTIFICATE----- -----BEGIN PRIVATE KEY-----MIIBVQIBADAN-----END PRIVATE KEY-----";
        let (out, sum) = redact_secrets(cert_and_key);
        assert!(
            out.contains("[REDACTED:private_key]") && !out.contains("MIIBVQIBADAN"),
            "single-line cert + private key leaked: {out}"
        );
        assert!(sum.categories.contains(&"private_key"));

        let sts = "token=ASIAIOSFODNN7EXAMPLE";
        let (out, _) = redact_secrets(sts);
        assert_eq!(out, "token=[REDACTED:api_key]");

        let basic = "Authorization: Basic dXNlcjpzZWNyZXQ=";
        let (out, _) = redact_secrets(basic);
        assert!(!out.contains("dXNlcjpzZWNyZXQ="), "Basic auth leaked: {out}");

        let proxy_basic = "Proxy-Authorization: Basic dXNlcjpwYXNzMTIz";
        let (out, _) = redact_secrets(proxy_basic);
        assert!(!out.contains("dXNlcjpwYXNzMTIz"), "Proxy Basic auth leaked: {out}");

        for benign in [
            "Basic Authentication failed",
            "Testing basic HTTP/1.1 proxy",
            "Run basic Cargo.toml checks",
            "basic v1.2.3-rc1",
        ] {
            let (out, sum) = redact_secrets(benign);
            assert_eq!(out, benign, "benign Basic prose over-redacted: {out}");
            assert_eq!(sum.count, 0, "unexpected redaction count on `{benign}`");
        }

        let escaped = r#"SECRET="abc\"def12345" ok=1"#;
        let (out, _) = redact_secrets(escaped);
        assert!(
            !out.contains("def12345") && out.ends_with(" ok=1"),
            "escaped quote in env secret truncated early: {out}"
        );
    }

    #[tokio::test]
    async fn unit1_review_fixes_net_proxy() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let policy = ProxyPolicy {
            mode: NetworkMode::Allowlist,
            allowed_domains: vec!["*.example.invalid".to_string()],
            ..Default::default()
        };
        let proxy = SandboxNetworkProxy::start_tcp(policy).await.unwrap();
        let addr = proxy.bind_addr().unwrap();

        // 1. DNS failure on allowlisted domain must return 502/504, NOT 403 or blocked_attempts.
        let mut s1 = tokio::net::TcpStream::connect(addr).await.unwrap();
        s1.write_all(b"GET http://nonexistent-unit1.example.invalid/ HTTP/1.1\r\nHost: nonexistent-unit1.example.invalid\r\n\r\n")
            .await
            .unwrap();
        let mut buf = Vec::new();
        s1.read_to_end(&mut buf).await.unwrap();
        let resp1 = String::from_utf8_lossy(&buf);
        assert!(
            resp1.starts_with("HTTP/1.1 502") || resp1.starts_with("HTTP/1.1 504"),
            "expected 502/504 on DNS failure, got: {resp1}"
        );
        assert!(
            !resp1.contains("X-Mehh-Sandbox-Blocked"),
            "DNS failure must not emit blocked header: {resp1}"
        );
        assert!(
            proxy.blocked_attempts().is_empty(),
            "DNS failure must not pollute blocked_attempts: {:?}",
            proxy.blocked_attempts()
        );

        // 2. Duplicate Host header, Upgrade header, Connection framing headers, and malformed header must be rejected with 400.
        for bad_req in [
            b"GET http://a.example.invalid/ HTTP/1.1\r\nHost: a.example.invalid\r\nHost: b.example.invalid\r\n\r\n".as_slice(),
            b"GET http://a.example.invalid/ HTTP/1.1\r\nHost: a.example.invalid\r\nUpgrade: websocket\r\n\r\n".as_slice(),
            b"GET http://a.example.invalid/ HTTP/1.1\r\nHost: a.example.invalid\r\nConnection: Content-Length\r\nContent-Length: 5\r\n\r\nhello".as_slice(),
            b"GET http://a.example.invalid/ HTTP/1.1\r\nHost: a.example.invalid\r\nConnection: Transfer-Encoding\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n".as_slice(),
            b"GET http://a.example.invalid/ HTTP/1.1\r\nHost: a.example.invalid\r\nBadHeaderNoColon\r\n\r\n".as_slice(),
        ] {
            let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
            s.write_all(bad_req).await.unwrap();
            let mut b = Vec::new();
            s.read_to_end(&mut b).await.unwrap();
            let r = String::from_utf8_lossy(&b);
        assert!(
            r.starts_with("HTTP/1.1 400"),
            "expected 400 Bad Request, got: {r}"
        );
        }

        proxy.shutdown();
    }

    #[tokio::test]
    async fn part1_review_fixes_comprehensive_policy_prepare_bwrap_seatbelt_proxy_redact_violation() {
        use std::net::IpAddr;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::{TcpListener, TcpStream};

        // 1. policy.rs: SandboxPolicy FromStr/as_str alignment, domain_is_allowed,
        //    double trailing dot & *.com wildcard rejection.
        let default_cfg = SandboxConfig::default();
        assert_eq!(default_cfg.policy, SandboxPolicy::WorkspaceWrite);
        assert_eq!(default_cfg.network, NetworkMode::Off);
        assert!(default_cfg.redact_secrets);
        assert_eq!(SandboxPolicy::DangerFullAccess.as_str(), "full_access");
        assert_eq!(
            "danger_full_access".parse::<SandboxPolicy>().unwrap(),
            SandboxPolicy::DangerFullAccess
        );
        assert_eq!(
            "full_access".parse::<SandboxPolicy>().unwrap(),
            SandboxPolicy::DangerFullAccess
        );
        assert!(normalize_domain_pattern("example.com..").is_err());
        assert!(!domain_matches_pattern("foo.com", "*.com"));
        assert!(!domain_matches_pattern("example.com..", "example.com"));
        assert!(!domain_is_allowed(
            "api.github.com",
            &["*.github.com".to_string()],
            &["api.github.com".to_string()]
        ));
        assert!(domain_is_allowed(
            "raw.github.com",
            &["*.github.com".to_string()],
            &["api.github.com".to_string()]
        ));

        // 2. prepare.rs: forbidden root, dead extra_writable_roots symlink check, .envrc, secret env keys.
        let root = std::env::temp_dir().join(format!("sb_part1_unit_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let ws = root.join("ws");
        let outside = root.join("outside");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(ws.join(".envrc"), b"export API_TOKEN=12345678\n").unwrap();

        #[cfg(not(windows))]
        let sys_root = PathBuf::from("/");
        #[cfg(windows)]
        let sys_root = PathBuf::from(r"C:\");
        assert!(
            SandboxPlan::new(SandboxPolicy::WorkspaceWrite, sys_root)
                .prepare()
                .is_err(),
            "WorkspaceWrite must reject system/drive root as cwd"
        );

        let ws_prep = SandboxPlan::new(SandboxPolicy::WorkspaceWrite, ws.clone())
            .prepare()
            .unwrap();
        assert!(
            ws_prep.deny_read_paths().iter().any(|p| p.ends_with(".envrc")),
            ".envrc must be masked in deny_read_paths: {:?}",
            ws_prep.deny_read_paths()
        );

        let extra_link = ws.join("extra_link");
        #[cfg(unix)]
        let extra_linked = std::os::unix::fs::symlink(&outside, &extra_link).is_ok();
        #[cfg(windows)]
        let extra_linked = std::os::windows::fs::symlink_dir(&outside, &extra_link).is_ok();
        if extra_linked {
            let mut p = SandboxPlan::new(SandboxPolicy::WorkspaceWrite, ws.clone());
            p.extra_writable_roots.push(extra_link);
            assert!(
                p.prepare().is_err(),
                "extra_writable_roots symlink inside cwd pointing outside must be rejected"
            );
        } else {
            #[cfg(unix)]
            panic!("symlink creation must succeed on Unix in extra_writable_roots symlink check");
            #[cfg(not(unix))]
            eprintln!("SKIPPED (extra_writable_roots symlink check): Windows symlink privilege unavailable");
        }

        assert!(!is_secret_env_key("AWS_REGION"));
        assert!(!is_secret_env_key("AWS_PROFILE"));
        assert!(is_secret_env_key("KUBECONFIG"));
        assert!(is_secret_env_key("MY_CREDENTIAL"));
        assert!(is_secret_env_key("APP_POSTGRES_URL"));
        assert!(is_secret_env_entry("HTTP_PROXY", "http://user:pass123@proxy.local:8080"));
        assert!(!is_secret_env_entry("HTTP_PROXY", "http://127.0.0.1:8080"));

        // 3. bwrap & seatbelt hardening checks.
        let ro_plan = SandboxPlan::new(SandboxPolicy::ReadOnly, ws.clone());
        let ro_prep = ro_plan.prepare().unwrap();
        let ro_bwrap = backend::bwrap::linux_wrapper_args(&ro_plan, &ro_prep);
        assert!(ro_bwrap.contains(&"--unshare-uts".to_string()));
        assert!(ro_bwrap.contains(&"--unshare-cgroup-try".to_string()));
        assert!(ro_bwrap.windows(2).any(|w| w == ["--remount-ro", "/tmp"]));
        let ro_sb = backend::seatbelt::seatbelt_profile(&ro_plan, &ro_prep);
        let ro_sb_norm = ro_sb.replace("\\\\", "/").replace('\\', "/");
        assert!(ro_sb_norm.contains(".local/bin") && !ro_sb.contains("subpath \"/private/tmp\""));
        assert!(ro_sb.contains("[eE][nN][vV][rR][cC]"));

        // 4. net_proxy: reject invalid *.com policy, block CONNECT :22, block GET https://,
        //    block plain HTTP pipelining, enforce denied_domains, fail-closed IPv6.
        assert!(
            SandboxNetworkProxy::start_tcp(ProxyPolicy {
                mode: NetworkMode::Allowlist,
                allowed_domains: vec!["*.com".to_string()],
                ..Default::default()
            })
            .await
            .is_err()
        );
        for non_public_v6 in ["100::1", "2001:2::1", "2001:10::1", "3fff::1", "fe80::1"] {
            let ip: IpAddr = non_public_v6.parse().unwrap();
            assert!(!default_public_ip_allowed(ip), "must block IPv6 {non_public_v6}");
        }

        let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let upstream_port = upstream.local_addr().unwrap().port();
        let seen_requests = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let seen_clone = std::sync::Arc::clone(&seen_requests);
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = upstream.accept().await {
                let seen = std::sync::Arc::clone(&seen_clone);
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    seen.lock()
                        .unwrap()
                        .push(String::from_utf8_lossy(&buf[..n]).into_owned());
                    let _ = sock
                        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
                        .await;
                });
            }
        });

        let proxy = SandboxNetworkProxy::start_tcp(ProxyPolicy {
            mode: NetworkMode::Allowlist,
            allowed_domains: vec!["localhost".to_string(), "*.example.com".to_string()],
            denied_domains: vec!["blocked.example.com".to_string()],
            allow_private_ips: true,
            ..Default::default()
        })
        .await
        .unwrap();
        let addr = proxy.bind_addr().unwrap();

        // 4a. CONNECT port 22 blocked by default.
        let mut s_ssh = TcpStream::connect(addr).await.unwrap();
        s_ssh
            .write_all(b"CONNECT localhost:22 HTTP/1.1\r\nHost: localhost:22\r\n\r\n")
            .await
            .unwrap();
        let mut b_ssh = Vec::new();
        s_ssh.read_to_end(&mut b_ssh).await.unwrap();
        assert!(String::from_utf8_lossy(&b_ssh).contains("403 Forbidden"));

        // 4b. Plain HTTP `https://` scheme rejected with 400.
        let mut s_https = TcpStream::connect(addr).await.unwrap();
        s_https
            .write_all(b"GET https://localhost/ HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await
            .unwrap();
        let mut b_https = Vec::new();
        s_https.read_to_end(&mut b_https).await.unwrap();
        assert!(String::from_utf8_lossy(&b_https).contains("400 Bad Request"));

        // 4c. Plain HTTP pipelined second request with Host: evil.example is blocked before upstream.
        let mut s_pipe = TcpStream::connect(addr).await.unwrap();
        let pipelined = format!(
            "GET http://localhost:{upstream_port}/first HTTP/1.1\r\nHost: localhost:{upstream_port}\r\n\r\nGET /second HTTP/1.1\r\nHost: evil.example\r\n\r\n"
        );
        s_pipe.write_all(pipelined.as_bytes()).await.unwrap();
        let mut b_pipe = Vec::new();
        s_pipe.read_to_end(&mut b_pipe).await.unwrap();
        assert!(String::from_utf8_lossy(&b_pipe).contains("400 Bad Request"));
        assert!(
            seen_requests.lock().unwrap().is_empty(),
            "pipelined request must not reach upstream: {:?}",
            *seen_requests.lock().unwrap()
        );

        // 4d. denied_domains overrides wildcard allowlist.
        let mut s_den = TcpStream::connect(addr).await.unwrap();
        s_den
            .write_all(b"CONNECT blocked.example.com:443 HTTP/1.1\r\nHost: blocked.example.com:443\r\n\r\n")
            .await
            .unwrap();
        let mut b_den = Vec::new();
        s_den.read_to_end(&mut b_den).await.unwrap();
        assert!(String::from_utf8_lossy(&b_den).contains("403 Forbidden"));
        proxy.shutdown();

        // 5. redact.rs: PGP private key, JSON-escaped truncated PEM, timestamped PEM, new prefixes,
        //    URL password, JSON lowercase password, env value with `(` / `[::1]`.
        let stripe_tok = ["sk_live_", "51AbCdEfGhIjKlMnOpQrStUvWxYz"].concat();
        let gitlab_tok = ["glpat-", "AbCdEf1234567890GhIj"].concat();
        let npm_tok = ["npm_", "AbCdEf1234567890GhIjKlMnOpQrSt"].concat();
        let google_tok = ["ya29.", "AbCdEf1234567890GhIjKlMnOpQr"].concat();
        let red_sample = [
            "-----BEGIN PGP PRIVATE KEY BLOCK-----\n",
            "lQOYBFtestbase64keyline\n",
            "-----END PGP PRIVATE KEY BLOCK-----\n",
            "{\"k\":\"-----BEGIN RSA PRIVATE KEY-----\\nMIIEtruncated123456\"}\n",
            "2026-12-06T00:00:01Z -----BEGIN EC PRIVATE KEY-----\n",
            "2026-12-06T00:00:02Z MHcCAQEEIexampleSecretBody12345\n",
            "2026-12-06T00:00:03Z -----END EC PRIVATE KEY-----\n",
            "stripe=",
            stripe_tok.as_str(),
            "\n",
            "gitlab=",
            gitlab_tok.as_str(),
            "\n",
            "npm=",
            npm_tok.as_str(),
            "\n",
            "google=",
            google_tok.as_str(),
            "\n",
            "jwt=eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3OCJ9.SflKxwRJSMeKKF2QT4fwpMeJf36POk6yJV_adQssw5c\n",
            "url=postgres://alice:s3cr3tPass!@[::1]/db\n",
            "{\"password\": \"mySecretPass99\", \"apiKey\": \"keySecretValue123\"}\n",
            "DB_PASSWORD=p(ss)1234\n",
            "DATABASE_URL=postgres://bob:pass@[::1]:5432/app\n",
            "connect(password=user_password)\n",
        ]
        .concat();
        let (red_out, _) = redact_secrets(&red_sample);
        for leaked in [
            "lQOYBFtestbase64keyline",
            "MIIEtruncated123456",
            "MHcCAQEEIexampleSecretBody12345",
            stripe_tok.as_str(),
            gitlab_tok.as_str(),
            npm_tok.as_str(),
            google_tok.as_str(),
            "SflKxwRJSMeKKF2QT4fwpMeJf36POk6yJV_adQssw5c",
            "s3cr3tPass!",
            "mySecretPass99",
            "keySecretValue123",
            "p(ss)1234",
            "postgres://bob:pass@[::1]:5432/app",
        ] {
            assert!(!red_out.contains(leaked), "secret leaked (`{leaked}`):\n{red_out}");
        }
        assert!(
            red_out.contains("connect(password=user_password)"),
            "benign code must stay unredacted:\n{red_out}"
        );

        // 6. violation.rs: exit 0 with blocked_network, STATUS_DLL_INIT_FAILED, bwrap uid map.
        let v_zero = classify_violation(
            "ok",
            Some(0),
            &[BlockedNetworkAttempt {
                host: "evil.example".to_string(),
                port: 443,
                reason: "domain not in sandbox allowlist".to_string(),
                timestamp_ms: 1,
            }],
        )
        .unwrap();
        assert_eq!(v_zero.kind, ViolationKind::NetworkBlocked);
        assert_eq!(
            classify_violation("", Some(STATUS_DLL_INIT_FAILED), &[]).map(|v| v.kind),
            Some(ViolationKind::PrivilegeDenied)
        );
        assert_eq!(
            classify_violation("", Some(STATUS_ACCESS_DENIED), &[]).map(|v| v.kind),
            Some(ViolationKind::PrivilegeDenied)
        );
        assert_eq!(
            classify_violation("bwrap: setting up uid map: Permission denied", Some(1), &[])
                .map(|v| v.kind),
            Some(ViolationKind::PrivilegeDenied)
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn unit1_sandbox_policy_helper_backend_parse_and_bwrap_wsl_remount_order() {
        // 1. SandboxBackendPreference Display/FromStr round-trip.
        for (raw, expected) in [
            ("auto", SandboxBackendPreference::Auto),
            ("native", SandboxBackendPreference::Native),
            ("none", SandboxBackendPreference::None),
        ] {
            let parsed: SandboxBackendPreference = raw.parse().expect("parse backend");
            assert_eq!(parsed, expected);
            assert_eq!(parsed.to_string(), raw);
        }
        assert!("invalid".parse::<SandboxBackendPreference>().is_err());

        // 2. check_host_network_policy covers DangerFullAccess, implicit/explicit Off, Allowlist, Full.
        let mut cfg = SandboxConfig {
            policy: SandboxPolicy::WorkspaceWrite,
            network: NetworkMode::Off,
            denied_domains: vec!["evil.example".to_string(), "*.bad.org".to_string()],
            ..Default::default()
        };
        assert!(check_host_network_policy(&cfg, false, Some("good.example"), "Web").is_ok());
        assert!(check_host_network_policy(&cfg, false, Some("evil.example"), "Web").is_err());
        assert!(check_host_network_policy(&cfg, false, Some("sub.bad.org"), "Web").is_err());
        assert!(check_host_network_policy(&cfg, true, Some("good.example"), "Web").is_err());

        cfg.network = NetworkMode::Allowlist;
        assert!(check_host_network_policy(&cfg, true, None, "Web").is_err());
        cfg.allowed_domains = vec!["*.example.org".to_string(), "evil.example".to_string()];
        assert!(check_host_network_policy(&cfg, true, Some("api.example.org"), "Web").is_ok());
        assert!(check_host_network_policy(&cfg, true, Some("evil.example"), "Web").is_err());
        assert!(check_host_network_policy(&cfg, true, Some("1.2.3.4"), "Web").is_err());
        assert!(check_host_network_policy(&cfg, true, Some("other.com"), "Web").is_err());

        cfg.network = NetworkMode::Full;
        assert!(check_host_network_policy(&cfg, true, Some("good.example"), "Web").is_ok());
        assert!(check_host_network_policy(&cfg, true, Some("evil.example"), "Web").is_err());

        cfg.policy = SandboxPolicy::DangerFullAccess;
        assert!(check_host_network_policy(&cfg, true, Some("evil.example"), "Web").is_ok());

        // 3. WSL /mnt/<drive> masking must defer --remount-ro until after workspace --bind.
        let wsl_root = std::env::temp_dir().join(format!("sandbox-wsl-mnt-{}", std::process::id()));
        let wsl_drive = wsl_root.join("mnt").join("c");
        let wsl_cwd = wsl_drive.join("Users").join("dev").join("repo");
        std::fs::create_dir_all(&wsl_cwd).unwrap();
        let plan = SandboxPlan::new(SandboxPolicy::WorkspaceWrite, wsl_cwd.clone());
        let prepared = plan.prepare().expect("prepare plan");
        let drive_str = wsl_drive.to_string_lossy().into_owned();
        let cwd_str = prepared.cwd().to_string_lossy().into_owned();
        let wsl_args = backend::bwrap::linux_wrapper_args_with_wsl_drives(
            &plan,
            &prepared,
            std::slice::from_ref(&drive_str),
        );
        let tmpfs_c = wsl_args
            .windows(2)
            .position(|w| w == ["--tmpfs", drive_str.as_str()])
            .expect("tmpfs drive");
        let bind_cwd = wsl_args
            .windows(2)
            .position(|w| w == ["--bind", cwd_str.as_str()])
            .expect("bind cwd");
        let remount_c = wsl_args
            .windows(2)
            .position(|w| w == ["--remount-ro", drive_str.as_str()])
            .expect("remount-ro drive");
        assert!(tmpfs_c < bind_cwd, "tmpfs must precede cwd bind: {wsl_args:?}");
        assert!(
            bind_cwd < remount_c,
            "cwd bind must precede --remount-ro drive to avoid EROFS: {wsl_args:?}"
        );
        let _ = std::fs::remove_dir_all(&wsl_root);
    }

    #[cfg(windows)]
    #[test]
    fn windows_env_block_strips_inherited_proxy_when_requested() {
        static TEST_PROXY_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _guard = TEST_PROXY_ENV_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let prev_http = std::env::var_os("HTTP_PROXY");
        let prev_https = std::env::var_os("HTTPS_PROXY");
        // SAFETY: Guarded by TEST_PROXY_ENV_LOCK.
        unsafe {
            std::env::set_var("HTTP_PROXY", "http://host-proxy.invalid:3128");
            std::env::set_var("HTTPS_PROXY", "http://host-proxy.invalid:3129");
        }
        let stripped = backend::windows::build_unicode_env_block(&[], &[], true).unwrap();
        let kept = backend::windows::build_unicode_env_block(&[], &[], false).unwrap();
        // SAFETY: Guarded by TEST_PROXY_ENV_LOCK.
        unsafe {
            match prev_http {
                Some(v) => std::env::set_var("HTTP_PROXY", v),
                None => std::env::remove_var("HTTP_PROXY"),
            }
            match prev_https {
                Some(v) => std::env::set_var("HTTPS_PROXY", v),
                None => std::env::remove_var("HTTPS_PROXY"),
            }
        }
        let stripped_s = String::from_utf16_lossy(&stripped);
        let kept_s = String::from_utf16_lossy(&kept);
        assert!(
            !stripped_s.contains("host-proxy.invalid"),
            "inherited proxy env must be stripped when strip_inherited_proxy=true: {stripped_s:?}"
        );
        assert!(
            kept_s.contains("host-proxy.invalid"),
            "inherited proxy env must be preserved when strip_inherited_proxy=false: {kept_s:?}"
        );
    }
}
