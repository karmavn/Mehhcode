//! Transport layer for MCP: In-memory and Stdio transports.

use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use anyhow::Context;
use async_trait::async_trait;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{mpsc, Mutex};

use crate::jsonrpc::JsonRpcMessage;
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
fn resolve_windows_command(
    command: &str,
    env: &HashMap<String, String>,
    cwd: Option<&Path>,
) -> std::path::PathBuf {
    let exts = windows_pathext_list(env);
    let lower_cmd = command.to_ascii_lowercase();
    let has_known_ext = exts.iter().any(|ext| lower_cmd.ends_with(ext));

    if command.contains(['/', '\\', ':']) {
        let raw_p = std::path::PathBuf::from(command);
        let p = if raw_p.is_relative() {
            cwd.map_or_else(|| raw_p.clone(), |base| base.join(&raw_p))
        } else {
            raw_p
        };
        if !has_known_ext && !p.is_file() {
            let base_str = p.to_string_lossy();
            for ext in &exts {
                let candidate = std::path::PathBuf::from(format!("{base_str}{ext}"));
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
enum WindowsStdioSpec {
    CmdBatch {
        cmd_exe: String,
        inner_args: String,
    },
    Direct {
        program: std::path::PathBuf,
    },
}

#[cfg(windows)]
fn prepare_windows_stdio_spec(
    command: &str,
    args: &[String],
    env: &HashMap<String, String>,
    cwd: Option<&Path>,
) -> anyhow::Result<WindowsStdioSpec> {
    let resolved = resolve_windows_command(command, env, cwd);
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
        Ok(WindowsStdioSpec::CmdBatch {
            cmd_exe,
            inner_args: parts.join(" "),
        })
    } else {
        Ok(WindowsStdioSpec::Direct { program: resolved })
    }
}

#[cfg(windows)]
fn build_stdio_command(
    command: &str,
    args: &[String],
    env: &HashMap<String, String>,
    cwd: Option<&Path>,
) -> anyhow::Result<Command> {
    match prepare_windows_stdio_spec(command, args, env, cwd)? {
        WindowsStdioSpec::CmdBatch {
            cmd_exe,
            inner_args,
        } => {
            use std::os::windows::process::CommandExt;
            let mut cmd = Command::new(cmd_exe);
            cmd.args(["/d", "/s", "/v:off", "/c"]);
            cmd.as_std_mut().raw_arg(format!("\"{inner_args}\""));
            Ok(cmd)
        }
        WindowsStdioSpec::Direct { program } => {
            let mut cmd = Command::new(program);
            cmd.args(args);
            Ok(cmd)
        }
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
    cwd: Option<&Path>,
) -> anyhow::Result<(String, Vec<String>, Option<String>)> {
    match prepare_windows_stdio_spec(command, args, env, cwd)? {
        WindowsStdioSpec::CmdBatch {
            cmd_exe,
            inner_args,
        } => {
            let raw_cmdline = format!("\"{cmd_exe}\" /d /s /v:off /c \"{inner_args}\"");
            Ok((cmd_exe, Vec::new(), Some(raw_cmdline)))
        }
        WindowsStdioSpec::Direct { program } => Ok((
            program.to_string_lossy().into_owned(),
            args.to_vec(),
            None,
        )),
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

fn is_link_or_reparse_meta(meta: &std::fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if (meta.file_attributes() & 0x0400) != 0 {
            return true;
        }
    }
    meta.file_type().is_symlink()
}

fn owner_pid_is_live(dir: &Path) -> bool {
    let pid_file = dir.join(".owner.pid");
    let Ok(raw) = std::fs::read_to_string(&pid_file) else {
        return false;
    };
    let Ok(pid) = raw.trim().parse::<u32>() else {
        return false;
    };
    mehh_sandbox::is_pid_alive(pid)
}

fn prune_stale_mcp_dirs_in_at(base: &Path, max_age: Duration, now: std::time::SystemTime) {
    let Ok(entries) = std::fs::read_dir(base) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        // Never prune MCP output directories (`mehh-mcp-out-*`).
        if !name_str.starts_with("mehh-mcp-") || name_str.starts_with("mehh-mcp-out-") {
            continue;
        }
        let path = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if is_link_or_reparse_meta(&meta) || !meta.is_dir() {
            continue;
        }
        if owner_pid_is_live(&path) {
            continue;
        }
        let Ok(modified) = meta.modified() else {
            continue;
        };
        if now
            .duration_since(modified)
            .is_ok_and(|age| age > max_age)
        {
            let _ = std::fs::remove_dir_all(path);
        }
    }
}

fn create_mcp_sandbox_cwd_at(parent: &Path) -> anyhow::Result<std::path::PathBuf> {
    let create_new_dir = |path: &Path| -> std::io::Result<()> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            std::fs::DirBuilder::new()
                .recursive(false)
                .mode(0o700)
                .create(path)
        }
        #[cfg(not(unix))]
        {
            std::fs::create_dir(path)
        }
    };
    create_new_dir(parent)?;
    if let Err(err) = std::fs::write(parent.join(".owner.pid"), std::process::id().to_string()) {
        let _ = std::fs::remove_dir_all(parent);
        return Err(err.into());
    }
    let dir = parent.join("mehh-mcp-cwd");
    if let Err(err) = create_new_dir(&dir) {
        let _ = std::fs::remove_dir_all(parent);
        return Err(err.into());
    }
    Ok(dir)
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
            std::fs::create_dir_all(temp_base)?;
            let parent = temp_base.join(format!("mehh-mcp-{}", uuid::Uuid::new_v4()));
            let dir = create_mcp_sandbox_cwd_at(&parent)?;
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
fn filter_bwrap_env(
    env: &HashMap<String, String>,
    sandbox_extra_env: &[(String, String)],
    strip_proxy_env: bool,
) -> HashMap<String, String> {
    let mut out = HashMap::with_capacity(env.len());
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
        out.insert(k.clone(), v.clone());
    }
    out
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
                    build_windows_raw_stdio_cmdline(&cmd_owned, &args_owned, &env_owned, Some(&effective_cwd))?;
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
        let cleanup_guard = inv.take_cleanup_guard();
        let wrapper_used = inv.status.is_enforced() || inv.program != command;
        #[cfg(unix)]
        let filtered_bwrap_env = if is_bwrap_program(&inv.program) {
            // `bwrap` does not pass `--clearenv`, so pass declared env vars via
            // process environment instead of `--setenv KEY VALUE` on argv where
            // secrets would be exposed via `/proc/<pid>/cmdline`.
            filter_bwrap_env(env, &inv.extra_env, strip_proxy_env)
        } else {
            HashMap::new()
        };
        #[cfg(unix)]
        let spawn_env_ref = if is_bwrap_program(&inv.program) {
            &filtered_bwrap_env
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
        let mut cmd = build_stdio_command(command, args, env, cwd)?;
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
                let _ = sb.wait_job_empty_timeout(150);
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
        #[cfg(windows)]
        if write_res.is_err() {
            if let Some(crash_err) = self.windows_early_crash_error().await {
                return Err(crash_err);
            }
        }
        write_res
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    static TEST_ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    #[tokio::test]
    async fn fuzz_bounded_frames() {
        for input in mehh_test_support::mutated_inputs(b"{\"jsonrpc\":\"2.0\",\"id\":1}\n{}\n") {
            let mut reader = tokio::io::BufReader::with_capacity(3, input.as_slice());
            let first = input.split_inclusive(|b| *b == b'\n').next();
            let result = read_bounded_line(&mut reader, &mut Vec::new(), 24).await;
            if first.is_some_and(|line| line.len() > 24) {
                assert!(result.is_err());
            } else {
                assert_eq!(result.unwrap().as_deref(), first);
            }
        }
    }

    #[tokio::test]
    async fn property_frame_limit_is_independent_of_buffer_capacity() {
        for size in 0..=64 {
            for cap in [1, 2, 7, 64] {
                let mut data = vec![b'x'; size];
                data.extend_from_slice(b"\nnext\n");
                let mut reader = tokio::io::BufReader::with_capacity(cap, data.as_slice());
                let mut buf = Vec::new();
                let result = read_bounded_line(&mut reader, &mut buf, 32).await;
                assert!(buf.is_empty());
                if size >= 32 {
                    assert!(result.is_err());
                } else {
                    assert_eq!(result.unwrap().unwrap(), &data[..=size]);
                    assert_eq!(read_bounded_line(&mut reader, &mut buf, 32).await.unwrap().unwrap(), b"next\n");
                }
            }
        }
    }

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
        let _env_lock = TEST_ENV_LOCK.lock().await;
        struct EnvGuard<'a> {
            prev: Vec<(&'static str, Option<std::ffi::OsString>)>,
            _lock: &'a tokio::sync::MutexGuard<'a, ()>,
        }
        impl<'a> EnvGuard<'a> {
            fn set(
                entries: &[(&'static str, &str)],
                lock: &'a tokio::sync::MutexGuard<'a, ()>,
            ) -> Self {
                let mut prev = Vec::new();
                for (k, v) in entries {
                    prev.push((*k, std::env::var_os(k)));
                    std::env::set_var(k, v);
                }
                Self { prev, _lock: lock }
            }
        }
        impl Drop for EnvGuard<'_> {
            fn drop(&mut self) {
                for (k, prev) in &self.prev {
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
        ], &_env_lock);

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
    async fn unit2_review_fixes_stdio_sandbox_status() {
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
    async fn part2_transport_fixes_stdio_sandbox_and_pathext() {
        // 1. Wrapper dangerous env and proxy env filters + bwrap setenv injection
        assert!(is_dangerous_wrapper_env_key("LD_PRELOAD"));
        assert!(is_dangerous_wrapper_env_key("dyld_insert_libraries"));
        assert!(is_proxy_env_key("no_proxy"));

        #[cfg(unix)]
        {
            let mut env = HashMap::new();
            env.insert("FOO".into(), "bar".into());
            env.insert("no_proxy".into(), "*".into());
            env.insert("LD_PRELOAD".into(), "/evil/lib.so".into());
            env.insert("BASH_ENV".into(), "/evil/rc.sh".into());
            env.insert("TMPDIR".into(), "/bad".into());
            let filtered = filter_bwrap_env(
                &env,
                &[("TMPDIR".into(), "/safe".into())],
                true,
            );
            assert_eq!(filtered.get("FOO").map(String::as_str), Some("bar"));
            assert!(!filtered.contains_key("no_proxy"));
            assert!(!filtered.contains_key("LD_PRELOAD"));
            assert!(!filtered.contains_key("BASH_ENV"));
            assert!(!filtered.contains_key("TMPDIR"));
        }

        // 2. Windows relative ./foo resolves PATHEXT (.cmd)
        #[cfg(windows)]
        {
            let dir = crate::TempTestDir::new("win_rel_pathext");
            let script = dir.path().join("mcp_tool.cmd");
            std::fs::write(&script, "@echo off\r\n").unwrap();
            let without_ext = dir.path().join("mcp_tool").to_string_lossy().into_owned();
            let resolved = resolve_windows_command(&without_ext, &HashMap::new(), None);
            assert_eq!(resolved, script);
            let rel_resolved =
                resolve_windows_command("./mcp_tool", &HashMap::new(), Some(dir.path()));
            assert_eq!(
                std::fs::canonicalize(&rel_resolved).unwrap(),
                std::fs::canonicalize(&script).unwrap()
            );
        }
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

    #[test]
    fn create_mcp_sandbox_cwd_rejects_preexisting_parent_and_sets_0700_on_unix() {
        let temp_base = crate::TempTestDir::new("mcp_nonrec");
        let existing = temp_base.path().join("mehh-mcp-existing");
        std::fs::create_dir(&existing).unwrap();
        let sentinel = existing.join("keep.txt");
        std::fs::write(&sentinel, b"keep").unwrap();

        let err = create_mcp_sandbox_cwd_at(&existing).unwrap_err();
        let io_err = err
            .downcast_ref::<std::io::Error>()
            .expect("expected io::Error for pre-existing parent");
        assert_eq!(io_err.kind(), std::io::ErrorKind::AlreadyExists);
        assert!(sentinel.exists(), "pre-existing directory must not be deleted");
        assert!(
            !existing.join(".owner.pid").exists(),
            "must not write .owner.pid into pre-existing directory"
        );

        let fresh_parent = temp_base.path().join("mehh-mcp-fresh");
        let fresh_dir = create_mcp_sandbox_cwd_at(&fresh_parent).unwrap();
        assert!(fresh_dir.is_dir());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            for p in [&fresh_parent, &fresh_dir] {
                let mode = std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
                assert_eq!(mode, 0o700, "expected mode 0o700 on {}", p.display());
            }
        }
    }
}
