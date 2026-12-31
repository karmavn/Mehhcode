#[cfg(any(target_os = "linux", test))]
use std::path::{Path, PathBuf};

#[cfg(any(target_os = "linux", test))]
use crate::backend::{cwd_access, CwdAccess};
#[cfg(any(target_os = "linux", test))]
use crate::policy::NetworkMode;
#[cfg(any(target_os = "linux", test))]
use crate::prepare::{PreparedSandbox, SandboxPlan};

#[cfg(any(target_os = "linux", test))]
pub(crate) const CONTAINER_PROXY_SOCKET_PATH: &str = "/run/mehh-sandbox/proxy.sock";

#[cfg(any(target_os = "linux", test))]
const SMALL_TMPFS_SIZE_BYTES: &str = "1048576";

#[cfg(target_os = "linux")]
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
        if denied_dirs.iter().any(|d| path != d && path.starts_with(d)) {
            continue;
        }
        let Ok(meta) = std::fs::symlink_metadata(path) else {
            continue;
        };
        if meta.file_type().is_symlink() {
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
