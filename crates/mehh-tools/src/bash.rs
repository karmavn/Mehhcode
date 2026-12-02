use std::path::PathBuf;
use std::sync::{Arc, RwLock};

use async_trait::async_trait;
use mehh_agent::{AgentTool, AgentToolResult, AgentToolUpdateCallback, ToolExecutionMode};
use serde_json::json;
use tokio_util::sync::CancellationToken;

use crate::core::context::PathPolicy;
use crate::core::shell::{parse_timeout_ms, run_shell_with_config, ShellKind};
use crate::SharedSandboxConfig;
use mehh_sandbox::{NetworkMode, SandboxConfig, SandboxPolicy};

#[derive(Debug, Clone)]
pub struct BashTool {
    pub cwd: PathBuf,
    pub path_policy: PathPolicy,
    pub sandbox_config: SharedSandboxConfig,
}

impl BashTool {
    pub fn new(cwd: PathBuf) -> Self {
        Self {
            cwd,
            path_policy: PathPolicy::Unrestricted,
            sandbox_config: Arc::new(RwLock::new(SandboxConfig::default())),
        }
    }

    pub fn with_path_policy(mut self, policy: PathPolicy) -> Self {
        self.path_policy = policy;
        self
    }

    /// Replaces `self.sandbox_config` with a detached clone updated to `policy`.
    /// Intended for standalone tools and tests; session-wired builders must use
    /// [`Self::with_sandbox_config`] so runtime `/sandbox` and `/reload` updates stay shared.
    pub fn with_sandbox_policy(mut self, policy: SandboxPolicy) -> Self {
        let mut cfg = mehh_ai::read_recover(&self.sandbox_config).clone();
        cfg.policy = policy;
        if policy == SandboxPolicy::DangerFullAccess {
            cfg.network = NetworkMode::Full;
        }
        self.sandbox_config = Arc::new(RwLock::new(cfg));
        self
    }

    pub fn with_sandbox_config(mut self, sandbox_config: SharedSandboxConfig) -> Self {
        self.sandbox_config = sandbox_config;
        self
    }
}

#[async_trait]
impl AgentTool for BashTool {
    fn name(&self) -> &str {
        "bash"
    }

    fn description(&self) -> &str {
        "Execute a shell command in the current working directory. Returns combined stdout and stderr. Output is truncated if it exceeds 30,000 characters. The timeout parameter is in milliseconds."
    }

    fn parameters(&self) -> serde_json::Value {
        json!({
            "type": "object",
            "properties": {
                "command": {
                    "type": "string",
                    "description": "Shell command to execute"
                },
                "timeout": {
                    "type": "integer",
                    "description": "Timeout in milliseconds (default: 120000; alias: timeoutMs; max: 600000)"
                },
                "timeoutMs": {
                    "type": "integer",
                    "description": "Explicit timeout in milliseconds (alias of timeout)"
                }
            },
            "required": ["command"]
        })
    }

    fn execution_mode(&self) -> ToolExecutionMode {
        ToolExecutionMode::Sequential
    }

    fn is_read_only(&self) -> Option<bool> {
        Some(false)
    }

    async fn execute(
        &self,
        _tool_call_id: &str,
        params: serde_json::Map<String, serde_json::Value>,
        cancel: CancellationToken,
        on_update: Option<AgentToolUpdateCallback>,
    ) -> Result<AgentToolResult, String> {
        if cancel.is_cancelled() {
            return Err("Command aborted".to_string());
        }
        self.path_policy.validate(&self.cwd)?;

        let command = params
            .get("command")
            .and_then(|v| v.as_str())
            .ok_or_else(|| "Missing required parameter 'command'".to_string())?;
        let timeout_ms = parse_timeout_ms(&params);
        let kind = if cfg!(windows) {
            ShellKind::WindowsPowerShellCompat
        } else {
            ShellKind::PosixSh
        };
        let sandbox_cfg = mehh_ai::read_recover(&self.sandbox_config).clone();

        let outcome = run_shell_with_config(
            kind,
            &self.cwd,
            command,
            timeout_ms,
            cancel,
            on_update,
            Some(&sandbox_cfg),
        )
        .await?;

        if let Some(reason) = outcome.aborted_reason {
            return Err(if outcome.text == "(no output)" {
                reason
            } else {
                format!("{reason}:\n{}", outcome.text)
            });
        }

        let exit_code = outcome.exit_status.as_ref().and_then(|s| s.code());
        let text = outcome.text;
        let blocked_network = outcome
            .sandbox
            .as_ref()
            .map(|s| s.blocked_network.clone())
            .unwrap_or_default();
        let violation = if sandbox_cfg.policy != SandboxPolicy::DangerFullAccess {
            mehh_sandbox::classify_violation(&text, exit_code, &blocked_network)
        } else {
            None
        };
        let sandbox_details = outcome.sandbox.as_ref().map(|sb| {
            json!({
                "sandbox": {
                    "policy": sb.policy,
                    "network": sb.network,
                    "status": sb.status,
                    "blockedNetwork": sb.blocked_network,
                    "violation": violation,
                }
            })
        });

        match outcome.exit_status {
            Some(status) if !status.success() => {
                let code = status.code().unwrap_or(-1);
                if let Some(ref v) = violation {
                    let mut res = AgentToolResult::text(format!(
                        "Command exited with code {code}:\n{text}\n{}",
                        v.remediation_hint
                    ));
                    res.details = sandbox_details;
                    res.is_error = Some(true);
                    Ok(res)
                } else {
                    Err(format!("Command exited with code {code}:\n{text}"))
                }
            }
            Some(_) => {
                let mut res = AgentToolResult::text(text);
                res.details = sandbox_details;
                Ok(res)
            }
            None => Err("Command finished without exit status".to_string()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    #[tokio::test]
    async fn test_bash_streams_updates_and_preserves_partial_output_on_timeout() {
        let dir = crate::TempTestDir::new("bash_stream");
        let tool = BashTool::new(dir.path().to_path_buf());
        let updates: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let updates_clone = updates.clone();
        let cb: AgentToolUpdateCallback = Arc::new(move |res| {
            if let Some(mehh_ai::ToolResultContentBlock::Text(t)) = res.content.first() {
                updates_clone.lock().unwrap().push(t.text.clone());
            }
        });

        let (cmd, timeout_ms) = if cfg!(windows) {
            // Cold PowerShell startup on Windows can exceed 2s under parallel test load.
            (
                "Write-Output 'partial_marker'; [Console]::Out.Flush(); Start-Sleep -Seconds 20",
                8000,
            )
        } else {
            ("echo partial_marker; sleep 10", 2000)
        };
        let params = json!({
            "command": cmd,
            "timeout": timeout_ms
        })
        .as_object()
        .unwrap()
        .clone();

        let err = tool
            .execute("tc", params, CancellationToken::new(), Some(cb))
            .await
            .unwrap_err();
        assert!(err.contains("timed out"), "unexpected err: {err}");
        assert!(err.contains("partial_marker"), "missing partial output in: {err}");
        assert!(!updates.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn test_bash_rejects_cwd_outside_workspace_policy() {
        let ws = crate::TempTestDir::new("bash_policy_ws");
        let outside = crate::TempTestDir::new("bash_policy_outside");
        let tool = BashTool::new(outside.path().to_path_buf())
            .with_path_policy(PathPolicy::WorkspaceOnly(vec![ws.path().to_path_buf()]));
        let params = json!({ "command": "echo hi" })
            .as_object()
            .unwrap()
            .clone();
        let err = tool
            .execute("tc", params, CancellationToken::new(), None)
            .await
            .unwrap_err();
        assert!(
            err.contains("outside the allowed workspace"),
            "unexpected err: {err}"
        );
    }
}
