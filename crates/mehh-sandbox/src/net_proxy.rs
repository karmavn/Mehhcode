use std::collections::VecDeque;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{watch, Semaphore};
use tokio::task::JoinHandle;

use crate::policy::{domain_matches_pattern, NetworkMode};
use crate::prepare::SandboxError;
use crate::violation::BlockedNetworkAttempt;

const MAX_HEADER_BYTES: usize = 16 * 1024;
const HEADER_READ_TIMEOUT: Duration = Duration::from_secs(10);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const QUEUE_WAIT_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_QUEUED_CONN_TASKS: usize = 256;
const MAX_BLOCKED_RECORDED: usize = 64;

/// Optional IP validation callback injected by higher layers (e.g., `mehh_ai::http_safety`).
pub type IpValidator = Arc<dyn Fn(IpAddr) -> bool + Send + Sync>;

/// Built-in fail-closed public-IP check matching standard anti-SSRF policies.
pub fn default_public_ip_allowed(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_public_ipv4(v4),
        IpAddr::V6(v6) => {
            if let Some(mapped) = v6.to_ipv4_mapped() {
                return is_public_ipv4(mapped);
            }
            is_public_ipv6(v6)
        }
    }
}

fn is_public_ipv4(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    let is_cgnat = o[0] == 100 && (o[1] & 0xC0) == 64;
    let is_this_net = o[0] == 0;
    let is_benchmark = o[0] == 198 && (o[1] == 18 || o[1] == 19);
    let is_reserved = o[0] >= 240;
    !(ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_broadcast()
        || ip.is_multicast()
        || ip.is_unspecified()
        || ip.is_documentation()
        || is_cgnat
        || is_this_net
        || is_benchmark
        || is_reserved)
}

fn is_public_ipv6(ip: Ipv6Addr) -> bool {
    let seg = ip.segments();
    let is_ula = (seg[0] & 0xfe00) == 0xfc00;
    let is_unicast_link_local = (seg[0] & 0xffc0) == 0xfe80;
    let is_doc = seg[0] == 0x2001 && seg[1] == 0x0db8;
    !(ip.is_loopback()
        || ip.is_unspecified()
        || ip.is_multicast()
        || is_ula
        || is_unicast_link_local
        || is_doc)
}

#[derive(Clone)]
pub struct ProxyPolicy {
    pub mode: NetworkMode,
    pub allowed_domains: Vec<String>,
    pub allow_private_ips: bool,
    pub ip_validator: Option<IpValidator>,
    pub max_concurrent_conns: usize,
}

impl Default for ProxyPolicy {
    fn default() -> Self {
        Self {
            mode: NetworkMode::Off,
            allowed_domains: Vec::new(),
            allow_private_ips: false,
            ip_validator: None,
            max_concurrent_conns: 64,
        }
    }
}

/// Host-side HTTP/HTTPS CONNECT allowlist & anti-SSRF proxy for sandboxed processes.
pub struct SandboxNetworkProxy {
    bind_addr: Option<SocketAddr>,
    uds_path: Option<PathBuf>,
    blocked: Arc<Mutex<VecDeque<BlockedNetworkAttempt>>>,
    shutdown_tx: watch::Sender<bool>,
    accept_task: Option<JoinHandle<()>>,
}

fn spawn_accepted_conn<S>(
    mut stream: S,
    sem: &Arc<Semaphore>,
    task_cap: &Arc<Semaphore>,
    policy: &Arc<ProxyPolicy>,
    blocked: &Arc<Mutex<VecDeque<BlockedNetworkAttempt>>>,
) where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let Ok(cap_permit) = Arc::clone(task_cap).try_acquire_owned() else {
        tokio::spawn(async move {
            write_http_error(
                &mut stream,
                "503 Service Unavailable",
                None,
                "Sandbox proxy overloaded",
            )
            .await;
        });
        return;
    };
    let sem = Arc::clone(sem);
    let p = Arc::clone(policy);
    let b = Arc::clone(blocked);
    tokio::spawn(async move {
        let _cap_permit = cap_permit;
        let Ok(Ok(permit)) = tokio::time::timeout(QUEUE_WAIT_TIMEOUT, sem.acquire_owned()).await
        else {
            write_http_error(
                &mut stream,
                "503 Service Unavailable",
                None,
                "Sandbox proxy busy waiting for connection slot",
            )
            .await;
            return;
        };
        let _permit = permit;
        let _ = handle_proxy_conn(stream, &p, &b).await;
    });
}

impl SandboxNetworkProxy {
    /// Starts an HTTP/HTTPS proxy on an ephemeral host loopback TCP port (`127.0.0.1:0`).
    pub async fn start_tcp(policy: ProxyPolicy) -> Result<Self, SandboxError> {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(|e| SandboxError::proxy_failed(format!("failed to bind sandbox proxy: {e}")))?;
        let addr = listener.local_addr().map_err(|e| {
            SandboxError::proxy_failed(format!("failed to read sandbox proxy addr: {e}"))
        })?;
        let blocked = Arc::new(Mutex::new(VecDeque::new()));
        let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
        let max_conns = policy.max_concurrent_conns.max(1);
        let sem = Arc::new(Semaphore::new(max_conns));
        let task_cap = Arc::new(Semaphore::new(MAX_QUEUED_CONN_TASKS.max(max_conns)));
        let policy = Arc::new(policy);
        let blocked_clone = Arc::clone(&blocked);

        let task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = shutdown_rx.changed() => {
                        if *shutdown_rx.borrow() {
                            break;
                        }
                    }
                    accept_res = listener.accept() => {
                        let Ok((stream, _peer)) = accept_res else {
                            break;
                        };
                        spawn_accepted_conn(stream, &sem, &task_cap, &policy, &blocked_clone);
                    }
                }
            }
        });

        Ok(Self {
            bind_addr: Some(addr),
            uds_path: None,
            blocked,
            shutdown_tx,
            accept_task: Some(task),
        })
    }

    /// Starts an HTTP/HTTPS proxy listening on a private Unix domain socket (`0o600`).
    #[cfg(unix)]
    pub async fn start_unix(policy: ProxyPolicy, socket_path: PathBuf) -> Result<Self, SandboxError> {
        use std::os::unix::fs::PermissionsExt;

        if let Some(parent) = socket_path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| {
                SandboxError::proxy_failed(format!("failed to create proxy socket dir: {e}"))
            })?;
        }
        let _ = std::fs::remove_file(&socket_path);
        let listener = tokio::net::UnixListener::bind(&socket_path).map_err(|e| {
            SandboxError::proxy_failed(format!("failed to bind sandbox UDS proxy: {e}"))
        })?;
        std::fs::set_permissions(&socket_path, std::fs::Permissions::from_mode(0o600)).map_err(
            |e| SandboxError::proxy_failed(format!("failed to secure proxy UDS permissions: {e}")),
        )?;

        let blocked = Arc::new(Mutex::new(VecDeque::new()));
        let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
        let max_conns = policy.max_concurrent_conns.max(1);
        let sem = Arc::new(Semaphore::new(max_conns));
        let task_cap = Arc::new(Semaphore::new(MAX_QUEUED_CONN_TASKS.max(max_conns)));
        let policy = Arc::new(policy);
        let blocked_clone = Arc::clone(&blocked);

        let task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = shutdown_rx.changed() => {
                        if *shutdown_rx.borrow() {
                            break;
                        }
                    }
                    accept_res = listener.accept() => {
                        let Ok((stream, _peer)) = accept_res else {
                            break;
                        };
                        spawn_accepted_conn(stream, &sem, &task_cap, &policy, &blocked_clone);
                    }
                }
            }
        });

        Ok(Self {
            bind_addr: None,
            uds_path: Some(socket_path),
            blocked,
            shutdown_tx,
            accept_task: Some(task),
        })
    }

    pub fn bind_addr(&self) -> Option<SocketAddr> {
        self.bind_addr
    }

    pub fn uds_path(&self) -> Option<&Path> {
        self.uds_path.as_deref()
    }

    pub fn proxy_url(&self) -> Option<String> {
        self.bind_addr.map(|addr| format!("http://{addr}"))
    }

    /// Standard proxy environment variables for child processes talking to this TCP proxy.
    pub fn proxy_env_vars(&self) -> Vec<(String, String)> {
        let Some(url) = self.proxy_url() else {
            return Vec::new();
        };
        vec![
            ("HTTP_PROXY".to_string(), url.clone()),
            ("HTTPS_PROXY".to_string(), url.clone()),
            ("ALL_PROXY".to_string(), url.clone()),
            ("http_proxy".to_string(), url.clone()),
            ("https_proxy".to_string(), url.clone()),
            ("all_proxy".to_string(), url),
            ("NO_PROXY".to_string(), String::new()),
            ("no_proxy".to_string(), String::new()),
            ("MEHH_SANDBOX_PROXY".to_string(), "1".to_string()),
        ]
    }

    pub fn blocked_attempts(&self) -> Vec<BlockedNetworkAttempt> {
        self.blocked
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .cloned()
            .collect()
    }

    pub fn take_blocked_attempts(&self) -> Vec<BlockedNetworkAttempt> {
        self.blocked
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain(..)
            .collect()
    }

    pub fn shutdown(mut self) {
        self.stop_inner();
    }

    fn stop_inner(&mut self) {
        let _ = self.shutdown_tx.send(true);
        if let Some(handle) = self.accept_task.take() {
            handle.abort();
        }
        if let Some(ref uds) = self.uds_path {
            let _ = std::fs::remove_file(uds);
        }
    }
}

impl Drop for SandboxNetworkProxy {
    fn drop(&mut self) {
        self.stop_inner();
    }
}

fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

fn record_blocked(
    store: &Mutex<VecDeque<BlockedNetworkAttempt>>,
    host: String,
    port: u16,
    reason: String,
) {
    let mut guard = store.lock().unwrap_or_else(|e| e.into_inner());
    if guard.len() >= MAX_BLOCKED_RECORDED {
        guard.pop_front();
    }
    guard.push_back(BlockedNetworkAttempt {
        host,
        port,
        reason,
        timestamp_ms: now_epoch_ms(),
    });
}

async fn write_http_error<S: AsyncWrite + Unpin>(
    stream: &mut S,
    status_line: &str,
    blocked_reason: Option<&str>,
    body: &str,
) {
    let header = if let Some(reason) = blocked_reason {
        let clean_reason = reason.replace(['\r', '\n'], " ");
        format!(
            "HTTP/1.1 {status_line}\r\nX-Mehh-Sandbox-Blocked: {clean_reason}\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        )
    } else {
        format!(
            "HTTP/1.1 {status_line}\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        )
    };
    let _ = stream.write_all(header.as_bytes()).await;
    let _ = stream.write_all(body.as_bytes()).await;
    let _ = stream.flush().await;
}

enum ParsedRequest {
    Connect {
        host: String,
        port: u16,
    },
    PlainHttp {
        host: String,
        port: u16,
        rewritten_head: Vec<u8>,
    },
}

fn parse_host_port(authority: &str, default_port: Option<u16>) -> Option<(String, u16)> {
    let auth = authority.trim();
    if auth.is_empty() || auth.contains('@') {
        return None;
    }
    if let Some(after_open) = auth.strip_prefix('[') {
        let close = after_open.find(']')?;
        let host = &after_open[..close];
        let rest = &after_open[close + 1..];
        let port = if rest.is_empty() {
            default_port?
        } else {
            rest.strip_prefix(':')?.parse::<u16>().ok()?
        };
        if host.is_empty()
            || port == 0
            || !host
                .bytes()
                .all(|b| b.is_ascii_hexdigit() || b == b':' || b == b'.')
        {
            return None;
        }
        return Some((host.to_string(), port));
    }

    let valid_host = |h: &str| -> bool {
        !h.is_empty()
            && !h.starts_with('.')
            && h.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-' || b == b'_')
    };

    match auth.rsplit_once(':') {
        Some((h, p_str)) if valid_host(h) => {
            let port = p_str.parse::<u16>().ok()?;
            if port == 0 {
                None
            } else {
                Some((h.to_string(), port))
            }
        }
        Some(_) => None,
        None => {
            if !valid_host(auth) {
                return None;
            }
            let port = default_port?;
            if port == 0 {
                None
            } else {
                Some((auth.to_string(), port))
            }
        }
    }
}

fn parse_proxy_request(header_lines: &[String]) -> Result<ParsedRequest, &'static str> {
    let first = header_lines.first().ok_or("Empty proxy request")?;
    let mut parts = first.split_whitespace();
    let method = parts.next().ok_or("Missing HTTP method")?;
    let target = parts.next().ok_or("Missing request target")?;
    let version = parts.next().unwrap_or("HTTP/1.1");
    if parts.next().is_some() {
        return Err("Malformed request line");
    }

    if method.eq_ignore_ascii_case("CONNECT") {
        let (host, port) =
            parse_host_port(target, None).ok_or("Malformed CONNECT host:port target")?;
        return Ok(ParsedRequest::Connect { host, port });
    }

    let mut header_host: Option<&str> = None;
    for line in &header_lines[1..] {
        if let Some((name, val)) = line.split_once(':') {
            if name.trim().eq_ignore_ascii_case("host") {
                header_host = Some(val.trim());
                break;
            }
        }
    }

    // Absolute-form plain HTTP proxy URL: `http://host[:port][/?#...]`
    let (host, port, origin_target) = if target.len() >= 7
        && target.as_bytes()[..7].eq_ignore_ascii_case(b"http://")
    {
        let after_scheme = &target[7..];
        let (auth, path) = match after_scheme.find(['/', '?', '#']) {
            Some(idx) => {
                let tail = &after_scheme[idx..];
                let normalized_tail = if tail.starts_with('?') || tail.starts_with('#') {
                    format!("/{tail}")
                } else {
                    tail.to_string()
                };
                (&after_scheme[..idx], normalized_tail)
            }
            None => (after_scheme, "/".to_string()),
        };
        let (host, port) = parse_host_port(auth, Some(80)).ok_or("Malformed URL host")?;
        if let Some(hdr) = header_host {
            let (hdr_host, hdr_port) =
                parse_host_port(hdr, Some(port)).ok_or("Malformed Host header")?;
            if !hdr_host.eq_ignore_ascii_case(&host) || hdr_port != port {
                return Err("Conflicting Host header");
            }
        }
        (host, port, path)
    } else {
        let host_hdr = header_host.ok_or("Missing Host header")?;
        let (host, port) = parse_host_port(host_hdr, Some(80)).ok_or("Malformed Host header")?;
        (host, port, target.to_string())
    };

    let host_header_val = if host.contains(':') {
        format!("[{host}]:{port}")
    } else if port == 80 {
        host.clone()
    } else {
        format!("{host}:{port}")
    };

    let mut head = format!("{method} {origin_target} {version}\r\nHost: {host_header_val}\r\n");
    for line in &header_lines[1..] {
        if let Some((name, _)) = line.split_once(':') {
            let trimmed_name = name.trim();
            if trimmed_name.eq_ignore_ascii_case("proxy-connection")
                || trimmed_name.eq_ignore_ascii_case("proxy-authorization")
                || trimmed_name.eq_ignore_ascii_case("connection")
                || trimmed_name.eq_ignore_ascii_case("keep-alive")
                || trimmed_name.eq_ignore_ascii_case("host")
            {
                continue;
            }
        }
        head.push_str(line);
        head.push_str("\r\n");
    }
    head.push_str("Connection: close\r\n\r\n");

    Ok(ParsedRequest::PlainHttp {
        host,
        port,
        rewritten_head: head.into_bytes(),
    })
}

async fn resolve_and_validate_target(
    host: &str,
    port: u16,
    policy: &ProxyPolicy,
) -> Result<Vec<SocketAddr>, String> {
    match policy.mode {
        NetworkMode::Off => {
            return Err("network disabled by sandbox policy".to_string());
        }
        NetworkMode::Allowlist => {
            if host.parse::<IpAddr>().is_ok() {
                return Err("direct IP connections are blocked; use a domain allowlist".to_string());
            }
            if !policy
                .allowed_domains
                .iter()
                .any(|pat| domain_matches_pattern(host, pat))
            {
                return Err("domain not in sandbox allowlist".to_string());
            }
        }
        NetworkMode::Full => {}
    }

    let addrs = tokio::net::lookup_host((host, port))
        .await
        .map_err(|e| format!("DNS resolution failed for '{host}': {e}"))?;

    let mut saw_any = false;
    let mut allowed_addrs = Vec::new();
    for addr in addrs {
        saw_any = true;
        if policy.allow_private_ips {
            allowed_addrs.push(addr);
            continue;
        }
        let allowed = match policy.ip_validator {
            Some(ref f) => f(addr.ip()),
            None => default_public_ip_allowed(addr.ip()),
        };
        if allowed {
            allowed_addrs.push(addr);
        }
    }

    if !allowed_addrs.is_empty() {
        Ok(allowed_addrs)
    } else if saw_any {
        Err("resolved IP blocked by anti-SSRF policy".to_string())
    } else {
        Err(format!("no addresses resolved for '{host}'"))
    }
}

async fn connect_first_validated(addrs: &[SocketAddr]) -> Result<TcpStream, String> {
    let mut last_err = None;
    for &addr in addrs {
        match tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect(addr)).await {
            Ok(Ok(stream)) => return Ok(stream),
            Ok(Err(e)) => last_err = Some(format!("Upstream connect failed: {e}")),
            Err(_) => last_err = Some("Upstream connect timed out".to_string()),
        }
    }
    Err(last_err.unwrap_or_else(|| "Upstream connect failed".to_string()))
}

async fn read_header_lines<R: AsyncRead + Unpin>(
    reader: &mut BufReader<R>,
) -> Result<Vec<String>, &'static str> {
    let mut lines = Vec::new();
    let mut total_bytes = 0usize;
    loop {
        let mut line = String::new();
        let n = tokio::time::timeout(HEADER_READ_TIMEOUT, reader.read_line(&mut line))
            .await
            .map_err(|_| "Proxy header timeout")?
            .map_err(|_| "Proxy read error")?;
        if n == 0 {
            return Err("Client closed connection before headers completed");
        }
        total_bytes += n;
        if total_bytes > MAX_HEADER_BYTES {
            return Err("Proxy request headers too large");
        }
        let trimmed = line.trim_end_matches(&['\r', '\n'][..]);
        if trimmed.is_empty() {
            break;
        }
        lines.push(trimmed.to_string());
    }
    Ok(lines)
}

async fn handle_proxy_conn<S>(
    stream: S,
    policy: &ProxyPolicy,
    blocked: &Mutex<VecDeque<BlockedNetworkAttempt>>,
) -> Result<(), ()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut reader = BufReader::new(stream);
    let lines = match read_header_lines(&mut reader).await {
        Ok(l) => l,
        Err(msg) => {
            write_http_error(reader.get_mut(), "400 Bad Request", None, msg).await;
            return Err(());
        }
    };

    let parsed = match parse_proxy_request(&lines) {
        Ok(p) => p,
        Err(msg) => {
            write_http_error(reader.get_mut(), "400 Bad Request", None, msg).await;
            return Err(());
        }
    };

    let (host, port, rewritten_head) = match parsed {
        ParsedRequest::Connect { host, port } => (host, port, None),
        ParsedRequest::PlainHttp {
            host,
            port,
            rewritten_head,
        } => (host, port, Some(rewritten_head)),
    };

    let target_addrs = match resolve_and_validate_target(&host, port, policy).await {
        Ok(addrs) => addrs,
        Err(reason) => {
            record_blocked(blocked, host, port, reason.clone());
            let body = format!("Blocked by Mehhcode sandbox: {reason}");
            write_http_error(reader.get_mut(), "403 Forbidden", Some(&reason), &body).await;
            return Err(());
        }
    };

    let mut upstream = match connect_first_validated(&target_addrs).await {
        Ok(s) => s,
        Err(msg) => {
            write_http_error(reader.get_mut(), "502 Bad Gateway", None, &msg).await;
            return Err(());
        }
    };

    let buffered_tail = reader.buffer().to_vec();
    let mut client = reader.into_inner();

    if let Some(head) = rewritten_head {
        if upstream.write_all(&head).await.is_err() {
            return Err(());
        }
        if !buffered_tail.is_empty() && upstream.write_all(&buffered_tail).await.is_err() {
            return Err(());
        }
    } else {
        if client
            .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
            .await
            .is_err()
        {
            return Err(());
        }
        if client.flush().await.is_err() {
            return Err(());
        }
        if !buffered_tail.is_empty() && upstream.write_all(&buffered_tail).await.is_err() {
            return Err(());
        }
    }

    let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
    Ok(())
}
