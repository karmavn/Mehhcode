use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// Hidden flag passed to `mehh` inside Linux `bwrap --unshare-net` namespaces
/// to bridge loopback TCP proxy connections onto the host UDS allowlist proxy.
pub const SANDBOX_BRIDGE_FLAG: &str = "--__mehh-sandbox-bridge";

static REGISTERED_BRIDGE_EXE: OnceLock<PathBuf> = OnceLock::new();

/// Registers the CLI executable capable of handling [`SANDBOX_BRIDGE_FLAG`].
///
/// Only the CLI binary implements that entrypoint, so library embedders and test
/// binaries leave this unset instead of spawning themselves recursively.
pub fn register_sandbox_bridge_exe(path: PathBuf) {
    let _ = REGISTERED_BRIDGE_EXE.set(path);
}

pub(crate) fn validate_bridge_exe_path(path: &Path) -> Option<PathBuf> {
    if !path.is_absolute() || path.to_string_lossy().ends_with(" (deleted)") {
        return None;
    }
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if (meta.permissions().mode() & 0o111) == 0 {
            return None;
        }
    }
    let canon = path.canonicalize().ok()?;
    if canon.to_string_lossy().ends_with(" (deleted)") {
        return None;
    }
    Some(canon)
}

/// Returns the registered sandbox bridge binary when it is still present on disk.
pub fn resolved_bridge_exe() -> Option<PathBuf> {
    REGISTERED_BRIDGE_EXE
        .get()
        .and_then(|p| validate_bridge_exe_path(p))
}

#[cfg(unix)]
pub fn run_linux_uds_bridge<S: AsRef<std::ffi::OsStr>>(
    uds_path: &std::path::Path,
    command_and_args: &[S],
) -> i32 {
    use std::ffi::OsStr;
    use std::io;
    use std::net::TcpListener;
    use std::os::unix::net::UnixStream;
    use std::os::unix::process::ExitStatusExt;
    use std::process::Command;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Arc;

    let trimmed = if command_and_args
        .first()
        .is_some_and(|arg| arg.as_ref() == OsStr::new("--"))
    {
        &command_and_args[1..]
    } else {
        command_and_args
    };
    let Some((program, args)) = trimmed.split_first() else {
        eprintln!("sandbox bridge: missing child program");
        return 2;
    };

    let listener = match TcpListener::bind("127.0.0.1:0") {
        Ok(l) => l,
        Err(e) => {
            eprintln!("sandbox bridge: failed to bind loopback listener: {e}");
            return 1;
        }
    };
    let port = match listener.local_addr() {
        Ok(a) => a.port(),
        Err(e) => {
            eprintln!("sandbox bridge: failed to inspect loopback listener port: {e}");
            return 1;
        }
    };
    const MAX_BRIDGE_CONNS: usize = 128;

    let stop = Arc::new(AtomicBool::new(false));
    let stop_accept = Arc::clone(&stop);
    let uds_owned = uds_path.to_path_buf();
    let active_conns = Arc::new(AtomicUsize::new(0));
    struct ConnGuard(Arc<AtomicUsize>);
    impl Drop for ConnGuard {
        fn drop(&mut self) {
            self.0.fetch_sub(1, Ordering::AcqRel);
        }
    }

    let accept_thread = match std::thread::Builder::new()
        .name("mehh-sandbox-bridge".to_string())
        .spawn(move || {
            while !stop_accept.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((tcp, _)) => {
                        if stop_accept.load(Ordering::Acquire) {
                            drop(tcp);
                            break;
                        }
                        if active_conns
                            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                                (n < MAX_BRIDGE_CONNS).then_some(n + 1)
                            })
                            .is_err()
                        {
                            drop(tcp);
                            continue;
                        }
                        let guard = ConnGuard(Arc::clone(&active_conns));
                        let uds_target = uds_owned.clone();
                        if let Err(err) = std::thread::Builder::new()
                            .name("mehh-sandbox-conn".to_string())
                            .spawn(move || {
                                let _conn_guard = guard;
                                let _ = tcp.set_nonblocking(false);
                                let Ok(unix) = UnixStream::connect(&uds_target) else {
                                    return;
                                };
                                let Ok(mut tcp_read) = tcp.try_clone() else {
                                    return;
                                };
                                let mut tcp_write = tcp;
                                let Ok(mut unix_read) = unix.try_clone() else {
                                    return;
                                };
                                let mut unix_write = unix;

                                let t1 = std::thread::Builder::new()
                                    .name("mehh-sandbox-pipe".to_string())
                                    .spawn(move || {
                                        let _ = io::copy(&mut tcp_read, &mut unix_write);
                                        let _ = unix_write.shutdown(std::net::Shutdown::Write);
                                    });
                                match t1 {
                                    Ok(handle) => {
                                        let _ = io::copy(&mut unix_read, &mut tcp_write);
                                        // Shut down both directions so `t1` wakes even if child holds TCP open.
                                        let _ = tcp_write.shutdown(std::net::Shutdown::Both);
                                        let _ = handle.join();
                                    }
                                    Err(err) => {
                                        eprintln!("sandbox bridge: pipe thread spawn failed: {err}");
                                    }
                                }
                            })
                        {
                            eprintln!("sandbox bridge: conn thread spawn failed: {err}");
                        }
                    }
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(_) => {
                        if stop_accept.load(Ordering::Acquire) {
                            break;
                        }
                        std::thread::sleep(std::time::Duration::from_millis(50));
                        continue;
                    }
                }
            }
        }) {
        Ok(h) => h,
        Err(err) => {
            eprintln!("sandbox bridge: accept thread spawn failed: {err}");
            stop.store(true, Ordering::Release);
            return 1;
        }
    };

    let proxy_url = format!("http://127.0.0.1:{port}");
    let mut cmd = Command::new(program.as_ref());
    cmd.args(args.iter().map(AsRef::as_ref))
        .env("HTTP_PROXY", &proxy_url)
        .env("HTTPS_PROXY", &proxy_url)
        .env("ALL_PROXY", &proxy_url)
        .env("http_proxy", &proxy_url)
        .env("https_proxy", &proxy_url)
        .env("all_proxy", &proxy_url)
        .env_remove("NO_PROXY")
        .env_remove("no_proxy")
        .env("MEHH_SANDBOX_PROXY", "1");

    let exit_code = match cmd.status() {
        Ok(status) => status
            .code()
            .unwrap_or_else(|| status.signal().map_or(1, |s| 128 + s)),
        Err(e) => {
            eprintln!(
                "sandbox bridge: failed to spawn '{}': {e}",
                program.as_ref().to_string_lossy()
            );
            127
        }
    };

    stop.store(true, Ordering::Release);
    let _ = std::net::TcpStream::connect(("127.0.0.1", port));
    let _ = accept_thread.join();
    exit_code
}

#[cfg(all(test, unix))]
mod tests {
    use super::run_linux_uds_bridge;

    #[test]
    fn run_linux_uds_bridge_rejects_missing_program() {
        let sock = std::env::temp_dir().join("mehh-bridge-missing-prog.sock");
        assert_eq!(run_linux_uds_bridge(&sock, &[] as &[&str]), 2);
        assert_eq!(run_linux_uds_bridge(&sock, &["--"]), 2);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn run_linux_uds_bridge_forwards_loopback_tcp_to_uds() {
        use std::io::{BufRead, BufReader, Write};
        use std::os::unix::net::{UnixListener, UnixStream};
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;

        let dir = std::env::temp_dir().join(format!(
            "mehh-bridge-e2e-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let sock_path = dir.join("proxy.sock");
        let listener = UnixListener::bind(&sock_path).unwrap();
        let received = Arc::new(AtomicBool::new(false));
        let received_srv = Arc::clone(&received);
        let server = std::thread::spawn(move || {
            let Ok((stream, _)) = listener.accept() else {
                return;
            };
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            if reader.read_line(&mut line).is_ok() && line == "ping\n" {
                received_srv.store(true, Ordering::Release);
                let mut writer = stream;
                let _ = writer.write_all(b"pong\n");
                let _ = writer.flush();
            }
        });

        let script = concat!(
            "test \"$MEHH_SANDBOX_PROXY\" = \"1\" && ",
            "test -z \"${NO_PROXY+x}\" && ",
            "test -z \"${no_proxy+x}\" && ",
            "test \"$HTTP_PROXY\" = \"$HTTPS_PROXY\" && ",
            "test \"$HTTP_PROXY\" = \"$ALL_PROXY\" && ",
            "hp=\"${HTTP_PROXY#http://}\" && ",
            "exec 3<>/dev/tcp/\"${hp%:*}\"/\"${hp#*:}\" && ",
            "printf 'ping\\n' >&3 && ",
            "IFS= read -r resp <&3 && ",
            "test \"$resp\" = \"pong\""
        );
        let code = run_linux_uds_bridge(&sock_path, &["--", "bash", "-c", script]);
        if !received.load(Ordering::Acquire) {
            let _ = UnixStream::connect(&sock_path);
        }
        server.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);

        assert_eq!(code, 0, "bridge child exited non-zero");
        assert!(received.load(Ordering::Acquire), "UDS server did not receive ping");
    }
}
