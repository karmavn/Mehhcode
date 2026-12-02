//! Append-only JSONL security audit log and live session audit statistics.

use std::collections::VecDeque;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use mehh_sandbox::{redact_secrets, SandboxPolicy, SandboxStatus, ViolationKind};
use serde::{Deserialize, Serialize};

const MAX_RECENT_ENTRIES: usize = 20;
const MAX_AUDIT_FILE_BYTES: u64 = 10 * 1024 * 1024; // 10 MiB soft cap
const MAX_SUMMARY_CHARS: usize = 240;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuditDecision {
    Allowed,
    Blocked,
    Executed,
    Violation,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuditEntry {
    pub timestamp_ms: u64,
    pub session_id: String,
    pub tool_call_id: String,
    pub tool_name: String,
    pub target_summary: String,
    pub decision: AuditDecision,
    pub sandbox_policy: SandboxPolicy,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox_status: Option<SandboxStatus>,
    pub is_error: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub violation_kind: Option<ViolationKind>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub blocked_hosts: Vec<String>,
    #[serde(default)]
    pub secrets_redacted: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditStats {
    pub total_events: usize,
    pub blocked_count: usize,
    pub violation_count: usize,
    pub redaction_count: usize,
    pub log_path: Option<PathBuf>,
    pub capped: bool,
    pub recent: Vec<AuditEntry>,
}

struct AuditInner {
    enabled: bool,
    audit_dir: Option<PathBuf>,
    session_id: String,
    log_path: Option<PathBuf>,
    written_bytes: u64,
    capped: bool,
    total_events: usize,
    blocked_count: usize,
    violation_count: usize,
    redaction_count: usize,
    recent: VecDeque<AuditEntry>,
}

impl AuditInner {
    fn resolve_log_path(audit_dir: Option<&Path>, session_id: &str) -> Option<PathBuf> {
        let dir = audit_dir?;
        let sanitized = sanitize_session_filename(session_id);
        Some(dir.join(format!("{sanitized}.jsonl")))
    }

    fn update_log_path(&mut self) {
        self.log_path = Self::resolve_log_path(self.audit_dir.as_deref(), &self.session_id);
        self.written_bytes = self
            .log_path
            .as_ref()
            .and_then(|p| std::fs::metadata(p).ok())
            .map_or(0, |m| m.len());
        self.capped = self.written_bytes >= MAX_AUDIT_FILE_BYTES;
    }

    fn snapshot(&self) -> AuditStats {
        AuditStats {
            total_events: self.total_events,
            blocked_count: self.blocked_count,
            violation_count: self.violation_count,
            redaction_count: self.redaction_count,
            log_path: self.log_path.clone(),
            capped: self.capped,
            recent: self.recent.iter().cloned().collect(),
        }
    }
}

#[derive(Default)]
struct PendingWrites {
    queue: VecDeque<(PathBuf, Vec<u8>)>,
    draining: bool,
}

struct DrainingResetGuard<'a> {
    pending: &'a Mutex<PendingWrites>,
    armed: bool,
}

impl Drop for DrainingResetGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            mehh_ai::lock_recover(self.pending).draining = false;
        }
    }
}

fn drain_pending_writes(pending: &Mutex<PendingWrites>, io_lock: &Mutex<()>) {
    let _io_guard = mehh_ai::lock_recover(io_lock);
    let mut reset_guard = DrainingResetGuard {
        pending,
        armed: true,
    };
    loop {
        let next = {
            let mut guard = mehh_ai::lock_recover(pending);
            match guard.queue.pop_front() {
                Some(item) => Some(item),
                None => {
                    guard.draining = false;
                    reset_guard.armed = false;
                    None
                }
            }
        };
        let Some((log_path, line)) = next else {
            break;
        };
        let _ = append_jsonl_line(&log_path, &line);
    }
}

/// Thread-safe security audit log persisted lazily as JSONL under `~/.mehh/agent/audit/`.
pub struct SecurityAuditLog {
    inner: Mutex<AuditInner>,
    pending: Arc<Mutex<PendingWrites>>,
    io_lock: Arc<Mutex<()>>,
}

impl SecurityAuditLog {
    /// Creates an audit log backed by `~/.mehh/agent/audit/<session_id>.jsonl`.
    pub fn new(session_id: String, enabled: bool) -> Self {
        let audit_dir = crate::user_home_dir().map(|h| h.join(".mehh").join("agent").join("audit"));
        Self::new_with_optional_dir(audit_dir, session_id, enabled)
    }

    /// Creates an audit log writing into an explicit directory (primarily for tests).
    pub fn new_with_dir(dir: PathBuf, session_id: String, enabled: bool) -> Self {
        Self::new_with_optional_dir(Some(dir), session_id, enabled)
    }

    fn new_with_optional_dir(audit_dir: Option<PathBuf>, session_id: String, enabled: bool) -> Self {
        let mut inner = AuditInner {
            enabled,
            audit_dir,
            session_id,
            log_path: None,
            written_bytes: 0,
            capped: false,
            total_events: 0,
            blocked_count: 0,
            violation_count: 0,
            redaction_count: 0,
            recent: VecDeque::with_capacity(MAX_RECENT_ENTRIES),
        };
        inner.update_log_path();
        Self {
            inner: Mutex::new(inner),
            pending: Arc::new(Mutex::new(PendingWrites::default())),
            io_lock: Arc::new(Mutex::new(())),
        }
    }

    /// Blocks until all queued JSONL audit entries have been written to disk.
    pub fn flush_blocking(&self) {
        drain_pending_writes(&self.pending, &self.io_lock);
    }

    /// Records a security-relevant event, redacting `target_summary` and appending to JSONL when enabled.
    pub fn record(&self, mut entry: AuditEntry) {
        let write_job: Option<(PathBuf, Vec<u8>)> = {
            let mut guard = mehh_ai::lock_recover(&self.inner);
            if !guard.enabled {
                return;
            }
            entry.target_summary = sanitize_and_redact_summary(&entry.target_summary);
            if entry.session_id.is_empty() {
                entry.session_id = guard.session_id.clone();
            }

            guard.total_events = guard.total_events.saturating_add(1);
            if entry.decision == AuditDecision::Blocked {
                guard.blocked_count = guard.blocked_count.saturating_add(1);
            }
            if entry.decision == AuditDecision::Violation || entry.violation_kind.is_some() {
                guard.violation_count = guard.violation_count.saturating_add(1);
            }
            guard.redaction_count = guard.redaction_count.saturating_add(entry.secrets_redacted);

            if guard.recent.len() >= MAX_RECENT_ENTRIES {
                guard.recent.pop_front();
            }
            guard.recent.push_back(entry.clone());

            if guard.capped {
                None
            } else if let Some(log_path) = guard.log_path.clone() {
                if let Ok(mut line) = serde_json::to_vec(&entry) {
                    line.push(b'\n');
                    if guard.written_bytes.saturating_add(line.len() as u64) > MAX_AUDIT_FILE_BYTES
                    {
                        guard.capped = true;
                        None
                    } else {
                        guard.written_bytes = guard.written_bytes.saturating_add(line.len() as u64);
                        Some((log_path, line))
                    }
                } else {
                    None
                }
            } else {
                None
            }
        };

        if let Some((log_path, line)) = write_job {
            let spawn_handle = {
                let mut pend = mehh_ai::lock_recover(&self.pending);
                pend.queue.push_back((log_path, line));
                match tokio::runtime::Handle::try_current() {
                    Ok(handle) => {
                        if pend.draining {
                            None
                        } else {
                            pend.draining = true;
                            Some(handle)
                        }
                    }
                    Err(_) => {
                        drop(pend);
                        self.flush_blocking();
                        return;
                    }
                }
            };
            if let Some(handle) = spawn_handle {
                let pending = Arc::clone(&self.pending);
                let io_lock = Arc::clone(&self.io_lock);
                handle.spawn_blocking(move || drain_pending_writes(&pending, &io_lock));
            }
        }
    }

    /// Non-blocking stats snapshot for TUI rendering. Returns `None` if lock is contended.
    pub fn try_stats(&self) -> Option<AuditStats> {
        self.inner.try_lock().ok().map(|g| g.snapshot())
    }

    /// Blocking stats snapshot for slash commands and diagnostics.
    pub fn stats(&self) -> AuditStats {
        self.flush_blocking();
        mehh_ai::lock_recover(&self.inner).snapshot()
    }

    /// Returns up to `limit` most recent audit entries (oldest-to-newest within window).
    pub fn recent_entries(&self, limit: usize) -> Vec<AuditEntry> {
        let guard = mehh_ai::lock_recover(&self.inner);
        let skip = guard.recent.len().saturating_sub(limit);
        guard.recent.iter().skip(skip).cloned().collect()
    }

    pub fn set_session_id(&self, session_id: String) {
        let mut guard = mehh_ai::lock_recover(&self.inner);
        guard.session_id = session_id;
        guard.recent.clear();
        guard.total_events = 0;
        guard.blocked_count = 0;
        guard.violation_count = 0;
        guard.redaction_count = 0;
        guard.update_log_path();
    }

    pub fn set_enabled(&self, enabled: bool) {
        let mut guard = mehh_ai::lock_recover(&self.inner);
        guard.enabled = enabled;
    }

    pub fn is_enabled(&self) -> bool {
        mehh_ai::lock_recover(&self.inner).enabled
    }
}

impl Drop for SecurityAuditLog {
    fn drop(&mut self) {
        self.flush_blocking();
    }
}

fn sanitize_session_filename(session_id: &str) -> String {
    let cleaned: String = session_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .take(96)
        .collect();
    if cleaned.is_empty() {
        "session".to_string()
    } else {
        cleaned
    }
}

fn sanitize_and_redact_summary(raw: &str) -> String {
    let (redacted, _) = redact_secrets(raw);
    let single_line: String = redacted
        .chars()
        .map(|c| if matches!(c, '\r' | '\n' | '\t') || c.is_control() { ' ' } else { c })
        .take(MAX_SUMMARY_CHARS)
        .collect();
    single_line.trim().to_string()
}

fn append_jsonl_line(path: &Path, line: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(parent)?;
        }
        #[cfg(not(unix))]
        std::fs::create_dir_all(parent)?;
    }
    let existed = path.exists();
    let mut opts = OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    #[cfg(windows)]
    if !existed {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_APPEND_DATA, FILE_WRITE_ATTRIBUTES, FILE_WRITE_EA, STANDARD_RIGHTS_WRITE,
            SYNCHRONIZE, WRITE_DAC,
        };
        opts.access_mode(
            FILE_APPEND_DATA
                | FILE_WRITE_ATTRIBUTES
                | FILE_WRITE_EA
                | STANDARD_RIGHTS_WRITE
                | SYNCHRONIZE
                | WRITE_DAC,
        );
    }
    let mut file = opts.open(path)?;
    #[cfg(windows)]
    if !existed {
        use std::os::windows::io::AsRawHandle;
        crate::settings::restrict_to_current_user_windows_handle(file.as_raw_handle())
            .map_err(std::io::Error::other)?;
    }
    #[cfg(not(windows))]
    let _ = existed;
    file.write_all(line)?;
    Ok(())
}

/// Extracts a concise redacted target summary from tool arguments for audit logging.
pub fn summarize_tool_args(args: &serde_json::Map<String, serde_json::Value>) -> String {
    if let Some(raw) = args
        .get("command")
        .or_else(|| args.get("path"))
        .or_else(|| args.get("url"))
        .or_else(|| args.get("query"))
        .or_else(|| args.get("task"))
        .or_else(|| args.get("prompt"))
        .and_then(|v| v.as_str())
    {
        return sanitize_and_redact_summary(raw);
    }
    if let Some(tasks) = args.get("tasks").and_then(|v| v.as_array()) {
        if let Some(first) = tasks.iter().find_map(|v| {
            v.as_str().or_else(|| {
                v.get("prompt")
                    .or_else(|| v.get("task"))
                    .or_else(|| v.get("command"))
                    .or_else(|| v.get("path"))
                    .and_then(|s| s.as_str())
            })
        }) {
            let label = if tasks.len() > 1 {
                format!("{} tasks: {first}", tasks.len())
            } else {
                first.to_string()
            };
            return sanitize_and_redact_summary(&label);
        }
    }
    if let Some(patch) = args.get("patch").and_then(|v| v.as_str()) {
        let line = patch
            .lines()
            .map(str::trim)
            .find(|l| {
                l.starts_with("*** Update File:")
                    || l.starts_with("*** Add File:")
                    || l.starts_with("*** Delete File:")
            })
            .or_else(|| patch.lines().map(str::trim).find(|l| !l.is_empty()))
            .unwrap_or("");
        return sanitize_and_redact_summary(line);
    }
    if let Some(code) = args
        .get("code")
        .or_else(|| args.get("input"))
        .and_then(|v| v.as_str())
    {
        let first_line = code.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("");
        return sanitize_and_redact_summary(first_line);
    }
    String::new()
}

pub(crate) fn record_blocked_tool_call(
    audit_log: Option<&SecurityAuditLog>,
    sandbox_config: Option<&mehh_tools::SharedSandboxConfig>,
    tool_call_id: &str,
    tool_name: &str,
    args: &serde_json::Map<String, serde_json::Value>,
    session_id: &str,
) {
    let Some(log) = audit_log.filter(|l| l.is_enabled()) else {
        return;
    };
    let policy = sandbox_config
        .map(|s| mehh_ai::read_recover(s).policy)
        .unwrap_or(SandboxPolicy::WorkspaceWrite);
    log.record(AuditEntry {
        timestamp_ms: mehh_ai::now_ms().max(0) as u64,
        session_id: session_id.to_string(),
        tool_call_id: tool_call_id.to_string(),
        tool_name: tool_name.to_string(),
        target_summary: summarize_tool_args(args),
        decision: AuditDecision::Blocked,
        sandbox_policy: policy,
        sandbox_status: None,
        is_error: true,
        violation_kind: None,
        blocked_hosts: Vec::new(),
        secrets_redacted: 0,
        duration_ms: None,
    });
}

fn redact_json_value(val: &serde_json::Value) -> (serde_json::Value, usize, bool) {
    match val {
        serde_json::Value::String(s) => {
            let (redacted, summary) = redact_secrets(s);
            if summary.count > 0 {
                (serde_json::Value::String(redacted), summary.count, true)
            } else {
                (val.clone(), 0, false)
            }
        }
        serde_json::Value::Array(arr) => {
            let mut count = 0usize;
            let mut changed = false;
            let mut out = Vec::with_capacity(arr.len());
            for item in arr {
                let (v, c, ch) = redact_json_value(item);
                count = count.saturating_add(c);
                changed |= ch;
                out.push(v);
            }
            if changed {
                (serde_json::Value::Array(out), count, true)
            } else {
                (val.clone(), 0, false)
            }
        }
        serde_json::Value::Object(map) => {
            let mut count = 0usize;
            let mut changed = false;
            let mut out = serde_json::Map::with_capacity(map.len());
            for (k, v) in map {
                let (nv, c, ch) = redact_json_value(v);
                count = count.saturating_add(c);
                changed |= ch;
                out.insert(k.clone(), nv);
            }
            if changed {
                (serde_json::Value::Object(out), count, true)
            } else {
                (val.clone(), 0, false)
            }
        }
        _ => (val.clone(), 0, false),
    }
}

fn redact_tool_result(
    result: &mehh_agent::AgentToolResult,
) -> (
    Option<Vec<mehh_ai::ToolResultContentBlock>>,
    Option<serde_json::Value>,
    Option<serde_json::Value>,
    usize,
) {
    let mut total_redacted = 0usize;
    let mut updated_content: Option<Vec<mehh_ai::ToolResultContentBlock>> = None;
    let mut new_blocks = Vec::with_capacity(result.content.len());
    let mut content_changed = false;
    for block in &result.content {
        match block {
            mehh_ai::ToolResultContentBlock::Text(tc) => {
                let (redacted_text, summary) = redact_secrets(&tc.text);
                if summary.count > 0 {
                    total_redacted = total_redacted.saturating_add(summary.count);
                    content_changed = true;
                    new_blocks.push(mehh_ai::ToolResultContentBlock::Text(
                        mehh_ai::TextContent {
                            text: redacted_text,
                            text_signature: tc.text_signature.clone(),
                        },
                    ));
                } else {
                    new_blocks.push(block.clone());
                }
            }
            other => new_blocks.push(other.clone()),
        }
    }
    if content_changed {
        updated_content = Some(new_blocks);
    }

    let updated_details = result.details.as_ref().and_then(|d| {
        let (v, count, changed) = redact_json_value(d);
        total_redacted = total_redacted.saturating_add(count);
        changed.then_some(v)
    });
    let updated_structured = result.structured_content.as_ref().and_then(|sc| {
        let (v, count, changed) = redact_json_value(sc);
        total_redacted = total_redacted.saturating_add(count);
        changed.then_some(v)
    });

    (
        updated_content,
        updated_details,
        updated_structured,
        total_redacted,
    )
}

fn extract_sandbox_audit_fields(
    result: &mehh_agent::AgentToolResult,
) -> (Option<SandboxStatus>, Option<ViolationKind>, Vec<String>) {
    let sb_details = result.details.as_ref().and_then(|d| d.get("sandbox"));
    let status: Option<SandboxStatus> = sb_details
        .and_then(|s| s.get("status"))
        .and_then(|v| serde_json::from_value(v.clone()).ok());
    let violation: Option<mehh_sandbox::SandboxViolation> = sb_details
        .and_then(|s| s.get("violation"))
        .and_then(|v| serde_json::from_value(v.clone()).ok());
    let mut blocked_hosts: Vec<String> = violation
        .as_ref()
        .map(|v| v.blocked_hosts.clone())
        .unwrap_or_default();
    if let Some(attempts) = sb_details
        .and_then(|s| s.get("blockedNetwork"))
        .and_then(|v| {
            serde_json::from_value::<Vec<mehh_sandbox::BlockedNetworkAttempt>>(v.clone()).ok()
        })
    {
        for attempt in attempts {
            if !blocked_hosts.contains(&attempt.host) {
                blocked_hosts.push(attempt.host);
            }
        }
    }
    let violation_kind = violation
        .as_ref()
        .map(|v| v.kind)
        .or_else(|| (!blocked_hosts.is_empty()).then_some(ViolationKind::NetworkBlocked));
    (status, violation_kind, blocked_hosts)
}

struct ExecutedAuditContext<'a> {
    policy: SandboxPolicy,
    tool_call_id: &'a str,
    tool_name: &'a str,
    args: &'a serde_json::Map<String, serde_json::Value>,
    session_id: &'a str,
    is_error: bool,
    status: Option<SandboxStatus>,
    violation_kind: Option<ViolationKind>,
    blocked_hosts: Vec<String>,
    secrets_redacted: usize,
    duration_ms: Option<u64>,
}

fn record_executed_audit(log: &SecurityAuditLog, ctx: ExecutedAuditContext<'_>) {
    let decision = if ctx.violation_kind.is_some() || !ctx.blocked_hosts.is_empty() {
        AuditDecision::Violation
    } else {
        AuditDecision::Executed
    };
    log.record(AuditEntry {
        timestamp_ms: mehh_ai::now_ms().max(0) as u64,
        session_id: ctx.session_id.to_string(),
        tool_call_id: ctx.tool_call_id.to_string(),
        tool_name: ctx.tool_name.to_string(),
        target_summary: summarize_tool_args(ctx.args),
        decision,
        sandbox_policy: ctx.policy,
        sandbox_status: ctx.status,
        is_error: ctx.is_error,
        violation_kind: ctx.violation_kind,
        blocked_hosts: ctx.blocked_hosts,
        secrets_redacted: ctx.secrets_redacted,
        duration_ms: ctx.duration_ms,
    });
}

/// Applies output secret redaction and persists a security audit entry after a tool completes.
pub(crate) fn apply_after_tool_security(
    after_ctx: &mehh_agent::types::AfterToolCallContext,
    sandbox_config: Option<&mehh_tools::SharedSandboxConfig>,
    audit_log: Option<&SecurityAuditLog>,
    session_id: &str,
) -> mehh_agent::types::AfterToolCallResult {
    let sb = sandbox_config
        .map(|s| mehh_ai::read_recover(s).clone())
        .unwrap_or_default();

    let (updated_content, updated_details, updated_structured, total_redacted) =
        if sb.redact_secrets {
            redact_tool_result(&after_ctx.result)
        } else {
            (None, None, None, 0)
        };

    if let Some(log) = audit_log.filter(|l| l.is_enabled()) {
        let (status, violation_kind, blocked_hosts) =
            extract_sandbox_audit_fields(&after_ctx.result);
        record_executed_audit(
            log,
            ExecutedAuditContext {
                policy: sb.policy,
                tool_call_id: &after_ctx.tool_call.id,
                tool_name: &after_ctx.tool_call.name,
                args: &after_ctx.args,
                session_id,
                is_error: after_ctx.is_error,
                status,
                violation_kind,
                blocked_hosts,
                secrets_redacted: total_redacted,
                duration_ms: after_ctx.duration_ms,
            },
        );
    }

    let content_replaced = updated_content.is_some();
    mehh_agent::types::AfterToolCallResult {
        content: updated_content,
        details: updated_details,
        structured_content: updated_structured.or_else(|| {
            content_replaced
                .then(|| after_ctx.result.structured_content.clone())
                .flatten()
        }),
        ..Default::default()
    }
}

/// Applies output/error secret redaction and security audit logging for direct tool calls
/// outside the main `mehh-agent` loop (nested codemode tools and RPC direct `bash`).
#[allow(clippy::too_many_arguments)]
pub(crate) fn redact_and_audit_tool_outcome(
    tool_call_id: &str,
    tool_name: &str,
    args: &serde_json::Map<String, serde_json::Value>,
    mut outcome: Result<mehh_agent::AgentToolResult, String>,
    sandbox_config: Option<&mehh_tools::SharedSandboxConfig>,
    audit_log: Option<&SecurityAuditLog>,
    session_id: &str,
    duration_ms: Option<u64>,
) -> Result<mehh_agent::AgentToolResult, String> {
    let sb = sandbox_config
        .map(|s| mehh_ai::read_recover(s).clone())
        .unwrap_or_default();
    let audit_enabled = audit_log.is_some_and(SecurityAuditLog::is_enabled);
    if !sb.redact_secrets && !audit_enabled {
        return outcome;
    }

    let mut total_redacted = 0usize;
    if sb.redact_secrets {
        match outcome {
            Ok(ref mut res) => {
                let (content, details, structured, count) = redact_tool_result(res);
                if let Some(c) = content {
                    res.content = c;
                }
                if let Some(d) = details {
                    res.details = Some(d);
                }
                if let Some(sc) = structured {
                    res.structured_content = Some(sc);
                }
                total_redacted = count;
            }
            Err(ref mut err_msg) => {
                let (redacted, summary) = redact_secrets(err_msg);
                if summary.count > 0 {
                    *err_msg = redacted;
                    total_redacted = summary.count;
                }
            }
        }
    }

    if let Some(log) = audit_log.filter(|l| l.is_enabled()) {
        let (is_error, status, violation_kind, blocked_hosts) = match &outcome {
            Ok(res) => {
                let (st, vk, bh) = extract_sandbox_audit_fields(res);
                (res.is_error.unwrap_or(false), st, vk, bh)
            }
            Err(_) => (true, None, None, Vec::new()),
        };
        record_executed_audit(
            log,
            ExecutedAuditContext {
                policy: sb.policy,
                tool_call_id,
                tool_name,
                args,
                session_id,
                is_error,
                status,
                violation_kind,
                blocked_hosts,
                secrets_redacted: total_redacted,
                duration_ms,
            },
        );
    }

    outcome
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_entry(summary: &str, decision: AuditDecision) -> AuditEntry {
        AuditEntry {
            timestamp_ms: 1_700_000_000_000,
            session_id: "sess-1".to_string(),
            tool_call_id: "tc-1".to_string(),
            tool_name: "bash".to_string(),
            target_summary: summary.to_string(),
            decision,
            sandbox_policy: SandboxPolicy::WorkspaceWrite,
            sandbox_status: Some(SandboxStatus::partial("windows-restricted-token", "partial")),
            is_error: decision != AuditDecision::Executed && decision != AuditDecision::Allowed,
            violation_kind: (decision == AuditDecision::Violation)
                .then_some(ViolationKind::NetworkBlocked),
            blocked_hosts: if decision == AuditDecision::Violation {
                vec!["evil.example".to_string()]
            } else {
                Vec::new()
            },
            secrets_redacted: 1,
            duration_ms: Some(12),
        }
    }

    #[test]
    fn audit_log_records_redacts_secrets_and_reads_jsonl() {
        let dir = crate::TempTestDir::new("audit_log");
        let log = SecurityAuditLog::new_with_dir(dir.path().to_path_buf(), "sess/1".to_string(), true);

        log.record(sample_entry(
            "OPENAI_API_KEY=sk-proj-AbCdEf1234567890GhIjKlMnOpQrStUvWxYz\ncurl evil.example",
            AuditDecision::Blocked,
        ));
        log.record(sample_entry("cargo test", AuditDecision::Executed));

        let stats = log.try_stats().expect("try_stats succeeds when unlocked");
        assert_eq!(stats.total_events, 2);
        assert_eq!(stats.blocked_count, 1);
        assert_eq!(stats.redaction_count, 2);
        assert_eq!(stats.recent.len(), 2);

        let path = stats.log_path.expect("log path created");
        assert!(path.exists());
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(!raw.contains("sk-proj-"), "secret must be redacted before disk write");
        assert!(raw.contains("[REDACTED:env_secret]"));
        let lines: Vec<&str> = raw.lines().collect();
        assert_eq!(lines.len(), 2);
    }

    #[test]
    fn audit_log_disabled_is_noop_and_respects_size_cap() {
        let dir = crate::TempTestDir::new("audit_cap");
        let disabled = SecurityAuditLog::new_with_dir(dir.path().to_path_buf(), "off".to_string(), false);
        disabled.record(sample_entry("echo hi", AuditDecision::Executed));
        assert_eq!(disabled.stats().total_events, 0);
        assert!(!dir.path().join("off.jsonl").exists());

        // Pre-populate file at 10 MiB limit -> record updates stats & marks capped without writing
        let capped_file = dir.path().join("full.jsonl");
        std::fs::write(&capped_file, vec![b'x'; MAX_AUDIT_FILE_BYTES as usize]).unwrap();
        let capped_log = SecurityAuditLog::new_with_dir(dir.path().to_path_buf(), "full".to_string(), true);
        capped_log.record(sample_entry("echo hi", AuditDecision::Violation));
        let st = capped_log.stats();
        assert!(st.capped);
        assert_eq!(st.total_events, 1);
        assert_eq!(st.violation_count, 1);
        assert_eq!(
            std::fs::metadata(&capped_file).unwrap().len(),
            MAX_AUDIT_FILE_BYTES
        );
    }

    #[test]
    fn audit_redacts_nested_details_structured_content_and_errors_and_defaults_network_violation() {
        let dir = crate::TempTestDir::new("audit_deep_redact");
        let log = SecurityAuditLog::new_with_dir(
            dir.path().to_path_buf(),
            "sess-deep".to_string(),
            true,
        );
        let sb = std::sync::Arc::new(std::sync::RwLock::new(mehh_sandbox::SandboxConfig::default()));

        let mut ok_res =
            mehh_agent::AgentToolResult::text("OPENAI_API_KEY=sk-proj-AbCdEf1234567890GhIjKlMnOpQrStUvWxYz");
        ok_res.details = Some(serde_json::json!({
            "nested": { "token": "ghp_1234567890abcdefABCDEF1234567890abcd" },
            "sandbox": {
                "blockedNetwork": [mehh_sandbox::BlockedNetworkAttempt {
                    host: "evil.example".to_string(),
                    port: 443,
                    reason: "denied".to_string(),
                    timestamp_ms: 1_700_000_000_000,
                }]
            }
        }));
        ok_res.structured_content = Some(serde_json::json!([
            "Bearer eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.abc123XYZ012345"
        ]));

        let args = serde_json::Map::new();
        let out = redact_and_audit_tool_outcome(
            "tc_deep_1",
            "mcp_tool",
            &args,
            Ok(ok_res),
            Some(&sb),
            Some(&log),
            "",
            Some(15),
        )
        .unwrap();
        let dumped = serde_json::to_string(&out).unwrap();
        assert!(!dumped.contains("sk-proj-"));
        assert!(!dumped.contains("ghp_123456"));
        assert!(!dumped.contains("eyJhbGciOiJIUzI1Ni"));

        let err_out = redact_and_audit_tool_outcome(
            "tc_deep_2",
            "bash",
            &args,
            Err("failed with ghp_1234567890abcdefABCDEF1234567890abcd".to_string()),
            Some(&sb),
            Some(&log),
            "",
            Some(7),
        )
        .unwrap_err();
        assert!(!err_out.contains("ghp_123456"));
        assert!(err_out.contains("[REDACTED:api_key]"));

        let stats = log.stats();
        assert_eq!(stats.total_events, 2);
        assert_eq!(stats.violation_count, 1);
        assert_eq!(stats.recent[0].violation_kind, Some(ViolationKind::NetworkBlocked));
        assert_eq!(stats.recent[0].blocked_hosts, vec!["evil.example".to_string()]);
        assert_eq!(stats.recent[0].session_id, "sess-deep");
    }

    #[test]
    fn apply_after_tool_security_preserves_clean_structured_content_when_content_redacted() {
        let sb: mehh_tools::SharedSandboxConfig = std::sync::Arc::new(std::sync::RwLock::new(
            mehh_sandbox::SandboxConfig::default(),
        ));
        let mut res = mehh_agent::AgentToolResult::text(
            "OPENAI_API_KEY=sk-proj-AbCdEf1234567890GhIjKlMnOpQrStUvWxYz",
        );
        res.structured_content = Some(serde_json::json!({ "clean": 42 }));

        let dir = crate::TempTestDir::new("audit_after_duration");
        let log = SecurityAuditLog::new_with_dir(
            dir.path().to_path_buf(),
            "sess-1".to_string(),
            true,
        );
        let after_ctx = mehh_agent::types::AfterToolCallContext {
            assistant_message: mehh_ai::faux_assistant_message("call"),
            tool_call: mehh_ai::faux_tool_call("tc1", "bash", serde_json::json!({})),
            args: serde_json::Map::new(),
            result: res,
            is_error: false,
            duration_ms: Some(42),
            context: mehh_agent::types::AgentContext {
                messages: std::sync::Arc::new(Vec::new()),
                tools: None,
            },
        };
        let after_res = apply_after_tool_security(&after_ctx, Some(&sb), Some(&log), "sess-1");
        assert!(
            after_res.content.is_some(),
            "expected text content to be redacted"
        );
        assert_eq!(
            after_res.structured_content,
            Some(serde_json::json!({ "clean": 42 })),
            "clean structured_content must be returned so mehh-agent does not drop it when content is replaced"
        );
        assert_eq!(
            log.stats().recent[0].duration_ms,
            Some(42),
            "executed audit entry must record duration_ms from AfterToolCallContext"
        );
    }

    #[test]
    fn summarize_tool_args_covers_apply_patch_codemode_and_subagent() {
        let patch_args = serde_json::json!({
            "patch": "*** Begin Patch\n*** Update File: src/main.rs\n@@ -1 +1 @@\n-a\n+b\n*** End Patch"
        })
        .as_object()
        .unwrap()
        .clone();
        assert_eq!(
            summarize_tool_args(&patch_args),
            "*** Update File: src/main.rs"
        );

        let code_args = serde_json::json!({
            "code": "\n  const x = await tools.read({ path: 'a.rs' });\n  return x;"
        })
        .as_object()
        .unwrap()
        .clone();
        assert_eq!(
            summarize_tool_args(&code_args),
            "const x = await tools.read({ path: 'a.rs' });"
        );

        let subagent_single = serde_json::json!({ "prompt": "Audit auth module" })
            .as_object()
            .unwrap()
            .clone();
        assert_eq!(summarize_tool_args(&subagent_single), "Audit auth module");

        let subagent_batch = serde_json::json!({ "tasks": ["Inspect A", "Inspect B"] })
            .as_object()
            .unwrap()
            .clone();
        assert_eq!(summarize_tool_args(&subagent_batch), "2 tasks: Inspect A");

        let subagent_obj_batch = serde_json::json!({
            "tasks": [{"prompt": "Inspect A"}, {"prompt": "Inspect B"}]
        })
        .as_object()
        .unwrap()
        .clone();
        assert_eq!(summarize_tool_args(&subagent_obj_batch), "2 tasks: Inspect A");
    }

    #[tokio::test]
    async fn wave4a_audit_record_in_tokio_preserves_fifo_order_and_flushes_on_stats() {
        let dir = crate::TempTestDir::new("wave4a_audit_async_fifo");
        let log = SecurityAuditLog::new_with_dir(
            dir.path().to_path_buf(),
            "sess-async-fifo".to_string(),
            true,
        );

        for idx in 0..5 {
            log.record(sample_entry(
                &format!("cmd-{idx}"),
                AuditDecision::Executed,
            ));
        }
        // Dropping/stats triggers blocking flush so async writes are guaranteed durable.
        let stats = log.stats();
        assert_eq!(stats.total_events, 5);
        let path = stats.log_path.expect("log path exists");
        let raw = std::fs::read_to_string(&path).unwrap();
        let lines: Vec<AuditEntry> = raw
            .lines()
            .map(|l| serde_json::from_str::<AuditEntry>(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 5);
        for (idx, entry) in lines.iter().enumerate() {
            assert_eq!(entry.target_summary, format!("cmd-{idx}"));
        }
    }
}
