use async_trait::async_trait;
use mehh_agent::{AgentTool, AgentToolResult, AgentToolUpdateCallback, ToolExecutionMode};
use tokio_util::sync::CancellationToken;

use crate::core::shell::{define_shell_tool_struct, shell_tool_parameters, ShellKind};

fn require_windows_platform() -> Result<(), String> {
    if !cfg!(windows) {
        return Err("PowerShell is not supported on this platform".to_string());
    }
    Ok(())
}

define_shell_tool_struct! {
    struct_name: PowerShellTool,
    kind: ShellKind::WindowsPowerShell,
    guard: require_windows_platform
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
        shell_tool_parameters("PowerShell command to execute")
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
    use mehh_ai::ToolResultContentBlock;
    use mehh_sandbox::{NetworkMode, SandboxConfig, SandboxPolicy};
    use serde_json::json;
    use std::path::PathBuf;
    use std::sync::{Arc, RwLock};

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

    #[test]
    fn with_sandbox_policy_preserves_allowlist_and_resets_full() {
        let dir = crate::TempTestDir::new("ps_allowlist_preserve");
        let cfg = SandboxConfig {
            network: NetworkMode::Allowlist,
            allowed_domains: vec!["api.github.com".to_string()],
            ..Default::default()
        };
        let shared = Arc::new(RwLock::new(cfg));
        let tool = PowerShellTool::new(dir.path().to_path_buf())
            .with_sandbox_config(shared)
            .with_sandbox_policy(SandboxPolicy::WorkspaceWrite)
            .with_sandbox_policy(SandboxPolicy::ReadOnly);
        assert_eq!(
            mehh_ai::read_recover(&tool.sandbox_config).network,
            NetworkMode::Allowlist
        );
        let reset = tool
            .with_sandbox_policy(SandboxPolicy::DangerFullAccess)
            .with_sandbox_policy(SandboxPolicy::WorkspaceWrite);
        assert_eq!(
            mehh_ai::read_recover(&reset.sandbox_config).network,
            NetworkMode::Off
        );
    }
}
