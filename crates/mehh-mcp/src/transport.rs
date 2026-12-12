//! Transport layer for MCP: In-memory, Stdio, and Streamable HTTP transports.

use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use anyhow::Context;
use async_trait::async_trait;
use futures::StreamExt;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{mpsc, Mutex, RwLock};

use crate::jsonrpc::JsonRpcMessage;
use crate::oauth::McpBearerProvider;
use mehh_ai::http_safety::sanitize_url_for_error;
use mehh_sandbox::{is_dangerous_wrapper_env_key, is_proxy_env_key};

pub const DEFAULT_MAX_MESSAGE_BYTES: usize = 16 * 1024 * 1024; // 16MB guard
pub const DEFAULT_MAX_STDERR_BYTES: usize = 64 * 1024; // 64KB ring buffer

/// Trait defining asynchronous transport for MCP JSON-RPC messages.
#[async_trait]
pub trait McpTransport: Send + Sync {
    /// Sends a JSON-RPC message over the transport.
    async fn send(&self, msg: JsonRpcMessage) -> anyhow::Result<()>;

    /// Receives the next JSON-RPC message, or None if the transport has closed.
    async fn recv(&self) -> Option<anyhow::Result<JsonRpcMessage>>;

    /// Notifies the transport of the negotiated MCP protocol version so that
    /// protocol-specific headers can be attached to subsequent requests.
    async fn on_protocol_negotiated(&self, _version: &str) {}

    /// Closes the transport and cleans up associated resources.
    async fn close(&self) -> anyhow::Result<()>;
}

// ---------------------------------------------------------------------------
// InMemoryTransport
// ---------------------------------------------------------------------------

/// In-memory transport for unit testing without subprocesses or networks.
pub struct InMemoryTransport {
    sender: mpsc::Sender<JsonRpcMessage>,
    receiver: Mutex<mpsc::Receiver<JsonRpcMessage>>,
    closed: AtomicBool,
    closed_token: tokio_util::sync::CancellationToken,
}

impl InMemoryTransport {
    /// Creates a connected pair of in-memory transports (client, server).
    pub fn pair() -> (Self, Self) {
        let (tx1, rx1) = mpsc::channel(256);
        let (tx2, rx2) = mpsc::channel(256);

        let t1 = Self {
            sender: tx2,
            receiver: Mutex::new(rx1),
            closed: AtomicBool::new(false),
            closed_token: tokio_util::sync::CancellationToken::new(),
        };
        let t2 = Self {
            sender: tx1,
            receiver: Mutex::new(rx2),
            closed: AtomicBool::new(false),
            closed_token: tokio_util::sync::CancellationToken::new(),
        };
        (t1, t2)
    }
}

#[async_trait]
impl McpTransport for InMemoryTransport {
    async fn send(&self, msg: JsonRpcMessage) -> anyhow::Result<()> {
        if self.closed.load(Ordering::SeqCst) {
            anyhow::bail!("In-memory transport is closed");
        }
        self.sender
            .send(msg)
            .await
            .map_err(|_| anyhow::anyhow!("Failed to send: receiver dropped"))
    }

    async fn recv(&self) -> Option<anyhow::Result<JsonRpcMessage>> {
        if self.closed.load(Ordering::SeqCst) {
            return None;
        }
        let mut rx = self.receiver.lock().await;
        tokio::select! {
            msg = rx.recv() => msg.map(Ok),
            _ = self.closed_token.cancelled() => None,
        }
    }

    async fn close(&self) -> anyhow::Result<()> {
        if self.closed.swap(true, Ordering::SeqCst) {
            return Ok(());
        }
        self.closed_token.cancel();
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// StdioTransport
// ---------------------------------------------------------------------------

/// Stdio transport launching a local subprocess communicating over stdin/stdout.
const HTTP_REQUEST_TIMEOUT: Duration = Duration::from_secs(60);
const SSE_IDLE_TIMEOUT: Duration = Duration::from_secs(120);
const MAX_HTTP_ERROR_BYTES: usize = 16 * 1024;
static SHARED_MCP_HTTP_CLIENT: std::sync::OnceLock<reqwest::Client> = std::sync::OnceLock::new();

fn shared_mcp_http_client() -> Result<reqwest::Client, String> {
    if let Some(client) = SHARED_MCP_HTTP_CLIENT.get() {
        return Ok(client.clone());
    }
    let client = mehh_ai::http_safety::build_safe_http_client(
        mehh_ai::http_safety::DnsPolicy::PublicAndLoopback,
        Duration::from_secs(15),
        None,
    )
    .map_err(|e| e.to_string())?;
    let _ = SHARED_MCP_HTTP_CLIENT.set(client.clone());
    Ok(client)
}

async fn read_bounded_line<R: tokio::io::AsyncBufRead + Unpin>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    max_bytes: usize,
) -> anyhow::Result<Option<Vec<u8>>> {
    loop {
        let available = reader
            .fill_buf()
            .await
            .map_err(|e| anyhow::anyhow!("I/O error reading child process stdout: {e}"))?;
        if available.is_empty() {
            if buf.is_empty() {
                return Ok(None);
            }
            return Ok(Some(std::mem::take(buf)));
        }

        if let Some(newline_pos) = available.iter().position(|&b| b == b'\n') {
            let take_len = newline_pos + 1;
            let new_len = buf.len().saturating_add(take_len);
            if new_len > max_bytes {
                buf.clear();
                return Err(anyhow::anyhow!(
                    "MCP stdio message length {new_len} exceeds limit of {max_bytes} bytes"
                ));
            }
            buf.extend_from_slice(&available[..take_len]);
            reader.consume(take_len);
            return Ok(Some(std::mem::take(buf)));
        } else {
            let avail_len = available.len();
            let new_len = buf.len().saturating_add(avail_len);
            if new_len > max_bytes {
                buf.clear();
                return Err(anyhow::anyhow!(
                    "MCP stdio message length {new_len} exceeds limit of {max_bytes} bytes"
                ));
            }
            buf.extend_from_slice(available);
            reader.consume(avail_len);
        }
    }
}

async fn read_limited_body_with_timeout(
    resp: reqwest::Response,
    max_bytes: usize,
    timeout: Duration,
    closed: &tokio_util::sync::CancellationToken,
) -> anyhow::Result<Vec<u8>> {
    if let Some(content_length) = resp.content_length() {
        if content_length > max_bytes as u64 {
            anyhow::bail!(
                "MCP HTTP response Content-Length ({content_length} bytes) exceeds limit of {max_bytes} bytes"
            );
        }
    }

    let deadline = tokio::time::Instant::now() + timeout;
    let mut stream = resp.bytes_stream();
    let mut buf = Vec::new();
    loop {
        let next = tokio::select! {
            biased;
            _ = closed.cancelled() => anyhow::bail!("MCP HTTP transport is closed"),
            res = tokio::time::timeout_at(deadline, stream.next()) => {
                res.map_err(|_| anyhow::anyhow!("Timed out while reading MCP HTTP response body"))?
            }
        };
        match next {
            Some(Ok(chunk)) => {
                let new_len = buf.len().saturating_add(chunk.len());
                if new_len > max_bytes {
                    anyhow::bail!(
                        "MCP HTTP response body exceeded limit of {max_bytes} bytes"
                    );
                }
                buf.extend_from_slice(&chunk);
            }
            Some(Err(e)) => {
                return Err(anyhow::anyhow!(
                    "Error reading MCP HTTP response body: {}",
                    e.without_url()
                ));
            }
            None => return Ok(buf),
        }
    }
}

type StdinWriteMsg = (Vec<u8>, tokio::sync::oneshot::Sender<anyhow::Result<()>>);

#[cfg(any(unix, windows))]
use mehh_sandbox::process_tree::ProcessTreeGuard;

#[cfg(windows)]
fn lookup_env_ci(env: &HashMap<String, String>, key: &str) -> Option<std::ffi::OsString> {
    env.iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(key))
        .map(|(_, v)| std::ffi::OsString::from(v))
        .or_else(|| std::env::var_os(key))
}

#[cfg(windows)]
fn windows_pathext_list(env: &HashMap<String, String>) -> Vec<String> {
    let pathext_os = lookup_env_ci(env, "PATHEXT")
        .filter(|v| !v.to_string_lossy().trim().is_empty())
        .unwrap_or_else(|| std::ffi::OsString::from(".COM;.EXE;.BAT;.CMD"));
    pathext_os
        .to_string_lossy()
        .split(';')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| {
            if s.starts_with('.') {
                s.to_ascii_lowercase()
            } else {
                format!(".{}", s.to_ascii_lowercase())
            }
        })
        .collect()
}

#[cfg(windows)]
fn resolve_windows_command(command: &str, env: &HashMap<String, String>) -> std::path::PathBuf {
    let exts = windows_pathext_list(env);
    let lower_cmd = command.to_ascii_lowercase();
    let has_known_ext = exts.iter().any(|ext| lower_cmd.ends_with(ext));

    if command.contains(['/', '\\', ':']) {
        let p = std::path::PathBuf::from(command);
        if !has_known_ext && !p.is_file() {
            for ext in &exts {
                let candidate = std::path::PathBuf::from(format!("{command}{ext}"));
                if candidate.is_file() {
                    return candidate;
                }
            }
        }
        return p;
    }

    if let Some(path_os) = lookup_env_ci(env, "PATH") {
        for dir in std::env::split_paths(&path_os) {
            if dir.as_os_str().is_empty() {
                continue;
            }
            if has_known_ext {
                let candidate = dir.join(command);
                if candidate.is_file() {
                    return candidate;
                }
            } else {
                for ext in &exts {
                    let candidate = dir.join(format!("{command}{ext}"));
                    if candidate.is_file() {
                        return candidate;
                    }
                }
                if Path::new(command).extension().is_some() {
                    let candidate = dir.join(command);
                    if candidate.is_file() {
                        return candidate;
                    }
                }
            }
        }
    }

    std::path::PathBuf::from(command)
}

#[cfg(windows)]
fn quote_cmd_arg(arg: &str) -> anyhow::Result<String> {
    if arg.chars().any(|c| matches!(c, '\0' | '\r' | '\n')) {
        anyhow::bail!("MCP stdio command/argument contains unsupported control character");
    }
    if arg.is_empty() {
        return Ok("\"\"".to_string());
    }
    if arg.bytes().all(|b| {
        b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'/' | b'\\' | b':' | b'@')
    }) {
        return Ok(arg.to_string());
    }

    let mut out = String::with_capacity(arg.len() + 8);
    let mut in_quotes = false;
    let mut backslashes = 0usize;

    let open_quotes = |out: &mut String, in_quotes: &mut bool| {
        if !*in_quotes {
            out.push('"');
            *in_quotes = true;
        }
    };
    let close_quotes = |out: &mut String, in_quotes: &mut bool| {
        if *in_quotes {
            out.push('"');
            *in_quotes = false;
        }
    };

    for ch in arg.chars() {
        match ch {
            '\\' => {
                backslashes += 1;
            }
            '"' => {
                close_quotes(&mut out, &mut in_quotes);
                for _ in 0..(backslashes * 2 + 1) {
                    out.push('\\');
                }
                backslashes = 0;
                out.push_str("^^^\"");
            }
            '%' => {
                if backslashes > 0 {
                    open_quotes(&mut out, &mut in_quotes);
                    for _ in 0..(backslashes * 2) {
                        out.push('\\');
                    }
                    backslashes = 0;
                }
                close_quotes(&mut out, &mut in_quotes);
                out.push_str("^%");
            }
            _ => {
                open_quotes(&mut out, &mut in_quotes);
                for _ in 0..backslashes {
                    out.push('\\');
                }
                backslashes = 0;
                out.push(ch);
            }
        }
    }

    if backslashes > 0 {
        open_quotes(&mut out, &mut in_quotes);
        for _ in 0..(backslashes * 2) {
            out.push('\\');
        }
    }
    close_quotes(&mut out, &mut in_quotes);
    Ok(out)
}

#[cfg(windows)]
fn build_stdio_command(command: &str, args: &[String], env: &HashMap<String, String>) -> anyhow::Result<Command> {
    let resolved = resolve_windows_command(command, env);
    let ext = resolved
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase());
    if matches!(ext.as_deref(), Some("cmd" | "bat")) {
        use std::os::windows::process::CommandExt;
        let cmd_exe = std::env::var("SystemRoot")
            .map(|r| format!("{r}\\System32\\cmd.exe"))
            .unwrap_or_else(|_| "cmd.exe".to_string());
        let resolved_str = resolved.to_string_lossy();
        let mut parts = Vec::with_capacity(args.len() + 1);
        parts.push(quote_cmd_arg(&resolved_str)?);
        for arg in args {
            parts.push(quote_cmd_arg(arg)?);
        }
        let inner = parts.join(" ");
        let mut cmd = Command::new(cmd_exe);
        cmd.args(["/d", "/s", "/v:off", "/c"]);
        cmd.as_std_mut().raw_arg(format!("\"{inner}\""));
        Ok(cmd)
    } else {
        let mut cmd = Command::new(resolved);
        cmd.args(args);
        Ok(cmd)
    }
}

pub struct StdioTransport {
    stdin_tx: std::sync::Mutex<Option<mpsc::Sender<StdinWriteMsg>>>,
    writer_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    stdout: Mutex<Option<BufReader<Box<dyn AsyncRead + Unpin + Send>>>>,
    #[cfg(windows)]
    stdout_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    partial_line: Mutex<Vec<u8>>,
    child: Mutex<Option<Child>>,
    #[cfg(any(unix, windows))]
    process_tree: std::sync::Mutex<Option<ProcessTreeGuard>>,
    #[cfg(windows)]
    sandboxed_child: std::sync::Mutex<Option<Arc<mehh_sandbox::backend::windows::WindowsSandboxedChild>>>,
    sandbox_status: Option<mehh_sandbox::SandboxStatus>,
    proxy_guard: std::sync::Mutex<Option<mehh_sandbox::SandboxNetworkProxy>>,
    sandbox_cleanup: std::sync::Mutex<Option<mehh_sandbox::SandboxCleanupGuard>>,
    owned_temp_cwd: std::sync::Mutex<Option<std::path::PathBuf>>,
    stderr_tail: Arc<Mutex<VecDeque<u8>>>,
    stderr_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    #[cfg(windows)]
    reader_threads: std::sync::Mutex<Vec<std::thread::JoinHandle<()>>>,
    max_message_bytes: usize,
    #[cfg(windows)]
    seen_valid_message: AtomicBool,
    closed: AtomicBool,
    closed_token: tokio_util::sync::CancellationToken,
}

#[cfg(windows)]
fn build_windows_raw_stdio_cmdline(
    command: &str,
    args: &[String],
    env: &HashMap<String, String>,
) -> anyhow::Result<(String, Vec<String>, Option<String>)> {
    let resolved = resolve_windows_command(command, env);
    let ext = resolved
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase());
    if matches!(ext.as_deref(), Some("cmd" | "bat")) {
        let cmd_exe = std::env::var("SystemRoot")
            .map(|r| format!("{r}\\System32\\cmd.exe"))
            .unwrap_or_else(|_| "cmd.exe".to_string());
        let resolved_str = resolved.to_string_lossy();
        let mut parts = Vec::with_capacity(args.len() + 1);
        parts.push(quote_cmd_arg(&resolved_str)?);
        for arg in args {
            parts.push(quote_cmd_arg(arg)?);
        }
        let inner = parts.join(" ");
        let raw_cmdline = format!("\"{cmd_exe}\" /d /s /v:off /c \"{inner}\"");
        Ok((cmd_exe, Vec::new(), Some(raw_cmdline)))
    } else {
        Ok((
            resolved.to_string_lossy().into_owned(),
            args.to_vec(),
            None,
        ))
    }
}

struct TempDirCleanup(Option<std::path::PathBuf>);

impl Drop for TempDirCleanup {
    fn drop(&mut self) {
        if let Some(dir) = self.0.take() {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

const MCP_TEMP_DIR_MAX_AGE: Duration = Duration::from_secs(600);

fn prune_stale_mcp_dirs_in_at(base: &Path, max_age: Duration, now: std::time::SystemTime) {
    let Ok(entries) = std::fs::read_dir(base) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if !name.to_string_lossy().starts_with("mehh-mcp-") {
            continue;
        }
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if !ft.is_dir() {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        let Ok(modified) = meta.modified() else {
            continue;
        };
        if now
            .duration_since(modified)
            .is_ok_and(|age| age > max_age)
        {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

fn prepare_mcp_sandbox_cwd_in(
    cwd: Option<&Path>,
    temp_base: &Path,
) -> anyhow::Result<(std::path::PathBuf, Option<std::path::PathBuf>)> {
    match cwd {
        Some(c) => Ok((c.to_path_buf(), None)),
        None => {
            prune_stale_mcp_dirs_in_at(
                temp_base,
                MCP_TEMP_DIR_MAX_AGE,
                std::time::SystemTime::now(),
            );
            let parent = temp_base.join(format!("mehh-mcp-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&parent)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o700))?;
            }
            let dir = parent.join("mehh-mcp-cwd");
            std::fs::create_dir_all(&dir)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
            }
            Ok((dir, Some(parent)))
        }
    }
}

fn prepare_mcp_sandbox_cwd(
    cwd: Option<&Path>,
) -> anyhow::Result<(std::path::PathBuf, Option<std::path::PathBuf>)> {
    prepare_mcp_sandbox_cwd_in(cwd, &std::env::temp_dir())
}

#[cfg(unix)]
fn is_bwrap_program(program: &str) -> bool {
    Path::new(program)
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n == "bwrap")
}

#[cfg(unix)]
fn inject_bwrap_setenv(
    args: &mut Vec<String>,
    env: &HashMap<String, String>,
    sandbox_extra_env: &[(String, String)],
    strip_proxy_env: bool,
) {
    let mut injected = Vec::with_capacity(env.len() * 3);
    for (k, v) in env {
        if is_dangerous_wrapper_env_key(k) {
            continue;
        }
        if strip_proxy_env && is_proxy_env_key(k) {
            continue;
        }
        if sandbox_extra_env
            .iter()
            .any(|(ek, _)| ek.eq_ignore_ascii_case(k))
        {
            continue;
        }
        injected.push("--setenv".to_string());
        injected.push(k.clone());
        injected.push(v.clone());
    }
    if injected.is_empty() {
        return;
    }
    if let Some(sep_idx) = args.iter().position(|a| a == "--") {
        args.splice(sep_idx..sep_idx, injected);
    }
}

impl StdioTransport {
    /// Returns the recorded sandbox enforcement status when spawned via `spawn_sandboxed`.
    pub fn sandbox_status(&self) -> Option<&mehh_sandbox::SandboxStatus> {
        self.sandbox_status.as_ref()
    }

    /// Spawns a child process with standard I/O pipes.
    pub fn spawn(
        command: &str,
        args: &[String],
        env: &HashMap<String, String>,
        cwd: Option<&Path>,
    ) -> anyhow::Result<Self> {
        Self::spawn_tokio_inner(command, args, env, cwd, &[], None, None, false, false)
    }

    /// Spawns a sandboxed MCP stdio server enforcing filesystem/process/network isolation
    /// and scrubbing inherited host credentials before applying declared `env`.
    pub async fn spawn_sandboxed(
        command: &str,
        args: &[String],
        env: &HashMap<String, String>,
        cwd: Option<&Path>,
        sandbox_config: &mehh_sandbox::SandboxConfig,
    ) -> anyhow::Result<Self> {
        let mut proxy_guard: Option<mehh_sandbox::SandboxNetworkProxy> = None;
        if sandbox_config.policy != mehh_sandbox::SandboxPolicy::DangerFullAccess
            && sandbox_config.network == mehh_sandbox::NetworkMode::Allowlist
        {
            let policy = mehh_sandbox::ProxyPolicy {
                mode: mehh_sandbox::NetworkMode::Allowlist,
                allowed_domains: sandbox_config.allowed_domains.clone(),
                denied_domains: sandbox_config.denied_domains.clone(),
                allow_private_ips: false,
                ip_validator: Some(Arc::new(|ip| !mehh_ai::http_safety::is_private_or_local_ip(ip))),
                max_concurrent_conns: 64,
                ..Default::default()
            };
            let p = mehh_sandbox::SandboxNetworkProxy::start_for_sandbox(
                sandbox_config,
                policy,
                "mehh-mcp-sb",
            )
            .await
            .map_err(|e| anyhow::anyhow!("MCP sandbox proxy setup failed: {e}"))?;
            proxy_guard = Some(p);
        }

        if sandbox_config.policy == mehh_sandbox::SandboxPolicy::DangerFullAccess {
            return Self::spawn_tokio_inner(
                command,
                args,
                env,
                cwd,
                &[],
                Some(mehh_sandbox::SandboxStatus::degraded(
                    "DangerFullAccess: sandbox disabled by user",
                )),
                proxy_guard,
                false,
                false,
            );
        }

        let strip_proxy_env = sandbox_config.network != mehh_sandbox::NetworkMode::Full;
        let (effective_cwd, owned_temp_cwd) = prepare_mcp_sandbox_cwd(cwd)?;
        let mut cwd_cleanup = TempDirCleanup(owned_temp_cwd);
        let cfg_owned = sandbox_config.clone();
        let cwd_for_plan = effective_cwd.clone();
        let proxy_args = mehh_sandbox::ProxyPlanArgs::from_proxy(proxy_guard.as_ref());

        #[cfg(windows)]
        if sandbox_config.backend != mehh_sandbox::SandboxBackendPreference::None {
            use std::ffi::{OsStr, OsString};

            let cmd_owned = command.to_string();
            let args_owned = args.to_vec();
            let env_owned = env.clone();
            let sb_child = tokio::task::spawn_blocking(move || {
                let (prog, prog_args, raw_command_line) =
                    build_windows_raw_stdio_cmdline(&cmd_owned, &args_owned, &env_owned)?;
                let plan = mehh_sandbox::build_sandbox_plan(
                    &cfg_owned,
                    cwd_for_plan.as_path(),
                    proxy_args,
                );
                let prepared = plan
                    .prepare()
                    .map_err(|e| anyhow::anyhow!("MCP sandbox prepare failed: {e}"))?;
                let explicit_env: Vec<(String, String)> = env_owned
                    .iter()
                    .filter(|(k, _)| !(strip_proxy_env && is_proxy_env_key(k)))
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect();
                let os_args: Vec<OsString> = prog_args.iter().map(OsString::from).collect();
                mehh_sandbox::backend::windows::spawn_windows_sandboxed(
                    OsStr::new(&prog),
                    &os_args,
                    &plan,
                    &prepared,
                    &mehh_sandbox::backend::windows::WindowsSpawnOptions {
                        limits: Default::default(),
                        stdin_pipe: true,
                        explicit_env,
                        raw_command_line,
                    },
                )
                .map_err(|e| {
                    anyhow::anyhow!("Failed to spawn sandboxed MCP process '{cmd_owned}': {e}")
                })
            })
            .await
            .context("MCP sandbox spawn task panicked")??;
            if let Some(reason) = sb_child.status().degraded_reason() {
                tracing::warn!(server_cmd = %command, "MCP stdio sandbox degraded: {reason}");
            }
            let transport = Self::wrap_windows_sandboxed_child(sb_child, proxy_guard);
            if let Some(dir) = cwd_cleanup.0.take() {
                if let Ok(mut guard) = transport.owned_temp_cwd.lock() {
                    *guard = Some(dir);
                }
            }
            return Ok(transport);
        }

        let cmd_owned = command.to_string();
        let args_owned = args.to_vec();
        let mut inv = tokio::task::spawn_blocking(move || {
            let plan =
                mehh_sandbox::build_sandbox_plan(&cfg_owned, cwd_for_plan.as_path(), proxy_args);
            mehh_sandbox::wrap(&plan, &cmd_owned, &args_owned)
                .map_err(|e| anyhow::anyhow!("MCP sandbox wrap failed: {e}"))
        })
        .await
        .context("MCP sandbox wrap task panicked")??;
        if let Some(reason) = inv.status.degraded_reason() {
            tracing::warn!(server_cmd = %command, "MCP stdio sandbox degraded: {reason}");
        }
        let cleanup_guard = inv.take_cleanup_guard();
        let wrapper_used = inv.status.is_enforced() || inv.program != command;
        #[cfg(unix)]
        let (spawn_env_owned, use_empty_wrapper_env) = if is_bwrap_program(&inv.program) {
            inject_bwrap_setenv(&mut inv.args, env, &inv.extra_env, strip_proxy_env);
            (HashMap::new(), true)
        } else {
            (HashMap::new(), false)
        };
        #[cfg(unix)]
        let spawn_env_ref = if use_empty_wrapper_env {
            &spawn_env_owned
        } else {
            env
        };
        #[cfg(not(unix))]
        let spawn_env_ref = env;

        let transport = Self::spawn_tokio_inner(
            &inv.program,
            &inv.args,
            spawn_env_ref,
            Some(inv.cwd.as_path()),
            &inv.extra_env,
            Some(inv.status),
            proxy_guard,
            wrapper_used,
            strip_proxy_env,
        )?;
        if let Some(cg) = cleanup_guard {
            if let Ok(mut guard) = transport.sandbox_cleanup.lock() {
                *guard = Some(cg);
            }
        }
        if let Some(dir) = cwd_cleanup.0.take() {
            if let Ok(mut guard) = transport.owned_temp_cwd.lock() {
                *guard = Some(dir);
            }
        }
        Ok(transport)
    }

    #[cfg(windows)]
    fn wrap_windows_sandboxed_child(
        mut sb_child: mehh_sandbox::backend::windows::WindowsSandboxedChild,
        proxy_guard: Option<mehh_sandbox::SandboxNetworkProxy>,
    ) -> Self {
        use std::io::{Read, Write};

        let sandbox_status = Some(sb_child.status().clone());
        let stdin_file = sb_child.take_stdin();
        let stdout_file = sb_child.take_stdout();
        let stderr_file = sb_child.take_stderr();
        let sb_arc = Arc::new(sb_child);

        let (stdin_tx, writer_task) = if let Some(mut child_stdin) = stdin_file {
            let (tx, mut rx) = mpsc::channel::<StdinWriteMsg>(64);
            let handle = tokio::task::spawn_blocking(move || {
                while let Some((bytes, ack)) = rx.blocking_recv() {
                    let res = child_stdin
                        .write_all(&bytes)
                        .and_then(|_| child_stdin.flush())
                        .map_err(anyhow::Error::from);
                    let failed = res.is_err();
                    let _ = ack.send(res);
                    if failed {
                        break;
                    }
                }
            });
            (Some(tx), Some(handle))
        } else {
            (None, None)
        };

        let mut reader_threads = Vec::new();
        let (stdout, stdout_task) = if let Some(mut out_file) = stdout_file {
            let (mut duplex_w, duplex_r) = tokio::io::duplex(64 * 1024);
            let (tx, mut rx) = mpsc::channel::<Vec<u8>>(64);
            let out_jh = std::thread::spawn(move || {
                let mut buf = [0u8; 4096];
                while let Ok(n) = out_file.read(&mut buf) {
                    if n == 0 {
                        break;
                    }
                    if tx.blocking_send(buf[..n].to_vec()).is_err() {
                        break;
                    }
                }
            });
            reader_threads.push(out_jh);
            let task = tokio::spawn(async move {
                while let Some(chunk) = rx.recv().await {
                    if duplex_w.write_all(&chunk).await.is_err() {
                        break;
                    }
                }
                let _ = duplex_w.shutdown().await;
            });
            let boxed: Box<dyn AsyncRead + Unpin + Send> = Box::new(duplex_r);
            (Some(BufReader::new(boxed)), Some(task))
        } else {
            (None, None)
        };

        let stderr_tail = Arc::new(Mutex::new(VecDeque::new()));
        let stderr_task = if let Some(mut err_file) = stderr_file {
            let tail_clone = stderr_tail.clone();
            let (tx, mut rx) = mpsc::channel::<Vec<u8>>(32);
            let err_jh = std::thread::spawn(move || {
                let mut buf = [0u8; 4096];
                while let Ok(n) = err_file.read(&mut buf) {
                    if n == 0 {
                        break;
                    }
                    if tx.blocking_send(buf[..n].to_vec()).is_err() {
                        break;
                    }
                }
            });
            reader_threads.push(err_jh);
            Some(tokio::spawn(async move {
                while let Some(chunk) = rx.recv().await {
                    let mut tail = tail_clone.lock().await;
                    for b in chunk {
                        if tail.len() >= DEFAULT_MAX_STDERR_BYTES {
                            tail.pop_front();
                        }
                        tail.push_back(b);
                    }
                }
            }))
        } else {
            None
        };

        Self {
            stdin_tx: std::sync::Mutex::new(stdin_tx),
            writer_task: Mutex::new(writer_task),
            stdout: Mutex::new(stdout),
            stdout_task: Mutex::new(stdout_task),
            partial_line: Mutex::new(Vec::new()),
            child: Mutex::new(None),
            #[cfg(any(unix, windows))]
            process_tree: std::sync::Mutex::new(None),
            sandboxed_child: std::sync::Mutex::new(Some(sb_arc)),
            sandbox_status,
            proxy_guard: std::sync::Mutex::new(proxy_guard),
            sandbox_cleanup: std::sync::Mutex::new(None),
            owned_temp_cwd: std::sync::Mutex::new(None),
            stderr_tail,
            stderr_task: Mutex::new(stderr_task),
            reader_threads: std::sync::Mutex::new(reader_threads),
            max_message_bytes: DEFAULT_MAX_MESSAGE_BYTES,
            #[cfg(windows)]
            seen_valid_message: AtomicBool::new(false),
            closed: AtomicBool::new(false),
            closed_token: tokio_util::sync::CancellationToken::new(),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn spawn_tokio_inner(
        command: &str,
        args: &[String],
        env: &HashMap<String, String>,
        cwd: Option<&Path>,
        sandbox_extra_env: &[(String, String)],
        sandbox_status: Option<mehh_sandbox::SandboxStatus>,
        proxy_guard: Option<mehh_sandbox::SandboxNetworkProxy>,
        is_wrapper_process: bool,
        strip_proxy_env: bool,
    ) -> anyhow::Result<Self> {
        #[cfg(windows)]
        let mut cmd = build_stdio_command(command, args, env)?;
        #[cfg(not(windows))]
        let mut cmd = {
            let mut c = Command::new(command);
            c.args(args);
            c
        };
        if let Some(c) = cwd {
            cmd.current_dir(c);
        }
        // Scrub inherited secret-shaped (and when launching a sandbox wrapper,
        // dangerous dynamic-loader / proxy) variables first; declared cfg.env values
        // are applied next, and sandbox proxy vars are applied last so configs cannot bypass Allowlist proxies.
        for (key, val) in std::env::vars_os() {
            let k_str = key.to_string_lossy();
            if mehh_sandbox::is_secret_env_entry(&k_str, &val.to_string_lossy())
                || (is_wrapper_process && is_dangerous_wrapper_env_key(&k_str))
                || ((strip_proxy_env || !sandbox_extra_env.is_empty()) && is_proxy_env_key(&k_str))
            {
                cmd.env_remove(&key);
            }
        }
        for (k, v) in env {
            if is_wrapper_process && is_dangerous_wrapper_env_key(k) {
                continue;
            }
            if (strip_proxy_env || !sandbox_extra_env.is_empty()) && is_proxy_env_key(k) {
                continue;
            }
            cmd.env(k, v);
        }
        for (k, v) in sandbox_extra_env {
            cmd.env(k, v);
        }
        cmd.stdin(std::process::Stdio::piped());
        cmd.stdout(std::process::Stdio::piped());
        cmd.stderr(std::process::Stdio::piped());
        cmd.kill_on_drop(true);
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            cmd.as_std_mut().process_group(0);
        }

        let mut child = cmd
            .spawn()
            .with_context(|| format!("Failed to spawn MCP process '{command}'"))?;
        #[cfg(any(unix, windows))]
        let process_tree = std::sync::Mutex::new(Some(ProcessTreeGuard::new(&child)));

        let stdin = child.stdin.take();
        let stdout = child.stdout.take().map(|out| {
            let boxed: Box<dyn AsyncRead + Unpin + Send> = Box::new(out);
            BufReader::new(boxed)
        });
        let stderr = child.stderr.take();

        // Dedicated writer task makes `send()` cancel-safe: once a framed line is
        // handed to the channel, cancelling the caller's future never leaves a
        // half-written JSON line on the pipe.
        let (stdin_tx, writer_task) = if let Some(mut child_stdin) = stdin {
            let (tx, mut rx) = mpsc::channel::<StdinWriteMsg>(64);
            let handle = tokio::spawn(async move {
                while let Some((bytes, ack)) = rx.recv().await {
                    let res = async {
                        child_stdin.write_all(&bytes).await?;
                        child_stdin.flush().await?;
                        Ok::<(), anyhow::Error>(())
                    }
                    .await;
                    let failed = res.is_err();
                    let _ = ack.send(res);
                    if failed {
                        break;
                    }
                }
            });
            (Some(tx), Some(handle))
        } else {
            (None, None)
        };

        let stderr_tail = Arc::new(Mutex::new(VecDeque::new()));

        let stderr_task = if let Some(mut err_reader) = stderr {
            let tail_clone = stderr_tail.clone();
            Some(tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                while let Ok(n) = err_reader.read(&mut buf).await {
                    if n == 0 {
                        break;
                    }
                    let mut tail = tail_clone.lock().await;
                    for &b in &buf[..n] {
                        if tail.len() >= DEFAULT_MAX_STDERR_BYTES {
                            tail.pop_front();
                        }
                        tail.push_back(b);
                    }
                }
            }))
        } else {
            None
        };

        Ok(Self {
            stdin_tx: std::sync::Mutex::new(stdin_tx),
            writer_task: Mutex::new(writer_task),
            stdout: Mutex::new(stdout),
            #[cfg(windows)]
            stdout_task: Mutex::new(None),
            partial_line: Mutex::new(Vec::new()),
            child: Mutex::new(Some(child)),
            #[cfg(any(unix, windows))]
            process_tree,
            #[cfg(windows)]
            sandboxed_child: std::sync::Mutex::new(None),
            sandbox_status,
            proxy_guard: std::sync::Mutex::new(proxy_guard),
            sandbox_cleanup: std::sync::Mutex::new(None),
            owned_temp_cwd: std::sync::Mutex::new(None),
            stderr_tail,
            stderr_task: Mutex::new(stderr_task),
            #[cfg(windows)]
            reader_threads: std::sync::Mutex::new(Vec::new()),
            max_message_bytes: DEFAULT_MAX_MESSAGE_BYTES,
            #[cfg(windows)]
            seen_valid_message: AtomicBool::new(false),
            closed: AtomicBool::new(false),
            closed_token: tokio_util::sync::CancellationToken::new(),
        })
    }

    /// Returns the captured tail of stderr as a lossy UTF-8 string.
    pub async fn stderr_tail(&self) -> String {
        let tail = self.stderr_tail.lock().await;
        let bytes: Vec<u8> = tail.iter().copied().collect();
        String::from_utf8_lossy(&bytes).to_string()
    }

    #[cfg(windows)]
    async fn windows_early_crash_error(&self) -> Option<anyhow::Error> {
        if self.closed.load(Ordering::SeqCst)
            || self.closed_token.is_cancelled()
            || self.seen_valid_message.load(Ordering::Relaxed)
        {
            return None;
        }
        let sb = self
            .sandboxed_child
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()?;
        let (exit_res, diag) = tokio::task::spawn_blocking(move || {
            let exit = sb.wait_timeout(200);
            (exit, sb.diagnostic_context().to_string())
        })
        .await
        .ok()?;
        if let Ok(Some(code)) = exit_res {
            if code == mehh_sandbox::STATUS_DLL_INIT_FAILED as u32 {
                return Some(anyhow::anyhow!(
                    "Sandboxed MCP child exited during initialization (0xC0000142 / STATUS_DLL_INIT_FAILED; {diag})"
                ));
            }
        }
        None
    }
}

impl Drop for StdioTransport {
    fn drop(&mut self) {
        self.closed.store(true, Ordering::SeqCst);
        self.closed_token.cancel();
        if let Ok(mut guard) = self.stdin_tx.lock() {
            let _ = guard.take();
        }
        if let Some(handle) = self.writer_task.get_mut().take() {
            handle.abort();
        }
        #[cfg(windows)]
        if let Some(handle) = self.stdout_task.get_mut().take() {
            handle.abort();
        }
        if let Some(handle) = self.stderr_task.get_mut().take() {
            handle.abort();
        }
        #[cfg(any(unix, windows))]
        if let Ok(mut guard) = self.process_tree.lock() {
            if let Some(mut pt) = guard.take() {
                pt.kill_now();
            }
        }
        #[cfg(windows)]
        if let Ok(mut guard) = self.sandboxed_child.lock() {
            if let Some(sb) = guard.take() {
                sb.terminate();
            }
        }
        if let Ok(mut guard) = self.proxy_guard.lock() {
            if let Some(proxy) = guard.take() {
                proxy.shutdown();
            }
        }
        if let Ok(mut guard) = self.sandbox_cleanup.lock() {
            let _ = guard.take();
        }
        if let Ok(mut guard) = self.owned_temp_cwd.lock() {
            if let Some(dir) = guard.take() {
                let attempts = if cfg!(windows) { 3 } else { 1 };
                for attempt in 0..attempts {
                    match std::fs::remove_dir_all(&dir) {
                        Ok(()) => break,
                        Err(_) if attempt + 1 < attempts => {
                            std::thread::sleep(Duration::from_millis(20));
                        }
                        Err(_) => break,
                    }
                }
            }
        }
    }
}

#[async_trait]
impl McpTransport for StdioTransport {
    async fn send(&self, msg: JsonRpcMessage) -> anyhow::Result<()> {
        if self.closed.load(Ordering::SeqCst) || self.closed_token.is_cancelled() {
            anyhow::bail!("Stdio transport is closed");
        }
        let tx = {
            let guard = self
                .stdin_tx
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.clone()
        }
        .ok_or_else(|| anyhow::anyhow!("Process stdin is unavailable or closed"))?;

        let mut bytes = serde_json::to_vec(&msg)?;
        bytes.push(b'\n');

        let (ack_tx, ack_rx) = tokio::sync::oneshot::channel();
        let write_res: anyhow::Result<()> = async {
            tokio::select! {
                res = tx.send((bytes, ack_tx)) => {
                    res.map_err(|_| anyhow::anyhow!("Process stdin writer task is closed"))?;
                }
                _ = self.closed_token.cancelled() => {
                    anyhow::bail!("Stdio transport is closed");
                }
            }
            tokio::select! {
                biased;
                _ = self.closed_token.cancelled() => anyhow::bail!("Stdio transport is closed"),
                ack_res = ack_rx => {
                    ack_res.map_err(|_| anyhow::anyhow!("Process stdin writer task dropped"))?
                }
            }
        }
        .await;
        if let Err(err) = write_res {
            #[cfg(windows)]
            if let Some(crash_err) = self.windows_early_crash_error().await {
                return Err(crash_err);
            }
            return Err(err);
        }
        Ok(())
    }

    async fn recv(&self) -> Option<anyhow::Result<JsonRpcMessage>> {
        if self.closed.load(Ordering::SeqCst) || self.closed_token.is_cancelled() {
            return None;
        }
        let mut stdout_guard = tokio::select! {
            guard = self.stdout.lock() => guard,
            _ = self.closed_token.cancelled() => return None,
        };
        let reader = stdout_guard.as_mut()?;
        let mut partial = self.partial_line.lock().await;

        loop {
            let line_res = tokio::select! {
                res = read_bounded_line(reader, &mut partial, self.max_message_bytes) => res,
                _ = self.closed_token.cancelled() => {
                    partial.clear();
                    let _ = stdout_guard.take();
                    return None;
                }
            };
            match line_res {
                Ok(None) => {
                    partial.clear();
                    let _ = stdout_guard.take();
                    drop(partial);
                    drop(stdout_guard);
                    #[cfg(windows)]
                    if let Some(err) = self.windows_early_crash_error().await {
                        return Some(Err(err));
                    }
                    return None;
                }
                Ok(Some(bytes)) => {
                    let line = match std::str::from_utf8(&bytes) {
                        Ok(s) => s,
                        Err(e) => {
                            return Some(Err(anyhow::anyhow!(
                                "MCP child stdout contained invalid UTF-8: {e}"
                            )));
                        }
                    };
                    let trimmed = line.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    match serde_json::from_str::<JsonRpcMessage>(trimmed) {
                        Ok(msg) => {
                            #[cfg(windows)]
                            self.seen_valid_message.store(true, Ordering::Relaxed);
                            return Some(Ok(msg));
                        }
                        Err(e) => {
                            return Some(Err(anyhow::anyhow!(
                                "Failed to parse JSON-RPC line from child stdout: {e}"
                            )))
                        }
                    }
                }
                Err(e) => {
                    partial.clear();
                    // Drop stdout reader on framing/size error so partial giant frames are not re-parsed.
                    let _ = stdout_guard.take();
                    return Some(Err(e));
                }
            }
        }
    }

    async fn close(&self) -> anyhow::Result<()> {
        if self.closed.swap(true, Ordering::SeqCst) {
            return Ok(());
        }
        self.closed_token.cancel();
        {
            let mut guard = self
                .stdin_tx
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let _ = guard.take(); // Drops channel sender, causing writer task to drop stdin and signal EOF
        }
        if let Some(mut handle) = self.writer_task.lock().await.take() {
            if tokio::time::timeout(Duration::from_millis(100), &mut handle)
                .await
                .is_err()
            {
                handle.abort();
            }
        }
        if let Some(handle) = self.stderr_task.lock().await.take() {
            handle.abort();
        }
        #[cfg(windows)]
        if let Some(handle) = self.stdout_task.lock().await.take() {
            handle.abort();
        }
        {
            let _ = self.stdout.lock().await.take();
        }
        {
            let mut child_guard = self.child.lock().await;
            #[cfg(any(unix, windows))]
            let mut pt_guard = self
                .process_tree
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .take();
            if let Some(mut child) = child_guard.take() {
                // Give the process a short grace period to exit after stdin EOF.
                let exited_cleanly = matches!(
                    tokio::time::timeout(Duration::from_millis(500), child.wait()).await,
                    Ok(Ok(_))
                );
                #[cfg(any(unix, windows))]
                if let Some(mut pt) = pt_guard.take() {
                    let fallback_pid = pt.try_kill_kernel();
                    if !exited_cleanly {
                        #[cfg(windows)]
                        if let Some(pid) = fallback_pid {
                            use std::os::windows::process::CommandExt;
                            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
                            let taskkill_bin = std::env::var("SystemRoot")
                                .map(|r| format!("{r}\\System32\\taskkill.exe"))
                                .unwrap_or_else(|_| "taskkill".to_string());
                            let mut tk = Command::new(taskkill_bin);
                            tk.args(["/PID", &pid.to_string(), "/T", "/F"])
                                .stdin(std::process::Stdio::null())
                                .stdout(std::process::Stdio::null())
                                .stderr(std::process::Stdio::null());
                            tk.as_std_mut().creation_flags(CREATE_NO_WINDOW);
                            let _ = tk.status().await;
                        }
                        #[cfg(not(windows))]
                        let _ = fallback_pid;
                    }
                    pt.disarm();
                }
                if !exited_cleanly {
                    let _ = child.start_kill();
                    let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
                }
            } else {
                #[cfg(any(unix, windows))]
                if let Some(mut pt) = pt_guard.take() {
                    pt.kill_now();
                }
            }
        }
        #[cfg(windows)]
        {
            struct TerminateOnDrop(Option<Arc<mehh_sandbox::backend::windows::WindowsSandboxedChild>>);
            impl Drop for TerminateOnDrop {
                fn drop(&mut self) {
                    if let Some(sb) = self.0.take() {
                        sb.terminate();
                    }
                }
            }

            let sb_opt = self
                .sandboxed_child
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .take();
            if let Some(sb) = sb_opt {
                let mut sb_guard = TerminateOnDrop(Some(Arc::clone(&sb)));
                let sb_wait = Arc::clone(&sb);
                let _ = tokio::task::spawn_blocking(move || sb_wait.wait_timeout(500)).await;
                sb.terminate();
                let sb_term = Arc::clone(&sb);
                let _ = tokio::task::spawn_blocking(move || {
                    let _ = sb_term.wait_timeout(200);
                    sb_term.wait_job_empty_timeout(300);
                })
                .await;
                sb_guard.0 = None;
            }
            let threads: Vec<_> = self
                .reader_threads
                .lock()
                .map(|mut g| std::mem::take(&mut *g))
                .unwrap_or_default();
            if !threads.is_empty() {
                let _ = tokio::time::timeout(
                    Duration::from_millis(500),
                    tokio::task::spawn_blocking(move || {
                        for jh in threads {
                            let _ = jh.join();
                        }
                    }),
                )
                .await;
            }
        }
        if let Ok(mut guard) = self.proxy_guard.lock() {
            if let Some(proxy) = guard.take() {
                proxy.shutdown();
            }
        }
        if let Ok(mut guard) = self.sandbox_cleanup.lock() {
            let _ = guard.take();
        }
        let temp_dir = self
            .owned_temp_cwd
            .lock()
            .ok()
            .and_then(|mut guard| guard.take());
        if let Some(dir) = temp_dir {
            let _ = tokio::task::spawn_blocking(move || {
                let attempts = if cfg!(windows) { 5 } else { 1 };
                for attempt in 0..attempts {
                    match std::fs::remove_dir_all(&dir) {
                        Ok(()) => break,
                        Err(_) if attempt + 1 < attempts => {
                            std::thread::sleep(Duration::from_millis(50));
                        }
                        Err(_) => break,
                    }
                }
            })
            .await;
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// StreamableHttpTransport
// ---------------------------------------------------------------------------

async fn send_incoming_or_closed(
    tx: &mpsc::Sender<anyhow::Result<JsonRpcMessage>>,
    closed: &tokio_util::sync::CancellationToken,
    item: anyhow::Result<JsonRpcMessage>,
) -> bool {
    tokio::select! {
        biased;
        _ = closed.cancelled() => false,
        res = tx.send(item) => res.is_ok(),
    }
}

async fn forward_sse_events(
    events: Vec<mehh_ai::sse::SseEvent>,
    tx: &mpsc::Sender<anyhow::Result<JsonRpcMessage>>,
    closed: &tokio_util::sync::CancellationToken,
    tracked_request_id: Option<&serde_json::Value>,
    delivered_response: &mut bool,
) -> bool {
    for ev in events {
        if ev.data.trim().is_empty() {
            continue;
        }
        let item = serde_json::from_str::<JsonRpcMessage>(&ev.data)
            .map_err(|e| anyhow::anyhow!("Invalid JSON-RPC payload in MCP SSE event: {e}"));
        if let Ok(JsonRpcMessage::Response(ref resp)) = item {
            if let Some(req_id) = tracked_request_id {
                if crate::jsonrpc::id_to_key(&resp.id) == crate::jsonrpc::id_to_key(req_id) {
                    *delivered_response = true;
                }
            }
        }
        if !send_incoming_or_closed(tx, closed, item).await {
            return false;
        }
    }
    true
}

async fn emit_sse_stream_failure(
    tx: &mpsc::Sender<anyhow::Result<JsonRpcMessage>>,
    closed: &tokio_util::sync::CancellationToken,
    request_id: Option<serde_json::Value>,
    delivered_response: bool,
    reason: String,
) {
    if !delivered_response {
        if let Some(req_id) = request_id {
            let synthetic = crate::jsonrpc::JsonRpcResponse::error(req_id, -32000, reason, None);
            let _ =
                send_incoming_or_closed(tx, closed, Ok(JsonRpcMessage::Response(synthetic))).await;
            return;
        }
    }
    let _ = send_incoming_or_closed(tx, closed, Err(anyhow::anyhow!("{reason}"))).await;
}

/// Validates a Streamable HTTP MCP endpoint URL against SSRF rules (via `mehh_ai::http_safety`)
/// and rejects insecure non-loopback `http://` targets.
pub(crate) fn validate_mcp_http_url(raw: &str) -> anyhow::Result<reqwest::Url> {
    let url = mehh_ai::http_safety::normalize_and_validate_http_url(raw)
        .map_err(|e| anyhow::anyhow!("Invalid MCP HTTP URL: {e}"))?;
    mehh_ai::http_safety::check_url_host_policy(
        mehh_ai::http_safety::DnsPolicy::PublicAndLoopback,
        &url,
    )
    .map_err(|e| anyhow::anyhow!("MCP HTTP URL blocked by SSRF policy: {e}"))?;
    if url.scheme() == "http" {
        let host = mehh_ai::http_safety::normalized_url_host(&url)
            .ok_or_else(|| anyhow::anyhow!("MCP HTTP URL is missing a host"))?;
        if !mehh_ai::http_safety::is_loopback_host(&host) {
            anyhow::bail!(
                "Insecure non-loopback HTTP scheme rejected for MCP URL (use https:// or loopback http://)"
            );
        }
    }
    Ok(url)
}

fn percent_decode_str_lossy(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hi = (bytes[i + 1] as char).to_digit(16);
            let lo = (bytes[i + 2] as char).to_digit(16);
            if let (Some(h), Some(l)) = (hi, lo) {
                decoded.push(((h << 4) | l) as u8);
                i += 3;
                continue;
            }
        }
        decoded.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

fn is_secret_query_key(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    [
        "key",
        "token",
        "secret",
        "auth",
        "pass",
        "pwd",
        "sig",
        "credential",
        "api",
        "access",
        "jwt",
        "session",
        "bearer",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

fn extract_url_secrets(raw_url: &str) -> Vec<String> {
    let Ok(parsed) = reqwest::Url::parse(raw_url) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    if let Some(pw) = parsed.password() {
        if pw.len() >= 3 {
            out.push(pw.to_string());
        }
        let decoded = percent_decode_str_lossy(pw);
        if decoded.len() >= 3 && decoded != pw {
            out.push(decoded);
        }
    }
    for (k, val) in parsed.query_pairs() {
        if val.len() >= 20 || (val.len() >= 6 && is_secret_query_key(&k)) {
            out.push(val.into_owned());
        }
    }
    out
}

/// Streamable HTTP transport for remote MCP servers using POST, SSE streams, and session tracking.
pub struct StreamableHttpTransport {
    client: Result<reqwest::Client, String>,
    url: String,
    validated_url: Result<reqwest::Url, String>,
    url_secrets: Vec<String>,
    headers: HashMap<String, String>,
    sandbox_config: Option<Arc<std::sync::RwLock<mehh_sandbox::SandboxConfig>>>,
    request_timeout: Duration,
    sse_idle_timeout: Duration,
    session_id: Arc<RwLock<Option<String>>>,
    protocol_version: Arc<RwLock<Option<String>>>,
    auth_provider: Option<Arc<dyn McpBearerProvider>>,
    incoming_tx: mpsc::Sender<anyhow::Result<JsonRpcMessage>>,
    incoming_rx: Mutex<mpsc::Receiver<anyhow::Result<JsonRpcMessage>>>,
    sse_tasks: Arc<Mutex<Vec<tokio::task::JoinHandle<()>>>>,
    closed: AtomicBool,
    closed_token: tokio_util::sync::CancellationToken,
}

impl StreamableHttpTransport {
    /// Creates a new Streamable HTTP transport targeting the given endpoint URL,
    /// failing immediately if the URL violates SSRF/HTTPS policy or the HTTP client
    /// cannot be constructed.
    pub fn try_new(
        url: impl Into<String>,
        headers: HashMap<String, String>,
    ) -> anyhow::Result<Self> {
        let transport = Self::new(url, headers);
        if let Err(ref e) = transport.validated_url {
            anyhow::bail!("{e}");
        }
        if let Err(ref e) = transport.client {
            anyhow::bail!("{e}");
        }
        Ok(transport)
    }

    /// Creates a new Streamable HTTP transport targeting the given endpoint URL.
    /// Any invalid URL or client-construction error is retained and enforced
    /// fail-closed on every request.
    pub fn new(url: impl Into<String>, headers: HashMap<String, String>) -> Self {
        let (tx, rx) = mpsc::channel(256);
        let raw_url = url.into();
        let validated_url = validate_mcp_http_url(&raw_url).map_err(|e| e.to_string());
        let url_secrets = extract_url_secrets(&raw_url);
        let client = shared_mcp_http_client();
        Self {
            client,
            url: raw_url,
            validated_url,
            url_secrets,
            headers,
            sandbox_config: None,
            request_timeout: HTTP_REQUEST_TIMEOUT,
            sse_idle_timeout: SSE_IDLE_TIMEOUT,
            session_id: Arc::new(RwLock::new(None)),
            protocol_version: Arc::new(RwLock::new(None)),
            auth_provider: None,
            incoming_tx: tx,
            incoming_rx: Mutex::new(rx),
            sse_tasks: Arc::new(Mutex::new(Vec::new())),
            closed: AtomicBool::new(false),
            closed_token: tokio_util::sync::CancellationToken::new(),
        }
    }

    /// Enforces a static [`mehh_sandbox::SandboxConfig`] network policy on every HTTP request.
    pub fn with_sandbox_config(mut self, cfg: mehh_sandbox::SandboxConfig) -> Self {
        self.sandbox_config = Some(Arc::new(std::sync::RwLock::new(cfg)));
        self
    }

    fn check_sandbox_network_policy(&self, target_url: &reqwest::Url) -> anyhow::Result<()> {
        let Some(ref sb) = self.sandbox_config else {
            return Ok(());
        };
        let cfg = mehh_ai::read_recover(sb);
        let host = mehh_ai::http_safety::normalized_url_host(target_url).ok_or_else(|| {
            anyhow::anyhow!("MCP HTTP URL is missing a host for sandbox policy check")
        })?;
        mehh_sandbox::check_host_network_policy(&cfg, true, Some(&host), "MCP HTTP request")
            .map_err(|e| anyhow::anyhow!(e))
    }

    fn build_request_headers(
        &self,
        token: Option<&str>,
        session_id: Option<&str>,
        protocol_version: Option<&str>,
        is_post: bool,
    ) -> reqwest::header::HeaderMap {
        use reqwest::header::{HeaderMap, HeaderName, HeaderValue};

        let mut map = HeaderMap::new();
        for (k, v) in &self.headers {
            if token.is_some() && k.eq_ignore_ascii_case("authorization") {
                continue;
            }
            if let (Ok(name), Ok(val)) = (
                HeaderName::from_bytes(k.as_bytes()),
                HeaderValue::from_str(v),
            ) {
                map.insert(name, val);
            }
        }
        if is_post {
            map.insert(
                reqwest::header::ACCEPT,
                HeaderValue::from_static("application/json, text/event-stream"),
            );
            map.insert(
                reqwest::header::CONTENT_TYPE,
                HeaderValue::from_static("application/json"),
            );
        }
        if let Some(t) = token {
            if let Ok(val) = HeaderValue::from_str(&format!("Bearer {t}")) {
                map.insert(reqwest::header::AUTHORIZATION, val);
            }
        }
        if let Some(sid) = session_id {
            if let Ok(val) = HeaderValue::from_str(sid) {
                map.insert(HeaderName::from_static("mcp-session-id"), val);
            }
        }
        if let Some(pv) = protocol_version {
            if let Ok(val) = HeaderValue::from_str(pv) {
                map.insert(HeaderName::from_static("mcp-protocol-version"), val);
            }
        }
        map
    }

    /// Configures a dynamic bearer token provider for authentication and 401 token refresh.
    pub fn with_auth_provider(mut self, auth_provider: Arc<dyn McpBearerProvider>) -> Self {
        self.auth_provider = Some(auth_provider);
        self
    }

    /// Configures the per-request HTTP and SSE idle timeouts.
    pub fn with_request_timeout(mut self, timeout: Duration) -> Self {
        self.request_timeout = timeout;
        self.sse_idle_timeout = timeout;
        self
    }

    /// Sets the negotiated protocol version sent with future requests.
    pub async fn set_protocol_version(&self, version: impl Into<String>) {
        let mut guard = self.protocol_version.write().await;
        *guard = Some(version.into());
    }

    /// Returns the active session ID, if established by the server.
    pub async fn session_id(&self) -> Option<String> {
        self.session_id.read().await.clone()
    }

    fn collect_secrets<'a>(
        &'a self,
        token: Option<&'a str>,
        new_token: Option<&'a str>,
    ) -> Vec<&'a str> {
        let mut secrets: Vec<&str> = Vec::new();
        if let Some(t) = token {
            secrets.push(t);
        }
        if let Some(nt) = new_token {
            secrets.push(nt);
        }
        for (k, v) in &self.headers {
            let lower = k.to_ascii_lowercase();
            if lower == "authorization"
                || lower == "proxy-authorization"
                || lower == "cookie"
                || lower == "x-api-key"
                || lower.contains("api-key")
                || lower.contains("apikey")
                || lower.contains("auth")
                || lower.contains("token")
                || lower.contains("secret")
                || lower.contains("key")
            {
                secrets.push(v);
                if lower == "cookie" {
                    for part in v.split(';') {
                        if let Some((_, cookie_val)) = part.trim().split_once('=') {
                            let cv = cookie_val.trim();
                            if cv.len() >= 4 {
                                secrets.push(cv);
                            }
                        }
                    }
                }
                if let Some((scheme, rest)) = v.split_once(' ') {
                    if matches!(
                        scheme.to_ascii_lowercase().as_str(),
                        "bearer" | "basic" | "token"
                    ) {
                        let bare = rest.trim();
                        if !bare.is_empty() {
                            secrets.push(bare);
                        }
                    }
                }
            }
        }
        for s in &self.url_secrets {
            secrets.push(s.as_str());
        }
        secrets
    }
}

impl Drop for StreamableHttpTransport {
    fn drop(&mut self) {
        self.closed.store(true, Ordering::SeqCst);
        self.closed_token.cancel();
        if let Ok(mut tasks) = self.sse_tasks.try_lock() {
            for handle in tasks.drain(..) {
                handle.abort();
            }
        }
    }
}

#[async_trait]
impl McpTransport for StreamableHttpTransport {
    async fn on_protocol_negotiated(&self, version: &str) {
        self.set_protocol_version(version).await;
    }

    async fn send(&self, msg: JsonRpcMessage) -> anyhow::Result<()> {
        if self.closed.load(Ordering::SeqCst) {
            anyhow::bail!("Streamable HTTP transport is closed");
        }

        let target_url = self
            .validated_url
            .as_ref()
            .map_err(|e| anyhow::anyhow!("{e}"))?
            .clone();
        self.check_sandbox_network_policy(&target_url)?;
        let client = self
            .client
            .as_ref()
            .map_err(|e| anyhow::anyhow!("{e}"))?;

        let request_id = match &msg {
            JsonRpcMessage::Request(req) => Some(req.id.clone()),
            _ => None,
        };
        let is_request = request_id.is_some();
        let mut body = serde_json::to_vec(&msg)?;

        let sid_snapshot = self.session_id.read().await.clone();
        let pv_snapshot = self.protocol_version.read().await.clone();

        let token = if let Some(ref auth) = self.auth_provider {
            tokio::select! {
                biased;
                _ = self.closed_token.cancelled() => {
                    anyhow::bail!("Streamable HTTP transport is closed");
                }
                res = auth.bearer_token() => {
                    res.context("Failed to obtain MCP bearer token")?
                }
            }
        } else {
            None
        };
        let mut new_token: Option<String> = None;

        let req_headers = self.build_request_headers(
            token.as_deref(),
            sid_snapshot.as_deref(),
            pv_snapshot.as_deref(),
            true,
        );
        let req = client.post(target_url.clone()).headers(req_headers);

        let first_body = if self.auth_provider.is_some() {
            body.clone()
        } else {
            std::mem::take(&mut body)
        };

        let mut resp = tokio::select! {
            biased;
            _ = self.closed_token.cancelled() => {
                anyhow::bail!("Streamable HTTP transport is closed");
            }
            out = tokio::time::timeout(self.request_timeout, req.body(first_body).send()) => {
                out.map_err(|_| {
                    let safe_url = sanitize_url_for_error(&self.url);
                    anyhow::anyhow!("Timed out connecting to MCP server '{safe_url}'")
                })?
                .map_err(|e| {
                    let safe_url = sanitize_url_for_error(&self.url);
                    let secrets = self.collect_secrets(token.as_deref(), new_token.as_deref());
                    let safe_err = crate::oauth::redact_oauth_error_body(
                        &e.without_url().to_string(),
                        &secrets,
                    );
                    anyhow::anyhow!("Failed to POST JSON-RPC to '{safe_url}': {safe_err}")
                })?
            }
        };

        if resp.status() == reqwest::StatusCode::UNAUTHORIZED {
            if let Some(ref auth) = self.auth_provider {
                let www_auth_vals: Vec<&str> = resp
                    .headers()
                    .get_all("www-authenticate")
                    .iter()
                    .filter_map(|v| v.to_str().ok())
                    .collect();
                let joined_www_auth = (!www_auth_vals.is_empty()).then(|| www_auth_vals.join(", "));
                let should_retry = tokio::select! {
                    biased;
                    _ = self.closed_token.cancelled() => anyhow::bail!("MCP HTTP transport closed during auth refresh"),
                    res = auth.on_unauthorized(token.as_deref(), joined_www_auth.as_deref()) => {
                        res.context("Failed to handle MCP 401 unauthorized challenge")?
                    }
                };
                if should_retry {
                    new_token = tokio::select! {
                        biased;
                        _ = self.closed_token.cancelled() => anyhow::bail!("MCP HTTP transport closed during token fetch"),
                        res = auth.bearer_token() => {
                            res.context("Failed to obtain refreshed MCP bearer token")?
                        }
                    };
                    let retry_headers = self.build_request_headers(
                        new_token.as_deref(),
                        sid_snapshot.as_deref(),
                        pv_snapshot.as_deref(),
                        true,
                    );
                    let retry_req = client.post(target_url.clone()).headers(retry_headers);
                    resp = tokio::select! {
                        biased;
                        _ = self.closed_token.cancelled() => anyhow::bail!("MCP HTTP transport closed during retry"),
                        res = tokio::time::timeout(self.request_timeout, retry_req.body(body).send()) => {
                            res.map_err(|_| {
                                let safe_url = sanitize_url_for_error(&self.url);
                                anyhow::anyhow!(
                                    "Timed out retrying authenticated POST to MCP server '{safe_url}'"
                                )
                            })?
                            .map_err(|e| {
                                let safe_url = sanitize_url_for_error(&self.url);
                                let secrets =
                                    self.collect_secrets(token.as_deref(), new_token.as_deref());
                                let safe_err = crate::oauth::redact_oauth_error_body(
                                    &e.without_url().to_string(),
                                    &secrets,
                                );
                                anyhow::anyhow!(
                                    "Failed to retry POST JSON-RPC to '{safe_url}': {safe_err}"
                                )
                            })?
                        }
                    };
                }
            }
        }

        let status = resp.status();
        if status.is_redirection() {
            if let Some(location) = resp.headers().get("location").and_then(|v| v.to_str().ok()) {
                if reqwest::Url::parse(location).is_ok() {
                    if let Err(err) = validate_mcp_http_url(location) {
                        let secrets = self.collect_secrets(token.as_deref(), new_token.as_deref());
                        anyhow::bail!(
                            "MCP HTTP redirect ({status}) target rejected: {}",
                            crate::oauth::redact_oauth_error_body(&err.to_string(), &secrets)
                        );
                    }
                } else if let Ok(resolved) = target_url.join(location) {
                    if let Err(err) = validate_mcp_http_url(resolved.as_str()) {
                        let secrets = self.collect_secrets(token.as_deref(), new_token.as_deref());
                        anyhow::bail!(
                            "MCP HTTP redirect ({status}) target rejected: {}",
                            crate::oauth::redact_oauth_error_body(&err.to_string(), &secrets)
                        );
                    }
                }
            }
            anyhow::bail!("MCP HTTP redirects are not supported ({status})");
        }
        if status == reqwest::StatusCode::NOT_FOUND && self.session_id.read().await.is_some() {
            *self.session_id.write().await = None;
            anyhow::bail!("MCP session expired (HTTP 404); re-initialize the session");
        }
        if !status.is_success() {
            let err_bytes = read_limited_body_with_timeout(
                resp,
                MAX_HTTP_ERROR_BYTES,
                self.request_timeout,
                &self.closed_token,
            )
            .await
            .unwrap_or_default();
            let err_body = String::from_utf8_lossy(&err_bytes);
            let secrets = self.collect_secrets(token.as_deref(), new_token.as_deref());
            let safe_body = crate::oauth::redact_oauth_error_body(&err_body, &secrets);
            anyhow::bail!("MCP HTTP request failed ({status}): {safe_body}");
        }

        // Extract session ID header candidate; commit it only after validating the response Content-Type.
        let maybe_sid = resp
            .headers()
            .get("mcp-session-id")
            .and_then(|v| v.to_str().ok())
            .filter(|s| !s.trim().is_empty())
            .map(str::to_string);

        if status == reqwest::StatusCode::ACCEPTED || status == reqwest::StatusCode::NO_CONTENT {
            if is_request {
                let _ = read_limited_body_with_timeout(
                    resp,
                    MAX_HTTP_ERROR_BYTES,
                    self.request_timeout,
                    &self.closed_token,
                )
                .await;
                anyhow::bail!("MCP HTTP {status} response is invalid for a JSON-RPC request");
            }
            if let Some(sid_str) = maybe_sid {
                let mut guard = self.session_id.write().await;
                *guard = Some(sid_str);
            }
            let _ = read_limited_body_with_timeout(
                resp,
                MAX_HTTP_ERROR_BYTES,
                self.request_timeout,
                &self.closed_token,
            )
            .await;
            return Ok(());
        }

        let raw_content_type = resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        let media_type = raw_content_type
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();

        let is_valid_content_type = media_type == "text/event-stream"
            || media_type == "application/json"
            || media_type.ends_with("+json");

        if !is_valid_content_type {
            let err_bytes = read_limited_body_with_timeout(
                resp,
                MAX_HTTP_ERROR_BYTES,
                self.request_timeout,
                &self.closed_token,
            )
            .await
            .unwrap_or_default();
            let preview: String = String::from_utf8_lossy(&err_bytes).chars().take(200).collect();
            let secrets = self.collect_secrets(token.as_deref(), new_token.as_deref());
            let safe_preview = crate::oauth::redact_oauth_error_body(&preview, &secrets);
            anyhow::bail!(
                "Unexpected Content-Type '{raw_content_type}' in MCP HTTP {status} response: {safe_preview}"
            );
        }

        if let Some(sid_str) = maybe_sid {
            let mut guard = self.session_id.write().await;
            *guard = Some(sid_str);
        }

        if media_type == "text/event-stream" {
            let mut byte_stream = resp.bytes_stream();
            let mut sse_parser = mehh_ai::sse::SseParser::new();
            let tx = self.incoming_tx.clone();
            let closed = self.closed_token.clone();
            let sse_idle_timeout = self.sse_idle_timeout;

            let handle = tokio::spawn(async move {
                let mut delivered_response = false;
                loop {
                    let next = tokio::select! {
                        biased;
                        _ = closed.cancelled() => return,
                        res = tokio::time::timeout(sse_idle_timeout, byte_stream.next()) => res,
                    };
                    match next {
                        Ok(Some(Ok(chunk))) => {
                            let events = sse_parser.feed_bytes(&chunk);
                            if sse_parser.has_overflowed() {
                                let reason = format!(
                                    "MCP SSE buffer exceeded {DEFAULT_MAX_MESSAGE_BYTES} byte limit"
                                );
                                emit_sse_stream_failure(
                                    &tx,
                                    &closed,
                                    request_id,
                                    delivered_response,
                                    reason,
                                )
                                .await;
                                return;
                            }
                            if !forward_sse_events(
                                events,
                                &tx,
                                &closed,
                                request_id.as_ref(),
                                &mut delivered_response,
                            )
                            .await
                            {
                                return;
                            }
                        }
                        Ok(Some(Err(e))) => {
                            let reason = format!("MCP SSE stream error: {}", e.without_url());
                            emit_sse_stream_failure(
                                &tx,
                                &closed,
                                request_id,
                                delivered_response,
                                reason,
                            )
                            .await;
                            return;
                        }
                        Ok(None) => break,
                        Err(_) => {
                            let reason = "MCP SSE stream idle timeout".to_string();
                            emit_sse_stream_failure(
                                &tx,
                                &closed,
                                request_id,
                                delivered_response,
                                reason,
                            )
                            .await;
                            return;
                        }
                    }
                }
                let final_events = sse_parser.finish();
                if sse_parser.has_overflowed() {
                    let reason = format!(
                        "MCP SSE buffer exceeded {DEFAULT_MAX_MESSAGE_BYTES} byte limit"
                    );
                    emit_sse_stream_failure(&tx, &closed, request_id, delivered_response, reason)
                        .await;
                    return;
                }
                if !forward_sse_events(
                    final_events,
                    &tx,
                    &closed,
                    request_id.as_ref(),
                    &mut delivered_response,
                )
                .await
                {
                    return;
                }
                if sse_parser.has_pending_bytes() {
                    emit_sse_stream_failure(
                        &tx,
                        &closed,
                        request_id,
                        delivered_response,
                        "MCP SSE stream ended with incomplete trailing frame".to_string(),
                    )
                    .await;
                    return;
                }
                if !delivered_response && request_id.is_some() {
                    emit_sse_stream_failure(
                        &tx,
                        &closed,
                        request_id,
                        delivered_response,
                        "MCP SSE stream ended before delivering response".to_string(),
                    )
                    .await;
                }
            });

            let mut tasks = self.sse_tasks.lock().await;
            if self.closed.load(Ordering::SeqCst) {
                handle.abort();
                anyhow::bail!("Streamable HTTP transport is closed");
            }
            tasks.retain(|h| !h.is_finished());
            tasks.push(handle);
        } else if media_type == "application/json" || media_type.ends_with("+json") {
            let raw = read_limited_body_with_timeout(
                resp,
                DEFAULT_MAX_MESSAGE_BYTES,
                self.request_timeout,
                &self.closed_token,
            )
            .await?;
            let text = std::str::from_utf8(&raw)
                .map_err(|e| anyhow::anyhow!("Invalid UTF-8 in MCP JSON response: {e}"))?;
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                if trimmed.starts_with('[') {
                    if let Ok(msgs) = serde_json::from_str::<Vec<JsonRpcMessage>>(trimmed) {
                        if let Some(ref expected) = request_id {
                            let matched = msgs.iter().any(|m| {
                                matches!(m, JsonRpcMessage::Response(r) if crate::jsonrpc::id_to_key(&r.id) == crate::jsonrpc::id_to_key(expected))
                            });
                            if !matched {
                                anyhow::bail!(
                                    "MCP JSON batch response missing matching JsonRpcResponse for request id"
                                );
                            }
                        }
                        for m in msgs {
                            if !send_incoming_or_closed(
                                &self.incoming_tx,
                                &self.closed_token,
                                Ok(m),
                            )
                            .await
                            {
                                anyhow::bail!("Streamable HTTP transport is closed");
                            }
                        }
                        return Ok(());
                    }
                } else if let Ok(m) = serde_json::from_str::<JsonRpcMessage>(trimmed) {
                    if let Some(ref expected) = request_id {
                        if !matches!(&m, JsonRpcMessage::Response(r) if crate::jsonrpc::id_to_key(&r.id) == crate::jsonrpc::id_to_key(expected)) {
                            anyhow::bail!(
                                "MCP JSON response did not match pending JSON-RPC request id"
                            );
                        }
                    }
                    if !send_incoming_or_closed(&self.incoming_tx, &self.closed_token, Ok(m))
                        .await
                    {
                        anyhow::bail!("Streamable HTTP transport is closed");
                    }
                    return Ok(());
                }
                let preview: String = trimmed.chars().take(200).collect();
                let secrets = self.collect_secrets(token.as_deref(), new_token.as_deref());
                let safe_preview = crate::oauth::redact_oauth_error_body(&preview, &secrets);
                anyhow::bail!("Invalid JSON-RPC payload in MCP HTTP response: {safe_preview}");
            } else if is_request {
                anyhow::bail!("MCP server returned empty JSON response body for a JSON-RPC request");
            }
        }

        Ok(())
    }

    async fn recv(&self) -> Option<anyhow::Result<JsonRpcMessage>> {
        if self.closed.load(Ordering::SeqCst) {
            return None;
        }
        let mut rx = self.incoming_rx.lock().await;
        tokio::select! {
            msg = rx.recv() => msg,
            _ = self.closed_token.cancelled() => None,
        }
    }

    async fn close(&self) -> anyhow::Result<()> {
        if self.closed.swap(true, Ordering::SeqCst) {
            return Ok(());
        }
        self.closed_token.cancel();
        {
            let mut tasks = self.sse_tasks.lock().await;
            for handle in tasks.drain(..) {
                handle.abort();
            }
        }
        let sid = self.session_id.write().await.take();
        let pv = self.protocol_version.read().await.clone();
        if let Some(session_id) = sid {
            if let (Ok(client), Ok(target_url)) = (&self.client, &self.validated_url) {
                if self.check_sandbox_network_policy(target_url).is_ok() {
                    // Bound the entire teardown DELETE (including any auth token lookup) to 1 second.
                    let _ = tokio::time::timeout(Duration::from_secs(1), async {
                        let token = if let Some(ref auth) = self.auth_provider {
                            match auth.bearer_token().await {
                                Ok(t) => t,
                                Err(e) => {
                                    tracing::warn!(
                                        "Failed to obtain bearer token when closing MCP session: {e}"
                                    );
                                    None
                                }
                            }
                        } else {
                            None
                        };
                        let headers = self.build_request_headers(
                            token.as_deref(),
                            Some(&session_id),
                            pv.as_deref(),
                            false,
                        );
                        let _ = client.delete(target_url.clone()).headers(headers).send().await;
                    })
                    .await;
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[tokio::test]
    async fn test_read_bounded_line_rejects_oversized_before_eof() {
        let oversized = vec![b'a'; 200];
        let mut reader = BufReader::with_capacity(32, Cursor::new(oversized));
        let mut buf = Vec::new();
        let err = read_bounded_line(&mut reader, &mut buf, 64).await.unwrap_err();
        assert!(err.to_string().contains("exceeds limit"));
    }

    #[tokio::test]
    async fn test_read_bounded_line_valid_multiline() {
        let data = b"{\"jsonrpc\":\"2.0\"}\n  \n{\"ok\":true}";
        let mut reader = BufReader::with_capacity(8, Cursor::new(data.as_slice()));
        let mut buf = Vec::new();
        let first = read_bounded_line(&mut reader, &mut buf, 128).await.unwrap().unwrap();
        assert_eq!(first, b"{\"jsonrpc\":\"2.0\"}\n");
        let second = read_bounded_line(&mut reader, &mut buf, 128).await.unwrap().unwrap();
        assert_eq!(second, b"  \n");
        let third = read_bounded_line(&mut reader, &mut buf, 128).await.unwrap().unwrap();
        assert_eq!(third, b"{\"ok\":true}");
        assert!(read_bounded_line(&mut reader, &mut buf, 128).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn stdio_transport_scrubs_secret_env_vars_unless_explicitly_configured() {
        struct EnvGuard(Vec<(&'static str, Option<std::ffi::OsString>)>);
        impl EnvGuard {
            fn set(entries: &[(&'static str, &str)]) -> Self {
                let mut prev = Vec::new();
                for (k, v) in entries {
                    prev.push((*k, std::env::var_os(k)));
                    std::env::set_var(k, v);
                }
                Self(prev)
            }
        }
        impl Drop for EnvGuard {
            fn drop(&mut self) {
                for (k, prev) in &self.0 {
                    match prev {
                        Some(v) => std::env::set_var(k, v),
                        None => std::env::remove_var(k),
                    }
                }
            }
        }

        let _guard = EnvGuard::set(&[
            ("MEHH_TEST_ANTHROPIC_API_KEY", "LEAK_ANTHROPIC"),
            ("MEHH_TEST_OPENAI_API_KEY", "LEAK_OPENAI"),
            ("MEHH_TEST_AWS_SECRET", "LEAK_AWS"),
            ("MEHH_TEST_GITHUB_TOKEN", "LEAK_GITHUB"),
            ("MEHH_TEST_DB_PASSWORD", "LEAK_PASSWORD"),
            ("DATABASE_URL", "LEAK_DATABASE_URL"),
            ("REDIS_URL", "LEAK_REDIS_URL"),
            ("GOOGLE_APPLICATION_CREDENTIALS", "LEAK_GOOGLE_CREDS"),
            ("CONNECTION_STRING", "LEAK_CONN_STR"),
        ]);

        let mut cfg_env = HashMap::new();
        cfg_env.insert(
            "MEHH_TEST_ANTHROPIC_API_KEY".to_string(),
            "EXPLICIT_OK".to_string(),
        );

        let (program, args) = if cfg!(windows) {
            (
                "cmd.exe",
                vec![
                    "/C".to_string(),
                    "echo __ENV_DUMP__ 1>&2 & set 1>&2 & echo __ENV_END__ 1>&2".to_string(),
                ],
            )
        } else {
            (
                "/bin/sh",
                vec![
                    "-c".to_string(),
                    "echo __ENV_DUMP__ >&2; env >&2; echo __ENV_END__ >&2".to_string(),
                ],
            )
        };

        let transport = StdioTransport::spawn(program, &args, &cfg_env, None).unwrap();
        let dump = tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                let tail = transport.stderr_tail().await;
                if tail.contains("__ENV_DUMP__") && tail.contains("__ENV_END__") {
                    return tail;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("child never dumped its environment");
        transport.close().await.unwrap();

        assert!(dump.contains("EXPLICIT_OK"), "declared cfg.env must win");
        for leak in [
            "LEAK_ANTHROPIC",
            "LEAK_OPENAI",
            "LEAK_AWS",
            "LEAK_GITHUB",
            "LEAK_PASSWORD",
            "LEAK_DATABASE_URL",
            "LEAK_REDIS_URL",
            "LEAK_GOOGLE_CREDS",
            "LEAK_CONN_STR",
        ] {
            assert!(!dump.contains(leak), "secret leaked to MCP child: {leak}");
        }
    }

    #[tokio::test]
    async fn streamable_http_rejects_ssrf_literals_and_non_loopback_http() {
        for bad in [
            "https://169.254.169.254/mcp",
            "https://10.0.0.1/mcp",
            "https://192.168.1.1/mcp",
            "https://[::ffff:169.254.169.254]/mcp",
            "https://[fe80::1]/mcp",
            "https://metadata.google.internal/mcp",
            "http://example.com/mcp",
            "http://93.184.216.34/mcp",
            "file:///etc/passwd",
        ] {
            assert!(
                StreamableHttpTransport::try_new(bad, HashMap::new()).is_err(),
                "try_new must reject {bad}"
            );
            let tr = StreamableHttpTransport::new(bad, HashMap::new());
            let req = JsonRpcMessage::Notification(crate::jsonrpc::JsonRpcNotification::new(
                "notifications/initialized",
                None,
            ));
            assert!(
                tr.send(req).await.is_err(),
                "send must fail closed for {bad}"
            );
        }

        for good in [
            "http://127.0.0.1:8080/mcp",
            "http://localhost:8080/mcp",
            "http://[::1]:8080/mcp",
            "https://example.com/mcp",
        ] {
            assert!(
                StreamableHttpTransport::try_new(good, HashMap::new()).is_ok(),
                "try_new must allow {good}"
            );
        }
    }

    #[tokio::test]
    async fn streamable_http_captures_session_id_only_on_2xx_and_rejects_bad_content_type() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let step = Arc::new(AtomicUsize::new(0));
        let step_srv = step.clone();

        let server = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = [0u8; 4096];
                let _ = sock.read(&mut buf).await;
                let cur = step_srv.fetch_add(1, Ordering::SeqCst);
                let resp = match cur {
                    // Step 0: 500 error with Mcp-Session-Id header -> must NOT be captured.
                    0 => "HTTP/1.1 500 Internal Server Error\r\nMcp-Session-Id: forged-500-sid\r\nContent-Length: 3\r\nConnection: close\r\n\r\nerr".to_string(),
                    // Step 1: 200 OK with text/html + Mcp-Session-Id -> must fail and NOT capture session ID.
                    1 => "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nMcp-Session-Id: forged-html-sid\r\nContent-Length: 13\r\nConnection: close\r\n\r\n<html></html>".to_string(),
                    // Step 2: 200 OK with application/json + Mcp-Session-Id -> must capture.
                    2 => {
                        let body = r#"{"jsonrpc":"2.0","id":1,"result":{"ok":true}}"#;
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nMcp-Session-Id: valid-200-sid\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        )
                    }
                    // Step 3: 202 Accepted with empty Content-Type -> must succeed.
                    3 => "HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string(),
                    // Step 4: DELETE on close() -> count once.
                    _ => "HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string(),
                };
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });

        let tr = StreamableHttpTransport::try_new(format!("http://{addr}/mcp"), HashMap::new()).unwrap();
        let msg = || {
            JsonRpcMessage::Request(crate::jsonrpc::JsonRpcRequest::new(
                serde_json::json!(1),
                "ping",
                None,
            ))
        };

        // 500 error: session ID must NOT be captured.
        assert!(tr.send(msg()).await.is_err());
        assert_eq!(tr.session_id().await, None);

        // 200 text/html: must return explicit error and not capture session ID.
        let ct_err = tr.send(msg()).await.unwrap_err();
        assert!(
            ct_err.to_string().contains("Unexpected Content-Type"),
            "expected unexpected Content-Type error, got: {ct_err}"
        );
        assert_eq!(tr.session_id().await, None);

        // 200 application/json: session ID must be captured.
        tr.send(msg()).await.unwrap();
        assert_eq!(tr.session_id().await.as_deref(), Some("valid-200-sid"));

        // 202 empty: must succeed.
        let notif = JsonRpcMessage::Notification(crate::jsonrpc::JsonRpcNotification::new(
            "notifications/initialized",
            None,
        ));
        tr.send(notif).await.unwrap();

        // Idempotent close(): DELETE sent at most once.
        tr.close().await.unwrap();
        tr.close().await.unwrap();
        assert_eq!(step.load(Ordering::SeqCst), 5);
        server.abort();
    }

    #[tokio::test]
    async fn streamable_http_propagates_auth_errors_and_redacts_refreshed_token() {
        use tokio::net::TcpListener;

        struct FailingBearerProvider;
        #[async_trait]
        impl McpBearerProvider for FailingBearerProvider {
            async fn bearer_token(&self) -> anyhow::Result<Option<String>> {
                anyhow::bail!("auth store corrupted")
            }
            async fn on_unauthorized(
                &self,
                _failed_token: Option<&str>,
                _www_authenticate: Option<&str>,
            ) -> anyhow::Result<bool> {
                Ok(false)
            }
        }

        let tr_err = StreamableHttpTransport::try_new("http://127.0.0.1:1/mcp", HashMap::new())
            .unwrap()
            .with_auth_provider(Arc::new(FailingBearerProvider));
        let err = tr_err
            .send(JsonRpcMessage::Notification(
                crate::jsonrpc::JsonRpcNotification::new("ping", None),
            ))
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("Failed to obtain MCP bearer token"),
            "bearer_token() error must propagate, got: {err}"
        );

        struct RefreshingProvider {
            calls: std::sync::atomic::AtomicUsize,
        }
        #[async_trait]
        impl McpBearerProvider for RefreshingProvider {
            async fn bearer_token(&self) -> anyhow::Result<Option<String>> {
                if self.calls.load(Ordering::SeqCst) == 0 {
                    Ok(Some("old-secret-token-111".to_string()))
                } else {
                    Ok(Some("new-secret-token-999".to_string()))
                }
            }
            async fn on_unauthorized(
                &self,
                _failed_token: Option<&str>,
                _www_authenticate: Option<&str>,
            ) -> anyhow::Result<bool> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                Ok(true)
            }
        }

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            for attempt in 0..2 {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = [0u8; 4096];
                let _ = sock.read(&mut buf).await;
                let resp = if attempt == 0 {
                    "HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string()
                } else {
                    let body = "rejected token new-secret-token-999";
                    format!(
                        "HTTP/1.1 403 Forbidden\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    )
                };
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });

        let tr_refresh = StreamableHttpTransport::try_new(format!("http://{addr}/mcp"), HashMap::new())
            .unwrap()
            .with_auth_provider(Arc::new(RefreshingProvider {
                calls: std::sync::atomic::AtomicUsize::new(0),
            }));
        let err = tr_refresh
            .send(JsonRpcMessage::Notification(
                crate::jsonrpc::JsonRpcNotification::new("ping", None),
            ))
            .await
            .unwrap_err();
        let msg = err.to_string();
        assert!(
            !msg.contains("new-secret-token-999"),
            "refreshed token must be redacted from error: {msg}"
        );
        assert!(msg.contains("[REDACTED]"), "expected [REDACTED] in: {msg}");
        srv.abort();
    }

    #[tokio::test]
    async fn read_limited_body_enforces_single_pinned_deadline_across_chunks() {
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 1024];
            let _ = sock.read(&mut buf).await;
            sock.write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nContent-Type: application/json\r\n\r\n")
                .await
                .unwrap();
            // Trickle 1 byte every 40ms (total > 120ms); per-chunk timeout would reset and never fire.
            for _ in 0..8 {
                if sock.write_all(b"1\r\na\r\n").await.is_err() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(40)).await;
            }
        });

        let resp = reqwest::get(format!("http://{addr}/slow")).await.unwrap();
        let err = read_limited_body_with_timeout(
            resp,
            1024,
            Duration::from_millis(120),
            &tokio_util::sync::CancellationToken::new(),
        )
        .await
        .unwrap_err();
        assert!(
            err.to_string().contains("Timed out"),
            "pinned overall deadline must reject slowloris trickle, got: {err}"
        );
        srv.abort();
    }

    #[tokio::test]
    async fn stdio_transport_recv_wakes_on_close_token() {
        let (program, args) = if cfg!(windows) {
            (
                "powershell.exe",
                vec!["-NoProfile".to_string(), "-Command".to_string(), "Start-Sleep -Seconds 10".to_string()],
            )
        } else {
            ("/bin/sh", vec!["-c".to_string(), "sleep 10".to_string()])
        };

        let transport = Arc::new(StdioTransport::spawn(program, &args, &HashMap::new(), None).unwrap());
        let tr_recv = transport.clone();
        let recv_task = tokio::spawn(async move { tr_recv.recv().await });

        tokio::time::sleep(Duration::from_millis(30)).await;
        transport.close().await.unwrap();

        let recv_res = tokio::time::timeout(Duration::from_secs(2), recv_task)
            .await
            .expect("recv() must wake up promptly on close()")
            .unwrap();
        assert!(recv_res.is_none());
    }

    #[tokio::test]
    async fn streamable_http_errors_strip_query_and_fragment_secrets() {
        // Bind and immediately drop a listener so the port refuses connections immediately.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);

        let url = format!("http://{addr}/mcp?api_key=super-secret-query-val#secret-frag");
        let tr = StreamableHttpTransport::try_new(url, HashMap::new()).unwrap();
        let err = tr
            .send(JsonRpcMessage::Notification(
                crate::jsonrpc::JsonRpcNotification::new("ping", None),
            ))
            .await
            .unwrap_err();
        let msg = err.to_string();
        assert!(!msg.contains("super-secret-query-val"), "query secret leaked: {msg}");
        assert!(!msg.contains("secret-frag"), "fragment secret leaked: {msg}");
        assert!(msg.contains(&format!("http://{addr}/mcp")), "expected sanitized URL in: {msg}");
    }

    #[tokio::test]
    async fn streamable_http_close_bounds_slow_bearer_provider() {
        struct SlowBearerProvider;
        #[async_trait]
        impl McpBearerProvider for SlowBearerProvider {
            async fn bearer_token(&self) -> anyhow::Result<Option<String>> {
                tokio::time::sleep(Duration::from_secs(10)).await;
                Ok(Some("tok".to_string()))
            }
            async fn on_unauthorized(
                &self,
                _failed_token: Option<&str>,
                _www_authenticate: Option<&str>,
            ) -> anyhow::Result<bool> {
                Ok(false)
            }
        }

        let tr = StreamableHttpTransport::try_new("http://127.0.0.1:1/mcp", HashMap::new())
            .unwrap()
            .with_auth_provider(Arc::new(SlowBearerProvider));
        *tr.session_id.write().await = Some("sid-123".to_string());

        let start = std::time::Instant::now();
        tr.close().await.unwrap();
        assert!(
            start.elapsed() < Duration::from_secs(3),
            "close() must bound slow auth refresh to ~1s, took {:?}",
            start.elapsed()
        );
    }

    #[tokio::test]
    async fn read_limited_body_error_strips_url_secrets() {
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 1024];
            let _ = sock.read(&mut buf).await;
            // Advertise 100 bytes, send only 2, and close immediately to trigger a reqwest body error.
            let _ = sock
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\nConnection: close\r\n\r\nhi")
                .await;
        });

        let resp = reqwest::get(format!("http://{addr}/mcp?api_key=secret-body-query"))
            .await
            .unwrap();
        let err = read_limited_body_with_timeout(
            resp,
            1024,
            Duration::from_secs(2),
            &tokio_util::sync::CancellationToken::new(),
        )
        .await
        .unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("Error reading MCP HTTP response body"),
            "expected body read error, got: {msg}"
        );
        assert!(
            !msg.contains("secret-body-query"),
            "query secret must be stripped via without_url(): {msg}"
        );
        srv.abort();
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn c7_stdio_transport_resolves_bare_cmd_via_pathext_and_quotes_args_safely() {
        let dir = crate::TempTestDir::new("c7_pathext");
        let ps1_path = dir.path().join("echo.ps1");
        std::fs::write(
            &ps1_path,
            "$args | ForEach-Object { [Console]::Error.WriteLine(('ARG:' + $_)) }\r\n",
        )
        .unwrap();
        let cmd_path = dir.path().join("mock_mcp_srv.cmd");
        std::fs::write(
            &cmd_path,
            "@echo off\r\n\"%SystemRoot%\\System32\\WindowsPowerShell\\v1.0\\powershell.exe\" -NoProfile -NonInteractive -File \"%~dp0echo.ps1\" %*\r\n",
        )
        .unwrap();

        let existing_path = std::env::var("PATH").unwrap_or_default();
        let mut env = HashMap::new();
        env.insert(
            "PATH".to_string(),
            format!("{};{existing_path}", dir.path().display()),
        );
        env.insert("PATHEXT".to_string(), ".COM;.EXE;.BAT;.CMD".to_string());

        let args = vec![
            "hello & echo INJECTED".to_string(),
            "%OS%".to_string(),
            "quoted\"val".to_string(),
        ];
        let transport = StdioTransport::spawn("mock_mcp_srv", &args, &env, None)
            .expect("bare .cmd command must resolve via PATH + PATHEXT");

        let output = tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                let tail = transport.stderr_tail().await;
                if tail.contains("ARG:quoted\"val") {
                    return tail;
                }
                tokio::time::sleep(Duration::from_millis(30)).await;
            }
        })
        .await
        .expect("timed out waiting for .cmd script arguments on stderr");

        assert!(
            output.contains("ARG:hello & echo INJECTED"),
            "expected literal arg with '&', got: {output}"
        );
        assert!(
            !output.lines().any(|line| line.trim() == "INJECTED"),
            "cmd metacharacter '&' must not execute: {output}"
        );
        assert!(
            output.contains("ARG:%OS%"),
            "percent env var must not expand: {output}"
        );
        assert!(
            output.contains("ARG:quoted\"val"),
            "quoted arg must survive safely: {output}"
        );
        transport.close().await.unwrap();
    }

    #[tokio::test]
    async fn c7_stdio_transport_reaps_grandchild_on_close_and_drop() {
        use tokio::net::TcpListener;

        for use_drop in [false, true] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();

            let (program, args) = if cfg!(windows) {
                let child_script = format!(
                    "$c = [Net.Sockets.TcpClient]::new('127.0.0.1', {port}); Start-Sleep -Seconds 30"
                );
                let utf16: Vec<u8> = child_script
                    .encode_utf16()
                    .flat_map(|u| u.to_le_bytes())
                    .collect();
                let encoded = base64::Engine::encode(
                    &base64::engine::general_purpose::STANDARD,
                    &utf16,
                );
                let ps_cmd = format!(
                    "Start-Process -NoNewWindow -FilePath powershell.exe -ArgumentList '-NoProfile','-NonInteractive','-EncodedCommand','{encoded}'"
                );
                (
                    "powershell.exe",
                    vec![
                        "-NoProfile".to_string(),
                        "-NonInteractive".to_string(),
                        "-Command".to_string(),
                        ps_cmd,
                    ],
                )
            } else {
                (
                    "/bin/sh",
                    vec![
                        "-c".to_string(),
                        format!(
                            "python3 -c 'import socket,time; s=socket.create_connection((\"127.0.0.1\",{port})); time.sleep(30)' &"
                        ),
                    ],
                )
            };

            let transport = StdioTransport::spawn(program, &args, &HashMap::new(), None).unwrap();
            let (mut sock, _) = tokio::time::timeout(Duration::from_secs(30), listener.accept())
                .await
                .expect("grandchild must connect")
                .unwrap();

            if use_drop {
                drop(transport);
            } else {
                transport.close().await.unwrap();
            }

            let mut buf = [0u8; 16];
            let read_res = tokio::time::timeout(Duration::from_secs(10), sock.read(&mut buf))
                .await
                .expect("grandchild socket must close promptly when process tree is reaped");
            assert!(
                matches!(read_res, Ok(0))
                    || matches!(
                        read_res,
                        Err(ref e)
                            if matches!(
                                e.kind(),
                                std::io::ErrorKind::ConnectionReset
                                    | std::io::ErrorKind::ConnectionAborted
                            )
                    ),
                "expected EOF or reset from terminated grandchild, got: {read_res:?}"
            );
        }
    }

    #[tokio::test]
    async fn c8_streamable_http_request_vs_notification_status_and_empty_body_handling() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let step = Arc::new(AtomicUsize::new(0));
        let step_srv = step.clone();

        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = [0u8; 4096];
                let _ = sock.read(&mut buf).await;
                let cur = step_srv.fetch_add(1, Ordering::SeqCst);
                let resp = match cur {
                    // 0: Request -> 202 Accepted (must fail)
                    0 => "HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    // 1: Request -> 204 No Content (must fail)
                    1 => "HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n",
                    // 2: Request -> 200 application/json with empty body (must fail)
                    2 => "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    // 3: Notification -> 202 Accepted with text/plain body (must succeed)
                    3 => "HTTP/1.1 202 Accepted\r\nContent-Type: text/plain\r\nContent-Length: 8\r\nConnection: close\r\n\r\naccepted",
                    // 4: Notification -> 204 No Content with application/json (must succeed)
                    _ => "HTTP/1.1 204 No Content\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n",
                };
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });

        let tr = StreamableHttpTransport::try_new(format!("http://{addr}/mcp"), HashMap::new()).unwrap();
        let mk_req = |id: i64| {
            JsonRpcMessage::Request(crate::jsonrpc::JsonRpcRequest::new(
                serde_json::json!(id),
                "ping",
                None,
            ))
        };
        let mk_notif = || {
            JsonRpcMessage::Notification(crate::jsonrpc::JsonRpcNotification::new(
                "notifications/initialized",
                None,
            ))
        };

        assert!(tr.send(mk_req(1)).await.is_err(), "Request + 202 must error");
        assert!(tr.send(mk_req(2)).await.is_err(), "Request + 204 must error");
        assert!(tr.send(mk_req(3)).await.is_err(), "Request + empty JSON body must error");
        tr.send(mk_notif()).await.expect("Notification + 202 text/plain must succeed");
        tr.send(mk_notif()).await.expect("Notification + 204 application/json must succeed");
        srv.abort();
    }

    #[tokio::test]
    async fn i20_streamable_http_sse_eof_without_response_emits_synthetic_error() {
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let _ = sock.read(&mut buf).await;
            // Send SSE headers + a notification event, then close stream without delivering the response.
            let body = "data: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/progress\",\"params\":{\"progressToken\":42,\"progress\":1}}\n\n";
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = sock.write_all(resp.as_bytes()).await;
        });

        let tr = StreamableHttpTransport::try_new(format!("http://{addr}/mcp"), HashMap::new()).unwrap();
        let req = JsonRpcMessage::Request(crate::jsonrpc::JsonRpcRequest::new(
            serde_json::json!(901),
            "tools/call",
            None,
        ));
        tr.send(req).await.unwrap();

        // First recv: the progress notification.
        let first = tokio::time::timeout(Duration::from_secs(2), tr.recv())
            .await
            .expect("notification must arrive")
            .unwrap()
            .unwrap();
        assert!(matches!(first, JsonRpcMessage::Notification(_)));

        // Second recv: must be synthetic JSON-RPC error for request id 901 instead of hanging!
        let second = tokio::time::timeout(Duration::from_secs(2), tr.recv())
            .await
            .expect("SSE EOF without response must emit synthetic error immediately")
            .unwrap()
            .unwrap();
        match second {
            JsonRpcMessage::Response(resp) => {
                assert_eq!(resp.id, serde_json::json!(901));
                let err = resp.error.expect("synthetic response must carry error");
                assert_eq!(err.code, -32000);
            }
            other => panic!("expected synthetic JsonRpcResponse::error, got {other:?}"),
        }
        srv.abort();
    }

    #[tokio::test]
    async fn c9_streamable_http_with_request_timeout_bounds_slow_post() {
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let (_sock, _) = listener.accept().await.unwrap();
            tokio::time::sleep(Duration::from_secs(5)).await;
        });

        let tr = StreamableHttpTransport::try_new(format!("http://{addr}/mcp"), HashMap::new())
            .unwrap()
            .with_request_timeout(Duration::from_millis(80));
        let start = std::time::Instant::now();
        let err = tr
            .send(JsonRpcMessage::Notification(
                crate::jsonrpc::JsonRpcNotification::new("ping", None),
            ))
            .await
            .unwrap_err();
        assert!(start.elapsed() < Duration::from_secs(2));
        assert!(err.to_string().contains("Timed out"));
        srv.abort();
    }

    #[tokio::test]
    async fn stdio_transport_spawn_sandboxed_round_trips_jsonrpc_and_closes_cleanly() {
        let dir = crate::TempTestDir::new("mcp_sb_stdio");
        assert_eq!(prepare_mcp_sandbox_cwd(Some(dir.path())).unwrap(), (dir.path().to_path_buf(), None));
        let cfg = mehh_sandbox::SandboxConfig::default();
        let env = HashMap::from([("EXPLICIT_TEST_TOKEN".to_string(), "ok-token".to_string())]);
        let (prog, args): (&str, Vec<String>) = if cfg!(windows) {
            (
                "powershell.exe",
                vec![
                    "-NoProfile".to_string(),
                    "-NonInteractive".to_string(),
                    "-Command".to_string(),
                    "$line = [Console]::In.ReadLine(); if ($line) { [Console]::Out.WriteLine($line); [Console]::Out.Flush() }".to_string(),
                ],
            )
        } else {
            ("cat", Vec::new())
        };

        let tr = StdioTransport::spawn_sandboxed(prog, &args, &env, Some(dir.path()), &cfg)
            .await
            .expect("spawn_sandboxed must succeed");

        let notif = crate::jsonrpc::JsonRpcNotification::new("ping", None);
        tr.send(JsonRpcMessage::Notification(notif)).await.unwrap();

        let received = match tokio::time::timeout(Duration::from_secs(30), tr.recv()).await {
            Ok(Some(Ok(msg))) => msg,
            other => {
                let stderr = tr.stderr_tail().await;
                #[cfg(windows)]
                let (diag, exit_status) = {
                    let sb = tr.sandboxed_child.lock().ok().and_then(|g| g.clone());
                    let diag = sb.as_ref().map(|c| c.diagnostic_context().to_string());
                    let exit = if let Some(child) = sb {
                        tokio::time::timeout(
                            Duration::from_millis(500),
                            tokio::task::spawn_blocking(move || child.wait_blocking()),
                        )
                        .await
                        .ok()
                        .and_then(|r| r.ok())
                    } else {
                        None
                    };
                    (diag, exit)
                };
                #[cfg(not(windows))]
                let (diag, exit_status): (Option<String>, Option<Result<u32, mehh_sandbox::SandboxError>>) =
                    (None, None);
                panic!(
                    "expected valid JSON-RPC message from sandboxed stdio child, got {other:?}; stderr={stderr:?}; exit_status={exit_status:?}; diag={diag:?}"
                );
            }
        };
        assert!(matches!(received, JsonRpcMessage::Notification(_)));
        tr.close().await.unwrap();
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn windows_stdio_sandbox_surfaces_dll_init_failure_diagnostics_on_early_eof() {
        let dir = crate::TempTestDir::new("mcp_sb_0xc0000142");
        let cfg = mehh_sandbox::SandboxConfig::default();
        let env = HashMap::new();

        // 1. Direct transport recv() surfaces 0xC0000142 + diagnostic_context once, then yields None.
        let crash_args = vec![
            "/d".to_string(),
            "/c".to_string(),
            "exit".to_string(),
            "/b".to_string(),
            "-1073741502".to_string(),
        ];
        let tr = StdioTransport::spawn_sandboxed("cmd.exe", &crash_args, &env, Some(dir.path()), &cfg)
            .await
            .expect("spawn cmd.exe crash stub must succeed");
        let first = tokio::time::timeout(Duration::from_secs(10), tr.recv())
            .await
            .expect("recv must return promptly on early child crash");
        let err = first
            .expect("expected Some(Err) on 0xC0000142 crash")
            .expect_err("expected error payload on 0xC0000142 crash");
        let msg = err.to_string();
        assert!(msg.contains("0xC0000142"), "missing status code in: {msg}");
        assert!(msg.contains("winsta="), "missing winsta context in: {msg}");
        assert!(msg.contains("desktop="), "missing desktop context in: {msg}");
        assert!(tr.recv().await.is_none(), "subsequent recv() after crash must yield None");
        tr.close().await.unwrap();

        // 2. McpClient::connect propagates the diagnostic error instead of bare "MCP connection closed".
        let tr_client = Arc::new(
            StdioTransport::spawn_sandboxed("cmd.exe", &crash_args, &env, Some(dir.path()), &cfg)
                .await
                .expect("spawn cmd.exe crash stub for client must succeed"),
        );
        let client_err = match crate::client::McpClient::connect_with_roots_and_timeout(
            tr_client,
            Vec::new(),
            Duration::from_secs(10),
        )
        .await
        {
            Ok(_) => panic!("connect must fail when sandboxed child exits with 0xC0000142"),
            Err(e) => e,
        };
        let client_msg = client_err.to_string();
        assert!(
            client_msg.contains("0xC0000142") && client_msg.contains("winsta="),
            "client handshake error must preserve Win32 diagnostics, got: {client_msg}"
        );

        // 2b. Fast-exiting child closes stdin before send() writes -> send() must still surface 0xC0000142 diagnostics.
        let tr_send_race = StdioTransport::spawn_sandboxed("cmd.exe", &crash_args, &env, Some(dir.path()), &cfg)
            .await
            .expect("spawn cmd.exe crash stub for send race test must succeed");
        tokio::time::sleep(Duration::from_millis(250)).await;
        let send_err = tr_send_race
            .send(JsonRpcMessage::Notification(
                crate::jsonrpc::JsonRpcNotification::new("notifications/initialized", None),
            ))
            .await
            .expect_err("send() after 0xC0000142 child exit must fail");
        let send_msg = send_err.to_string();
        assert!(
            send_msg.contains("0xC0000142") && send_msg.contains("winsta=") && send_msg.contains("desktop="),
            "send() broken pipe after 0xC0000142 exit must preserve Win32 diagnostics, got: {send_msg}"
        );
        tr_send_race.close().await.unwrap();

        // 3. Clean exit 0 without output returns None without spurious error.
        let ok_args = vec![
            "/d".to_string(),
            "/c".to_string(),
            "exit".to_string(),
            "/b".to_string(),
            "0".to_string(),
        ];
        let tr_ok = StdioTransport::spawn_sandboxed("cmd.exe", &ok_args, &env, Some(dir.path()), &cfg)
            .await
            .expect("spawn cmd.exe exit 0 must succeed");
        let eof = tokio::time::timeout(Duration::from_secs(10), tr_ok.recv())
            .await
            .expect("recv must finish cleanly on exit 0");
        assert!(eof.is_none(), "clean exit 0 without JSON-RPC output must return None");
        tr_ok.close().await.unwrap();
    }

    #[tokio::test]
    async fn transport_cancel_safe_recv_and_isolated_cwd_and_cmd_quoting() {
        #[cfg(windows)]
        {
            let quoted = quote_cmd_arg(r"a\%b").unwrap();
            assert_eq!(quoted, r#""a\\"^%"b""#);
        }

        // 1. Two prepare_mcp_sandbox_cwd(None) calls must create unique isolated directories ending with mehh-mcp-cwd.
        let (cwd1, owner1) = prepare_mcp_sandbox_cwd(None).unwrap();
        let (cwd2, owner2) = prepare_mcp_sandbox_cwd(None).unwrap();
        assert!(cwd1.ends_with("mehh-mcp-cwd"));
        assert!(cwd2.ends_with("mehh-mcp-cwd"));
        assert_ne!(cwd1, cwd2);
        let owner1_path = owner1.clone().unwrap();
        assert!(owner1_path.exists());
        let _ = owner2.map(std::fs::remove_dir_all);

        // 2. StdioTransport::recv is cancel-safe when dropped mid-line under timeout,
        //    and close() deletes owned_temp_cwd.
        let (mut writer, reader) = tokio::io::duplex(4096);
        let boxed: Box<dyn AsyncRead + Unpin + Send> = Box::new(reader);
        let tr = StdioTransport {
            stdin_tx: std::sync::Mutex::new(None),
            writer_task: Mutex::new(None),
            stdout: Mutex::new(Some(BufReader::new(boxed))),
            #[cfg(windows)]
            stdout_task: Mutex::new(None),
            partial_line: Mutex::new(Vec::new()),
            child: Mutex::new(None),
            #[cfg(any(unix, windows))]
            process_tree: std::sync::Mutex::new(None),
            #[cfg(windows)]
            sandboxed_child: std::sync::Mutex::new(None),
            sandbox_status: None,
            proxy_guard: std::sync::Mutex::new(None),
            sandbox_cleanup: std::sync::Mutex::new(None),
            owned_temp_cwd: std::sync::Mutex::new(owner1),
            stderr_tail: Arc::new(Mutex::new(VecDeque::new())),
            stderr_task: Mutex::new(None),
            #[cfg(windows)]
            reader_threads: std::sync::Mutex::new(Vec::new()),
            max_message_bytes: DEFAULT_MAX_MESSAGE_BYTES,
            #[cfg(windows)]
            seen_valid_message: AtomicBool::new(false),
            closed: AtomicBool::new(false),
            closed_token: tokio_util::sync::CancellationToken::new(),
        };
        tokio::io::AsyncWriteExt::write_all(&mut writer, b"{\"jsonrpc\":\"2.0\",")
            .await
            .unwrap();
        let timed_out = tokio::time::timeout(Duration::from_millis(50), tr.recv()).await;
        assert!(timed_out.is_err(), "partial line should time out awaiting newline");

        tokio::io::AsyncWriteExt::write_all(&mut writer, b"\"method\":\"ping\"}\n")
            .await
            .unwrap();
        let msg = tr.recv().await.unwrap().unwrap();
        assert!(matches!(msg, JsonRpcMessage::Notification(n) if n.method == "ping"));
        tr.close().await.unwrap();
        assert!(!owner1_path.exists(), "close() must clean up owned_temp_cwd");

        // 3. StreamableHttpTransport::send stops on close() even if incoming channel is full.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 1024];
            let _ = sock.read(&mut buf).await;
            let body = r#"{"jsonrpc":"2.0","id":1,"result":{}}"#;
            let resp = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
            let _ = sock.write_all(resp.as_bytes()).await;
        });
        let http_tr = Arc::new(
            StreamableHttpTransport::try_new(format!("http://{addr}/mcp"), HashMap::new()).unwrap(),
        );
        for i in 0..256 {
            http_tr
                .incoming_tx
                .try_send(Ok(JsonRpcMessage::Notification(
                    crate::jsonrpc::JsonRpcNotification::new(format!("fill_{i}"), None),
                )))
                .unwrap();
        }
        let send_fut = http_tr.send(JsonRpcMessage::Request(
            crate::jsonrpc::JsonRpcRequest::new(serde_json::json!(1), "ping", None),
        ));
        let closer = tokio::spawn({
            let tr_c = http_tr.clone();
            async move {
                tokio::time::sleep(Duration::from_millis(80)).await;
                let _ = tr_c.close().await;
            }
        });
        let res = tokio::time::timeout(Duration::from_secs(2), send_fut)
            .await
            .expect("send must abort cleanly on close when incoming queue is full");
        assert!(res.is_err());
        let _ = closer.await;
        srv.abort();
    }

    #[tokio::test]
    async fn streamable_http_requires_matching_response_for_request_and_redacts_secrets() {
        let mut hdrs = HashMap::new();
        hdrs.insert("Authorization".to_string(), "Bearer tok_secret_123".to_string());
        hdrs.insert("Cookie".to_string(), "sid=cookie_val".to_string());
        hdrs.insert("X-Custom-Api-Key".to_string(), "key_val_456".to_string());
        let tr = StreamableHttpTransport::try_new("https://mcp.example.com/mcp", hdrs).unwrap();
        let secrets = tr.collect_secrets(None, None);
        assert!(secrets.contains(&"tok_secret_123"), "{secrets:?}");
        assert!(secrets.contains(&"cookie_val") || secrets.contains(&"sid=cookie_val"), "{secrets:?}");
        assert!(secrets.contains(&"key_val_456"), "{secrets:?}");

        // Server returns notification instead of Response to a JSON-RPC Request -> must error.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 1024];
            let _ = sock.read(&mut buf).await;
            let body = r#"{"jsonrpc":"2.0","method":"notifications/progress"}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = sock.write_all(resp.as_bytes()).await;
        });
        let bad_tr = StreamableHttpTransport::try_new(format!("http://{addr}/mcp"), HashMap::new()).unwrap();
        let err = bad_tr
            .send(JsonRpcMessage::Request(
                crate::jsonrpc::JsonRpcRequest::new(serde_json::json!(99), "tools/list", None),
            ))
            .await
            .expect_err("application/json response missing matching JsonRpcMessage::Response must error");
        assert!(!err.to_string().is_empty());
        srv.abort();
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn stdio_transport_temp_cwd_removed_after_forced_close() {
        let cfg = mehh_sandbox::SandboxConfig::default();
        let env = HashMap::new();
        let args = vec![
            "/d".to_string(),
            "/c".to_string(),
            "ping -n 10 127.0.0.1 >NUL".to_string(),
        ];
        let tr = StdioTransport::spawn_sandboxed("cmd.exe", &args, &env, None, &cfg)
            .await
            .expect("spawn_sandboxed with temp cwd must succeed");
        let temp_parent = tr
            .owned_temp_cwd
            .lock()
            .unwrap()
            .clone()
            .expect("owned_temp_cwd must be allocated when cwd is None");
        assert!(temp_parent.exists(), "temp cwd parent must exist before close");

        tr.close().await.unwrap();
        assert!(
            !temp_parent.exists(),
            "close() must remove temp cwd parent even after forced TerminateJobObject: {}",
            temp_parent.display()
        );
    }

    #[tokio::test]
    async fn unit2_review_fixes_transport_secrets_timeout_and_sandbox_status() {
        let tr = StreamableHttpTransport::try_new(
            "https://mcp.example.com/mcp?api_key=query_secret_9876",
            HashMap::new(),
        )
        .unwrap()
        .with_request_timeout(Duration::from_secs(9));
        let secrets = tr.collect_secrets(None, None);
        assert!(secrets.contains(&"query_secret_9876"), "{secrets:?}");
        assert_eq!(tr.sse_idle_timeout, Duration::from_secs(9));

        let tr_userinfo = StreamableHttpTransport::new(
            "https://user:p%40ss12345@mcp.example.com/mcp?env=production&token=abc12345",
            HashMap::new(),
        );
        let ui_secrets = tr_userinfo.collect_secrets(None, None);
        assert!(ui_secrets.contains(&"p%40ss12345"), "{ui_secrets:?}");
        assert!(ui_secrets.contains(&"p@ss12345"), "{ui_secrets:?}");
        assert!(ui_secrets.contains(&"abc12345"), "{ui_secrets:?}");
        assert!(!ui_secrets.contains(&"production"), "{ui_secrets:?}");

        let cfg = mehh_sandbox::SandboxConfig::default();
        let env = HashMap::new();
        let (cmd, args) = if cfg!(windows) {
            ("cmd.exe", vec!["/d".into(), "/c".into(), "echo ok".into()])
        } else {
            ("sh", vec!["-c".into(), "echo ok".into()])
        };
        let stdio = StdioTransport::spawn_sandboxed(cmd, &args, &env, None, &cfg)
            .await
            .unwrap();
        assert!(stdio.sandbox_status().is_some());
        stdio.close().await.unwrap();
    }

    #[tokio::test]
    async fn part2_transport_fixes_headers_sse_sandbox_and_secrets() {
        // 1. Wrapper dangerous env and proxy env filters + bwrap setenv injection
        assert!(is_dangerous_wrapper_env_key("LD_PRELOAD"));
        assert!(is_dangerous_wrapper_env_key("dyld_insert_libraries"));
        assert!(is_proxy_env_key("no_proxy"));

        #[cfg(unix)]
        {
            let mut bwrap_args = vec![
                "--ro-bind".into(),
                "/".into(),
                "/".into(),
                "--".into(),
                "node".into(),
                "srv.js".into(),
            ];
            let mut env = HashMap::new();
            env.insert("FOO".into(), "bar".into());
            env.insert("no_proxy".into(), "*".into());
            env.insert("LD_PRELOAD".into(), "/evil/lib.so".into());
            env.insert("BASH_ENV".into(), "/evil/rc.sh".into());
            env.insert("TMPDIR".into(), "/bad".into());
            inject_bwrap_setenv(
                &mut bwrap_args,
                &env,
                &[("TMPDIR".into(), "/safe".into())],
                true,
            );
            assert!(bwrap_args.windows(3).any(|w| w == ["--setenv", "FOO", "bar"]));
            assert!(!bwrap_args.iter().any(|a| a == "no_proxy"));
            assert!(!bwrap_args.iter().any(|a| a == "LD_PRELOAD"));
            assert!(!bwrap_args.iter().any(|a| a == "BASH_ENV"));
            assert!(!bwrap_args.iter().any(|a| a == "/bad"));
        }

        // 2. Windows relative ./foo resolves PATHEXT (.cmd)
        #[cfg(windows)]
        {
            let dir = crate::TempTestDir::new("win_rel_pathext");
            let script = dir.path().join("mcp_tool.cmd");
            std::fs::write(&script, "@echo off\r\n").unwrap();
            let without_ext = dir.path().join("mcp_tool").to_string_lossy().into_owned();
            let resolved = resolve_windows_command(&without_ext, &HashMap::new());
            assert_eq!(resolved, script);
        }

        // 3. sanitize_url_for_error fallback strips userinfo and cookie secrets are split
        assert_eq!(
            sanitize_url_for_error("http://[::bad/http://alice:topsecret@host/mcp?k=1#frag"),
            "http://[::bad/http://alice:topsecret@host/mcp"
        );
        assert_eq!(
            sanitize_url_for_error("https://alice:topsecret@not valid url/mcp?token=x"),
            "https://not valid url/mcp"
        );

        let mut hdrs = HashMap::new();
        hdrs.insert("Cookie".into(), "a=1; session=cookie_secret_xyz; c=2".into());
        hdrs.insert("accept".into(), "application/custom".into());
        hdrs.insert("content-type".into(), "text/plain".into());
        let tr = StreamableHttpTransport::try_new("https://mcp.example.com/mcp", hdrs)
            .unwrap()
            .with_sandbox_config(mehh_sandbox::SandboxConfig {
                policy: mehh_sandbox::SandboxPolicy::WorkspaceWrite,
                network: mehh_sandbox::NetworkMode::Off,
                ..Default::default()
            });
        let secrets = tr.collect_secrets(None, None);
        assert!(secrets.contains(&"cookie_secret_xyz"), "{secrets:?}");

        // Header deduplication replaces lowercase accept/content-type rather than duplicating
        let hmap = tr.build_request_headers(Some("tok"), Some("sid1"), Some("2025-03-26"), true);
        assert_eq!(hmap.get_all("accept").iter().count(), 1);
        assert_eq!(hmap.get_all("content-type").iter().count(), 1);
        assert_eq!(
            hmap.get("accept").unwrap().to_str().unwrap(),
            "application/json, text/event-stream"
        );

        // Sandbox NetworkMode::Off blocks send() on StreamableHttpTransport
        let err = tr
            .send(JsonRpcMessage::Notification(
                crate::jsonrpc::JsonRpcNotification::new("notifications/initialized", None),
            ))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("network=off"), "{err}");

        // 4. Whitespace-only SSE event skipped, single synthetic error on SSE failure
        let (tx, mut rx) = mpsc::channel(8);
        let closed = tokio_util::sync::CancellationToken::new();
        let mut delivered = false;
        let ws_events = vec![mehh_ai::sse::SseEvent {
            event: None,
            data: "   \t  ".to_string(),
        }];
        assert!(forward_sse_events(ws_events, &tx, &closed, Some(&serde_json::json!(7)), &mut delivered).await);
        assert!(rx.try_recv().is_err(), "whitespace-only SSE keepalive must be ignored");

        emit_sse_stream_failure(&tx, &closed, Some(serde_json::json!(7)), false, "idle timeout".into()).await;
        let first = rx.recv().await.unwrap().unwrap();
        assert!(matches!(first, JsonRpcMessage::Response(r) if r.id == serde_json::json!(7)));
        assert!(rx.try_recv().is_err(), "must emit exactly one synthetic response, not Err + Response");
    }

    #[test]
    fn prepare_mcp_sandbox_cwd_prunes_stale_mehh_mcp_dirs_older_than_10m() {
        let temp_base = crate::TempTestDir::new("mcp_prune");
        let stale = temp_base.path().join("mehh-mcp-stale-dir");
        std::fs::create_dir_all(&stale).unwrap();
        std::fs::write(stale.join("marker"), b"old").unwrap();
        let unrelated = temp_base.path().join("keep-other-dir");
        std::fs::create_dir_all(&unrelated).unwrap();
        std::fs::write(unrelated.join("marker"), b"keep").unwrap();

        let stale_mtime = std::fs::metadata(&stale).unwrap().modified().unwrap();

        // Within 5m (< 10m): must NOT prune stale dir yet.
        prune_stale_mcp_dirs_in_at(
            temp_base.path(),
            Duration::from_secs(600),
            stale_mtime + Duration::from_secs(300),
        );
        assert!(stale.exists(), "dir younger than 10m must not be pruned");
        assert!(unrelated.exists());

        // Past 10m (601s): stale mehh-mcp-* dir must be pruned, unrelated dir kept.
        prune_stale_mcp_dirs_in_at(
            temp_base.path(),
            Duration::from_secs(600),
            stale_mtime + Duration::from_secs(601),
        );
        assert!(!stale.exists(), "stale mehh-mcp-* dir > 10m must be pruned");
        assert!(unrelated.exists(), "non-mehh-mcp-* dir must never be pruned");

        // Fresh creation via prepare_mcp_sandbox_cwd_in succeeds inside temp_base.
        let (dir, cleanup_parent) =
            prepare_mcp_sandbox_cwd_in(None, temp_base.path()).unwrap();
        assert!(dir.exists());
        if let Some(p) = cleanup_parent {
            let _ = std::fs::remove_dir_all(p);
        }
    }
}
