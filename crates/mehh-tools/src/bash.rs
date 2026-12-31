use async_trait::async_trait;
use mehh_agent::{AgentTool, AgentToolResult, AgentToolUpdateCallback, ToolExecutionMode};
use tokio_util::sync::CancellationToken;

use crate::core::shell::{define_shell_tool_struct, shell_tool_parameters, ShellKind};

define_shell_tool_struct! {
    struct_name: BashTool,
    kind: if cfg!(windows) {
        ShellKind::WindowsPowerShellCompat
    } else {
        ShellKind::PosixSh
    },
    guard: || Ok(())
}

#[async_trait]
impl AgentTool for BashTool {
    fn name(&self) -> &str {
        "bash"
    }

    fn description(&self) -> &str {
        if cfg!(windows) {
            "Execute a command in the current working directory via Windows PowerShell 5.1 (not POSIX bash: avoid `&&`, `head`, `cat`, `ls -la`; use `;` and PowerShell cmdlets; standalone commands like `git status -s` execute directly). Returns combined stdout and stderr. Output is truncated if it exceeds 30,000 characters. The timeout parameter is in milliseconds."
        } else {
            "Execute a shell command in the current working directory. Returns combined stdout and stderr. Output is truncated if it exceeds 30,000 characters. The timeout parameter is in milliseconds."
        }
    }

    fn parameters(&self) -> serde_json::Value {
        shell_tool_parameters("Shell command to execute")
    }

    fn execution_mode(&self) -> ToolExecutionMode {
        ToolExecutionMode::Sequential
    }

    fn is_read_only(&self) -> Option<bool> {
        Some(false)
    }

    async fn execute(
        &self,
        tool_call_id: &str,
        params: serde_json::Map<String, serde_json::Value>,
        cancel: CancellationToken,
        on_update: Option<AgentToolUpdateCallback>,
    ) -> Result<AgentToolResult, String> {
        self.execute_shell(tool_call_id, &params, cancel, on_update).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::context::PathPolicy;
    use mehh_sandbox::{NetworkMode, SandboxConfig, SandboxPolicy};
    use serde_json::json;
    use std::sync::{Arc, Mutex, RwLock};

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

        let res = tool
            .execute("tc", params, CancellationToken::new(), Some(cb))
            .await
            .expect("sandboxed shell timeout preserves sandbox metadata in AgentToolResult");
        assert_eq!(res.is_error, Some(true));
        let text = match &res.content[0] {
            mehh_ai::ToolResultContentBlock::Text(t) => t.text.clone(),
            _ => panic!("expected text"),
        };
        assert!(text.contains("timed out"), "unexpected text: {text}");
        assert!(text.contains("partial_marker"), "missing partial output in: {text}");
        assert!(res.details.as_ref().and_then(|d| d.get("sandbox")).is_some());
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

    #[tokio::test]
    async fn unit2_review_fixes_bash_redaction_policy_and_outcome() {
        let dir = crate::TempTestDir::new("bash_u2");
        let tool = BashTool::new(dir.path().to_path_buf())
            .with_sandbox_policy(SandboxPolicy::DangerFullAccess)
            .with_sandbox_policy(SandboxPolicy::WorkspaceWrite);
        {
            let cfg = mehh_ai::read_recover(&tool.sandbox_config);
            assert_eq!(
                cfg.network,
                NetworkMode::Off,
                "switching away from DangerFullAccess must reset network to Off"
            );
        }

        let cmd = if cfg!(windows) {
            "Write-Output 'sk-ant-api03-12345678901234567890'"
        } else {
            "echo sk-ant-api03-12345678901234567890"
        };
        let params = json!({ "command": cmd }).as_object().unwrap().clone();
        let res = tool
            .execute("tc", params, CancellationToken::new(), None)
            .await
            .unwrap();
        let text = match &res.content[0] {
            mehh_ai::ToolResultContentBlock::Text(t) => &t.text,
            _ => panic!("expected text"),
        };
        assert!(
            !text.contains("sk-ant-"),
            "final shell output must be redacted when redact_secrets=true: {text}"
        );
        let details = res.details.expect("sandbox details expected");
        assert_eq!(details["sandbox"]["secretsRedacted"], 1, "{details:?}");
    }

    #[test]
    fn with_sandbox_policy_preserves_allowlist_network_mode() {
        let dir = crate::TempTestDir::new("bash_allowlist_preserve");
        let cfg = SandboxConfig {
            network: NetworkMode::Allowlist,
            allowed_domains: vec!["api.github.com".to_string()],
            ..Default::default()
        };
        let shared = Arc::new(RwLock::new(cfg));
        let tool = BashTool::new(dir.path().to_path_buf())
            .with_sandbox_config(shared)
            .with_sandbox_policy(SandboxPolicy::WorkspaceWrite)
            .with_sandbox_policy(SandboxPolicy::ReadOnly);
        assert_eq!(
            mehh_ai::read_recover(&tool.sandbox_config).network,
            NetworkMode::Allowlist
        );
    }

    #[test]
    fn description_discloses_windows_powershell_backend() {
        let dir = crate::TempTestDir::new("bash_desc");
        let tool = BashTool::new(dir.path().to_path_buf());
        let desc = tool.description();
        if cfg!(windows) {
            assert!(desc.contains("PowerShell 5.1"), "unexpected desc: {desc}");
        } else {
            assert!(!desc.contains("PowerShell"), "unexpected desc: {desc}");
        }
    }
}
