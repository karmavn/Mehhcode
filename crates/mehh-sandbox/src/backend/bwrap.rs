#[cfg(any(target_os = "linux", test))]
use std::path::{Path, PathBuf};

#[cfg(any(target_os = "linux", test))]
use crate::backend::{cwd_access, CwdAccess};
#[cfg(any(target_os = "linux", test))]
use crate::policy::NetworkMode;
#[cfg(any(target_os = "linux", test))]
use crate::prepare::{DenyReadSymlinkState, PreparedSandbox, SandboxPlan};

#[cfg(any(target_os = "linux", test))]
pub(crate) const CONTAINER_PROXY_SOCKET_PATH: &str = "/run/mehh-sandbox/proxy.sock";

#[cfg(any(target_os = "linux", test))]
const SMALL_TMPFS_SIZE_BYTES: &str = "1048576";

#[cfg(all(target_os = "linux", test))]
pub(crate) fn find_in_path(binary: &str) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let paths = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&paths) {
        let candidate = dir.join(binary);
        if let Ok(meta) = std::fs::metadata(&candidate) {
            if meta.is_file() && (meta.permissions().mode() & 0o111 != 0) {
                return Some(candidate);
            }
        }
    }
    None
}

#[cfg(target_os = "linux")]
pub(crate) fn find_usable_bwrap() -> Result<PathBuf, String> {
    use std::collections::HashMap;
    use std::os::unix::fs::PermissionsExt;
    use std::process::{Command, Stdio};
    use std::sync::{Mutex, OnceLock};

    static BWRAP_PROBE_CACHE: OnceLock<Mutex<HashMap<PathBuf, bool>>> = OnceLock::new();
    let Some(paths) = std::env::var_os("PATH") else {
        return Err("bwrap binary not found on PATH".to_string());
    };
    let mut found_any = false;
    let cache = BWRAP_PROBE_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    for dir in std::env::split_paths(&paths) {
        if dir.as_os_str().is_empty() || !dir.is_absolute() {
            continue;
        }
        let path = dir.join("bwrap");
        let Ok(meta) = std::fs::metadata(&path) else {
            continue;
        };
        if !meta.is_file() || (meta.permissions().mode() & 0o111 == 0) {
            continue;
        }
        found_any = true;
        if let Some(&usable) = cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&path)
        {
            if usable {
                return Ok(path);
            }
            continue;
        }
        let usable = Command::new(&path)
            .args([
                "--unshare-user",
                "--unshare-pid",
                "--unshare-net",
                "--proc",
                "/proc",
                "--dev",
                "/dev",
                "--size",
                SMALL_TMPFS_SIZE_BYTES,
                "--tmpfs",
                "/tmp",
                "--cap-drop",
                "ALL",
                "--ro-bind",
                "/",
                "/",
                "--",
                "true",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(path.clone(), usable);
        if usable {
            return Ok(path);
        }
    }
    if found_any {
        Err("bwrap found but unprivileged user namespaces or required flags are blocked by kernel/AppArmor"
            .to_string())
    } else {
        Err("bwrap binary not found on PATH".to_string())
    }
}

#[cfg(target_os = "linux")]
pub(crate) fn linux_wrapper_with_bwrap(
    bwrap: &Path,
    plan: &SandboxPlan,
    prepared: &PreparedSandbox,
) -> (String, Vec<String>) {
    (
        bwrap.to_string_lossy().into_owned(),
        linux_wrapper_args(plan, prepared),
    )
}

#[cfg(any(target_os = "linux", test))]
pub(crate) fn linux_wrapper_args(plan: &SandboxPlan, prepared: &PreparedSandbox) -> Vec<String> {
    let is_wsl = Path::new("/run/WSL").exists()
        || Path::new("/mnt/wslg/distro").exists()
        || Path::new("/proc/sys/fs/binfmt_misc/WSLInterop").exists();
    let mut wsl_drives = Vec::new();
    if is_wsl {
        for letter in b'a'..=b'z' {
            let mnt_path = format!("/mnt/{}", letter as char);
            if Path::new(&mnt_path).exists() {
                wsl_drives.push(mnt_path);
            }
        }
    }
    linux_wrapper_args_with_wsl_drives(plan, prepared, &wsl_drives)
}

#[cfg(any(target_os = "linux", test))]
pub(crate) fn linux_wrapper_args_with_wsl_drives(
    plan: &SandboxPlan,
    prepared: &PreparedSandbox,
    wsl_drives: &[String],
) -> Vec<String> {
    let writable_cwd = cwd_access(plan.policy) == CwdAccess::Writable;
    let net_mode = plan.effective_network_mode();
    let host_binds_tmp = prepared.cwd() == Path::new("/tmp")
        || (writable_cwd
            && prepared
                .extra_writable_roots()
                .iter()
                .any(|r| r == Path::new("/tmp")));
    let mut args = vec![
        "--new-session".to_string(),
        "--die-with-parent".to_string(),
        "--unshare-user".to_string(),
        "--unshare-pid".to_string(),
        "--unshare-ipc".to_string(),
        "--unshare-uts".to_string(),
        "--unshare-cgroup-try".to_string(),
    ];
    if net_mode != NetworkMode::Full {
        args.push("--unshare-net".to_string());
    }
    args.push("--cap-drop".to_string());
    args.push("ALL".to_string());
    args.push("--ro-bind".to_string());
    args.push("/".to_string());
    args.push("/".to_string());
    args.push("--dev".to_string());
    args.push("/dev".to_string());
    args.push("--proc".to_string());
    args.push("/proc".to_string());
    if !host_binds_tmp {
        if writable_cwd {
            args.push("--size".to_string());
            args.push("536870912".to_string());
        }
        args.push("--tmpfs".to_string());
        args.push("/tmp".to_string());
    }
    let host_binds_run = prepared.cwd() == Path::new("/run")
        || (writable_cwd
            && prepared
                .extra_writable_roots()
                .iter()
                .any(|r| r == Path::new("/run")));
    let mounted_run_tmpfs = net_mode == NetworkMode::Allowlist
        && plan.proxy_uds_path.is_some()
        && plan.bridge_exe.is_some()
        && !host_binds_run;
    if mounted_run_tmpfs {
        // `/run` must be writable before creating `/run/mehh-sandbox` under `--ro-bind / /`.
        args.push("--size".to_string());
        args.push(SMALL_TMPFS_SIZE_BYTES.to_string());
        args.push("--tmpfs".to_string());
        args.push("/run".to_string());
    }
    // Mount empty tmpfs over WSL Windows drive roots first; defer `--remount-ro` until
    // after child workspace/bridge binds so bwrap can create mountpoints under `/mnt/<drive>`.
    let mut masked_wsl_drives: Vec<String> = Vec::new();
    for mnt_path in wsl_drives {
        let p = Path::new(mnt_path);
        if prepared.cwd() != p
            && !(writable_cwd
                && prepared.extra_writable_roots().iter().any(|r| r == p))
        {
            args.push("--tmpfs".to_string());
            args.push(mnt_path.clone());
            masked_wsl_drives.push(mnt_path.clone());
        }
    }
    let cwd = prepared.cwd().to_string_lossy().into_owned();
    let cwd_bind = if writable_cwd {
        "--bind"
    } else {
        "--ro-bind"
    };
    args.push(cwd_bind.to_string());
    args.push(cwd.clone());
    args.push(cwd);
    if writable_cwd {
        for root in prepared.extra_writable_roots() {
            if root == prepared.cwd() {
                continue;
            }
            let rendered = root.to_string_lossy().into_owned();
            args.push("--bind".to_string());
            args.push(rendered.clone());
            args.push(rendered);
        }
    }

    let mut ro_bound_protected: Vec<String> = Vec::new();
    let mut push_ro_protected = |p: &Path| {
        let rendered = p.to_string_lossy().into_owned();
        if !ro_bound_protected.contains(&rendered) {
            args.push("--ro-bind".to_string());
            args.push(rendered.clone());
            args.push(rendered.clone());
            ro_bound_protected.push(rendered);
        }
    };
    for path in prepared.protected_paths() {
        if path.exists() {
            push_ro_protected(path);
        } else if writable_cwd {
            // Lock nearest existing ancestor strictly inside a writable root (never the root itself).
            let containing_root = std::iter::once(prepared.cwd())
                .chain(prepared.extra_writable_roots().iter().map(PathBuf::as_path))
                .find(|root| path.starts_with(root) && path != *root);
            if let Some(root) = containing_root {
                let mut anc = path.parent();
                while let Some(cur) = anc {
                    if cur == root || !cur.starts_with(root) {
                        break;
                    }
                    if cur.exists() {
                        push_ro_protected(cur);
                        break;
                    }
                    anc = cur.parent();
                }
            }
        }
    }
    let mut denied_dirs: Vec<PathBuf> = Vec::new();
    let mut deny_paths: Vec<&PathBuf> = prepared.deny_read_paths().iter().collect();
    deny_paths.sort_by_key(|p| p.components().count());
    for path in deny_paths {
        // Avoid mounting `/dev/null` or tmpfs inside a directory already masked
        // with a read-only tmpfs (prevents `EROFS` on nested `.env*` dirs).
        if denied_dirs.iter().any(|d| path.starts_with(d)) {
            continue;
        }
        let Ok(meta) = std::fs::symlink_metadata(path) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            // Residual path-based TOCTTOU window exists between this check and `bwrap` exec.
            let expected_matches = match prepared.deny_read_symlink_state(path) {
                Some(DenyReadSymlinkState::Live(expected_target)) => {
                    // Expected live symlink recorded during `prepare()` whose canonical
                    // target is unchanged and also present in `deny_read_paths`.
                    std::fs::canonicalize(path).ok().as_deref() == Some(expected_target.as_path())
                }
                Some(DenyReadSymlinkState::Dangling(expected_raw_target)) => {
                    // Pre-existing dangling symlink pointing outside writable roots:
                    // skip only while it remains dangling with the exact raw link target.
                    std::fs::canonicalize(path).is_err()
                        && std::fs::read_link(path).ok().as_deref()
                            == Some(expected_raw_target.as_path())
                }
                None => false,
            };
            if expected_matches {
                continue;
            }
            // Fail closed on symlink TOCTTOU (path was not a symlink at prepare
            // time, or its target changed/dangled/materialized): force `--ro-bind /dev/null`
            // so bwrap either refuses the symlink/dir destination or masks it
            // with `/dev/null` instead of silently skipping the deny entry.
            let rendered = path.to_string_lossy().into_owned();
            args.push("--ro-bind".to_string());
            args.push("/dev/null".to_string());
            args.push(rendered);
            continue;
        }
        let rendered = path.to_string_lossy().into_owned();
        if meta.is_file() {
            args.push("--ro-bind".to_string());
            args.push("/dev/null".to_string());
            args.push(rendered);
        } else if meta.is_dir() {
            args.push("--tmpfs".to_string());
            args.push(rendered.clone());
            args.push("--remount-ro".to_string());
            args.push(rendered);
            denied_dirs.push(path.clone());
        }
    }
    // WSL interop lets a Linux process escape by calling powershell.exe.
    for wsl_path in ["/run/WSL", "/mnt/wslg/distro"] {
        if Path::new(wsl_path).exists() {
            args.push("--tmpfs".to_string());
            args.push(wsl_path.to_string());
            args.push("--remount-ro".to_string());
            args.push(wsl_path.to_string());
        }
    }
    if net_mode == NetworkMode::Allowlist {
        if let (Some(uds), Some(bridge)) = (&plan.proxy_uds_path, &plan.bridge_exe) {
            let uds_str = uds.to_string_lossy().into_owned();
            let (proxy_dir, proxy_sock) = if host_binds_run && host_binds_tmp {
                ("/dev/mehh-sandbox", "/dev/mehh-sandbox/proxy.sock")
            } else if host_binds_run {
                ("/tmp/mehh-sandbox", "/tmp/mehh-sandbox/proxy.sock")
            } else {
                ("/run/mehh-sandbox", CONTAINER_PROXY_SOCKET_PATH)
            };
            // Mount the proxy socket in an isolated tmpfs directory independent of `/tmp`,
            // falling back to `/tmp/mehh-sandbox` or `/dev/mehh-sandbox` when host mounts collide.
            args.push("--size".to_string());
            args.push(SMALL_TMPFS_SIZE_BYTES.to_string());
            args.push("--tmpfs".to_string());
            args.push(proxy_dir.to_string());
            args.push("--bind".to_string());
            args.push(uds_str);
            args.push(proxy_sock.to_string());

            let bridge_str = bridge.to_string_lossy().into_owned();
            if !bridge_str.starts_with("/usr/") && !bridge_str.starts_with("/bin/") {
                args.push("--ro-bind".to_string());
                args.push(bridge_str.clone());
                args.push(bridge_str.clone());
            }
            args.push("--remount-ro".to_string());
            args.push(proxy_dir.to_string());
            if mounted_run_tmpfs {
                args.push("--remount-ro".to_string());
                args.push("/run".to_string());
            }
            if !writable_cwd && !host_binds_tmp {
                args.push("--remount-ro".to_string());
                args.push("/tmp".to_string());
            }
            for mnt_path in &masked_wsl_drives {
                args.push("--remount-ro".to_string());
                args.push(mnt_path.clone());
            }
            args.push("--".to_string());
            args.push(bridge_str);
            args.push(crate::bridge::SANDBOX_BRIDGE_FLAG.to_string());
            args.push(proxy_sock.to_string());
            args.push("--".to_string());
            return args;
        }
    }
    if !writable_cwd && !host_binds_tmp {
        args.push("--remount-ro".to_string());
        args.push("/tmp".to_string());
    }
    for mnt_path in &masked_wsl_drives {
        args.push("--remount-ro".to_string());
        args.push(mnt_path.clone());
    }
    args.push("--".to_string());
    args
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::policy::SandboxPolicy;

    struct TempDirGuard(PathBuf);

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn unique_test_dir(label: &str) -> TempDirGuard {
        let dir = std::env::temp_dir().join(format!(
            "mehh-bwrap-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        TempDirGuard(dir)
    }

    #[test]
    fn nested_env_dirs_mask_only_parent_with_tmpfs_and_remount_ro() {
        let dir = unique_test_dir("nested_env");
        let parent_env = dir.0.join(".env");
        let nested_env_dir = parent_env.join("sub").join(".env");
        let nested_env_file = parent_env.join(".env.local");
        std::fs::create_dir_all(&nested_env_dir).unwrap();
        std::fs::write(&nested_env_file, b"SECRET=1").unwrap();

        let plan = SandboxPlan::new(SandboxPolicy::WorkspaceWrite, dir.0.clone());
        let prepared = plan.prepare().unwrap();
        let args = linux_wrapper_args_with_wsl_drives(&plan, &prepared, &[]);

        let parent_s = prepared.cwd().join(".env").to_string_lossy().into_owned();
        let nested_dir_s = prepared
            .cwd()
            .join(".env")
            .join("sub")
            .join(".env")
            .to_string_lossy()
            .into_owned();
        let nested_file_s = prepared
            .cwd()
            .join(".env")
            .join(".env.local")
            .to_string_lossy()
            .into_owned();

        assert!(
            args.windows(4)
                .any(|w| w == ["--tmpfs", &parent_s, "--remount-ro", &parent_s]),
            "parent .env dir must be masked with --tmpfs + --remount-ro: {args:?}"
        );
        assert!(
            !args.iter().any(|a| a == &nested_dir_s),
            "nested .env dir must not be mounted separately under masked parent: {args:?}"
        );
        assert!(
            !args.iter().any(|a| a == &nested_file_s),
            "nested .env.local file must not be mounted separately under masked parent: {args:?}"
        );
    }

    #[test]
    fn symlink_entries_skip_expected_symlinks_and_fail_closed_on_tocttou_swap() {
        let dir = unique_test_dir("symlink_tocttou");
        let target = dir.0.join(".env.local");
        let link = dir.0.join(".env");
        let swap_target = dir.0.join("decoy.txt");
        let swapped_env = dir.0.join("swap.env");
        std::fs::write(&target, b"SECRET=1").unwrap();
        std::fs::write(&swap_target, b"DECOY=2").unwrap();
        std::fs::write(&swapped_env, b"ORIG=3").unwrap();

        #[cfg(unix)]
        let linked = std::os::unix::fs::symlink(&target, &link).is_ok();
        #[cfg(windows)]
        let linked = std::os::windows::fs::symlink_file(&target, &link).is_ok();
        if !linked {
            #[cfg(unix)]
            panic!("symlink creation must succeed on Unix");
            #[cfg(not(unix))]
            {
                eprintln!("SKIPPED (symlink_entries_skip_expected_symlinks_and_fail_closed_on_tocttou_swap): Windows symlink privilege unavailable");
                return;
            }
        }

        let plan = SandboxPlan::new(SandboxPolicy::ReadOnly, dir.0.clone());
        let prepared = plan.prepare().unwrap();
        let link_canon = prepared.cwd().join(".env");
        let target_canon = prepared.cwd().join(".env.local");
        let swapped_canon = prepared.cwd().join("swap.env");
        assert_eq!(
            prepared.deny_read_symlink_state(&link_canon),
            Some(&DenyReadSymlinkState::Live(target_canon.clone()))
        );
        assert_eq!(prepared.deny_read_symlink_state(&swapped_canon), None);

        // Simulate a TOCTTOU swap after `prepare()` completed.
        std::fs::remove_file(&swapped_env).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&swap_target, &swapped_env).unwrap();
        #[cfg(windows)]
        std::os::windows::fs::symlink_file(&swap_target, &swapped_env).unwrap();

        let args = linux_wrapper_args_with_wsl_drives(&plan, &prepared, &[]);
        let link_s = link_canon.to_string_lossy().into_owned();
        let target_s = target_canon.to_string_lossy().into_owned();
        let swapped_s = swapped_canon.to_string_lossy().into_owned();

        assert!(
            !args
                .windows(3)
                .any(|w| w == ["--ro-bind", "/dev/null", &link_s]),
            "expected symlink recorded in prepare() must be skipped: {args:?}"
        );
        assert!(
            args.windows(3)
                .any(|w| w == ["--ro-bind", "/dev/null", &target_s]),
            "canonical target of expected symlink must be masked: {args:?}"
        );
        assert!(
            args.windows(3)
                .any(|w| w == ["--ro-bind", "/dev/null", &swapped_s]),
            "TOCTTOU symlink swap must fail closed with --ro-bind /dev/null: {args:?}"
        );
    }

    #[test]
    fn retargeted_expected_symlink_fails_closed() {
        let dir = unique_test_dir("retargeted_symlink");
        let orig_target = dir.0.join(".env.local");
        let other_secret = dir.0.join("other_secret.txt");
        let link = dir.0.join(".env");
        std::fs::write(&orig_target, b"ORIG=1").unwrap();
        std::fs::write(&other_secret, b"OTHER=2").unwrap();

        #[cfg(unix)]
        let linked = std::os::unix::fs::symlink(&orig_target, &link).is_ok();
        #[cfg(windows)]
        let linked = std::os::windows::fs::symlink_file(&orig_target, &link).is_ok();
        if !linked {
            #[cfg(unix)]
            panic!("symlink creation must succeed on Unix");
            #[cfg(not(unix))]
            {
                eprintln!("SKIPPED (retargeted_expected_symlink_fails_closed): Windows symlink privilege unavailable");
                return;
            }
        }

        let plan = SandboxPlan::new(SandboxPolicy::ReadOnly, dir.0.clone());
        let prepared = plan.prepare().unwrap();
        let link_canon = prepared.cwd().join(".env");
        let orig_canon = prepared.cwd().join(".env.local");
        assert_eq!(
            prepared.deny_read_symlink_state(&link_canon),
            Some(&DenyReadSymlinkState::Live(orig_canon))
        );

        // Retarget the expected symlink to a different file after `prepare()`.
        std::fs::remove_file(&link).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&other_secret, &link).unwrap();
        #[cfg(windows)]
        std::os::windows::fs::symlink_file(&other_secret, &link).unwrap();

        let args = linux_wrapper_args_with_wsl_drives(&plan, &prepared, &[]);
        let link_s = link_canon.to_string_lossy().into_owned();
        assert!(
            args.windows(3)
                .any(|w| w == ["--ro-bind", "/dev/null", &link_s]),
            "retargeted expected symlink must fail closed with --ro-bind /dev/null: {args:?}"
        );
    }

    #[test]
    fn preexisting_dangling_symlink_outside_writable_roots_is_skipped() {
        let dir = unique_test_dir("dangling_skip");
        let outside_dir = unique_test_dir("dangling_skip_outside");
        let missing_outside = outside_dir.0.join("missing.env");
        let link = dir.0.join(".env");

        #[cfg(unix)]
        let linked = std::os::unix::fs::symlink(&missing_outside, &link).is_ok();
        #[cfg(windows)]
        let linked = std::os::windows::fs::symlink_file(&missing_outside, &link).is_ok();
        if !linked {
            #[cfg(unix)]
            panic!("symlink creation must succeed on Unix");
            #[cfg(not(unix))]
            {
                eprintln!("SKIPPED (preexisting_dangling_symlink_outside_writable_roots_is_skipped): Windows symlink privilege unavailable");
                return;
            }
        }

        let plan = SandboxPlan::new(SandboxPolicy::ReadOnly, dir.0.clone());
        let prepared = plan.prepare().unwrap();
        let link_canon = prepared.cwd().join(".env");
        assert_eq!(
            prepared.deny_read_symlink_state(&link_canon),
            Some(&DenyReadSymlinkState::Dangling(missing_outside))
        );

        let args = linux_wrapper_args_with_wsl_drives(&plan, &prepared, &[]);
        let link_s = link_canon.to_string_lossy().into_owned();
        assert!(
            !args
                .windows(3)
                .any(|w| w == ["--ro-bind", "/dev/null", &link_s]),
            "pre-existing dangling symlink pointing outside writable roots must be skipped: {args:?}"
        );
    }

    #[test]
    fn preexisting_dangling_symlink_retargeted_or_made_live_fails_closed() {
        let dir = unique_test_dir("dangling_mutated");
        let outside_dir = unique_test_dir("dangling_mutated_outside");
        let missing_outside = outside_dir.0.join("missing.env");
        let other_missing = outside_dir.0.join("other_missing.env");
        let link = dir.0.join(".env");

        #[cfg(unix)]
        let linked = std::os::unix::fs::symlink(&missing_outside, &link).is_ok();
        #[cfg(windows)]
        let linked = std::os::windows::fs::symlink_file(&missing_outside, &link).is_ok();
        if !linked {
            #[cfg(unix)]
            panic!("symlink creation must succeed on Unix");
            #[cfg(not(unix))]
            {
                eprintln!("SKIPPED (preexisting_dangling_symlink_retargeted_or_made_live_fails_closed): Windows symlink privilege unavailable");
                return;
            }
        }

        let plan = SandboxPlan::new(SandboxPolicy::ReadOnly, dir.0.clone());
        let prepared = plan.prepare().unwrap();
        let link_canon = prepared.cwd().join(".env");
        let link_s = link_canon.to_string_lossy().into_owned();

        // Retarget dangling symlink to a different nonexistent path.
        std::fs::remove_file(&link).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&other_missing, &link).unwrap();
        #[cfg(windows)]
        std::os::windows::fs::symlink_file(&other_missing, &link).unwrap();

        let args_retargeted = linux_wrapper_args_with_wsl_drives(&plan, &prepared, &[]);
        assert!(
            args_retargeted
                .windows(3)
                .any(|w| w == ["--ro-bind", "/dev/null", &link_s]),
            "retargeted dangling symlink must fail closed with --ro-bind /dev/null: {args_retargeted:?}"
        );

        // Restore original raw link target, then materialize it into a live file.
        std::fs::remove_file(&link).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&missing_outside, &link).unwrap();
        #[cfg(windows)]
        std::os::windows::fs::symlink_file(&missing_outside, &link).unwrap();
        std::fs::write(&missing_outside, b"LIVE=1").unwrap();

        let args_live = linux_wrapper_args_with_wsl_drives(&plan, &prepared, &[]);
        assert!(
            args_live
                .windows(3)
                .any(|w| w == ["--ro-bind", "/dev/null", &link_s]),
            "dangling symlink made live must fail closed with --ro-bind /dev/null: {args_live:?}"
        );
    }

    #[test]
    fn previously_live_symlink_turned_dangling_fails_closed() {
        let dir = unique_test_dir("live_turned_dangling");
        let target = dir.0.join(".env.local");
        let link = dir.0.join(".env");
        std::fs::write(&target, b"SECRET=1").unwrap();

        #[cfg(unix)]
        let linked = std::os::unix::fs::symlink(&target, &link).is_ok();
        #[cfg(windows)]
        let linked = std::os::windows::fs::symlink_file(&target, &link).is_ok();
        if !linked {
            #[cfg(unix)]
            panic!("symlink creation must succeed on Unix");
            #[cfg(not(unix))]
            {
                eprintln!("SKIPPED (previously_live_symlink_turned_dangling_fails_closed): Windows symlink privilege unavailable");
                return;
            }
        }

        let plan = SandboxPlan::new(SandboxPolicy::ReadOnly, dir.0.clone());
        let prepared = plan.prepare().unwrap();
        let link_canon = prepared.cwd().join(".env");
        let target_canon = prepared.cwd().join(".env.local");
        assert_eq!(
            prepared.deny_read_symlink_state(&link_canon),
            Some(&DenyReadSymlinkState::Live(target_canon))
        );

        // Delete the target after `prepare()` so the previously-live symlink now dangles.
        std::fs::remove_file(&target).unwrap();

        let args = linux_wrapper_args_with_wsl_drives(&plan, &prepared, &[]);
        let link_s = link_canon.to_string_lossy().into_owned();
        assert!(
            args.windows(3)
                .any(|w| w == ["--ro-bind", "/dev/null", &link_s]),
            "previously-live symlink turned dangling must fail closed with --ro-bind /dev/null: {args:?}"
        );
    }
}
