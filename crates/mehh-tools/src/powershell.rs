use std::path::PathBuf;
use std::sync::{Arc, RwLock};

use async_trait::async_trait;
use mehh_agent::{AgentTool, AgentToolResult, AgentToolUpdateCallback, ToolExecutionMode};
use tokio_util::sync::CancellationToken;

use crate::core::context::PathPolicy;
use crate::core::shell::{
    execute_shell_tool, shell_tool_parameters, with_sandbox_policy_detached, ShellKind,
};
use crate::session_spill::{SessionSpillRegistry, SpillAccessHint};
use crate::SharedSandboxConfig;
use mehh_sandbox::{SandboxConfig, SandboxPolicy};

#[derive(Debug, Clone)]
pub struct PowerShellTool {
    pub cwd: PathBuf,
    pub path_policy: PathPolicy,
    pub sandbox_config: SharedSandboxConfig,
    pub proxy_pool: Arc<mehh_sandbox::ProxyPool>,
    pub spill_registry: Option<Arc<SessionSpillRegistry>>,
    pub spill_hint: SpillAccessHint,
}

impl PowerShellTool {
    pub fn new(cwd: PathBuf) -> Self {
        Self {
            cwd,
            path_policy: PathPolicy::Unrestricted,
            sandbox_config: Arc::new(RwLock::new(SandboxConfig::default())),
            proxy_pool: Arc::new(mehh_sandbox::ProxyPool::new()),
            spill_registry: None,
            spill_hint: SpillAccessHint::Disabled,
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
        self.sandbox_config = with_sandbox_policy_detached(&self.sandbox_config, policy);
        self
    }

    pub fn with_sandbox_config(mut self, sandbox_config: SharedSandboxConfig) -> Self {
        self.sandbox_config = sandbox_config;
        self
    }

    pub fn with_proxy_pool(mut self, proxy_pool: Arc<mehh_sandbox::ProxyPool>) -> Self {
        self.proxy_pool = proxy_pool;
        self
    }

    pub fn with_spill_registry(mut self, spill_registry: Arc<SessionSpillRegistry>) -> Self {
        self.spill_registry = Some(spill_registry);
        self
    }

    pub fn with_spill_hint(mut self, spill_hint: SpillAccessHint) -> Self {
        self.spill_hint = spill_hint;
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
        _tool_call_id: &str,
        params: serde_json::Map<String, serde_json::Value>,
        cancel: CancellationToken,
        on_update: Option<AgentToolUpdateCallback>,
    ) -> Result<AgentToolResult, String> {
        if !cfg!(windows) {
            return Err("PowerShell is not supported on this platform".to_string());
        }
        execute_shell_tool(
            ShellKind::WindowsPowerShell,
            &self.cwd,
            &self.path_policy,
            &self.sandbox_config,
            Some(&self.proxy_pool),
            self.spill_registry.as_ref(),
            self.spill_hint,
            &params,
            cancel,
            on_update,
        )
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mehh_ai::ToolResultContentBlock;
    use mehh_sandbox::NetworkMode;
    use serde_json::json;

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
