use std::collections::VecDeque;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{watch, Semaphore};
use tokio::task::JoinHandle;

use crate::policy::{
    domain_matches_pattern, normalize_domain_pattern, NetworkMode, SandboxBackendPreference,
    SandboxConfig,
};
use crate::prepare::SandboxError;
use crate::violation::BlockedNetworkAttempt;

const MAX_HEADER_BYTES: usize = 16 * 1024;
const HEADER_READ_TIMEOUT: Duration = Duration::from_secs(10);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const TUNNEL_IDLE_TIMEOUT: Duration = Duration::from_secs(300);
const QUEUE_WAIT_TIMEOUT: Duration = Duration::from_secs(5);
const OVERLOAD_WRITE_TIMEOUT: Duration = Duration::from_secs(1);
const MAX_QUEUED_CONN_TASKS: usize = 256;
const MAX_OVERLOAD_RESPONSE_TASKS: usize = 32;
const MAX_HTTP_CHUNK_BYTES: u64 = 64 * 1024 * 1024;
const MAX_HTTP_TRAILER_LINES: usize = 64;
const MAX_HTTP_TRAILER_BYTES: usize = 16 * 1024;
const MAX_BLOCKED_RECORDED: usize = 64;
#[cfg(unix)]
const MAX_UNIX_SUN_PATH_BYTES: usize = 100;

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
    let is_ietf_protocol = o[0] == 192 && o[1] == 0 && o[2] == 0;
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
        || is_ietf_protocol
        || is_benchmark
        || is_reserved)
}

fn is_public_ipv6(ip: Ipv6Addr) -> bool {
    let seg = ip.segments();
    // Fail-closed: only Global Unicast `2000::/3` may be public.
    if (seg[0] & 0xe000) != 0x2000 {
        return false;
    }
    let is_teredo = seg[0] == 0x2001 && seg[1] == 0x0000;
    let is_benchmark = seg[0] == 0x2001 && seg[1] == 0x0002 && seg[2] == 0x0000;
    let is_orchid = seg[0] == 0x2001 && ((seg[1] & 0xfff0) == 0x0010 || (seg[1] & 0xfff0) == 0x0020);
    let is_doc = seg[0] == 0x2001 && seg[1] == 0x0db8;
    let is_6to4 = seg[0] == 0x2002;
    let is_rfc9637_doc = seg[0] == 0x3fff && (seg[1] & 0xf000) == 0x0000;
    let is_isatap = (seg[4] & 0xfcff) == 0 && seg[5] == 0x5efe;
    !(ip.is_loopback()
        || ip.is_unspecified()
        || ip.is_multicast()
        || is_teredo
        || is_benchmark
        || is_orchid
        || is_doc
        || is_6to4
        || is_rfc9637_doc
        || is_isatap)
}

#[derive(Clone)]
pub struct ProxyPolicy {
    pub mode: NetworkMode,
    pub allowed_domains: Vec<String>,
    pub denied_domains: Vec<String>,
    pub allowed_connect_ports: Vec<u16>,
    pub allow_private_ips: bool,
    pub ip_validator: Option<IpValidator>,
    pub max_concurrent_conns: usize,
}

impl Default for ProxyPolicy {
    fn default() -> Self {
        Self {
            mode: NetworkMode::Off,
            allowed_domains: Vec::new(),
            denied_domains: Vec::new(),
            allowed_connect_ports: vec![443],
            allow_private_ips: false,
            ip_validator: None,
            max_concurrent_conns: 64,
        }
    }
}

fn validate_and_normalize_domain_list(list: &[String], label: &str) -> Result<Vec<String>, SandboxError> {
    let mut out = Vec::with_capacity(list.len());
    for raw in list {
        let trimmed = raw.trim();
        let norm = if trimmed.eq_ignore_ascii_case("localhost") {
            "localhost".to_string()
        } else {
            normalize_domain_pattern(trimmed)
                .map_err(|e| SandboxError::proxy_failed(format!("invalid {label} entry: {e}")))?
        };
        if !out.contains(&norm) {
            out.push(norm);
        }
    }
    Ok(out)
}

fn validate_and_normalize_proxy_policy(policy: &mut ProxyPolicy) -> Result<(), SandboxError> {
    policy.allowed_domains =
        validate_and_normalize_domain_list(&policy.allowed_domains, "allowed_domains")?;
    policy.denied_domains =
        validate_and_normalize_domain_list(&policy.denied_domains, "denied_domains")?;
    Ok(())
}

#[derive(Debug, Default)]
struct BlockedLog {
    next_seq: u64,
    entries: VecDeque<(u64, BlockedNetworkAttempt)>,
}

/// Host-side HTTP/HTTPS CONNECT allowlist & anti-SSRF proxy for sandboxed processes.
pub struct SandboxNetworkProxy {
    bind_addr: Option<SocketAddr>,
    uds_path: Option<PathBuf>,
    owned_uds_dir: Option<PathBuf>,
    blocked: Arc<Mutex<BlockedLog>>,
    shutdown_tx: watch::Sender<bool>,
    accept_task: Option<JoinHandle<()>>,
}

async fn wait_for_shutdown(rx: &mut watch::Receiver<bool>) {
    if *rx.borrow_and_update() {
        return;
    }
    while rx.changed().await.is_ok() {
        if *rx.borrow() {
            return;
        }
    }
}

fn spawn_accepted_conn<S>(
    mut stream: S,
    sem: &Arc<Semaphore>,
    task_cap: &Arc<Semaphore>,
    overload_cap: &Arc<Semaphore>,
    policy: &Arc<ProxyPolicy>,
    blocked: &Arc<Mutex<BlockedLog>>,
    mut shutdown_rx: watch::Receiver<bool>,
) where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let Ok(cap_permit) = Arc::clone(task_cap).try_acquire_owned() else {
        if let Ok(ov_permit) = Arc::clone(overload_cap).try_acquire_owned() {
            tokio::spawn(async move {
                let _ov_permit = ov_permit;
                tokio::select! {
                    biased;
                    _ = wait_for_shutdown(&mut shutdown_rx) => {}
                    _ = tokio::time::timeout(
                        OVERLOAD_WRITE_TIMEOUT,
                        write_http_error(
                            &mut stream,
                            "503 Service Unavailable",
                            None,
                            "Sandbox proxy overloaded",
                        ),
                    ) => {}
                }
            });
        }
        return;
    };
    let sem = Arc::clone(sem);
    let p = Arc::clone(policy);
    let b = Arc::clone(blocked);
    tokio::spawn(async move {
        let _cap_permit = cap_permit;
        if *shutdown_rx.borrow() {
            return;
        }
        let permit = tokio::select! {
            biased;
            _ = wait_for_shutdown(&mut shutdown_rx) => return,
            res = tokio::time::timeout(QUEUE_WAIT_TIMEOUT, sem.acquire_owned()) => {
                match res {
                    Ok(Ok(permit)) => permit,
                    _ => {
                        let _ = tokio::time::timeout(
                            OVERLOAD_WRITE_TIMEOUT,
                            write_http_error(
                                &mut stream,
                                "503 Service Unavailable",
                                None,
                                "Sandbox proxy busy waiting for connection slot",
                            ),
                        )
                        .await;
                        return;
                    }
                }
            }
        };
        let _permit = permit;
        tokio::select! {
            biased;
            _ = wait_for_shutdown(&mut shutdown_rx) => {},
            _ = handle_proxy_conn(stream, &p, &b) => {},
        }
    });
}

/// Selected transport for an outbound allowlist proxy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AllowlistProxyTransport {
    LinuxUdsBridge,
    LoopbackTcp,
    FailClosedMissingBridge,
}

/// Selects the host proxy transport cleanly for OS isolation capabilities.
pub fn select_allowlist_proxy_transport_for_os(
    cfg: &SandboxConfig,
    is_linux: bool,
    has_bwrap: bool,
    has_bridge_exe: bool,
) -> AllowlistProxyTransport {
    if !is_linux || cfg.backend == SandboxBackendPreference::None || !has_bwrap {
        AllowlistProxyTransport::LoopbackTcp
    } else if has_bridge_exe {
        AllowlistProxyTransport::LinuxUdsBridge
    } else {
        AllowlistProxyTransport::FailClosedMissingBridge
    }
}

impl SandboxNetworkProxy {
    /// Starts the appropriate allowlist proxy for the current OS and sandbox backend.
    pub async fn start_for_sandbox(
        cfg: &SandboxConfig,
        policy: ProxyPolicy,
        unix_prefix: &str,
    ) -> Result<Self, SandboxError> {
        #[cfg(target_os = "linux")]
        {
            let has_bwrap = crate::backend::bwrap::find_usable_bwrap().is_ok();
            let has_bridge = crate::bridge::resolved_bridge_exe().is_some();
            match select_allowlist_proxy_transport_for_os(cfg, true, has_bwrap, has_bridge) {
                AllowlistProxyTransport::LinuxUdsBridge => {
                    Self::start_unix_private(policy, unix_prefix).await
                }
                AllowlistProxyTransport::LoopbackTcp => Self::start_tcp(policy).await,
                AllowlistProxyTransport::FailClosedMissingBridge => Err(SandboxError::proxy_failed(
                    "allowlist network under Linux bwrap requires a registered sandbox bridge binary",
                )),
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (cfg, unix_prefix);
            Self::start_tcp(policy).await
        }
    }

    /// Starts an HTTP/HTTPS proxy on an ephemeral host loopback TCP port (`127.0.0.1:0`).
    pub async fn start_tcp(mut policy: ProxyPolicy) -> Result<Self, SandboxError> {
        validate_and_normalize_proxy_policy(&mut policy)?;
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(|e| SandboxError::proxy_failed(format!("failed to bind sandbox proxy: {e}")))?;
        let addr = listener.local_addr().map_err(|e| {
            SandboxError::proxy_failed(format!("failed to read sandbox proxy addr: {e}"))
        })?;
        let blocked = Arc::new(Mutex::new(BlockedLog::default()));
        let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
        let max_conns = policy.max_concurrent_conns.max(1);
        let sem = Arc::new(Semaphore::new(max_conns));
        let task_cap = Arc::new(Semaphore::new(MAX_QUEUED_CONN_TASKS.max(max_conns)));
        let overload_cap = Arc::new(Semaphore::new(MAX_OVERLOAD_RESPONSE_TASKS));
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
                        match accept_res {
                            Ok((stream, _peer)) => {
                                spawn_accepted_conn(stream, &sem, &task_cap, &overload_cap, &policy, &blocked_clone, shutdown_rx.clone());
                            }
                            Err(_) => {
                                if wait_accept_backoff(&mut shutdown_rx).await {
                                    break;
                                }
                            }
                        }
                    }
                }
            }
        });

        Ok(Self {
            bind_addr: Some(addr),
            uds_path: None,
            owned_uds_dir: None,
            blocked,
            shutdown_tx,
            accept_task: Some(task),
        })
    }

    /// Starts an HTTP/HTTPS proxy listening inside an atomic private `0o700` directory.
    #[cfg(unix)]
    pub async fn start_unix_private(
        policy: ProxyPolicy,
        prefix: &str,
    ) -> Result<Self, SandboxError> {
        use std::collections::hash_map::RandomState;
        use std::hash::{BuildHasher, Hasher};
        use std::os::unix::fs::DirBuilderExt;
        use std::sync::atomic::{AtomicU64, Ordering};

        static SEQ: AtomicU64 = AtomicU64::new(1);
        let safe_prefix: String = prefix
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
            .take(16)
            .collect();
        let label = if safe_prefix.is_empty() {
            "mehh-sb".to_string()
        } else {
            safe_prefix
        };
        let pid = std::process::id();
        let temp_root = std::env::temp_dir();
        let guard_state = Arc::new(std::sync::Mutex::new((false, None::<PathBuf>)));
        struct DirGuard(Arc<std::sync::Mutex<(bool, Option<PathBuf>)>>);
        impl Drop for DirGuard {
            fn drop(&mut self) {
                let dir_to_remove = {
                    let mut guard = self.0.lock().unwrap_or_else(|e| e.into_inner());
                    guard.0 = true;
                    guard.1.take()
                };
                if let Some(dir) = dir_to_remove {
                    let _ = std::fs::remove_dir_all(&dir);
                }
            }
        }
        let dir_guard = DirGuard(guard_state.clone());
        let state_for_blocking = guard_state.clone();
        let dir = tokio::task::spawn_blocking(move || -> Result<(PathBuf, PathBuf), SandboxError> {
            let roots = if temp_root != Path::new("/tmp") {
                vec![temp_root, PathBuf::from("/tmp")]
            } else {
                vec![temp_root]
            };
            let mut chosen_root = None;
            for root in &roots {
                let sample = root.join(format!("{label}-{pid}-0-0000000000000000")).join("proxy.sock");
                if sample.as_os_str().len() <= MAX_UNIX_SUN_PATH_BYTES {
                    chosen_root = Some(root.clone());
                    break;
                }
            }
            let root = chosen_root.ok_or_else(|| {
                SandboxError::proxy_failed("proxy UDS path exceeds sun_path limit")
            })?;
            for _ in 0..16 {
                let seq = SEQ.fetch_add(1, Ordering::Relaxed);
                let nonce = RandomState::new().build_hasher().finish();
                let candidate = root.join(format!("{label}-{pid}-{seq}-{nonce:016x}"));
                let sock = candidate.join("proxy.sock");
                if sock.as_os_str().len() > MAX_UNIX_SUN_PATH_BYTES {
                    return Err(SandboxError::proxy_failed(
                        "proxy UDS path exceeds sun_path limit",
                    ));
                }
                match std::fs::DirBuilder::new().mode(0o700).create(&candidate) {
                    Ok(()) => {
                        let cancelled = {
                            let mut guard =
                                state_for_blocking.lock().unwrap_or_else(|e| e.into_inner());
                            if guard.0 {
                                true
                            } else {
                                guard.1 = Some(candidate.clone());
                                false
                            }
                        };
                        if cancelled {
                            let _ = std::fs::remove_dir_all(&candidate);
                            return Err(SandboxError::proxy_failed(
                                "proxy dir setup cancelled",
                            ));
                        }
                        return Ok((candidate, sock));
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                    Err(e) => {
                        return Err(SandboxError::proxy_failed(format!(
                            "failed to create private proxy socket dir: {e}"
                        )));
                    }
                }
            }
            Err(SandboxError::proxy_failed(
                "exhausted attempts creating private proxy socket dir",
            ))
        })
        .await
        .map_err(|e| SandboxError::proxy_failed(format!("proxy dir setup task failed: {e}")))??;
        let (dir, socket_path) = dir;
        match Self::start_unix_with_owned_dir(policy, socket_path, Some(dir)).await {
            Ok(proxy) => {
                let mut guard = dir_guard.0.lock().unwrap_or_else(|e| e.into_inner());
                guard.1 = None;
                Ok(proxy)
            }
            Err(err) => {
                let dir_to_remove = {
                    let mut guard = dir_guard.0.lock().unwrap_or_else(|e| e.into_inner());
                    guard.1.take()
                };
                if let Some(dir) = dir_to_remove {
                    let _ = tokio::task::spawn_blocking(move || {
                        let _ = std::fs::remove_dir_all(&dir);
                    })
                    .await;
                }
                Err(err)
            }
        }
    }

    /// Starts an HTTP/HTTPS proxy listening on a private Unix domain socket (`0o600`).
    #[cfg(unix)]
    pub async fn start_unix(policy: ProxyPolicy, socket_path: PathBuf) -> Result<Self, SandboxError> {
        Self::start_unix_with_owned_dir(policy, socket_path, None).await
    }

    #[cfg(unix)]
    async fn start_unix_with_owned_dir(
        mut policy: ProxyPolicy,
        socket_path: PathBuf,
        owned_uds_dir: Option<PathBuf>,
    ) -> Result<Self, SandboxError> {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};

        validate_and_normalize_proxy_policy(&mut policy)?;
        if socket_path.as_os_str().len() > MAX_UNIX_SUN_PATH_BYTES {
            return Err(SandboxError::proxy_failed(
                "proxy UDS path exceeds sun_path limit",
            ));
        }

        let socket_for_prep = socket_path.clone();
        let has_owned_dir = owned_uds_dir.is_some();
        tokio::task::spawn_blocking(move || -> Result<(), SandboxError> {
            if !has_owned_dir {
                if let Some(parent) = socket_for_prep.parent() {
                    if !parent.as_os_str().is_empty() {
                        std::fs::DirBuilder::new()
                            .recursive(true)
                            .mode(0o700)
                            .create(parent)
                            .map_err(|e| {
                                SandboxError::proxy_failed(format!(
                                    "failed to create proxy socket dir: {e}"
                                ))
                            })?;
                    }
                }
            }
            let _ = std::fs::remove_file(&socket_for_prep);
            Ok(())
        })
        .await
        .map_err(|e| SandboxError::proxy_failed(format!("proxy socket prep task failed: {e}")))??;

        let listener = tokio::net::UnixListener::bind(&socket_path).map_err(|e| {
            SandboxError::proxy_failed(format!("failed to bind sandbox UDS proxy: {e}"))
        })?;
        let sock_for_perm = socket_path.clone();
        tokio::task::spawn_blocking(move || {
            std::fs::set_permissions(&sock_for_perm, std::fs::Permissions::from_mode(0o600))
        })
        .await
        .map_err(|e| SandboxError::proxy_failed(format!("proxy socket perm task failed: {e}")))?
        .map_err(|e| {
            SandboxError::proxy_failed(format!("failed to secure proxy UDS permissions: {e}"))
        })?;

        let blocked = Arc::new(Mutex::new(BlockedLog::default()));
        let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
        let max_conns = policy.max_concurrent_conns.max(1);
        let sem = Arc::new(Semaphore::new(max_conns));
        let task_cap = Arc::new(Semaphore::new(MAX_QUEUED_CONN_TASKS.max(max_conns)));
        let overload_cap = Arc::new(Semaphore::new(MAX_OVERLOAD_RESPONSE_TASKS));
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
                        match accept_res {
                            Ok((stream, _peer)) => {
                                spawn_accepted_conn(stream, &sem, &task_cap, &overload_cap, &policy, &blocked_clone, shutdown_rx.clone());
                            }
                            Err(_) => {
                                if wait_accept_backoff(&mut shutdown_rx).await {
                                    break;
                                }
                            }
                        }
                    }
                }
            }
        });

        Ok(Self {
            bind_addr: None,
            uds_path: Some(socket_path),
            owned_uds_dir,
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
        // Emit lowercase before uppercase so Windows case-insensitive env blocks retain uppercase
        // `HTTP_PROXY`/`HTTPS_PROXY`/`ALL_PROXY`/`NO_PROXY` for MSYS2/POSIX tools while POSIX keeps both.
        vec![
            ("http_proxy".to_string(), url.clone()),
            ("https_proxy".to_string(), url.clone()),
            ("all_proxy".to_string(), url.clone()),
            ("no_proxy".to_string(), String::new()),
            ("HTTP_PROXY".to_string(), url.clone()),
            ("HTTPS_PROXY".to_string(), url.clone()),
            ("ALL_PROXY".to_string(), url),
            ("NO_PROXY".to_string(), String::new()),
            ("MEHH_SANDBOX_PROXY".to_string(), "1".to_string()),
        ]
    }

    pub fn is_alive(&self) -> bool {
        self.accept_task
            .as_ref()
            .is_some_and(|h| !h.is_finished())
            && !*self.shutdown_tx.borrow()
    }

    pub fn blocked_cursor(&self) -> u64 {
        self.blocked
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .next_seq
    }

    pub fn blocked_attempts_since(&self, cursor: u64) -> Vec<BlockedNetworkAttempt> {
        self.blocked
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entries
            .iter()
            .filter(|(seq, _)| *seq > cursor)
            .map(|(_, a)| a.clone())
            .collect()
    }

    pub fn blocked_attempts(&self) -> Vec<BlockedNetworkAttempt> {
        self.blocked
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entries
            .iter()
            .map(|(_, a)| a.clone())
            .collect()
    }

    pub fn take_blocked_attempts(&self) -> Vec<BlockedNetworkAttempt> {
        self.blocked
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entries
            .drain(..)
            .map(|(_, a)| a)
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
        if let Some(dir) = self.owned_uds_dir.take() {
            let _ = std::fs::remove_dir_all(dir);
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
    store: &Mutex<BlockedLog>,
    host: String,
    port: u16,
    reason: String,
) {
    let mut guard = store.lock().unwrap_or_else(|e| e.into_inner());
    guard.next_seq = guard.next_seq.saturating_add(1);
    let seq = guard.next_seq;
    if guard.entries.len() >= MAX_BLOCKED_RECORDED {
        guard.entries.pop_front();
    }
    guard.entries.push_back((
        seq,
        BlockedNetworkAttempt {
            host,
            port,
            reason,
            timestamp_ms: now_epoch_ms(),
        },
    ));
}

/// Canonical cache key covering transport, mode, domain lists, ports, private IP policy, and connection cap.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ProxyPolicyKey {
    pub transport: AllowlistProxyTransport,
    pub mode: NetworkMode,
    pub allowed_domains: Vec<String>,
    pub denied_domains: Vec<String>,
    pub allowed_connect_ports: Vec<u16>,
    pub allow_private_ips: bool,
    pub max_concurrent_conns: usize,
}

impl ProxyPolicyKey {
    pub fn from_config_and_policy(
        cfg: &SandboxConfig,
        policy: &ProxyPolicy,
    ) -> Result<Self, SandboxError> {
        let transport = {
            #[cfg(target_os = "linux")]
            {
                let has_bwrap = crate::backend::bwrap::find_usable_bwrap().is_ok();
                let has_bridge = crate::bridge::resolved_bridge_exe().is_some();
                select_allowlist_proxy_transport_for_os(cfg, true, has_bwrap, has_bridge)
            }
            #[cfg(not(target_os = "linux"))]
            {
                let _ = cfg;
                AllowlistProxyTransport::LoopbackTcp
            }
        };
        let mut allowed_domains =
            validate_and_normalize_domain_list(&policy.allowed_domains, "allowed_domains")?;
        allowed_domains.sort();
        allowed_domains.dedup();
        let mut denied_domains =
            validate_and_normalize_domain_list(&policy.denied_domains, "denied_domains")?;
        denied_domains.sort();
        denied_domains.dedup();
        let mut allowed_connect_ports = policy.allowed_connect_ports.clone();
        allowed_connect_ports.sort_unstable();
        allowed_connect_ports.dedup();
        Ok(Self {
            transport,
            mode: policy.mode,
            allowed_domains,
            denied_domains,
            allowed_connect_ports,
            allow_private_ips: policy.allow_private_ips,
            max_concurrent_conns: policy.max_concurrent_conns.max(1),
        })
    }
}

/// Session-scoped reusable proxy pool holding one warm allowlist proxy per matching policy.
/// Parallel callers receive ephemeral proxies; stale proxies are shut down outside locks.
#[derive(Default)]
pub struct ProxyPool {
    slot: Mutex<Option<(ProxyPolicyKey, SandboxNetworkProxy)>>,
}

impl std::fmt::Debug for ProxyPool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let parked = self
            .slot
            .lock()
            .map(|g| g.is_some())
            .unwrap_or(false);
        f.debug_struct("ProxyPool")
            .field("has_parked_proxy", &parked)
            .finish()
    }
}

impl ProxyPool {
    pub fn new() -> Self {
        Self::default()
    }

    pub async fn acquire(
        self: &Arc<Self>,
        cfg: &SandboxConfig,
        policy: ProxyPolicy,
        unix_prefix: &str,
    ) -> Result<PooledProxyLease, SandboxError> {
        let key = ProxyPolicyKey::from_config_and_policy(cfg, &policy)?;
        if policy.ip_validator.is_some() {
            let proxy = SandboxNetworkProxy::start_for_sandbox(cfg, policy, unix_prefix).await?;
            return Ok(PooledProxyLease::ephemeral(proxy));
        }
        let stale_proxy = {
            let mut slot = self.slot.lock().unwrap_or_else(|e| e.into_inner());
            match slot.take() {
                Some((existing_key, existing_proxy))
                    if existing_key == key && existing_proxy.is_alive() =>
                {
                    let cursor = existing_proxy.blocked_cursor();
                    return Ok(PooledProxyLease {
                        pool: Some(Arc::clone(self)),
                        key: Some(key),
                        proxy: Some(existing_proxy),
                        cursor,
                    });
                }
                Some((_, stale)) => Some(stale),
                None => None,
            }
        };
        if let Some(stale) = stale_proxy {
            stale.shutdown();
        }
        let proxy = SandboxNetworkProxy::start_for_sandbox(cfg, policy, unix_prefix).await?;
        let cursor = proxy.blocked_cursor();
        Ok(PooledProxyLease {
            pool: Some(Arc::clone(self)),
            key: Some(key),
            proxy: Some(proxy),
            cursor,
        })
    }

    pub fn shutdown(&self) {
        let parked = {
            self.slot
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take()
        };
        if let Some((_, proxy)) = parked {
            proxy.shutdown();
        }
    }
}

impl Drop for ProxyPool {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// RAII lease to a `SandboxNetworkProxy`, returning live proxies to the pool on drop and
/// reading only newly blocked network attempts since acquisition via `cursor`.
pub struct PooledProxyLease {
    pool: Option<Arc<ProxyPool>>,
    key: Option<ProxyPolicyKey>,
    proxy: Option<SandboxNetworkProxy>,
    cursor: u64,
}

impl PooledProxyLease {
    pub fn ephemeral(proxy: SandboxNetworkProxy) -> Self {
        let cursor = proxy.blocked_cursor();
        Self {
            pool: None,
            key: None,
            proxy: Some(proxy),
            cursor,
        }
    }

    pub fn proxy(&self) -> Option<&SandboxNetworkProxy> {
        self.proxy.as_ref()
    }

    pub fn blocked_attempts(&self) -> Vec<BlockedNetworkAttempt> {
        self.proxy
            .as_ref()
            .map(|p| p.blocked_attempts_since(self.cursor))
            .unwrap_or_default()
    }
}

impl Drop for PooledProxyLease {
    fn drop(&mut self) {
        let Some(proxy) = self.proxy.take() else {
            return;
        };
        let (Some(pool), Some(key)) = (self.pool.take(), self.key.take()) else {
            proxy.shutdown();
            return;
        };
        if !proxy.is_alive() {
            proxy.shutdown();
            return;
        }
        let returned_stale = {
            let mut slot = pool.slot.lock().unwrap_or_else(|e| e.into_inner());
            if slot.is_none() {
                *slot = Some((key, proxy));
                None
            } else {
                Some(proxy)
            }
        };
        if let Some(extra) = returned_stale {
            extra.shutdown();
        }
    }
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
    let _ = tokio::time::timeout(CONNECT_TIMEOUT, async {
        let _ = stream.write_all(header.as_bytes()).await;
        let _ = stream.write_all(body.as_bytes()).await;
        let _ = stream.flush().await;
    })
    .await;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RequestBodyFraming {
    None,
    ContentLength(u64),
    Chunked,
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
        body_framing: RequestBodyFraming,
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
                .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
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
    if !matches!(version, "HTTP/1.0" | "HTTP/1.1") {
        return Err("Unsupported HTTP version");
    }

    if method.eq_ignore_ascii_case("CONNECT") {
        let (host, port) =
            parse_host_port(target, None).ok_or("Malformed CONNECT host:port target")?;
        let mut seen_host = false;
        for line in &header_lines[1..] {
            let Some((name, val)) = line.split_once(':') else {
                return Err("Malformed HTTP header line");
            };
            let trimmed_name = name.trim();
            if trimmed_name.is_empty() || name.bytes().any(|b| b.is_ascii_whitespace()) {
                return Err("Malformed HTTP header name");
            }
            if trimmed_name.eq_ignore_ascii_case("host") {
                if seen_host {
                    return Err("Duplicate Host header");
                }
                seen_host = true;
                let (hdr_host, hdr_port) =
                    parse_host_port(val.trim(), Some(port)).ok_or("Malformed Host header")?;
                if !hdr_host.eq_ignore_ascii_case(&host) || hdr_port != port {
                    return Err("Conflicting Host header");
                }
            }
        }
        return Ok(ParsedRequest::Connect { host, port });
    }

    let mut header_host: Option<&str> = None;
    let mut connection_hop_headers: Vec<String> = Vec::new();
    let mut content_length: Option<u64> = None;
    let mut is_chunked = false;
    for line in &header_lines[1..] {
        let Some((name, val)) = line.split_once(':') else {
            return Err("Malformed HTTP header line");
        };
        let trimmed_name = name.trim();
        if trimmed_name.is_empty() || name.bytes().any(|b| b.is_ascii_whitespace()) {
            return Err("Malformed HTTP header name");
        }
        if trimmed_name.eq_ignore_ascii_case("upgrade") {
            return Err("Plain HTTP Upgrade requests are not permitted by sandbox proxy");
        }
        if trimmed_name.eq_ignore_ascii_case("host") {
            if header_host.is_some() {
                return Err("Duplicate Host header");
            }
            header_host = Some(val.trim());
        } else if trimmed_name.eq_ignore_ascii_case("content-length") {
            if content_length.is_some() {
                return Err("Duplicate Content-Length header");
            }
            let raw_len = val.trim();
            if raw_len.is_empty() || !raw_len.bytes().all(|b| b.is_ascii_digit()) {
                return Err("Invalid Content-Length header");
            }
            let parsed_len = raw_len
                .parse::<u64>()
                .map_err(|_| "Invalid Content-Length header")?;
            content_length = Some(parsed_len);
        } else if trimmed_name.eq_ignore_ascii_case("transfer-encoding") {
            if is_chunked || !val.trim().eq_ignore_ascii_case("chunked") {
                return Err("Unsupported Transfer-Encoding header");
            }
            is_chunked = true;
        } else if trimmed_name.eq_ignore_ascii_case("connection") {
            for token in val.split(',') {
                let tok = token.trim();
                if tok.eq_ignore_ascii_case("content-length")
                    || tok.eq_ignore_ascii_case("transfer-encoding")
                {
                    return Err("Invalid Connection header");
                }
                if !tok.is_empty() {
                    connection_hop_headers.push(tok.to_ascii_lowercase());
                }
            }
        }
    }
    if content_length.is_some() && is_chunked {
        return Err("Conflicting Content-Length and Transfer-Encoding headers");
    }
    let body_framing = if is_chunked {
        RequestBodyFraming::Chunked
    } else if let Some(len) = content_length {
        if len == 0 {
            RequestBodyFraming::None
        } else {
            RequestBodyFraming::ContentLength(len)
        }
    } else {
        RequestBodyFraming::None
    };

    // Absolute-form plain HTTP proxy URL: `http://host[:port][/?#...]`
    let (host, port, origin_target) = if target.len() >= 7
        && target.as_bytes()[..7].eq_ignore_ascii_case(b"http://")
    {
        let after_scheme = &target[7..];
        let (auth, path) = match after_scheme.find(['/', '?', '#']) {
            Some(idx) => {
                let tail = &after_scheme[idx..];
                let mut normalized_tail = if tail.starts_with('?') || tail.starts_with('#') {
                    format!("/{tail}")
                } else {
                    tail.to_string()
                };
                if let Some(hash) = normalized_tail.find('#') {
                    normalized_tail.truncate(hash);
                }
                if normalized_tail.is_empty() {
                    normalized_tail.push('/');
                }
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
        if target.contains("://")
            || (!target.starts_with('/') && !(target == "*" && method.eq_ignore_ascii_case("OPTIONS")))
        {
            return Err("Unsupported proxy request target; use CONNECT for HTTPS");
        }
        let host_hdr = header_host.ok_or("Missing Host header")?;
        let (host, port) = parse_host_port(host_hdr, Some(80)).ok_or("Malformed Host header")?;
        let mut clean_target = target.to_string();
        if let Some(hash) = clean_target.find('#') {
            clean_target.truncate(hash);
            if clean_target.is_empty() {
                clean_target.push('/');
            }
        }
        (host, port, clean_target)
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
                || trimmed_name.eq_ignore_ascii_case("upgrade")
                || trimmed_name.eq_ignore_ascii_case("te")
                || trimmed_name.eq_ignore_ascii_case("trailer")
                || trimmed_name.eq_ignore_ascii_case("trailers")
                || connection_hop_headers
                    .iter()
                    .any(|h| trimmed_name.eq_ignore_ascii_case(h))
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
        body_framing,
    })
}

async fn wait_accept_backoff(shutdown_rx: &mut watch::Receiver<bool>) -> bool {
    tokio::select! {
        _ = wait_for_shutdown(shutdown_rx) => true,
        _ = tokio::time::sleep(Duration::from_millis(50)) => *shutdown_rx.borrow(),
    }
}

enum ResolveTargetError {
    PolicyBlocked(String),
    DnsFailed { timed_out: bool, message: String },
}

fn validate_target_policy(
    host: &str,
    port: u16,
    is_connect: bool,
    policy: &ProxyPolicy,
) -> Result<(), ResolveTargetError> {
    match policy.mode {
        NetworkMode::Off => Err(ResolveTargetError::PolicyBlocked(
            "network disabled by sandbox policy".to_string(),
        )),
        NetworkMode::Allowlist => {
            if host.parse::<IpAddr>().is_ok() || crate::policy::is_numeric_or_hex_ip_like(host) {
                return Err(ResolveTargetError::PolicyBlocked(
                    "direct IP connections are blocked; use a domain allowlist".to_string(),
                ));
            }
            if policy
                .denied_domains
                .iter()
                .any(|pat| domain_matches_pattern(host, pat))
            {
                return Err(ResolveTargetError::PolicyBlocked(
                    "domain is denied by sandbox policy".to_string(),
                ));
            }
            if !policy
                .allowed_domains
                .iter()
                .any(|pat| domain_matches_pattern(host, pat))
            {
                return Err(ResolveTargetError::PolicyBlocked(
                    "domain not in sandbox allowlist".to_string(),
                ));
            }
            if !policy.allowed_connect_ports.is_empty() {
                let port_allowed = if is_connect {
                    policy.allowed_connect_ports.contains(&port)
                } else {
                    // Plain HTTP allows port 80 by default even when `allowed_connect_ports`
                    // defaults to `[443]`, plus any explicitly allowlisted port, while
                    // blocking arbitrary non-HTTP ports via `Host` or absolute URLs.
                    port == 80 || policy.allowed_connect_ports.contains(&port)
                };
                if !port_allowed {
                    let kind = if is_connect { "CONNECT" } else { "HTTP" };
                    return Err(ResolveTargetError::PolicyBlocked(format!(
                        "{kind} port {port} is blocked by sandbox policy"
                    )));
                }
            }
            Ok(())
        }
        NetworkMode::Full => {
            if policy
                .denied_domains
                .iter()
                .any(|pat| domain_matches_pattern(host, pat))
            {
                return Err(ResolveTargetError::PolicyBlocked(
                    "domain is denied by sandbox policy".to_string(),
                ));
            }
            Ok(())
        }
    }
}

async fn resolve_and_validate_target(
    host: &str,
    port: u16,
    is_connect: bool,
    policy: &ProxyPolicy,
) -> Result<Vec<SocketAddr>, ResolveTargetError> {
    validate_target_policy(host, port, is_connect, policy)?;

    let addrs = match tokio::time::timeout(CONNECT_TIMEOUT, tokio::net::lookup_host((host, port)))
        .await
    {
        Ok(Ok(addrs)) => addrs,
        Ok(Err(e)) => {
            return Err(ResolveTargetError::DnsFailed {
                timed_out: false,
                message: format!("DNS resolution failed for '{host}': {e}"),
            });
        }
        Err(_) => {
            return Err(ResolveTargetError::DnsFailed {
                timed_out: true,
                message: format!("DNS resolution timed out for '{host}'"),
            });
        }
    };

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
        Err(ResolveTargetError::PolicyBlocked(
            "resolved IP blocked by anti-SSRF policy".to_string(),
        ))
    } else {
        Err(ResolveTargetError::DnsFailed {
            timed_out: false,
            message: format!("no addresses resolved for '{host}'"),
        })
    }
}

async fn connect_first_validated(addrs: &[SocketAddr]) -> Result<TcpStream, String> {
    let deadline = tokio::time::Instant::now() + CONNECT_TIMEOUT;
    let mut last_err = None;
    for &addr in addrs.iter().take(8) {
        match tokio::time::timeout_at(deadline, TcpStream::connect(addr)).await {
            Ok(Ok(stream)) => return Ok(stream),
            Ok(Err(e)) => last_err = Some(format!("Upstream connect failed: {e}")),
            Err(_) => {
                last_err = Some("Upstream connect timed out".to_string());
                break;
            }
        }
    }
    Err(last_err.unwrap_or_else(|| "Upstream connect failed".to_string()))
}

struct PrefixedReader<'a, R> {
    prefix: &'a [u8],
    offset: usize,
    inner: &'a mut R,
}

impl<'a, R: AsyncRead + Unpin> PrefixedReader<'a, R> {
    fn new(prefix: &'a [u8], inner: &'a mut R) -> Self {
        Self {
            prefix,
            offset: 0,
            inner,
        }
    }

    fn remaining_prefix(&self) -> &[u8] {
        &self.prefix[self.offset..]
    }

    async fn read_more(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        use tokio::io::AsyncReadExt;
        if self.offset < self.prefix.len() {
            let n = (self.prefix.len() - self.offset).min(buf.len());
            buf[..n].copy_from_slice(&self.prefix[self.offset..self.offset + n]);
            self.offset += n;
            return Ok(n);
        }
        tokio::time::timeout(TUNNEL_IDLE_TIMEOUT, self.inner.read(buf))
            .await
            .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "idle timeout"))?
    }

    async fn read_line_crlf(
        &mut self,
        max_len: usize,
        timeout: Duration,
    ) -> std::io::Result<Vec<u8>> {
        use tokio::io::AsyncReadExt;
        let mut line = Vec::new();
        let mut byte = [0u8; 1];
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let n = if self.offset < self.prefix.len() {
                byte[0] = self.prefix[self.offset];
                self.offset += 1;
                1
            } else {
                tokio::time::timeout_at(deadline, self.inner.read(&mut byte))
                    .await
                    .map_err(|_| {
                        std::io::Error::new(std::io::ErrorKind::TimedOut, "chunk line timeout")
                    })??
            };
            if n == 0 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "unexpected EOF in chunked framing",
                ));
            }
            let b = byte[0];
            if (b < 0x20 && !matches!(b, b'\r' | b'\n' | b'\t')) || b == 0x7f {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "chunk line contains invalid control character",
                ));
            }
            line.push(b);
            if line.len() > max_len {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "chunk header line too large",
                ));
            }
            if b == b'\n' {
                return Ok(line);
            }
        }
    }
}

async fn forward_single_http_body<R, W>(
    client: &mut R,
    upstream: &mut W,
    buffered_tail: &[u8],
    framing: RequestBodyFraming,
) -> Result<(), &'static str>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    match framing {
        RequestBodyFraming::None => {
            if !buffered_tail.is_empty() {
                return Err("Pipelined HTTP requests are not supported by sandbox proxy");
            }
            Ok(())
        }
        RequestBodyFraming::ContentLength(total) => {
            if (buffered_tail.len() as u64) > total {
                return Err("Pipelined HTTP requests are not supported by sandbox proxy");
            }
            let mut remaining = total;
            if !buffered_tail.is_empty() {
                tokio::time::timeout(CONNECT_TIMEOUT, upstream.write_all(buffered_tail))
                    .await
                    .map_err(|_| "Upstream write timeout")?
                    .map_err(|_| "Upstream write failed")?;
                remaining -= buffered_tail.len() as u64;
            }
            let mut reader = PrefixedReader::new(&[], client);
            let mut buf = [0u8; 8192];
            while remaining > 0 {
                let to_read = (remaining.min(buf.len() as u64)) as usize;
                let n = reader.read_more(&mut buf[..to_read]).await.map_err(|e| {
                    if e.kind() == std::io::ErrorKind::TimedOut {
                        "Client body read timeout"
                    } else {
                        "Client body read failed"
                    }
                })?;
                if n == 0 {
                    return Err("Truncated HTTP request body");
                }
                tokio::time::timeout(CONNECT_TIMEOUT, upstream.write_all(&buf[..n]))
                    .await
                    .map_err(|_| "Upstream write timeout")?
                    .map_err(|_| "Upstream write failed")?;
                remaining -= n as u64;
            }
            Ok(())
        }
        RequestBodyFraming::Chunked => {
            let mut reader = PrefixedReader::new(buffered_tail, client);
            let mut buf = [0u8; 8192];
            loop {
                let size_line = reader
                    .read_line_crlf(1024, HEADER_READ_TIMEOUT)
                    .await
                    .map_err(|_| "Malformed chunked request body")?;
                if !size_line.ends_with(b"\r\n") {
                    return Err("Malformed chunked request body");
                }
                if size_line[..size_line.len() - 2].contains(&b'\r') {
                    return Err("Malformed chunked request body");
                }
                let size_text = std::str::from_utf8(&size_line[..size_line.len() - 2])
                    .map_err(|_| "Malformed chunked size")?;
                let hex_part = size_text
                    .split(';')
                    .next()
                    .unwrap_or("")
                    .trim_end_matches([' ', '\t']);
                if hex_part.is_empty() || !hex_part.bytes().all(|b| b.is_ascii_hexdigit()) {
                    return Err("Invalid chunked hex size");
                }
                let chunk_len = u64::from_str_radix(hex_part, 16)
                    .map_err(|_| "Invalid chunked hex size")?;
                if chunk_len > MAX_HTTP_CHUNK_BYTES {
                    return Err("Chunked payload exceeds limit");
                }
                tokio::time::timeout(CONNECT_TIMEOUT, upstream.write_all(&size_line))
                    .await
                    .map_err(|_| "Upstream write timeout")?
                    .map_err(|_| "Upstream write failed")?;
                if chunk_len == 0 {
                    let mut trailer_lines: usize = 0;
                    let mut trailer_bytes: usize = 0;
                    loop {
                        let trailer = reader
                            .read_line_crlf(4096, HEADER_READ_TIMEOUT)
                            .await
                            .map_err(|_| "Malformed chunked trailer")?;
                        if !trailer.ends_with(b"\r\n") {
                            return Err("Malformed chunked trailer");
                        }
                        if trailer[..trailer.len() - 2].contains(&b'\r') {
                            return Err("Malformed chunked trailer");
                        }
                        if trailer == b"\r\n" {
                            tokio::time::timeout(CONNECT_TIMEOUT, upstream.write_all(&trailer))
                                .await
                                .map_err(|_| "Upstream write timeout")?
                                .map_err(|_| "Upstream write failed")?;
                            break;
                        }
                        if trailer_lines >= MAX_HTTP_TRAILER_LINES {
                            return Err("Too many chunked trailers");
                        }
                        trailer_lines += 1;
                        trailer_bytes += trailer.len();
                        if trailer_bytes > MAX_HTTP_TRAILER_BYTES {
                            return Err("Chunked trailers exceed limit");
                        }
                        tokio::time::timeout(CONNECT_TIMEOUT, upstream.write_all(&trailer))
                            .await
                            .map_err(|_| "Upstream write timeout")?
                            .map_err(|_| "Upstream write failed")?;
                    }
                    if !reader.remaining_prefix().is_empty() {
                        return Err("Pipelined HTTP requests are not supported by sandbox proxy");
                    }
                    break;
                }
                let mut rem = chunk_len;
                while rem > 0 {
                    let to_read = (rem.min(buf.len() as u64)) as usize;
                    let n = reader
                        .read_more(&mut buf[..to_read])
                        .await
                        .map_err(|_| "Truncated chunked payload")?;
                    if n == 0 {
                        return Err("Truncated chunked payload");
                    }
                    tokio::time::timeout(CONNECT_TIMEOUT, upstream.write_all(&buf[..n]))
                        .await
                        .map_err(|_| "Upstream write timeout")?
                        .map_err(|_| "Upstream write failed")?;
                    rem -= n as u64;
                }
                let mut crlf = [0u8; 2];
                let mut got = 0usize;
                while got < 2 {
                    let n = reader
                        .read_more(&mut crlf[got..])
                        .await
                        .map_err(|_| "Truncated chunked payload")?;
                    if n == 0 {
                        return Err("Truncated chunked payload");
                    }
                    got += n;
                }
                if crlf != *b"\r\n" {
                    return Err("Malformed chunked terminator");
                }
                tokio::time::timeout(CONNECT_TIMEOUT, upstream.write_all(&crlf))
                    .await
                    .map_err(|_| "Upstream write timeout")?
                    .map_err(|_| "Upstream write failed")?;
            }
            Ok(())
        }
    }
}

async fn copy_with_idle_timeout<R, W>(
    mut reader: R,
    mut writer: W,
    idle_timeout: Duration,
) -> std::io::Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    use tokio::io::AsyncReadExt;
    let mut buf = [0u8; 16 * 1024];
    loop {
        let n = tokio::time::timeout(idle_timeout, reader.read(&mut buf))
            .await
            .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "idle timeout"))??;
        if n == 0 {
            let _ = writer.shutdown().await;
            return Ok(());
        }
        tokio::time::timeout(idle_timeout, writer.write_all(&buf[..n]))
            .await
            .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "idle timeout"))??;
    }
}

async fn copy_bidirectional_with_idle_timeout<A, B>(a: A, b: B, idle_timeout: Duration)
where
    A: AsyncRead + AsyncWrite + Unpin,
    B: AsyncRead + AsyncWrite + Unpin,
{
    let (ar, aw) = tokio::io::split(a);
    let (br, bw) = tokio::io::split(b);
    let _ = tokio::join!(
        copy_with_idle_timeout(ar, bw, idle_timeout),
        copy_with_idle_timeout(br, aw, idle_timeout),
    );
}

async fn read_header_lines<R: AsyncRead + Unpin>(
    reader: &mut BufReader<R>,
) -> Result<Vec<String>, &'static str> {
    let mut lines = Vec::new();
    let mut current = Vec::new();
    let mut total_bytes = 0usize;
    let deadline = tokio::time::Instant::now() + HEADER_READ_TIMEOUT;

    loop {
        let chunk = tokio::time::timeout_at(deadline, reader.fill_buf())
            .await
            .map_err(|_| "Proxy header timeout")?
            .map_err(|_| "Proxy read error")?;
        if chunk.is_empty() {
            return Err("Client closed connection before headers completed");
        }
        if let Some(nl_idx) = chunk.iter().position(|&b| b == b'\n') {
            let take = nl_idx + 1;
            total_bytes = total_bytes.saturating_add(take);
            if total_bytes > MAX_HEADER_BYTES {
                reader.consume(take);
                return Err("Proxy request headers too large");
            }
            current.extend_from_slice(&chunk[..nl_idx]);
            reader.consume(take);
            if current.last() == Some(&b'\r') {
                current.pop();
            }
            if current
                .iter()
                .any(|&b| (b < 0x20 && b != b'\t') || b == 0x7f)
            {
                return Err("Proxy header contains invalid control character");
            }
            if current.is_empty() {
                break;
            }
            let line = String::from_utf8(std::mem::take(&mut current))
                .map_err(|_| "Proxy header contains invalid UTF-8")?;
            lines.push(line);
        } else {
            let len = chunk.len();
            total_bytes = total_bytes.saturating_add(len);
            if total_bytes > MAX_HEADER_BYTES {
                reader.consume(len);
                return Err("Proxy request headers too large");
            }
            current.extend_from_slice(chunk);
            reader.consume(len);
        }
    }
    Ok(lines)
}

async fn handle_proxy_conn<S>(
    stream: S,
    policy: &ProxyPolicy,
    blocked: &Mutex<BlockedLog>,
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

    let (host, port, is_connect, rewritten_head, body_framing) = match parsed {
        ParsedRequest::Connect { host, port } => (host, port, true, None, RequestBodyFraming::None),
        ParsedRequest::PlainHttp {
            host,
            port,
            rewritten_head,
            body_framing,
        } => (host, port, false, Some(rewritten_head), body_framing),
    };

    if !is_connect {
        // Reject pipelined bytes beyond declared Content-Length (or any tail for
        // bodiless requests) before DNS/connect or sending rewritten headers upstream.
        let pipelined = match body_framing {
            RequestBodyFraming::None => !reader.buffer().is_empty(),
            RequestBodyFraming::ContentLength(total) => (reader.buffer().len() as u64) > total,
            RequestBodyFraming::Chunked => false,
        };
        if pipelined {
            write_http_error(
                reader.get_mut(),
                "400 Bad Request",
                None,
                "Pipelined HTTP requests are not supported by sandbox proxy",
            )
            .await;
            return Err(());
        }
    }

    let target_addrs = match resolve_and_validate_target(&host, port, is_connect, policy).await {
        Ok(addrs) => addrs,
        Err(ResolveTargetError::PolicyBlocked(reason)) => {
            record_blocked(blocked, host, port, reason.clone());
            let body = format!("Blocked by Mehhcode sandbox: {reason}");
            write_http_error(reader.get_mut(), "403 Forbidden", Some(&reason), &body).await;
            return Err(());
        }
        Err(ResolveTargetError::DnsFailed { timed_out, message }) => {
            let status = if timed_out {
                "504 Gateway Timeout"
            } else {
                "502 Bad Gateway"
            };
            write_http_error(reader.get_mut(), status, None, &message).await;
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
        if tokio::time::timeout(CONNECT_TIMEOUT, upstream.write_all(&head))
            .await
            .map_or(true, |r| r.is_err())
        {
            return Err(());
        }
        if let Err(_msg) =
            forward_single_http_body(&mut client, &mut upstream, &buffered_tail, body_framing).await
        {
            return Err(());
        }
        // Do not call `upstream.shutdown()` before reading the response: some
        // HTTP/1.1 servers abort the response on early write-side half-close.
        let _ = copy_with_idle_timeout(upstream, client, TUNNEL_IDLE_TIMEOUT).await;
        return Ok(());
    } else {
        let established = tokio::time::timeout(CONNECT_TIMEOUT, async {
            client
                .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                .await?;
            client.flush().await
        })
        .await;
        if established.map_or(true, |r| r.is_err()) {
            return Err(());
        }
        if !buffered_tail.is_empty()
            && tokio::time::timeout(CONNECT_TIMEOUT, upstream.write_all(&buffered_tail))
                .await
                .map_or(true, |r| r.is_err())
        {
            return Err(());
        }
    }

    copy_bidirectional_with_idle_timeout(client, upstream, TUNNEL_IDLE_TIMEOUT).await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_http_port_policy_blocks_arbitrary_ports_but_allows_80_and_allowlisted() {
        let policy = ProxyPolicy {
            mode: NetworkMode::Allowlist,
            allowed_domains: vec!["example.invalid".to_string()],
            allowed_connect_ports: vec![443],
            ..Default::default()
        };

        // Plain HTTP to port 80 (implicit) and 443 (allowlisted), and CONNECT to 443, are allowed.
        assert!(validate_target_policy("example.invalid", 80, false, &policy).is_ok());
        assert!(validate_target_policy("example.invalid", 443, false, &policy).is_ok());
        assert!(validate_target_policy("example.invalid", 443, true, &policy).is_ok());

        // Plain HTTP to an arbitrary port on an allowlisted domain is blocked.
        match validate_target_policy("example.invalid", 2375, false, &policy) {
            Err(ResolveTargetError::PolicyBlocked(msg)) => {
                assert!(msg.contains("2375"), "unexpected block reason: {msg}");
            }
            _ => panic!("plain HTTP to port 2375 must be policy-blocked"),
        }

        // CONNECT to a port outside the allowlist stays blocked.
        match validate_target_policy("example.invalid", 80, true, &policy) {
            Err(ResolveTargetError::PolicyBlocked(msg)) => {
                assert!(msg.contains("80"), "unexpected block reason: {msg}");
            }
            _ => panic!("CONNECT to port 80 must be policy-blocked when only 443 is allowed"),
        }

        // Non-allowlisted domains are blocked.
        match validate_target_policy("blocked.invalid", 443, true, &policy) {
            Err(ResolveTargetError::PolicyBlocked(msg)) => {
                assert!(
                    msg.contains("allowlist"),
                    "unexpected non-allowlisted domain block reason: {msg}"
                );
            }
            _ => panic!("non-allowlisted domain must be policy-blocked"),
        }

        // Direct private IPs are blocked.
        for ip in ["127.0.0.1", "10.0.0.1"] {
            match validate_target_policy(ip, 443, true, &policy) {
                Err(ResolveTargetError::PolicyBlocked(msg)) => {
                    assert!(
                        msg.contains("direct IP"),
                        "unexpected private IP block reason for {ip}: {msg}"
                    );
                }
                _ => panic!("direct private IP {ip} must be policy-blocked"),
            }
        }
    }

    #[test]
    fn default_public_ip_blocks_isatap_inside_global_unicast() {
        for raw in [
            "2001:4860::5efe:127.0.0.1",
            "2001:4860::5efe:169.254.169.254",
            "2001:4860::0200:5efe:10.0.0.1",
        ] {
            let ip: IpAddr = raw.parse().unwrap();
            assert!(
                !default_public_ip_allowed(ip),
                "ISATAP address {raw} must be blocked"
            );
        }
    }

    #[tokio::test]
    async fn proxy_pool_reuses_live_proxy_spawns_ephemeral_on_contention_and_slices_cursor() {
        let pool = Arc::new(ProxyPool::new());
        // Exercise TCP pooling independently of host bwrap and bridge availability.
        let cfg = SandboxConfig {
            backend: SandboxBackendPreference::None,
            network: NetworkMode::Allowlist,
            ..Default::default()
        };
        let policy1 = ProxyPolicy {
            mode: NetworkMode::Allowlist,
            allowed_domains: vec!["example.com".to_string()],
            ..Default::default()
        };

        // 1. First acquire creates proxy; blocked attempts recorded during lease 1 are sliced via cursor
        let lease1 = pool.acquire(&cfg, policy1.clone(), "test-sb").await.unwrap();
        let addr1 = lease1.proxy().unwrap().bind_addr().unwrap();
        assert!(lease1.blocked_attempts().is_empty());
        record_blocked(
            &lease1.proxy().unwrap().blocked,
            "blocked1.example".to_string(),
            443,
            "denied".to_string(),
        );
        assert_eq!(lease1.blocked_attempts().len(), 1);
        drop(lease1);

        // 2. Second sequential acquire with matching policy reuses exact same proxy address and sees clean cursor
        let lease2 = pool.acquire(&cfg, policy1.clone(), "test-sb").await.unwrap();
        let addr2 = lease2.proxy().unwrap().bind_addr().unwrap();
        assert_eq!(addr1, addr2, "ProxyPool must reuse warm proxy for identical policy");
        assert!(
            lease2.blocked_attempts().is_empty(),
            "cursor must hide previous lease's blocked attempts"
        );

        // Concurrent acquire while lease2 is held returns an ephemeral proxy on a distinct port
        let lease_concurrent = pool.acquire(&cfg, policy1.clone(), "test-sb").await.unwrap();
        let addr_concurrent = lease_concurrent.proxy().unwrap().bind_addr().unwrap();
        assert_ne!(addr2, addr_concurrent);
        drop(lease_concurrent);
        drop(lease2);

        // 3. Changing policy invalidates and starts a new proxy
        let policy2 = ProxyPolicy {
            mode: NetworkMode::Allowlist,
            allowed_domains: vec!["other.example".to_string()],
            ..Default::default()
        };
        let lease3 = pool.acquire(&cfg, policy2, "test-sb").await.unwrap();
        let addr3 = lease3.proxy().unwrap().bind_addr().unwrap();
        assert_ne!(addr2, addr3, "policy change must invalidate parked proxy");

        // 4. Dead accept_task invalidates parked proxy on next acquire
        let handle_aborted = {
            let p = lease3.proxy().unwrap();
            let _ = p.shutdown_tx.send(true);
            p.blocked_cursor()
        };
        let _ = handle_aborted;
        drop(lease3);
        let policy2_again = ProxyPolicy {
            mode: NetworkMode::Allowlist,
            allowed_domains: vec!["other.example".to_string()],
            ..Default::default()
        };
        let lease4 = pool.acquire(&cfg, policy2_again, "test-sb").await.unwrap();
        assert!(lease4.proxy().unwrap().is_alive());
        drop(lease4);
    }

    async fn run_chunked_proxy(input: &[u8]) -> (Result<(), &'static str>, Vec<u8>) {
        let mut upstream = Vec::new();
        let mut client = tokio::io::empty();
        let result = forward_single_http_body(
            &mut client,
            &mut upstream,
            input,
            RequestBodyFraming::Chunked,
        )
        .await;
        (result, upstream)
    }

    #[tokio::test]
    async fn forward_chunked_rejects_overflow_size_and_does_not_forward_smuggled_request() {
        let (result, upstream) =
            run_chunked_proxy(b"fffffffffffffffe\r\nGET /smuggled HTTP/1.1\r\n\r\n").await;
        assert!(result.is_err());
        assert!(
            upstream.is_empty(),
            "nothing must be forwarded before chunk size validation"
        );
    }

    #[tokio::test]
    async fn forward_chunked_rejects_oversized_chunk_bare_cr_bare_lf_and_excessive_trailers() {
        let (result, _) = run_chunked_proxy(b"4000001\r\n").await;
        assert!(result.is_err(), "chunk larger than 64 MiB must be rejected");

        for input in [
            &b"+5\r\nhello\r\n0\r\n\r\n"[..],
            &b" 5\r\nhello\r\n0\r\n\r\n"[..],
            &b"5;ext=a\rb\r\nhello\r\n0\r\n\r\n"[..],
            &b"5\nhello\r\n0\r\n\r\n"[..],
        ] {
            let (result, _) = run_chunked_proxy(input).await;
            assert!(
                result.is_err(),
                "must reject malformed chunk framing {:?}",
                String::from_utf8_lossy(input)
            );
        }

        let (result, _) = run_chunked_proxy(b"5\r\nhello\n0\r\n\r\n").await;
        assert_eq!(result, Err("Malformed chunked terminator"));

        let mut ok_trailers = b"0\r\n".to_vec();
        for _ in 0..64 {
            ok_trailers.extend_from_slice(b"X-T: 1\r\n");
        }
        ok_trailers.extend_from_slice(b"\r\n");
        let (result, upstream) = run_chunked_proxy(&ok_trailers).await;
        assert_eq!(result, Ok(()));
        assert_eq!(upstream, ok_trailers);

        let mut too_many_trailers = b"0\r\n".to_vec();
        for _ in 0..65 {
            too_many_trailers.extend_from_slice(b"X-T: 1\r\n");
        }
        too_many_trailers.extend_from_slice(b"\r\n");
        let (result, _) = run_chunked_proxy(&too_many_trailers).await;
        assert!(result.is_err(), "65 trailer lines must be rejected");

        let mut oversized_trailers = b"0\r\n".to_vec();
        for _ in 0..5 {
            oversized_trailers.extend_from_slice(b"X-T: ");
            oversized_trailers.extend_from_slice(&vec![b'a'; 3900]);
            oversized_trailers.extend_from_slice(b"\r\n");
        }
        oversized_trailers.extend_from_slice(b"\r\n");
        let (result, _) = run_chunked_proxy(&oversized_trailers).await;
        assert!(result.is_err(), "trailers exceeding 16 KiB must be rejected");

        let valid = b"5;ext=1\r\nhello\r\n0\r\n\r\n";
        let (result, upstream) = run_chunked_proxy(valid).await;
        assert_eq!(result, Ok(()));
        assert_eq!(upstream, valid);
    }

    async fn proxy_connect_status(bind_addr: SocketAddr, target: SocketAddr) -> String {
        use tokio::io::AsyncReadExt;
        let mut stream = TcpStream::connect(bind_addr).await.unwrap();
        let request = format!("CONNECT {target} HTTP/1.1\r\nHost: {target}\r\n\r\n");
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut buf = [0u8; 256];
        let n = stream.read(&mut buf).await.unwrap();
        String::from_utf8_lossy(&buf[..n])
            .lines()
            .next()
            .unwrap_or("")
            .to_string()
    }

    #[tokio::test]
    async fn proxy_pool_does_not_reuse_proxy_with_custom_ip_validator() {
        let pool = Arc::new(ProxyPool::new());
        // Exercise TCP pooling independently of host bwrap and bridge availability.
        let cfg = SandboxConfig {
            backend: SandboxBackendPreference::None,
            network: NetworkMode::Allowlist,
            ..Default::default()
        };
        let custom_policy = ProxyPolicy {
            mode: NetworkMode::Allowlist,
            allowed_domains: vec!["example.com".to_string()],
            ip_validator: Some(Arc::new(|_| true)),
            ..Default::default()
        };

        let lease = pool.acquire(&cfg, custom_policy.clone(), "test-sb").await.unwrap();
        assert!(lease.proxy().is_some());
        drop(lease);
        assert!(
            format!("{pool:?}").contains("has_parked_proxy: false"),
            "custom-validator proxy must never be parked: {pool:?}"
        );

        let default_policy = ProxyPolicy {
            mode: NetworkMode::Allowlist,
            allowed_domains: vec!["example.com".to_string()],
            ..Default::default()
        };
        let lease_default = pool
            .acquire(&cfg, default_policy.clone(), "test-sb")
            .await
            .unwrap();
        let default_addr = lease_default.proxy().unwrap().bind_addr().unwrap();
        drop(lease_default);
        assert!(format!("{pool:?}").contains("has_parked_proxy: true"));

        let lease_custom = pool.acquire(&cfg, custom_policy.clone(), "test-sb").await.unwrap();
        let custom_addr = lease_custom.proxy().unwrap().bind_addr().unwrap();
        assert_ne!(
            custom_addr, default_addr,
            "custom-validator caller must not receive a proxy parked under default policy"
        );
        assert!(
            format!("{pool:?}").contains("has_parked_proxy: true"),
            "parked default proxy must stay parked when custom-validator lease begins"
        );
        drop(lease_custom);
        assert!(format!("{pool:?}").contains("has_parked_proxy: true"));

        let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let upstream_addr = upstream.local_addr().unwrap();
        let allow_lease = pool
            .acquire(
                &cfg,
                ProxyPolicy {
                    mode: NetworkMode::Full,
                    ip_validator: Some(Arc::new(|_| true)),
                    ..Default::default()
                },
                "test-sb",
            )
            .await
            .unwrap();
        let deny_lease = pool
            .acquire(
                &cfg,
                ProxyPolicy {
                    mode: NetworkMode::Full,
                    ip_validator: Some(Arc::new(|_| false)),
                    ..Default::default()
                },
                "test-sb",
            )
            .await
            .unwrap();
        let allow_status = proxy_connect_status(
            allow_lease.proxy().unwrap().bind_addr().unwrap(),
            upstream_addr,
        )
        .await;
        let deny_status = proxy_connect_status(
            deny_lease.proxy().unwrap().bind_addr().unwrap(),
            upstream_addr,
        )
        .await;
        assert!(
            allow_status.contains("200"),
            "allowing validator must connect: {allow_status}"
        );
        assert!(
            deny_status.contains("403"),
            "denying validator must block: {deny_status}"
        );
        drop(allow_lease);
        drop(deny_lease);
        drop(upstream);
    }

    #[tokio::test]
    async fn plain_http_enforces_port_allowlist() {
        use tokio::io::AsyncReadExt;

        let proxy = SandboxNetworkProxy::start_tcp(ProxyPolicy {
            mode: NetworkMode::Allowlist,
            allowed_domains: vec!["example.invalid".to_string()],
            ..Default::default()
        })
        .await
        .unwrap();
        let addr = proxy.bind_addr().unwrap();

        for req in [
            "GET http://example.invalid:22/ HTTP/1.1\r\nHost: example.invalid:22\r\n\r\n",
            "GET / HTTP/1.1\r\nHost: example.invalid:8080\r\n\r\n",
        ] {
            let mut client = TcpStream::connect(addr).await.unwrap();
            client.write_all(req.as_bytes()).await.unwrap();
            let mut resp = Vec::new();
            client.read_to_end(&mut resp).await.unwrap();
            let text = String::from_utf8_lossy(&resp);
            assert!(
                text.contains("403 Forbidden"),
                "non-allowlisted plain HTTP port must be blocked: {text}"
            );
            assert!(
                text.contains("port") && text.contains("blocked by sandbox policy"),
                "expected port policy reason, got: {text}"
            );
        }
        assert_eq!(proxy.take_blocked_attempts().len(), 2);

        // Standard plain HTTP port 80 proceeds past policy check to DNS (502/504, not 403).
        let mut ok_client = TcpStream::connect(addr).await.unwrap();
        ok_client
            .write_all(b"GET http://example.invalid/ HTTP/1.1\r\nHost: example.invalid\r\n\r\n")
            .await
            .unwrap();
        let mut ok_resp = Vec::new();
        ok_client.read_to_end(&mut ok_resp).await.unwrap();
        let ok_text = String::from_utf8_lossy(&ok_resp);
        assert!(
            ok_text.starts_with("HTTP/1.1 502") || ok_text.starts_with("HTTP/1.1 504"),
            "port 80 on allowlisted domain must pass port check: {ok_text}"
        );
    }

    #[test]
    fn parse_proxy_request_rejects_unsupported_http_version_and_non_digit_content_length() {
        let h2 = vec!["GET http://example.com/ HTTP/2.0".to_string()];
        assert!(matches!(
            parse_proxy_request(&h2),
            Err("Unsupported HTTP version")
        ));

        for bad_len in ["+5", "-5", "5a", ""] {
            let req = vec![
                "POST http://example.com/ HTTP/1.1".to_string(),
                "Host: example.com".to_string(),
                format!("Content-Length: {bad_len}"),
            ];
            assert!(
                matches!(parse_proxy_request(&req), Err("Invalid Content-Length header")),
                "expected Content-Length '{bad_len}' to be rejected"
            );
        }
    }

    #[tokio::test]
    async fn allowlist_blocks_numeric_and_hex_ip_hosts_and_full_enforces_denied_domains() {
        let allow_policy = ProxyPolicy {
            mode: NetworkMode::Allowlist,
            allowed_domains: vec!["0x7f000001".to_string(), "2130706433".to_string()],
            ..Default::default()
        };
        for host in ["0x7f000001", "2130706433"] {
            match resolve_and_validate_target(host, 443, true, &allow_policy).await {
                Err(ResolveTargetError::PolicyBlocked(msg)) => {
                    assert!(
                        msg.contains("direct IP"),
                        "unexpected block reason for {host}: {msg}"
                    );
                }
                _ => panic!("numeric/hex IP host {host} must be blocked in Allowlist"),
            }
        }

        let full_policy = ProxyPolicy {
            mode: NetworkMode::Full,
            denied_domains: vec!["*.blocked.example".to_string()],
            ..Default::default()
        };
        match resolve_and_validate_target("api.blocked.example", 443, true, &full_policy).await {
            Err(ResolveTargetError::PolicyBlocked(msg)) => {
                assert!(
                    msg.contains("denied"),
                    "unexpected block reason in Full mode: {msg}"
                );
            }
            _ => panic!("denied_domains must block matching host in NetworkMode::Full"),
        }
    }

    #[tokio::test]
    async fn read_header_lines_rejects_control_characters() {
        for bad in *b"\x00\x0b\x7f" {
            let mut raw = b"GET http://example.com/ HTTP/1.1\r\nX-Test: a".to_vec();
            raw.push(bad);
            raw.extend_from_slice(b"b\r\n\r\n");
            let mut reader = BufReader::new(std::io::Cursor::new(raw));
            assert_eq!(
                read_header_lines(&mut reader).await,
                Err("Proxy header contains invalid control character"),
                "control byte 0x{bad:02x} must be rejected"
            );
        }
    }

    #[tokio::test]
    async fn read_line_crlf_rejects_control_characters_and_allows_tab_crlf() {
        for bad in *b"\x00\x0b\x1f\x7f" {
            let mut raw = b"5".to_vec();
            raw.push(bad);
            raw.extend_from_slice(b"\r\n");

            let mut empty = std::io::Cursor::new(Vec::<u8>::new());
            let mut from_prefix = PrefixedReader::new(&raw, &mut empty);
            let err = from_prefix
                .read_line_crlf(64, HEADER_READ_TIMEOUT)
                .await
                .unwrap_err();
            assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
            assert!(
                err.to_string().contains("invalid control character"),
                "prefix control byte 0x{bad:02x}: {err}"
            );

            let mut inner = std::io::Cursor::new(raw);
            let mut from_inner = PrefixedReader::new(&[], &mut inner);
            let err = from_inner
                .read_line_crlf(64, HEADER_READ_TIMEOUT)
                .await
                .unwrap_err();
            assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
            assert!(
                err.to_string().contains("invalid control character"),
                "inner control byte 0x{bad:02x}: {err}"
            );
        }

        let mut inner = std::io::Cursor::new(b"\t;ext\r\n".to_vec());
        let mut reader = PrefixedReader::new(b"5", &mut inner);
        let line = reader
            .read_line_crlf(64, HEADER_READ_TIMEOUT)
            .await
            .unwrap();
        assert_eq!(line, b"5\t;ext\r\n");
    }

    #[tokio::test]
    async fn read_line_crlf_enforces_cumulative_deadline() {
        let (mut writer, mut server) = tokio::io::duplex(64);
        let drip = tokio::spawn(async move {
            for &b in b"abcdefghij\r\n" {
                tokio::time::sleep(Duration::from_millis(50)).await;
                if writer.write_all(&[b]).await.is_err() {
                    break;
                }
            }
        });

        let mut reader = PrefixedReader::new(&[], &mut server);
        let err = reader
            .read_line_crlf(64, Duration::from_millis(140))
            .await
            .unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);
        assert!(
            err.to_string().contains("chunk line timeout"),
            "unexpected timeout error: {err}"
        );
        drip.abort();
    }

    #[tokio::test]
    async fn handle_proxy_conn_rejects_pipelined_content_length_before_sending_upstream() {
        use tokio::io::AsyncReadExt;

        let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let upstream_addr = upstream.local_addr().unwrap();
        let policy = ProxyPolicy {
            mode: NetworkMode::Full,
            allow_private_ips: true,
            ..Default::default()
        };
        let blocked = Mutex::new(BlockedLog::default());
        let (mut client, server) = tokio::io::duplex(4096);
        let req = format!(
            "POST http://{upstream_addr}/ HTTP/1.1\r\nHost: {upstream_addr}\r\nContent-Length: 3\r\n\r\nabcGET /smuggled HTTP/1.1\r\n\r\n"
        );
        client.write_all(req.as_bytes()).await.unwrap();

        let proxy_task = tokio::spawn(async move {
            handle_proxy_conn(server, &policy, &blocked).await
        });

        let mut resp = Vec::new();
        client.read_to_end(&mut resp).await.unwrap();
        let text = String::from_utf8_lossy(&resp);
        assert!(
            text.starts_with("HTTP/1.1 400 Bad Request") && text.contains("Pipelined"),
            "expected 400 pipelining rejection, got: {text}"
        );
        assert!(proxy_task.await.unwrap().is_err());
        assert!(
            tokio::time::timeout(Duration::from_millis(50), upstream.accept())
                .await
                .is_err(),
            "pipelined Content-Length request must not connect or send bytes upstream"
        );
    }

    #[tokio::test]
    async fn handle_proxy_conn_delivers_plain_http_response_without_early_upstream_shutdown() {
        use tokio::io::AsyncReadExt;

        let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let upstream_addr = upstream.local_addr().unwrap();
        let upstream_task = tokio::spawn(async move {
            let (conn, _) = upstream.accept().await.unwrap();
            let mut reader = BufReader::new(conn);
            let mut line = String::new();
            loop {
                line.clear();
                let n = reader.read_line(&mut line).await.unwrap();
                assert!(n > 0, "unexpected EOF reading proxied request headers");
                if line == "\r\n" {
                    break;
                }
            }
            let mut body = [0u8; 5];
            reader.read_exact(&mut body).await.unwrap();
            assert_eq!(&body, b"hello");

            let mut conn = reader.into_inner();
            let mut probe = [0u8; 1];
            let probe_res =
                tokio::time::timeout(Duration::from_millis(50), conn.read(&mut probe)).await;
            assert!(
                probe_res.is_err(),
                "proxy must not half-close upstream before reading response: {probe_res:?}"
            );
            conn.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nworld")
                .await
                .unwrap();
            conn.flush().await.unwrap();
            let _ = conn.shutdown().await;
        });

        let policy = ProxyPolicy {
            mode: NetworkMode::Full,
            allow_private_ips: true,
            ..Default::default()
        };
        let blocked = Mutex::new(BlockedLog::default());
        let (mut client, server) = tokio::io::duplex(4096);
        let req = format!(
            "POST http://{upstream_addr}/echo HTTP/1.1\r\nHost: {upstream_addr}\r\nContent-Length: 5\r\n\r\nhello"
        );
        client.write_all(req.as_bytes()).await.unwrap();

        let proxy_task = tokio::spawn(async move {
            handle_proxy_conn(server, &policy, &blocked).await
        });

        let mut resp = Vec::new();
        client.read_to_end(&mut resp).await.unwrap();
        let text = String::from_utf8_lossy(&resp);
        assert!(
            text.starts_with("HTTP/1.1 200 OK") && text.ends_with("\r\n\r\nworld"),
            "unexpected proxied response: {text}"
        );
        assert!(proxy_task.await.unwrap().is_ok());
        upstream_task.await.unwrap();
    }
}
