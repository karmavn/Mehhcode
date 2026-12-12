//! Shared helpers for the `mehh` CLI.

use std::io::Read;
use std::path::PathBuf;
use std::time::Duration;
use mehh_ai::{TextContent, UserContent, UserContentBlock};
use mehh_coding_agent::trust::TrustOverride;
use mehh_coding_agent::ProcessedPromptArgs;
use tokio::time::{timeout, timeout_at, Instant};

pub const MAX_STDIN_BYTES: usize = 16 * 1024 * 1024;
const STDIN_READ_CHUNK_BYTES: usize = 64 * 1024;
const SUPPLEMENTARY_IDLE_TIMEOUT: Duration = Duration::from_secs(5);
const SUPPLEMENTARY_MAX_WALL_BUDGET: Duration = Duration::from_secs(30);
const FIRST_READ_IDLE_WINDOW: Duration = Duration::from_millis(500);

#[derive(clap::Parser, Debug, Clone, PartialEq, Eq)]
#[command(
    name = "mehh",
    version,
    about = "mehh coding agent CLI",
    after_help = "Examples:\n  mehh                                    Start interactive TUI session\n  mehh -p \"Summarize recent git changes\"  Run a single non-interactive prompt\n  mehh --mode json -p \"List crates\"       Stream JSON event lines to stdout\n  mehh -r=abc123                          Resume a specific session by ID or prefix\n  mehh --provider openrouter -m anthropic/claude-sonnet-4 \"Review diff\"\n  mehh --login openrouter                 Store an API key in ~/.mehh/agent/auth.json"
)]
pub struct CliArgs {
    #[arg(help = "Prompt text or @file arguments")]
    pub prompt: Vec<String>,

    #[arg(
        short = 'p',
        long = "print",
        help = "Run prompt non-interactively and print the final response",
        help_heading = "Output & Automation"
    )]
    pub print: bool,

    #[arg(
        short = 'c',
        long = "continue",
        help = "Continue the most recent saved session for this directory",
        help_heading = "Session"
    )]
    pub continue_session: bool,

    #[arg(
        short = 'r',
        long = "resume",
        num_args = 0..=1,
        require_equals = true,
        value_name = "SESSION",
        help = "Resume a saved session (-r=<SESSION> by ID/prefix, or -r interactively)",
        help_heading = "Session"
    )]
    pub resume: Option<Option<String>>,

    #[arg(
        long = "login",
        value_name = "PROVIDER",
        help = "Authenticate and store credentials for a provider",
        help_heading = "Model & Provider"
    )]
    pub login: Option<String>,

    #[arg(
        long = "logout",
        value_name = "PROVIDER",
        help = "Remove stored credentials for a provider",
        help_heading = "Model & Provider"
    )]
    pub logout: Option<String>,

    #[arg(
        long = "mode",
        default_value = "text",
        help = "Output mode: text, json, rpc, or interactive",
        help_heading = "Output & Automation"
    )]
    pub mode: String,

    #[arg(
        long = "permission-mode",
        value_name = "MODE",
        help = "Approval mode (e.g. default, plan, accept-edits, bypass)",
        help_heading = "Sandbox & Permissions"
    )]
    pub permission_mode: Option<String>,

    #[arg(
        long = "worker-model",
        value_name = "MODEL",
        help = "Override model used by subagent workers",
        help_heading = "Model & Provider"
    )]
    pub worker_model: Option<String>,

    #[arg(
        long = "lead-turns",
        value_name = "TURNS",
        help = "Maximum reasoning turns for lead orchestration",
        help_heading = "Output & Automation"
    )]
    pub lead_turns: Option<usize>,

    #[arg(
        short = 'm',
        long = "model",
        help = "Model ID or provider/model slug (e.g. claude-sonnet-4)",
        help_heading = "Model & Provider"
    )]
    pub model: Option<String>,

    #[arg(
        long = "provider",
        help = "Provider name (e.g. anthropic, openai, openrouter, gemini)",
        help_heading = "Model & Provider"
    )]
    pub provider: Option<String>,

    #[arg(
        long = "api-key",
        help = "Explicit API key override for the selected provider",
        help_heading = "Model & Provider"
    )]
    pub api_key: Option<String>,

    #[arg(
        long = "thinking",
        help = "Reasoning effort: off, minimal, low, medium, high, xhigh, max",
        help_heading = "Model & Provider"
    )]
    pub thinking: Option<String>,

    #[arg(
        long = "system-prompt",
        help = "Replace the default system prompt text or file path",
        help_heading = "Model & Provider"
    )]
    pub system_prompt: Option<String>,

    #[arg(
        long = "append-system-prompt",
        help = "Append additional instructions to the system prompt",
        help_heading = "Model & Provider"
    )]
    pub append_system_prompt: Option<String>,

    #[arg(
        long = "session",
        help = "Use or create an explicit session .jsonl file path",
        help_heading = "Session"
    )]
    pub session: Option<PathBuf>,

    #[arg(
        long = "no-session",
        help = "Run in memory without reading or writing session files",
        help_heading = "Session"
    )]
    pub no_session: bool,

    #[arg(
        long = "no-tools",
        help = "Disable all built-in tools and MCP tools",
        help_heading = "Tools & MCP"
    )]
    pub no_tools: bool,

    #[arg(
        long = "no-mcp",
        help = "Disable loading and connecting configured MCP servers",
        help_heading = "Tools & MCP"
    )]
    pub no_mcp: bool,

    #[arg(
        long = "codemode",
        help = "Expose bundled JS sandbox codemode execution tool",
        help_heading = "Tools & MCP"
    )]
    pub codemode: bool,

    #[arg(
        long = "list-models",
        help = "Print available catalog and custom models as JSON lines and exit",
        help_heading = "Model & Provider"
    )]
    pub list_models: bool,

    #[arg(
        long = "trust",
        help = "Trust the current workspace project configuration non-interactively",
        help_heading = "Session"
    )]
    pub trust: bool,

    #[arg(
        long = "name",
        value_name = "NAME",
        help = "Assign a human-readable display name to the session",
        help_heading = "Session"
    )]
    pub name: Option<String>,

    #[arg(
        long = "session-id",
        value_name = "ID",
        help = "Create or target a session with a specific session ID",
        help_heading = "Session"
    )]
    pub session_id: Option<String>,

    #[arg(
        long = "session-dir",
        value_name = "PATH",
        help = "Override the directory used for reading and saving sessions",
        help_heading = "Session"
    )]
    pub session_dir: Option<PathBuf>,

    #[arg(
        long = "fork",
        value_name = "ENTRY_ID",
        help = "Fork the session starting from a specific entry ID",
        help_heading = "Session"
    )]
    pub fork: Option<String>,

    #[arg(
        long = "models",
        value_name = "MODELS",
        help = "Comma/space-separated list of scoped models for Ctrl+P cycling",
        help_heading = "Model & Provider"
    )]
    pub models: Option<String>,

    #[arg(
        long = "tools",
        value_name = "TOOLS",
        help = "Comma-separated allowlist of built-in tools to enable",
        help_heading = "Tools & MCP"
    )]
    pub tools: Option<String>,

    #[arg(
        long = "exclude-tools",
        value_name = "TOOLS",
        help = "Comma-separated list of built-in tools to disable",
        help_heading = "Tools & MCP"
    )]
    pub exclude_tools: Option<String>,

    #[arg(
        long = "no-builtin-tools",
        help = "Disable built-in file/shell tools while keeping MCP tools",
        help_heading = "Tools & MCP"
    )]
    pub no_builtin_tools: bool,

    #[arg(
        long = "export",
        value_name = "SESSION_FILE",
        help = "Export a saved session .jsonl file to standalone HTML",
        help_heading = "Session"
    )]
    pub export: Option<PathBuf>,

    #[arg(
        long = "skills",
        help = "Explicitly enable loading project and user skills",
        help_heading = "Model & Provider"
    )]
    pub skills: bool,

    #[arg(
        long = "no-skills",
        help = "Disable loading skills",
        help_heading = "Model & Provider"
    )]
    pub no_skills: bool,

    #[arg(
        long = "prompt-templates",
        help = "Explicitly enable loading slash prompt templates",
        help_heading = "Model & Provider"
    )]
    pub prompt_templates: bool,

    #[arg(
        long = "no-prompt-templates",
        help = "Disable loading slash prompt templates",
        help_heading = "Model & Provider"
    )]
    pub no_prompt_templates: bool,

    #[arg(
        long = "use-theme",
        value_name = "THEME",
        help = "Load a built-in theme (dark/light) or custom theme JSON path",
        help_heading = "Model & Provider"
    )]
    pub use_theme: Option<String>,

    #[arg(
        long = "no-themes",
        help = "Ignore custom theme files and use the built-in dark theme",
        help_heading = "Model & Provider"
    )]
    pub no_themes: bool,

    #[arg(
        long = "no-context-files",
        help = "Skip loading AGENTS.md / MEHH.md context files",
        help_heading = "Model & Provider"
    )]
    pub no_context_files: bool,

    #[arg(
        short = 'v',
        long = "verbose",
        help = "Print resolved model, provider, and diagnostic details to stderr",
        help_heading = "Output & Automation"
    )]
    pub verbose: bool,

    #[arg(
        long = "approve",
        help = "Approve workspace trust/project commands automatically",
        help_heading = "Sandbox & Permissions"
    )]
    pub approve: bool,

    #[arg(
        long = "no-approve",
        help = "Deny untrusted workspace execution without prompting",
        help_heading = "Sandbox & Permissions"
    )]
    pub no_approve: bool,

    #[arg(
        long = "sandbox",
        value_name = "POLICY",
        help = "Filesystem sandbox policy: off, workspace-write, or read-only",
        help_heading = "Sandbox & Permissions"
    )]
    pub sandbox: Option<String>,

    #[arg(
        long = "sandbox-net",
        value_name = "MODE",
        help = "Network access mode inside sandbox: off, allowlist, or full",
        help_heading = "Sandbox & Permissions"
    )]
    pub sandbox_net: Option<String>,

    #[arg(
        long = "sandbox-allow-domain",
        value_name = "DOMAIN",
        help = "Permit outbound sandbox network access to a specific domain",
        help_heading = "Sandbox & Permissions"
    )]
    pub sandbox_allow_domain: Vec<String>,

    #[arg(
        long = "sandbox-strict",
        help = "Fail closed if the requested OS sandbox backend is unavailable",
        help_heading = "Sandbox & Permissions"
    )]
    pub sandbox_strict: bool,

    #[arg(
        long = "sandbox-backend",
        value_name = "BACKEND",
        help = "Select OS sandbox backend: auto, native, or none",
        help_heading = "Sandbox & Permissions"
    )]
    pub sandbox_backend: Option<String>,
}

fn validate_session_id(id: &str) -> anyhow::Result<()> {
    if id.is_empty() {
        anyhow::bail!("--session-id cannot be empty");
    }
    if id.chars().any(|c| c.is_whitespace()) {
        anyhow::bail!("--session-id cannot contain whitespace");
    }
    if id.chars().any(|c| c.is_control()) {
        anyhow::bail!("--session-id cannot contain control characters");
    }
    if id.contains('/') || id.contains('\\') || id.contains(':') {
        anyhow::bail!("--session-id cannot contain path separators or ':'");
    }
    if id == "." || id.contains("..") {
        anyhow::bail!("--session-id cannot be '.' or contain '..'");
    }
    Ok(())
}

impl CliArgs {
    pub fn validate(&self) -> anyhow::Result<()> {
        if (self.approve || self.trust) && self.no_approve {
            anyhow::bail!("Cannot specify both --approve/--trust and --no-approve");
        }
        let parsed_perm_mode = if let Some(ref mode) = self.permission_mode {
            Some(
                mode.parse::<mehh_coding_agent::PermissionMode>()
                    .map_err(|e| anyhow::anyhow!("Invalid --permission-mode: {e}"))?,
            )
        } else {
            None
        };
        if self.approve && parsed_perm_mode.is_some() {
            anyhow::bail!("Cannot combine --approve with --permission-mode");
        }
        if self.no_approve && parsed_perm_mode == Some(mehh_coding_agent::PermissionMode::Auto) {
            anyhow::bail!("Cannot combine --no-approve with --permission-mode auto");
        }
        let parsed_policy = if let Some(ref policy) = self.sandbox {
            Some(
                policy
                    .parse::<mehh_coding_agent::SandboxPolicy>()
                    .map_err(|e| anyhow::anyhow!("Invalid --sandbox policy: {e}"))?,
            )
        } else {
            None
        };
        let parsed_net = if let Some(ref net) = self.sandbox_net {
            Some(
                net.parse::<mehh_coding_agent::NetworkMode>()
                    .map_err(|e| anyhow::anyhow!("Invalid --sandbox-net mode: {e}"))?,
            )
        } else {
            None
        };
        let parsed_backend = if let Some(ref backend) = self.sandbox_backend {
            Some(
                backend
                    .parse::<mehh_coding_agent::SandboxBackendPreference>()
                    .map_err(|e| anyhow::anyhow!("Invalid --sandbox-backend: {e}"))?,
            )
        } else {
            None
        };
        if parsed_backend == Some(mehh_coding_agent::SandboxBackendPreference::None)
            && self.sandbox_strict
        {
            anyhow::bail!("Cannot combine --sandbox-backend none with --sandbox-strict");
        }
        if self.no_approve
            && parsed_backend == Some(mehh_coding_agent::SandboxBackendPreference::None)
        {
            anyhow::bail!("Cannot combine --no-approve with --sandbox-backend none");
        }
        for domain in &self.sandbox_allow_domain {
            mehh_coding_agent::normalize_domain_pattern(domain).map_err(|e| {
                anyhow::anyhow!("Invalid --sandbox-allow-domain '{domain}': {e}")
            })?;
        }
        if !self.sandbox_allow_domain.is_empty()
            && matches!(
                parsed_net,
                Some(mehh_coding_agent::NetworkMode::Off | mehh_coding_agent::NetworkMode::Full)
            )
        {
            anyhow::bail!(
                "Cannot specify --sandbox-allow-domain together with --sandbox-net off or --sandbox-net full"
            );
        }
        if parsed_policy == Some(mehh_coding_agent::SandboxPolicy::DangerFullAccess)
            && self.sandbox_strict
        {
            anyhow::bail!("Cannot combine --sandbox full-access with --sandbox-strict");
        }
        if parsed_policy == Some(mehh_coding_agent::SandboxPolicy::DangerFullAccess)
            && (parsed_net.is_some_and(|n| n != mehh_coding_agent::NetworkMode::Full)
                || !self.sandbox_allow_domain.is_empty())
        {
            anyhow::bail!(
                "Cannot combine --sandbox full-access with restricted network flags (--sandbox-net off/allowlist or --sandbox-allow-domain)"
            );
        }
        if self.no_approve
            && (parsed_policy.is_some_and(|p| p != mehh_coding_agent::SandboxPolicy::ReadOnly)
                || parsed_net.is_some_and(|n| n != mehh_coding_agent::NetworkMode::Off)
                || !self.sandbox_allow_domain.is_empty())
        {
            anyhow::bail!(
                "Cannot combine --no-approve with write or network sandbox relaxations (--sandbox workspace-write/full-access, --sandbox-net allowlist/full, --sandbox-allow-domain)"
            );
        }
        if self.login.is_some() && self.logout.is_some() {
            anyhow::bail!("Cannot specify both --login and --logout");
        }
        let cli_mode = parse_cli_mode(&self.mode)?;
        if self.print && matches!(cli_mode, CliMode::Rpc | CliMode::Interactive) {
            anyhow::bail!(
                "Cannot specify -p/--print with --mode {}",
                self.mode.trim()
            );
        }
        if matches!(cli_mode, CliMode::Rpc | CliMode::Interactive) && !self.prompt.is_empty() {
            anyhow::bail!(
                "Cannot pass prompt arguments with --mode {}",
                self.mode.trim()
            );
        }
        if self.no_session
            && (self.continue_session || self.resume.is_some() || self.session.is_some())
        {
            anyhow::bail!(
                "Cannot specify --no-session with session resumption or session file flags"
            );
        }
        if self.continue_session && self.session.is_some() {
            anyhow::bail!("Cannot specify both -c/--continue and --session");
        }
        if self.continue_session && self.resume.is_some() {
            anyhow::bail!("Cannot specify both -c/--continue and -r/--resume");
        }
        if self.resume.is_some() && self.session.is_some() {
            anyhow::bail!("Cannot specify both -r/--resume and --session");
        }
        if self.fork.is_some()
            && !(self.continue_session || self.resume.is_some() || self.session.is_some())
        {
            anyhow::bail!(
                "--fork requires an existing session (-c/--continue, -r/--resume, or --session)"
            );
        }
        if self.session_dir.is_some() && (self.no_session || self.session.is_some()) {
            anyhow::bail!("--session-dir cannot be combined with --no-session or --session");
        }
        if let Some(ref id) = self.session_id {
            if self.no_session
                || self.session.is_some()
                || self.continue_session
                || self.resume.is_some()
            {
                anyhow::bail!(
                    "--session-id cannot be combined with --no-session, --session, -c/--continue, or -r/--resume"
                );
            }
            validate_session_id(id)?;
        }
        if self.skills && self.no_skills {
            anyhow::bail!("Cannot specify both --skills and --no-skills");
        }
        if self.prompt_templates && self.no_prompt_templates {
            anyhow::bail!("Cannot specify both --prompt-templates and --no-prompt-templates");
        }
        if self.use_theme.is_some() && self.no_themes {
            anyhow::bail!("Cannot specify both --use-theme and --no-themes");
        }
        Ok(())
    }

    pub fn trust_override(&self) -> TrustOverride {
        if self.no_approve {
            TrustOverride::NoApprove
        } else if self.trust {
            // --approve only controls tool approvals. Letting it also trust the
            // repo would enable project MCP servers, skills and instructions
            // without the user ever making a trust decision.
            TrustOverride::Approve
        } else {
            TrustOverride::None
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CliMode {
    Text,
    Json,
    Rpc,
    Interactive,
}

/// Compute bounded optimal string alignment (Damerau-Levenshtein) distance, case-insensitively.
fn damerau_levenshtein_ci(a: &str, b: &str) -> usize {
    let a_chars: Vec<char> = a.to_ascii_lowercase().chars().collect();
    let b_chars: Vec<char> = b.to_ascii_lowercase().chars().collect();
    let n = a_chars.len();
    let m = b_chars.len();
    if n == 0 {
        return m;
    }
    if m == 0 {
        return n;
    }
    let mut dp = vec![vec![0usize; m + 1]; n + 1];
    for (i, row) in dp.iter_mut().enumerate() {
        row[0] = i;
    }
    for (j, cell) in dp[0].iter_mut().enumerate() {
        *cell = j;
    }
    for i in 1..=n {
        for j in 1..=m {
            let cost = usize::from(a_chars[i - 1] != b_chars[j - 1]);
            let mut best = (dp[i - 1][j] + 1)
                .min(dp[i][j - 1] + 1)
                .min(dp[i - 1][j - 1] + cost);
            if i > 1
                && j > 1
                && a_chars[i - 1] == b_chars[j - 2]
                && a_chars[i - 2] == b_chars[j - 1]
            {
                best = best.min(dp[i - 2][j - 2] + 1);
            }
            dp[i][j] = best;
        }
    }
    dp[n][m]
}

/// Suggest the closest candidate string within a conservative edit distance budget (max 1-3).
pub fn suggest_closest<'a>(needle: &str, candidates: &[&'a str]) -> Option<&'a str> {
    let trimmed = needle.trim();
    if trimmed.is_empty() || candidates.is_empty() {
        return None;
    }
    let needle_len = trimmed.chars().count();
    let max_dist = if needle_len <= 3 {
        1
    } else if needle_len <= 6 {
        2
    } else {
        3
    };
    let mut best: Option<(&'a str, usize)> = None;
    for &cand in candidates {
        let cand_len = cand.chars().count();
        if cand_len.abs_diff(needle_len) > max_dist {
            continue;
        }
        let dist = damerau_levenshtein_ci(trimmed, cand);
        if dist <= max_dist && dist * 2 <= needle_len.max(cand_len) {
            let replace = match best {
                None => true,
                Some((prev, prev_dist)) => dist < prev_dist || (dist == prev_dist && cand < prev),
            };
            if replace {
                best = Some((cand, dist));
            }
        }
    }
    best.map(|(cand, _)| cand)
}

pub fn parse_cli_mode(s: &str) -> anyhow::Result<CliMode> {
    match s.trim().to_ascii_lowercase().as_str() {
        "text" => Ok(CliMode::Text),
        "json" => Ok(CliMode::Json),
        "rpc" => Ok(CliMode::Rpc),
        "interactive" | "tui" => Ok(CliMode::Interactive),
        other => {
            if let Some(best) = suggest_closest(other, &["text", "json", "rpc", "interactive"]) {
                anyhow::bail!(
                    "Invalid mode '{}'. Allowed: text, json, rpc, interactive. Did you mean '{}'?",
                    other,
                    best
                );
            }
            anyhow::bail!(
                "Invalid mode '{}'. Allowed: text, json, rpc, interactive",
                other
            );
        }
    }
}

pub fn should_run_interactive(
    args: &CliArgs,
    cli_mode: CliMode,
    stdin_is_terminal: bool,
    stdout_is_terminal: bool,
) -> bool {
    stdin_is_terminal
        && stdout_is_terminal
        && (cli_mode == CliMode::Interactive
            || (cli_mode == CliMode::Text && !args.print && args.prompt.is_empty()))
}

/// Fails closed when `--mode interactive` / `--mode tui` is requested without TTY stdin and stdout.
pub fn validate_interactive_tty(
    cli_mode: CliMode,
    stdin_is_terminal: bool,
    stdout_is_terminal: bool,
) -> anyhow::Result<()> {
    if cli_mode == CliMode::Interactive && (!stdin_is_terminal || !stdout_is_terminal) {
        anyhow::bail!(
            "Interactive mode requires TTY stdin and stdout (redirected input/output is not supported)."
        );
    }
    Ok(())
}

fn spawn_stdin_reader<R>(
    mut reader: R,
) -> anyhow::Result<tokio::sync::mpsc::Receiver<std::io::Result<Vec<u8>>>>
where
    R: Read + Send + 'static,
{
    let (tx, rx) = tokio::sync::mpsc::channel::<std::io::Result<Vec<u8>>>(16);
    // Run blocking reads on a detached OS thread rather than tokio::io::stdin()
    // so an open/stalled pipe never blocks Tokio runtime shutdown.
    std::thread::Builder::new()
        .name("mehh-stdin-reader".to_string())
        .spawn(move || {
            let mut buf = vec![0u8; STDIN_READ_CHUNK_BYTES];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        if tx.blocking_send(Ok(buf[..n].to_vec())).is_err() {
                            break;
                        }
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(err) => {
                        let _ = tx.blocking_send(Err(err));
                        break;
                    }
                }
            }
        })
        .map_err(|err| anyhow::anyhow!("Failed to spawn stdin reader thread: {err}"))?;
    Ok(rx)
}

/// Async reader backed by a detached OS reader thread so an open/stalled stdin pipe
/// never prevents the Tokio runtime from shutting down on early exit.
pub struct ChannelAsyncReader {
    rx: tokio::sync::mpsc::Receiver<std::io::Result<Vec<u8>>>,
    buf: Vec<u8>,
    pos: usize,
}

pub fn channel_async_reader_from<R>(reader: R) -> anyhow::Result<ChannelAsyncReader>
where
    R: Read + Send + 'static,
{
    Ok(ChannelAsyncReader {
        rx: spawn_stdin_reader(reader)?,
        buf: Vec::new(),
        pos: 0,
    })
}

pub fn detached_stdin_reader() -> anyhow::Result<ChannelAsyncReader> {
    channel_async_reader_from(std::io::stdin())
}

impl tokio::io::AsyncRead for ChannelAsyncReader {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        dst: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        if dst.remaining() == 0 {
            return std::task::Poll::Ready(Ok(()));
        }
        loop {
            if self.pos < self.buf.len() {
                let n = (self.buf.len() - self.pos).min(dst.remaining());
                dst.put_slice(&self.buf[self.pos..self.pos + n]);
                self.pos += n;
                if self.pos == self.buf.len() {
                    self.buf.clear();
                    self.pos = 0;
                }
                return std::task::Poll::Ready(Ok(()));
            }
            match self.rx.poll_recv(cx) {
                std::task::Poll::Pending => return std::task::Poll::Pending,
                std::task::Poll::Ready(None) => return std::task::Poll::Ready(Ok(())),
                std::task::Poll::Ready(Some(Err(err))) => return std::task::Poll::Ready(Err(err)),
                std::task::Poll::Ready(Some(Ok(chunk))) => {
                    if !chunk.is_empty() {
                        self.buf = chunk;
                        self.pos = 0;
                    }
                }
            }
        }
    }
}

fn append_capped_chunk(
    bytes: &mut Vec<u8>,
    chunk: &[u8],
    max_bytes: usize,
) -> anyhow::Result<()> {
    if bytes.len().saturating_add(chunk.len()) > max_bytes {
        anyhow::bail!(
            "Piped stdin exceeded maximum allowed size of {} bytes",
            max_bytes
        );
    }
    bytes.extend_from_slice(chunk);
    Ok(())
}

/// Reads piped input from a reader using a detached OS thread and a byte cap.
///
/// When `supplementary` is true, stdin is only an addition to a prompt argument,
/// so an idle pipe must not block the run forever. When false, stdin is the
/// prompt itself and the reader is drained until EOF or `max_bytes`.
pub async fn read_piped_stdin_from_with_limit<R>(
    reader: R,
    supplementary: bool,
    max_bytes: usize,
) -> anyhow::Result<String>
where
    R: Read + Send + 'static,
{
    read_piped_stdin_from_with_timeouts(
        reader,
        supplementary,
        max_bytes,
        FIRST_READ_IDLE_WINDOW,
        SUPPLEMENTARY_IDLE_TIMEOUT,
        SUPPLEMENTARY_MAX_WALL_BUDGET,
    )
    .await
}

async fn read_piped_stdin_from_with_timeouts<R>(
    reader: R,
    supplementary: bool,
    max_bytes: usize,
    first_idle: Duration,
    chunk_idle: Duration,
    max_wall: Duration,
) -> anyhow::Result<String>
where
    R: Read + Send + 'static,
{
    let mut rx = spawn_stdin_reader(reader)?;
    let mut bytes = Vec::new();
    let mut truncated_on_timeout = false;

    if supplementary {
        // A short idle window on the *first* read only decides whether anything
        // is piped at all. Once bytes start arriving, wait up to `chunk_idle`
        // between active writes, bounded overall by `max_wall`.
        let first = match timeout(first_idle, rx.recv()).await {
            Ok(Some(res)) => res?,
            Ok(None) => return Ok(String::new()),
            Err(_) => {
                eprintln!(
                    "Warning: supplementary piped stdin produced no data within {}ms while the pipe remained open; continuing with prompt argument only.",
                    first_idle.as_millis()
                );
                return Ok(String::new());
            }
        };
        if first.is_empty() {
            return Ok(String::new());
        }
        append_capped_chunk(&mut bytes, &first, max_bytes)?;

        let wall_deadline = Instant::now() + max_wall;
        loop {
            let now = Instant::now();
            if now >= wall_deadline {
                truncated_on_timeout = true;
                break;
            }
            let step_deadline = (now + chunk_idle).min(wall_deadline);
            match timeout_at(step_deadline, rx.recv()).await {
                Ok(Some(res)) => {
                    let chunk = res?;
                    append_capped_chunk(&mut bytes, &chunk, max_bytes)?;
                }
                Ok(None) => break,
                Err(_) => {
                    truncated_on_timeout = true;
                    break;
                }
            }
        }
    } else {
        while let Some(res) = rx.recv().await {
            let chunk = res?;
            append_capped_chunk(&mut bytes, &chunk, max_bytes)?;
        }
    }

    let mut text = match String::from_utf8(bytes) {
        Ok(text) => text,
        Err(err) => String::from_utf8_lossy(err.as_bytes()).into_owned(),
    };
    if truncated_on_timeout {
        eprintln!(
            "Warning: supplementary piped stdin was truncated after timeout while the pipe remained open."
        );
        if !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str(
            "\n[... supplementary piped stdin truncated after timeout while stream remained open ...]\n",
        );
    }
    Ok(text)
}

/// Reads piped input from an arbitrary reader capped at [`MAX_STDIN_BYTES`] (16 MiB).
pub async fn read_piped_stdin_from<R>(reader: R, supplementary: bool) -> anyhow::Result<String>
where
    R: Read + Send + 'static,
{
    read_piped_stdin_from_with_limit(reader, supplementary, MAX_STDIN_BYTES).await
}

/// Reads piped stdin with the policy implied by the prompt arguments.
/// An explicit prompt argument makes stdin supplementary (bounded read);
/// with no argument, stdin is the prompt itself and is drained to EOF.
pub async fn read_piped_stdin_for_prompt<R>(
    reader: R,
    prompt_args: &[String],
) -> anyhow::Result<String>
where
    R: Read + Send + 'static,
{
    read_piped_stdin_from(reader, !prompt_args.is_empty()).await
}

/// Merges piped stdin into the prompt argument and builds the final content.
/// `process_file_arguments` mirrors the prompt text into the first Text block,
/// so that block must be updated in place; otherwise piped input is lost.
pub fn build_print_user_content(
    processed: ProcessedPromptArgs,
    piped: &str,
) -> anyhow::Result<UserContent> {
    let mut prompt_text = processed.text;
    let mut blocks = processed.blocks;

    let mut piped = piped;
    loop {
        let next = mehh_ai::strip_utf8_bom(piped);
        if next.len() == piped.len() {
            break;
        }
        piped = next;
    }
    if !piped.trim().is_empty() {
        if !prompt_text.trim().is_empty() {
            prompt_text.push_str("\n\n");
        }
        prompt_text.push_str(piped);
    }

    if prompt_text.trim().is_empty() && blocks.is_empty() {
        anyhow::bail!(
            "Prompt is required. Pass a prompt argument, pipe input via stdin, or use --mode rpc."
        );
    }

    if blocks.is_empty() {
        return Ok(UserContent::Text(prompt_text));
    }

    if !prompt_text.trim().is_empty() {
        match blocks
            .iter_mut()
            .find(|b| matches!(b, UserContentBlock::Text(_)))
        {
            Some(UserContentBlock::Text(text)) => text.text = prompt_text,
            _ => blocks.insert(
                0,
                UserContentBlock::Text(TextContent {
                    text: prompt_text,
                    text_signature: None,
                }),
            ),
        }
    }

    Ok(UserContent::Blocks(blocks))
}

pub fn parse_faux_script_json(raw: &str) -> anyhow::Result<Vec<mehh_ai::AssistantMessage>> {
    let val: serde_json::Value = serde_json::from_str(raw)
        .map_err(|e| anyhow::anyhow!("Invalid MEHH_FAUX_SCRIPT JSON: {e}"))?;
    let turns = val
        .as_array()
        .ok_or_else(|| anyhow::anyhow!("MEHH_FAUX_SCRIPT must be a JSON array of turn objects"))?;
    if turns.is_empty() {
        anyhow::bail!("MEHH_FAUX_SCRIPT must contain at least one turn");
    }

    let mut out = Vec::with_capacity(turns.len());
    for (idx, turn) in turns.iter().enumerate() {
        let obj = turn
            .as_object()
            .ok_or_else(|| anyhow::anyhow!("MEHH_FAUX_SCRIPT turn {idx} must be a JSON object"))?;
        let mut content = Vec::new();
        if let Some(text_val) = obj.get("text") {
            let text = text_val.as_str().ok_or_else(|| {
                anyhow::anyhow!("MEHH_FAUX_SCRIPT turn {idx} 'text' must be a string")
            })?;
            if !text.is_empty() {
                content.push(mehh_ai::AssistantContentBlock::Text(mehh_ai::TextContent {
                    text: text.to_string(),
                    text_signature: None,
                }));
            }
        }

        let mut has_tool_calls = false;
        if let Some(calls_val) = obj.get("tool_calls") {
            let calls = calls_val.as_array().ok_or_else(|| {
                anyhow::anyhow!("MEHH_FAUX_SCRIPT turn {idx} 'tool_calls' must be an array")
            })?;
            for (c_idx, call) in calls.iter().enumerate() {
                let c_obj = call.as_object().ok_or_else(|| {
                    anyhow::anyhow!(
                        "MEHH_FAUX_SCRIPT turn {idx} tool_call {c_idx} must be an object"
                    )
                })?;
                let id = c_obj
                    .get("id")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.trim().is_empty())
                    .ok_or_else(|| {
                        anyhow::anyhow!(
                            "MEHH_FAUX_SCRIPT turn {idx} tool_call {c_idx} requires non-empty string 'id'"
                        )
                    })?;
                let name = c_obj
                    .get("name")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.trim().is_empty())
                    .ok_or_else(|| {
                        anyhow::anyhow!(
                            "MEHH_FAUX_SCRIPT turn {idx} tool_call {c_idx} requires non-empty string 'name'"
                        )
                    })?;
                let arguments = match c_obj.get("arguments") {
                    Some(v) => v.as_object().cloned().ok_or_else(|| {
                        anyhow::anyhow!(
                            "MEHH_FAUX_SCRIPT turn {idx} tool_call {c_idx} 'arguments' must be a JSON object"
                        )
                    })?,
                    None => serde_json::Map::new(),
                };
                content.push(mehh_ai::AssistantContentBlock::ToolCall(mehh_ai::ToolCall {
                    id: id.to_string(),
                    name: name.to_string(),
                    arguments,
                    arguments_error: None,
                    thought_signature: None,
                }));
                has_tool_calls = true;
            }
        }

        if content.is_empty() {
            anyhow::bail!(
                "MEHH_FAUX_SCRIPT turn {idx} must include non-empty 'text' or at least one 'tool_calls' entry"
            );
        }

        out.push(mehh_ai::AssistantMessage {
            content,
            api: "faux".to_string(),
            provider: "faux".to_string(),
            model: "faux-1".to_string(),
            response_id: Some(format!("faux-script-{idx}")),
            usage: mehh_ai::Usage::default(),
            stop_reason: if has_tool_calls {
                mehh_ai::StopReason::ToolUse
            } else {
                mehh_ai::StopReason::Stop
            },
            error_message: None,
            timestamp: mehh_ai::now_ms(),
        });
    }

    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    struct ChannelReader {
        rx: std::sync::mpsc::Receiver<std::io::Result<Vec<u8>>>,
        buf: Vec<u8>,
        pos: usize,
    }

    impl ChannelReader {
        fn pair() -> (std::sync::mpsc::Sender<std::io::Result<Vec<u8>>>, Self) {
            let (tx, rx) = std::sync::mpsc::channel();
            (
                tx,
                Self {
                    rx,
                    buf: Vec::new(),
                    pos: 0,
                },
            )
        }
    }

    impl std::io::Read for ChannelReader {
        fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
            while self.pos >= self.buf.len() {
                match self.rx.recv() {
                    Ok(Ok(chunk)) => {
                        self.buf = chunk;
                        self.pos = 0;
                    }
                    Ok(Err(err)) => return Err(err),
                    Err(_) => return Ok(0),
                }
            }
            let available = &self.buf[self.pos..];
            let n = available.len().min(out.len());
            out[..n].copy_from_slice(&available[..n]);
            self.pos += n;
            Ok(n)
        }
    }

    #[tokio::test]
    async fn supplementary_read_keeps_chunk_arriving_after_idle_gap() {
        let (tx, reader) = ChannelReader::pair();
        let producer = tokio::spawn(async move {
            tx.send(Ok(b"A\n".to_vec())).unwrap();
            tokio::time::sleep(Duration::from_secs(1)).await;
            let _ = tx.send(Ok(b"B\n".to_vec()));
        });

        let output = read_piped_stdin_from(reader, true).await.unwrap();
        producer.await.unwrap();

        assert_eq!(output, "A\nB\n");
    }

    #[tokio::test]
    async fn open_idle_pipe_does_not_block_when_prompt_argument_present() {
        // Keep the writer alive: EOF never arrives. With a prompt argument,
        // stdin is supplementary and must stop after the first idle window.
        let (_tx, reader) = ChannelReader::pair();
        let outcome = timeout(
            Duration::from_millis(900),
            read_piped_stdin_for_prompt(reader, &["hello".to_string()]),
        )
        .await;
        assert!(
            matches!(outcome, Ok(Ok(ref text)) if text.is_empty()),
            "stdin must not be drained to EOF when a prompt argument exists: {outcome:?}"
        );
    }

    #[tokio::test]
    async fn slow_first_byte_is_waited_for_when_stdin_is_the_prompt() {
        let (tx, reader) = ChannelReader::pair();
        let producer = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(650)).await;
            tx.send(Ok(b"review this".to_vec())).unwrap();
        });

        let output = read_piped_stdin_for_prompt(reader, &[]).await.unwrap();
        producer.await.unwrap();

        assert_eq!(
            output, "review this",
            "stdin is the prompt, so a slow first byte must not hit the idle window"
        );
    }

    #[tokio::test]
    async fn stdin_reader_enforces_16_mib_cap() {
        assert_eq!(MAX_STDIN_BYTES, 16 * 1024 * 1024);

        let exact = std::io::Cursor::new(vec![b'a'; MAX_STDIN_BYTES]);
        let output = read_piped_stdin_from(exact, false).await.unwrap();
        assert_eq!(output.len(), MAX_STDIN_BYTES);

        let over_prompt = std::io::Cursor::new(vec![b'a'; MAX_STDIN_BYTES + 1]);
        let err_prompt = read_piped_stdin_from(over_prompt, false)
            .await
            .unwrap_err();
        assert!(
            err_prompt.to_string().contains("exceeded maximum"),
            "unexpected error for >16 MiB prompt stdin: {err_prompt}"
        );

        let over_supp = std::io::Cursor::new(vec![b'b'; MAX_STDIN_BYTES + 1]);
        let err_supp = read_piped_stdin_from(over_supp, true).await.unwrap_err();
        assert!(
            err_supp.to_string().contains("exceeded maximum"),
            "unexpected error for >16 MiB supplementary stdin: {err_supp}"
        );
    }

    #[tokio::test]
    async fn stdin_reader_propagates_io_errors() {
        let (tx, reader) = ChannelReader::pair();
        tx.send(Err(std::io::Error::new(
            std::io::ErrorKind::BrokenPipe,
            "simulated broken pipe",
        )))
        .unwrap();

        let err = read_piped_stdin_from(reader, false).await.unwrap_err();
        assert!(
            err.to_string().contains("simulated broken pipe"),
            "expected IO error propagation, got: {err}"
        );
    }

    #[test]
    fn cli_args_validate_rejects_invalid_session_id() {
        for bad in [
            "",
            " ",
            "has space",
            "has\ttab",
            "has\nnewline",
            "has\0nul",
            "has\x1bctrl",
            "foo/bar",
            "foo\\bar",
            "C:foo",
            ".",
            "..",
            "../escape",
            "..\\escape",
            "a..b",
        ] {
            let args = CliArgs::try_parse_from(["mehh", "--session-id", bad]).unwrap();
            let res = args.validate();
            assert!(
                res.is_err(),
                "expected --session-id {bad:?} to be rejected, got {res:?}"
            );
        }

        for good in [
            "session-1",
            "550e8400-e29b-41d4-a716-446655440000",
            "alpha_beta.v2",
        ] {
            let args = CliArgs::try_parse_from(["mehh", "--session-id", good]).unwrap();
            assert!(
                args.validate().is_ok(),
                "expected --session-id {good:?} to be valid"
            );
        }
    }

    #[test]
    fn cli_args_validate_rejects_conflicting_flags() {
        let invalid_cases: &[&[&str]] = &[
            &["mehh", "-p", "--mode", "rpc"],
            &["mehh", "--print", "--mode", "interactive"],
            &["mehh", "-p", "--mode", "tui"],
            &["mehh", "--mode", "rpc", "prompt-arg"],
            &["mehh", "--mode", "interactive", "prompt-arg"],
            &["mehh", "--mode", "tui", "prompt-arg"],
            &["mehh", "--mode", "invalid"],
            &["mehh", "--login", "anthropic", "--logout", "openai"],
            &["mehh", "-r", "--session", "s.jsonl"],
            &["mehh", "-c", "-r"],
            &["mehh", "-c", "--session", "s.jsonl"],
            &["mehh", "--no-session", "-c"],
            &["mehh", "--no-session", "-r"],
            &["mehh", "--no-session", "--session", "s.jsonl"],
            &["mehh", "--no-session", "--fork", "entry-1"],
            &["mehh", "--fork", "entry-1"],
            &["mehh", "--session-id", "abc", "--fork", "entry-1"],
            &["mehh", "--session-id", "abc", "--no-session"],
            &["mehh", "--session-id", "abc", "--session", "s.jsonl"],
            &["mehh", "--session-id", "abc", "-c"],
            &["mehh", "--session-id", "abc", "-r"],
            &["mehh", "--approve", "--no-approve"],
            &["mehh", "--trust", "--no-approve"],
            &["mehh", "--approve", "--permission-mode", "chat"],
            &["mehh", "--approve", "--permission-mode", "auto"],
            &["mehh", "--permission-mode", "bogus"],
            &["mehh", "--no-approve", "--permission-mode", "auto"],
            &["mehh", "--session-dir", "sessions", "--no-session"],
            &["mehh", "--session-dir", "sessions", "--session", "s.jsonl"],
        ];

        for argv in invalid_cases {
            let args = CliArgs::try_parse_from(*argv).unwrap();
            assert!(
                args.validate().is_err(),
                "expected validation error for {argv:?}"
            );
        }

        let valid_cases: &[&[&str]] = &[
            &["mehh", "--mode", "json", "-p", "explain code"],
            &["mehh", "--session-id", "abc-123", "--session-dir", "sessions"],
            &["mehh", "-c", "--session-dir", "sessions"],
            &["mehh", "-r", "abc-123", "--session-dir", "sessions"],
            &["mehh", "--mode", "rpc"],
        ];
        for argv in valid_cases {
            let args = CliArgs::try_parse_from(*argv).unwrap();
            assert!(
                args.validate().is_ok(),
                "expected validation ok for {argv:?}"
            );
        }
    }

    #[test]
    fn should_run_interactive_checks_stdout_and_stdin_terminals() {
        let default_args = CliArgs::try_parse_from(["mehh"]).unwrap();
        assert!(should_run_interactive(&default_args, CliMode::Text, true, true));
        assert!(!should_run_interactive(
            &default_args,
            CliMode::Text,
            true,
            false
        ));
        assert!(!should_run_interactive(
            &default_args,
            CliMode::Text,
            false,
            true
        ));
        assert!(!should_run_interactive(
            &default_args,
            CliMode::Text,
            false,
            false
        ));

        let prompt_args = CliArgs::try_parse_from(["mehh", "explain"]).unwrap();
        assert!(!should_run_interactive(
            &prompt_args,
            CliMode::Text,
            true,
            true
        ));

        let print_args = CliArgs::try_parse_from(["mehh", "-p"]).unwrap();
        assert!(!should_run_interactive(&print_args, CliMode::Text, true, true));

        let interactive_args =
            CliArgs::try_parse_from(["mehh", "--mode", "interactive"]).unwrap();
        assert!(should_run_interactive(
            &interactive_args,
            CliMode::Interactive,
            true,
            true
        ));
        assert!(!should_run_interactive(
            &interactive_args,
            CliMode::Interactive,
            false,
            true
        ));
        assert!(!should_run_interactive(
            &interactive_args,
            CliMode::Interactive,
            true,
            false
        ));

        let rpc_args = CliArgs::try_parse_from(["mehh", "--mode", "rpc"]).unwrap();
        assert!(!should_run_interactive(&rpc_args, CliMode::Rpc, true, true));

        assert!(validate_interactive_tty(CliMode::Interactive, true, true).is_ok());
        assert!(validate_interactive_tty(CliMode::Interactive, false, true).is_err());
        assert!(validate_interactive_tty(CliMode::Interactive, true, false).is_err());
        assert!(validate_interactive_tty(CliMode::Text, false, false).is_ok());
    }

    #[test]
    fn build_print_user_content_merges_piped_stdin_with_prompt_and_at_file() {
        let dir = std::env::temp_dir().join(format!(
            "mehh_merge_{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.txt"), "FILE_BODY").unwrap();

        let processed = mehh_coding_agent::process_file_arguments(
            &dir,
            &["review".to_string(), "@a.txt".to_string()],
        )
        .unwrap();
        let content = build_print_user_content(processed, "\u{feff}DIFF_BODY").unwrap();

        let blocks = match content {
            mehh_ai::UserContent::Blocks(blocks) => blocks,
            other => panic!("expected blocks, got {other:?}"),
        };
        let text = blocks
            .iter()
            .find_map(|b| match b {
                mehh_ai::UserContentBlock::Text(t) => Some(t.text.as_str()),
                _ => None,
            })
            .expect("a text block must exist");

        assert!(text.contains("review"), "prompt argument lost: {text}");
        assert!(text.contains("FILE_BODY"), "@file content lost: {text}");
        assert!(
            text.contains("DIFF_BODY"),
            "piped stdin lost when a prompt argument is present: {text}"
        );
        assert!(!text.contains('\u{feff}'), "BOM must be stripped: {text}");

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn parse_faux_script_accepts_text_and_tool_calls() {
        let raw = r#"[
            {"tool_calls": [{"id": "call_1", "name": "write", "arguments": {"path": "a.txt", "content": "hi"}}]},
            {"text": "all done"}
        ]"#;
        let msgs = parse_faux_script_json(raw).unwrap();
        assert_eq!(msgs.len(), 2);
        assert_eq!(msgs[0].stop_reason, mehh_ai::StopReason::ToolUse);
        assert_eq!(msgs[0].tool_calls().len(), 1);
        assert_eq!(msgs[0].tool_calls()[0].name, "write");
        assert_eq!(msgs[1].stop_reason, mehh_ai::StopReason::Stop);
        assert_eq!(msgs[1].text_content(), "all done");
    }

    #[test]
    fn parse_faux_script_rejects_malformed_or_empty_inputs() {
        assert!(parse_faux_script_json("not json").is_err());
        assert!(parse_faux_script_json("[]").is_err());
        assert!(parse_faux_script_json("[{}]").is_err());
        assert!(parse_faux_script_json(r#"[{"tool_calls": [{"id": "1", "name": "", "arguments": {}}]}]"#).is_err());
        assert!(parse_faux_script_json(r#"[{"tool_calls": [{"id": "1", "name": "write", "arguments": "bad"}]}]"#).is_err());
    }

    #[test]
    fn sandbox_cli_flags_parse_and_validate() {
        use clap::Parser;
        let ok = CliArgs::try_parse_from([
            "mehh",
            "--sandbox",
            "read-only",
            "--sandbox-net",
            "allowlist",
            "--sandbox-allow-domain",
            "api.github.com",
            "--sandbox-allow-domain",
            "*.npmjs.org",
            "--sandbox-strict",
        ])
        .unwrap();
        ok.validate().unwrap();
        assert_eq!(ok.sandbox.as_deref(), Some("read-only"));
        assert_eq!(ok.sandbox_net.as_deref(), Some("allowlist"));
        assert_eq!(ok.sandbox_allow_domain, vec!["api.github.com", "*.npmjs.org"]);
        assert!(ok.sandbox_strict);

        let bad_policy = CliArgs::try_parse_from(["mehh", "--sandbox", "bogus"]).unwrap();
        assert!(bad_policy.validate().is_err());

        let bad_net = CliArgs::try_parse_from(["mehh", "--sandbox-net", "weird"]).unwrap();
        assert!(bad_net.validate().is_err());

        let ok_backend =
            CliArgs::try_parse_from(["mehh", "--sandbox-backend", "native"]).unwrap();
        ok_backend.validate().unwrap();
        assert_eq!(ok_backend.sandbox_backend.as_deref(), Some("native"));

        let bad_backend =
            CliArgs::try_parse_from(["mehh", "--sandbox-backend", "bogus"]).unwrap();
        assert!(bad_backend.validate().is_err());

        let strict_none_backend = CliArgs::try_parse_from([
            "mehh",
            "--sandbox-strict",
            "--sandbox-backend",
            "none",
        ])
        .unwrap();
        assert!(strict_none_backend.validate().is_err());

        let no_approve_none_backend = CliArgs::try_parse_from([
            "mehh",
            "--no-approve",
            "--sandbox-backend",
            "none",
        ])
        .unwrap();
        assert!(no_approve_none_backend.validate().is_err());

        let conflict = CliArgs::try_parse_from([
            "mehh",
            "--sandbox-net",
            "off",
            "--sandbox-allow-domain",
            "api.github.com",
        ])
        .unwrap();
        assert!(conflict.validate().is_err());

        let no_approve_relax = CliArgs::try_parse_from([
            "mehh",
            "--no-approve",
            "--sandbox",
            "full-access",
        ])
        .unwrap();
        assert!(no_approve_relax.validate().is_err());

        let no_approve_net = CliArgs::try_parse_from([
            "mehh",
            "--no-approve",
            "--sandbox-allow-domain",
            "api.github.com",
        ])
        .unwrap();
        assert!(no_approve_net.validate().is_err());

        let no_approve_ro = CliArgs::try_parse_from([
            "mehh",
            "--no-approve",
            "--sandbox",
            "read-only",
            "--sandbox-net",
            "off",
        ])
        .unwrap();
        no_approve_ro.validate().unwrap();
    }

    #[test]
    fn unit5_review_fixes_sandbox_flag_conflicts() {
        use clap::Parser;
        for argv in [
            vec!["mehh", "--sandbox-net", "full", "--sandbox-allow-domain", "api.github.com"],
            vec!["mehh", "--sandbox", "full-access", "--sandbox-strict"],
            vec!["mehh", "--sandbox", "full-access", "--sandbox-net", "off"],
            vec![
                "mehh",
                "--sandbox",
                "full-access",
                "--sandbox-net",
                "allowlist",
                "--sandbox-allow-domain",
                "api.github.com",
            ],
        ] {
            let args = CliArgs::try_parse_from(&argv).unwrap();
            assert!(args.validate().is_err(), "expected validation failure for {argv:?}");
        }
    }

    #[tokio::test]
    async fn supplementary_stdin_resets_idle_on_activity_and_marks_timeout_truncation() {
        // 1. Active stream producing chunks every 45ms > chunk_idle (90ms total > 80ms) completes cleanly without truncation notice.
        let (tx1, r1) = ChannelReader::pair();
        let prod1 = tokio::spawn(async move {
            tx1.send(Ok(b"chunk1\n".to_vec())).unwrap();
            tokio::time::sleep(Duration::from_millis(45)).await;
            tx1.send(Ok(b"chunk2\n".to_vec())).unwrap();
            tokio::time::sleep(Duration::from_millis(45)).await;
            let _ = tx1.send(Ok(b"chunk3\n".to_vec()));
        });
        let full = read_piped_stdin_from_with_timeouts(
            r1,
            true,
            MAX_STDIN_BYTES,
            Duration::from_millis(200),
            Duration::from_millis(80),
            Duration::from_millis(500),
        )
        .await
        .unwrap();
        prod1.await.unwrap();
        assert_eq!(full, "chunk1\nchunk2\nchunk3\n");

        // 2. Open stalled stream after initial chunk emits explicit truncation notice.
        let (tx2, r2) = ChannelReader::pair();
        tx2.send(Ok(b"partial line".to_vec())).unwrap();
        let truncated = read_piped_stdin_from_with_timeouts(
            r2,
            true,
            MAX_STDIN_BYTES,
            Duration::from_millis(200),
            Duration::from_millis(60),
            Duration::from_millis(120),
        )
        .await
        .unwrap();
        drop(tx2);
        assert!(truncated.starts_with("partial line\n"));
        assert!(
            truncated.contains("truncated after timeout"),
            "timeout cut-off must notify model in stdin payload: {truncated:?}"
        );
    }

    #[test]
    fn channel_async_reader_does_not_hang_runtime_on_open_stdin() {
        use tokio::io::AsyncBufReadExt;

        let (tx, rx) = ChannelReader::pair();
        tx.send(Ok(b"{\"id\":\"1\",\"type\":\"get_state\"}\n".to_vec()))
            .unwrap();
        // Hold `tx` open without sending EOF to simulate an idle/open pipe on early RPC exit.
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async move {
            let reader = channel_async_reader_from(rx).unwrap();
            let mut buf_reader = tokio::io::BufReader::new(reader);
            let mut line = String::new();
            let n = buf_reader.read_line(&mut line).await.unwrap();
            assert!(n > 0);
            assert!(line.contains("get_state"));
        });

        let start = std::time::Instant::now();
        drop(rt);
        assert!(
            start.elapsed() < Duration::from_secs(1),
            "runtime drop blocked on open stdin reader"
        );
        drop(tx);
    }

    #[test]
    fn cli_help_renders_grouped_headings_and_resume_equals_examples() {
        use clap::CommandFactory;
        let help = CliArgs::command().render_long_help().to_string();
        for heading in [
            "Session",
            "Model & Provider",
            "Tools & MCP",
            "Sandbox & Permissions",
            "Output & Automation",
        ] {
            assert!(
                help.contains(heading),
                "expected help heading '{heading}' in:\n{help}"
            );
        }
        assert!(
            help.contains("-r=<SESSION>") || help.contains("--resume=<SESSION>"),
            "expected -r=<SESSION> usage/example in:\n{help}"
        );
    }

    #[test]
    fn parse_cli_mode_suggests_closest_match() {
        let typo = parse_cli_mode("jsn").unwrap_err().to_string();
        assert!(
            typo.contains("Did you mean 'json'?"),
            "expected 'Did you mean' suggestion for 'jsn', got: {typo}"
        );
        let unrelated = parse_cli_mode("bogus").unwrap_err().to_string();
        assert!(
            !unrelated.contains("Did you mean"),
            "unrelated mode must not emit bogus suggestion: {unrelated}"
        );
        assert!(suggest_closest("jsn", &["text", "json", "rpc", "interactive"]).is_some());
        assert_eq!(
            suggest_closest("bogus", &["text", "json", "rpc", "interactive"]),
            None
        );
    }
}
