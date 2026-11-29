/// Hidden flag passed to `mehh` inside Linux `bwrap --unshare-net` namespaces
/// to bridge loopback TCP proxy connections onto the host UDS allowlist proxy.
pub const SANDBOX_BRIDGE_FLAG: &str = "--__mehh-sandbox-bridge";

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
    use std::sync::atomic::{AtomicBool, Ordering};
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
    let _ = listener.set_nonblocking(true);

    let stop = Arc::new(AtomicBool::new(false));
    let stop_accept = Arc::clone(&stop);
    let uds_owned = uds_path.to_path_buf();

    let accept_thread = std::thread::spawn(move || {
        while !stop_accept.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((tcp, _)) => {
                    let uds_target = uds_owned.clone();
                    std::thread::spawn(move || {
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

                        let t1 = std::thread::spawn(move || {
                            let _ = io::copy(&mut tcp_read, &mut unix_write);
                            let _ = unix_write.shutdown(std::net::Shutdown::Write);
                        });
                        let _ = io::copy(&mut unix_read, &mut tcp_write);
                        let _ = tcp_write.shutdown(std::net::Shutdown::Write);
                        let _ = t1.join();
                    });
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
    });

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

    stop.store(true, Ordering::Relaxed);
    let _ = accept_thread.join();
    exit_code
}
