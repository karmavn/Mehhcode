#[cfg(any(target_os = "linux", test))]
use std::path::Path;
#[cfg(target_os = "linux")]
use std::path::PathBuf;

#[cfg(any(target_os = "linux", test))]
use crate::backend::{cwd_access, CwdAccess};
#[cfg(any(target_os = "linux", test))]
use crate::policy::NetworkMode;
#[cfg(any(target_os = "linux", test))]
use crate::prepare::{PreparedSandbox, SandboxPlan};

#[cfg(any(target_os = "linux", test))]
pub(crate) const CONTAINER_PROXY_SOCKET_PATH: &str = "/run/mehh-sandbox/proxy.sock";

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
pub(crate) fn linux_wrapper(plan: &SandboxPlan, prepared: &PreparedSandbox) -> Option<(String, Vec<String>)> {
    let bwrap = find_in_path("bwrap")?;
    Some((
        bwrap.to_string_lossy().into_owned(),
        linux_wrapper_args(plan, prepared),
    ))
}

#[cfg(any(target_os = "linux", test))]
pub(crate) fn linux_wrapper_args(plan: &SandboxPlan, prepared: &PreparedSandbox) -> Vec<String> {
    let writable_cwd = cwd_access(plan.policy) == CwdAccess::Writable;
    let net_mode = plan.effective_network_mode();
    let cwd_is_tmp = prepared.cwd() == Path::new("/tmp");
    let extra_has_tmp = writable_cwd
        && prepared
            .extra_writable_roots()
            .iter()
            .any(|r| r == Path::new("/tmp"));
    let mut args = vec![
        "--new-session".to_string(),
        "--die-with-parent".to_string(),
        "--unshare-user".to_string(),
        "--unshare-pid".to_string(),
        "--unshare-ipc".to_string(),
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
    if (writable_cwd || net_mode == NetworkMode::Allowlist) && !cwd_is_tmp && !extra_has_tmp {
        args.push("--tmpfs".to_string());
        args.push("/tmp".to_string());
    }
    let cwd_is_run = prepared.cwd() == Path::new("/run");
    let extra_has_run = writable_cwd
        && prepared
            .extra_writable_roots()
            .iter()
            .any(|r| r == Path::new("/run"));
    if net_mode == NetworkMode::Allowlist
        && plan.proxy_uds_path.is_some()
        && plan.bridge_exe.is_some()
        && !cwd_is_run
        && !extra_has_run
    {
        // `/run` must be writable before creating `/run/mehh-sandbox` under `--ro-bind / /`.
        args.push("--tmpfs".to_string());
        args.push("/run".to_string());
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

    for path in prepared.protected_paths() {
        let rendered = path.to_string_lossy().into_owned();
        if path.exists() {
            args.push("--ro-bind".to_string());
            args.push(rendered.clone());
            args.push(rendered);
        }
    }
    for path in prepared.deny_read_paths() {
        let rendered = path.to_string_lossy().into_owned();
        if path.is_file() {
            args.push("--ro-bind".to_string());
            args.push("/dev/null".to_string());
            args.push(rendered);
        } else if path.is_dir() {
            args.push("--tmpfs".to_string());
            args.push(rendered);
        }
    }
    // WSL interop lets a Linux process escape by calling powershell.exe.
    for wsl_path in ["/run/WSL", "/mnt/wslg/distro"] {
        if Path::new(wsl_path).exists() {
            args.push("--tmpfs".to_string());
            args.push(wsl_path.to_string());
        }
    }
    if net_mode == NetworkMode::Allowlist {
        if let (Some(uds), Some(bridge)) = (&plan.proxy_uds_path, &plan.bridge_exe) {
            let uds_str = uds.to_string_lossy().into_owned();
            // Mount the proxy socket in an isolated tmpfs directory independent of `/tmp`,
            // so `cwd == /tmp` in ReadOnly or WorkspaceWrite never fails (`EROFS`) or touches host `/tmp`.
            args.push("--tmpfs".to_string());
            args.push("/run/mehh-sandbox".to_string());
            args.push("--bind".to_string());
            args.push(uds_str);
            args.push(CONTAINER_PROXY_SOCKET_PATH.to_string());

            let bridge_str = bridge.to_string_lossy().into_owned();
            if !bridge_str.starts_with("/usr/") && !bridge_str.starts_with("/bin/") {
                args.push("--ro-bind".to_string());
                args.push(bridge_str.clone());
                args.push(bridge_str.clone());
            }
            args.push("--".to_string());
            args.push(bridge_str);
            args.push(crate::bridge::SANDBOX_BRIDGE_FLAG.to_string());
            args.push(CONTAINER_PROXY_SOCKET_PATH.to_string());
            args.push("--".to_string());
            return args;
        }
    }
    args.push("--".to_string());
    args
}
