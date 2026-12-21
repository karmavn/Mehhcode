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
pub struct BashTool {
    pub cwd: PathBuf,
    pub path_policy: PathPolicy,
    pub sandbox_config: SharedSandboxConfig,
    pub proxy_pool: Arc<mehh_sandbox::ProxyPool>,
    pub spill_registry: Option<Arc<SessionSpillRegistry>>,
    pub spill_hint: SpillAccessHint,
}

impl BashTool {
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
impl AgentTool for BashTool {
    fn name(&self) -> &str {
        "bash"
    }

    fn description(&self) -> &str {
        "Execute a shell command in the current working directory. Returns combined stdout and stderr. Output is truncated if it exceeds 30,000 characters. The timeout parameter is in milliseconds."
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
        _tool_call_id: &str,
        params: serde_json::Map<String, serde_json::Value>,
        cancel: CancellationToken,
        on_update: Option<AgentToolUpdateCallback>,
    ) -> Result<AgentToolResult, String> {
        let kind = if cfg!(windows) {
            ShellKind::WindowsPowerShellCompat
        } else {
            ShellKind::PosixSh
        };
        execute_shell_tool(
            kind,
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
    use mehh_sandbox::NetworkMode;
    use serde_json::json;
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
}
