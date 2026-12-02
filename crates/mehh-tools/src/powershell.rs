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
pub struct PowerShellTool {
    pub cwd: PathBuf,
    pub path_policy: PathPolicy,
    pub sandbox_config: SharedSandboxConfig,
}

impl PowerShellTool {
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
impl AgentTool for PowerShellTool {
    fn name(&self) -> &str {
        "powershell"
    }

    fn description(&self) -> &str {
        "Execute a PowerShell command in the current working directory. Returns combined stdout and stderr. Output is truncated if it exceeds 30,000 characters. The timeout parameter is in milliseconds."
    }

    fn parameters(&self) -> serde_json::Value {
        json!({
            "type": "object",
            "properties": {
                "command": {
                    "type": "string",
                    "description": "PowerShell command to execute"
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
        if !cfg!(windows) {
            return Err("PowerShell is not supported on this platform".to_string());
        }
        self.path_policy.validate(&self.cwd)?;

        let command = params
            .get("command")
            .and_then(|v| v.as_str())
            .ok_or_else(|| "Missing required parameter 'command'".to_string())?;
        let timeout_ms = parse_timeout_ms(&params);
        let sandbox_cfg = mehh_ai::read_recover(&self.sandbox_config).clone();

        let outcome = run_shell_with_config(
            ShellKind::WindowsPowerShell,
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
                format!("{reason}:\nPartial output:\n{}", outcome.text)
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
                let code_str = status
                    .code()
                    .map(|c| c.to_string())
                    .unwrap_or_else(|| "terminated by signal".to_string());
                if let Some(ref v) = violation {
                    let mut res = AgentToolResult::text(format!(
                        "Command exited with code {code_str}:\n{text}\n{}",
                        v.remediation_hint
                    ));
                    res.details = sandbox_details;
                    res.is_error = Some(true);
                    Ok(res)
                } else {
                    Err(format!("Command exited with code {code_str}:\n{text}"))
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
    use mehh_ai::ToolResultContentBlock;

    #[tokio::test]
    async fn powershell_tool_executes_on_windows_and_handles_native_stderr() {
        let tool = PowerShellTool::new(PathBuf::from("."));
        let cancel = CancellationToken::new();

        if cfg!(windows) {
            let params = json!({
                "command": "Write-Output 'UTF8-Test-Chào-Bạn'"
            })
            .as_object()
            .unwrap()
            .clone();

            let res = tool.execute("call-1", params, cancel.clone(), None).await.unwrap();
            let text = match &res.content[0] {
                ToolResultContentBlock::Text(t) => &t.text,
                _ => panic!("expected text"),
            };
            assert!(text.contains("UTF8-Test-Chào-Bạn"));

            let params2 = json!({
                "command": "cmd.exe /c 'echo fake error 1>&2'"
            })
            .as_object()
            .unwrap()
            .clone();
            let res2 = tool.execute("call-2", params2, cancel.clone(), None).await;
            assert!(res2.is_ok(), "Native stderr with exit code 0 must succeed");
        } else {
            let params = json!({
                "command": "Get-Process"
            })
            .as_object()
            .unwrap()
            .clone();

            let res = tool.execute("call-1", params, cancel, None).await;
            assert!(res.is_err());
            assert!(res.unwrap_err().contains("not supported"));
        }
    }

    #[tokio::test]
    async fn powershell_tool_wires_sandbox_plan_and_fails_closed_on_invalid_cwd() {
        if !cfg!(windows) {
            return;
        }
        let missing =
            std::env::temp_dir().join(format!("mehh_ps_missing_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&missing);
        let tool = PowerShellTool::new(missing);
        let params = json!({ "command": "Write-Output ok" })
            .as_object()
            .unwrap()
            .clone();

        let err = tool
            .execute("call-1", params, CancellationToken::new(), None)
            .await
            .unwrap_err();
        assert!(
            err.contains("Sandbox setup failed"),
            "sandbox plan must be applied before spawn, got: {err}"
        );
    }

    #[tokio::test]
    async fn powershell_rejects_cwd_outside_workspace_policy() {
        if !cfg!(windows) {
            return;
        }
        let ws = crate::TempTestDir::new("ps_policy_ws");
        let outside = crate::TempTestDir::new("ps_policy_outside");
        let tool = PowerShellTool::new(outside.path().to_path_buf())
            .with_path_policy(PathPolicy::WorkspaceOnly(vec![ws.path().to_path_buf()]));
        let params = json!({ "command": "Write-Output ok" })
            .as_object()
            .unwrap()
            .clone();
        let err = tool
            .execute("call-1", params, CancellationToken::new(), None)
            .await
            .unwrap_err();
        assert!(
            err.contains("outside the allowed workspace"),
            "unexpected err: {err}"
        );
    }
}
