use serde::{Deserialize, Serialize};

/// Recorded network connection attempt blocked by the host allowlist/anti-SSRF proxy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BlockedNetworkAttempt {
    pub host: String,
    pub port: u16,
    pub reason: String,
    pub timestamp_ms: u64,
}

/// Structured category describing why a sandboxed command was blocked.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ViolationKind {
    FilesystemDenied,
    NetworkBlocked,
    ProcessLimit,
    SyscallBlocked,
    PrivilegeDenied,
    StrictSandboxUnavailable,
}

impl ViolationKind {
    pub fn as_str(self) -> &'static str {
        match self {
            ViolationKind::FilesystemDenied => "filesystem_denied",
            ViolationKind::NetworkBlocked => "network_blocked",
            ViolationKind::ProcessLimit => "process_limit",
            ViolationKind::SyscallBlocked => "syscall_blocked",
            ViolationKind::PrivilegeDenied => "privilege_denied",
            ViolationKind::StrictSandboxUnavailable => "strict_sandbox_unavailable",
        }
    }
}

/// Structured violation payload surfaced across tool details, UI hints, and security audit logs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SandboxViolation {
    pub kind: ViolationKind,
    pub summary: String,
    pub blocked_hosts: Vec<String>,
    pub remediation_hint: String,
}

const STATUS_COMMITMENT_LIMIT: i32 = 0xC000_012D_u32 as i32;
pub const STATUS_ACCESS_DENIED: i32 = 0xC000_0022_u32 as i32;
pub const STATUS_DLL_INIT_FAILED: i32 = 0xC000_0142_u32 as i32;
const SYSCALL_MARKERS: &[&str] = &["bad system call", "sigsys"];
const PROCESS_LIMIT_MARKERS: &[&str] = &[
    "status_commitment_limit",
    "0xc000012d",
    "paging file is too small",
    "0x80070718",
    "cannot allocate memory",
    "activeprocesslimit",
];
const NETWORK_MARKERS: &[&str] = &[
    "network is unreachable",
    "temporary failure in name resolution",
    "could not resolve host",
    "x-mehh-sandbox-blocked",
    "blocked by mehhcode sandbox",
];
const PRIVILEGE_MARKERS: &[&str] = &[
    "operation not permitted",
    "eperm",
    "unauthorizedaccessexception",
    "0x80070005",
    "privilege is not held",
    "bwrap: setting up uid map",
    "setting up uid map",
    "creating new namespace",
    "user namespace",
];
const FILESYSTEM_MARKERS: &[&str] = &[
    "permission denied",
    "read-only file system",
    "access is denied",
    "bwrap:",
    "sandbox-exec:",
];

fn collect_unique_hosts(blocked_network: &[BlockedNetworkAttempt]) -> Vec<String> {
    let mut hosts = Vec::new();
    for attempt in blocked_network {
        if !hosts.iter().any(|h: &String| h.eq_ignore_ascii_case(&attempt.host)) {
            hosts.push(attempt.host.clone());
        }
    }
    hosts
}

/// Classifies a command outcome into a structured sandbox violation when appropriate.
pub fn classify_violation(
    output: &str,
    exit_code: Option<i32>,
    blocked_network: &[BlockedNetworkAttempt],
) -> Option<SandboxViolation> {
    let hosts = collect_unique_hosts(blocked_network);
    if !hosts.is_empty() {
        let first = &hosts[0];
        let first_is_ip = first.parse::<std::net::IpAddr>().is_ok();
        let ssrf_blocked = blocked_network.iter().any(|a| {
            let low = a.reason.to_ascii_lowercase();
            low.contains("ssrf") || low.contains("private") || low.contains("direct ip")
        });
        let summary = if hosts.len() == 1 {
            format!("Outbound network request to '{first}' was blocked by sandbox policy.")
        } else {
            format!(
                "Outbound network requests to {} host(s) ({}) were blocked by sandbox policy.",
                hosts.len(),
                hosts.join(", ")
            )
        };
        let remediation_hint = if first_is_ip || ssrf_blocked {
            "Direct IP, loopback, and private-network destinations are blocked by sandbox anti-SSRF rules; use an allowlisted public hostname.".to_string()
        } else {
            format!(
                "Run `/sandbox allow {first}` to allow this domain or `/sandbox net full`."
            )
        };
        return Some(SandboxViolation {
            kind: ViolationKind::NetworkBlocked,
            summary,
            remediation_hint,
            blocked_hosts: hosts,
        });
    }

    if exit_code == Some(0) {
        return None;
    }

    let output_lower = output.to_ascii_lowercase();
    let sigsys_exit = if cfg!(target_os = "macos") { 140 } else { 159 };
    if exit_code == Some(sigsys_exit) || SYSCALL_MARKERS.iter().any(|m| output_lower.contains(m)) {
        return Some(SandboxViolation {
            kind: ViolationKind::SyscallBlocked,
            summary: "Command terminated due to a disallowed system call.".to_string(),
            blocked_hosts: Vec::new(),
            remediation_hint:
                "Inspect `/sandbox status`; approve a non-sandboxed run only if trusted."
                    .to_string(),
        });
    }

    if exit_code == Some(STATUS_COMMITMENT_LIMIT)
        || PROCESS_LIMIT_MARKERS.iter().any(|m| output_lower.contains(m))
    {
        return Some(SandboxViolation {
            kind: ViolationKind::ProcessLimit,
            summary: "Command exceeded sandbox memory commit or active process limits."
                .to_string(),
            blocked_hosts: Vec::new(),
            remediation_hint:
                "Inspect `/sandbox status`; re-run or raise sandbox limits if a build requires more resources."
                    .to_string(),
        });
    }

    if NETWORK_MARKERS.iter().any(|m| output_lower.contains(m)) {
        return Some(SandboxViolation {
            kind: ViolationKind::NetworkBlocked,
            summary: "Command attempted network access blocked by sandbox policy.".to_string(),
            blocked_hosts: hosts,
            remediation_hint:
                "Run `/sandbox allow <domain>` or `/sandbox net full` if network access is intended."
                    .to_string(),
        });
    }

    if exit_code == Some(STATUS_DLL_INIT_FAILED) || exit_code == Some(STATUS_ACCESS_DENIED) {
        let code_name = if exit_code == Some(STATUS_DLL_INIT_FAILED) {
            "STATUS_DLL_INIT_FAILED (0xC0000142)"
        } else {
            "STATUS_ACCESS_DENIED (0xC0000022)"
        };
        return Some(SandboxViolation {
            kind: ViolationKind::PrivilegeDenied,
            summary: format!(
                "Command failed Windows sandbox token/desktop initialization ({code_name})."
            ),
            blocked_hosts: Vec::new(),
            remediation_hint:
                "Inspect `/sandbox status`; verify WindowStation/Desktop permissions or run with `/sandbox policy workspace_write`."
                    .to_string(),
        });
    }

    if PRIVILEGE_MARKERS.iter().any(|m| output_lower.contains(m)) {
        return Some(SandboxViolation {
            kind: ViolationKind::PrivilegeDenied,
            summary: "Command was denied elevated privileges or protected path access."
                .to_string(),
            blocked_hosts: Vec::new(),
            remediation_hint:
                "Use `/sandbox policy workspace_write` for workspace edits, or review `/sandbox status`."
                    .to_string(),
        });
    }

    if FILESYSTEM_MARKERS.iter().any(|m| output_lower.contains(m)) {
        return Some(SandboxViolation {
            kind: ViolationKind::FilesystemDenied,
            summary: "Command attempted a write or access blocked by filesystem sandbox rules."
                .to_string(),
            blocked_hosts: Vec::new(),
            remediation_hint:
                "Check `/sandbox status` (ReadOnly vs WorkspaceWrite) or move target inside workspace."
                    .to_string(),
        });
    }

    None
}

/// Best-effort signal that a non-zero exit was caused by the sandbox rather
/// than by the command itself.
pub fn detect_violation(output: &str, exit_code: Option<i32>) -> bool {
    classify_violation(output, exit_code, &[]).is_some()
}
