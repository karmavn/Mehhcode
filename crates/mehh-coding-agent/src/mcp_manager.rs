//! MCP server connection management, tool lifecycle, and summaries.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use mehh_agent::AgentTool;
use mehh_mcp::{
    create_mcp_agent_tools_with_shared_names_and_timeout, load_mcp_configs_with_trust,
    ListMcpResourceTemplatesTool, ListMcpResourcesTool, McpClient, McpRoot, McpServerConfig,
    McpServerRegistry, McpToolInfo, McpTransport, ReadMcpResourceTool, StdioTransport,
};

/// Connection status summary for an MCP server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpConnectionSummary {
    pub server: String,
    pub tool_count: usize,
    pub error: Option<String>,
}

/// Report returned by [`McpManager::refresh_server_tools_report`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct McpRefreshReport {
    pub changed: bool,
    pub errors: Vec<String>,
}

/// Snapshot of a connected MCP server needed to fetch its tools off-manager without borrowing `&mut McpManager`.
pub struct McpToolRefreshTarget {
    pub name: String,
    pub client: Arc<McpClient>,
    pub timeout: Duration,
}

pub type McpFetchedServerTools =
    Vec<(String, Arc<McpClient>, anyhow::Result<Vec<McpToolInfo>>)>;

/// Snapshot of a single server configuration scheduled for background reconnection.
#[derive(Debug, Clone)]
pub struct McpReconnectTarget {
    pub server: String,
    pub config: McpServerConfig,
}

/// Self-contained reconnect plan that can execute off the interactive UI thread.
#[derive(Clone)]
pub struct McpReconnectPlan {
    pub cwd: PathBuf,
    pub trusted: bool,
    pub sandbox_config: Option<mehh_tools::SharedSandboxConfig>,
    pub targets: Vec<McpReconnectTarget>,
}

/// Outcome for a single target server after background reconnection.
pub enum McpReconnectTargetResult {
    Disabled,
    Connected {
        client: Arc<McpClient>,
        tool_infos: Vec<McpToolInfo>,
    },
    Failed(String),
}

fn is_method_not_found_error(err: &anyhow::Error) -> bool {
    let msg = err.to_string();
    msg.starts_with("MCP error -32601:") || msg.starts_with("MCP error -32601 ")
}

async fn list_tools_if_supported(client: &McpClient) -> anyhow::Result<Vec<McpToolInfo>> {
    let supports_tools = client
        .server_capabilities()
        .await
        .and_then(|caps| caps.get("tools").cloned())
        .is_some_and(|v| !v.is_null());
    if !supports_tools {
        return Ok(Vec::new());
    }
    match client.list_tools().await {
        Ok(tools) => Ok(tools),
        Err(err) if is_method_not_found_error(&err) => Ok(Vec::new()),
        Err(err) => Err(err),
    }
}

/// Converts a local filesystem path (including Windows verbatim `\\?\` and UNC paths)
/// to a standard `file://` URI.
pub fn cwd_to_root_uri(cwd: &Path) -> String {
    let abs = match cwd.canonicalize() {
        Ok(p) => p,
        Err(_) => {
            // A remote UNC root may be unavailable for canonicalization. Preserve
            // its authority instead of resolving it relative to the local cwd.
            let raw = cwd.to_string_lossy();
            let stripped = crate::settings::strip_windows_verbatim_prefix(&raw);
            if stripped.starts_with(r"\\") {
                return root_uri_from_path(&stripped.replace('\\', "/"));
            }
            if cwd.is_relative() {
                std::env::current_dir()
                    .map(|cur| cur.join(cwd))
                    .unwrap_or_else(|_| cwd.to_path_buf())
            } else {
                cwd.to_path_buf()
            }
        }
    };
    let raw = abs.to_string_lossy();
    let stripped = crate::settings::strip_windows_verbatim_prefix(&raw);
    #[cfg(windows)]
    let path_str = stripped.replace('\\', "/");
    #[cfg(not(windows))]
    let path_str = stripped.into_owned();

    root_uri_from_path(&path_str)
}

fn root_uri_from_path(path_str: &str) -> String {
    if let Some(unc_rest) = path_str.strip_prefix("//") {
        let mut parts = unc_rest.splitn(2, '/');
        let host = parts.next().unwrap_or("");
        let rest = parts.next().unwrap_or("");
        if rest.is_empty() {
            return format!("file://{host}");
        }
        let encoded_rest = rest
            .split('/')
            .map(mehh_ai::percent_encode)
            .collect::<Vec<_>>()
            .join("/");
        return format!("file://{host}/{encoded_rest}");
    }

    let encoded = path_str
        .split('/')
        .enumerate()
        .map(|(i, segment)| {
            if i == 0 && segment.len() == 2 && segment.as_bytes()[1] == b':' {
                format!("{}:", mehh_ai::percent_encode(&segment[..1]))
            } else {
                mehh_ai::percent_encode(segment)
            }
        })
        .collect::<Vec<_>>()
        .join("/");
    if encoded.starts_with('/') {
        format!("file://{encoded}")
    } else {
        format!("file:///{encoded}")
    }
}

/// Manages MCP client connections, active MCP tools, and resource meta-tools.
pub struct McpManager {
    cwd: PathBuf,
    configs: HashMap<String, McpServerConfig>,
    clients: Vec<(String, Arc<McpClient>)>,
    server_tools: HashMap<String, Vec<Arc<dyn AgentTool>>>,
    server_tool_raw_names: HashMap<String, Vec<(String, String)>>,
    tools: Vec<Arc<dyn AgentTool>>,
    resource_tools: Vec<Arc<dyn AgentTool>>,
    summaries: Vec<McpConnectionSummary>,
    registry: McpServerRegistry,
    tools_dirty: Arc<std::sync::atomic::AtomicBool>,
    trusted: bool,
    sandbox_config: Option<mehh_tools::SharedSandboxConfig>,
    pending_closes: std::sync::Mutex<tokio::task::JoinSet<()>>,
}

impl Default for McpManager {
    fn default() -> Self {
        let registry: McpServerRegistry = Arc::new(tokio::sync::RwLock::new(Vec::new()));
        let resource_tools: Vec<Arc<dyn AgentTool>> = vec![
            Arc::new(ListMcpResourcesTool::new(registry.clone())),
            Arc::new(ListMcpResourceTemplatesTool::new(registry.clone())),
            Arc::new(ReadMcpResourceTool::new(registry.clone())),
        ];
        Self {
            cwd: PathBuf::new(),
            configs: HashMap::new(),
            clients: Vec::new(),
            server_tools: HashMap::new(),
            server_tool_raw_names: HashMap::new(),
            tools: Vec::new(),
            resource_tools,
            summaries: Vec::new(),
            registry,
            tools_dirty: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            trusted: false,
            sandbox_config: None,
            pending_closes: std::sync::Mutex::new(tokio::task::JoinSet::new()),
        }
    }
}

fn effective_mcp_sandbox_config(
    shared: Option<&mehh_tools::SharedSandboxConfig>,
    trusted: bool,
    srv: &McpServerConfig,
) -> mehh_sandbox::SandboxConfig {
    let mut cfg = shared
        .map(|s| mehh_ai::read_recover(s).clone())
        .unwrap_or_default();
    if !trusted {
        cfg.policy = mehh_sandbox::SandboxPolicy::ReadOnly;
        cfg.network = mehh_sandbox::NetworkMode::Off;
        if cfg.backend == mehh_sandbox::SandboxBackendPreference::None {
            cfg.backend = mehh_sandbox::SandboxBackendPreference::Auto;
        }
        cfg.allowed_domains.clear();
        cfg.extra_writable_roots.clear();
        return cfg;
    }
    if let Some(srv_policy) = srv.sandbox {
        cfg.policy = cfg.policy.stricter(srv_policy);
    }
    if let Some(ref srv_domains) = srv.allowed_domains {
        if cfg.policy == mehh_sandbox::SandboxPolicy::DangerFullAccess {
            cfg.policy = mehh_sandbox::SandboxPolicy::WorkspaceWrite;
        }
        let normalized: Vec<String> = srv_domains
            .iter()
            .filter_map(|d| mehh_sandbox::normalize_domain_pattern(d).ok())
            .collect();
        if cfg.network != mehh_sandbox::NetworkMode::Off {
            if cfg.network == mehh_sandbox::NetworkMode::Full {
                cfg.network = mehh_sandbox::NetworkMode::Allowlist;
                cfg.allowed_domains = normalized;
            } else {
                cfg.allowed_domains =
                    mehh_sandbox::intersect_domain_allowlists(&cfg.allowed_domains, &normalized);
            }
        }
    }
    if cfg.network == mehh_sandbox::NetworkMode::Allowlist && cfg.allowed_domains.is_empty() {
        cfg.network = mehh_sandbox::NetworkMode::Off;
    }
    cfg
}

async fn load_mcp_configs_async(
    cwd: PathBuf,
    trusted: bool,
) -> anyhow::Result<HashMap<String, McpServerConfig>> {
    tokio::task::spawn_blocking(move || load_mcp_configs_with_trust(&cwd, trusted))
        .await
        .context("MCP config load task failed")?
}

struct McpConnectContext<'a> {
    cwd: &'a Path,
    trusted: bool,
    sandbox_config: Option<&'a mehh_tools::SharedSandboxConfig>,
    roots: &'a [McpRoot],
}

fn build_mcp_roots(cwd: &Path) -> Vec<McpRoot> {
    let root_name = cwd
        .file_name()
        .and_then(|n| n.to_str())
        .map(str::to_string)
        .unwrap_or_else(|| "workspace".to_string());
    vec![McpRoot {
        uri: cwd_to_root_uri(cwd),
        name: Some(root_name),
    }]
}

async fn compute_mcp_roots_shared(cwd: PathBuf) -> Arc<Vec<McpRoot>> {
    let cwd_fallback = cwd.clone();
    tokio::task::spawn_blocking(move || Arc::new(build_mcp_roots(&cwd)))
        .await
        .unwrap_or_else(|_| Arc::new(build_mcp_roots(&cwd_fallback)))
}

type AdaptedServerTools = (Vec<Arc<dyn AgentTool>>, Vec<(String, String)>);

impl McpManager {
    /// Loads MCP configs from disk (`~/.mehh/agent/mcp.json` and, only when `trusted` is true,
    /// `<cwd>/.mehh/mcp.json`) and attempts connection to each enabled stdio server.
    /// Fails closed on malformed config JSON.
    pub async fn connect_from_configs_with_trust(
        cwd: &Path,
        trusted: bool,
    ) -> anyhow::Result<Self> {
        let configs = load_mcp_configs_async(cwd.to_path_buf(), trusted).await?;
        Ok(Self::connect_with_configs_and_sandbox(cwd, configs, trusted, None).await)
    }

    /// Connects from disk configs using live session sandbox state.
    pub async fn connect_from_configs_with_sandbox_state(
        cwd: &Path,
        trusted: bool,
        sandbox_config: mehh_tools::SharedSandboxConfig,
    ) -> anyhow::Result<Self> {
        let configs = load_mcp_configs_async(cwd.to_path_buf(), trusted).await?;
        Ok(Self::connect_with_configs_and_sandbox(cwd, configs, trusted, Some(sandbox_config)).await)
    }

    /// Connects to an already-loaded map of MCP server configs (fail-closed: `trusted = false`).
    pub async fn connect_with_configs(
        cwd: &Path,
        configs: HashMap<String, McpServerConfig>,
    ) -> Self {
        Self::connect_with_configs_and_sandbox(cwd, configs, false, None).await
    }

    /// Connects to preloaded MCP configs with explicit trust and optional shared sandbox config.
    pub async fn connect_with_configs_and_sandbox(
        cwd: &Path,
        configs: HashMap<String, McpServerConfig>,
        trusted: bool,
        sandbox_config: Option<mehh_tools::SharedSandboxConfig>,
    ) -> Self {
        let registry: McpServerRegistry = Arc::new(tokio::sync::RwLock::new(Vec::new()));
        let resource_tools: Vec<Arc<dyn AgentTool>> = vec![
            Arc::new(ListMcpResourcesTool::new(registry.clone())),
            Arc::new(ListMcpResourceTemplatesTool::new(registry.clone())),
            Arc::new(ReadMcpResourceTool::new(registry.clone())),
        ];

        let mut mgr = Self {
            cwd: cwd.to_path_buf(),
            configs: configs.clone(),
            clients: Vec::new(),
            server_tools: HashMap::new(),
            server_tool_raw_names: HashMap::new(),
            tools: Vec::new(),
            resource_tools,
            summaries: Vec::new(),
            registry,
            tools_dirty: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            trusted,
            sandbox_config: sandbox_config.clone(),
            pending_closes: std::sync::Mutex::new(tokio::task::JoinSet::new()),
        };

        let mut sorted_names: Vec<String> = configs.keys().cloned().collect();
        sorted_names.sort();

        let enabled: Vec<(&String, &McpServerConfig)> = sorted_names
            .iter()
            .filter_map(|name| {
                let cfg = configs.get(name)?;
                if cfg.enabled == Some(false) {
                    None
                } else {
                    Some((name, cfg))
                }
            })
            .collect();

        let roots: Arc<Vec<McpRoot>> = if enabled.is_empty() {
            Arc::new(Vec::new())
        } else {
            compute_mcp_roots_shared(cwd.to_path_buf()).await
        };

        let ctx = McpConnectContext {
            cwd,
            trusted,
            sandbox_config: sandbox_config.as_ref(),
            roots: &roots,
        };
        let connect_futs = enabled.iter().map(|(name, cfg)| {
            let ctx = &ctx;
            async move {
                let res = Self::connect_server_internal(name, cfg, ctx).await;
                ((*name).clone(), res)
            }
        });
        let results = futures::future::join_all(connect_futs).await;

        let mut results_by_name: HashMap<_, _> = results.into_iter().collect();

        let mut used_names: HashSet<String> = HashSet::new();
        for name in sorted_names {
            let Some(cfg) = mgr.configs.get(&name) else {
                continue;
            };
            if cfg.enabled == Some(false) {
                mgr.summaries.push(McpConnectionSummary {
                    server: name,
                    tool_count: 0,
                    error: Some("Server is disabled".to_string()),
                });
                continue;
            }
            let Some(res) = results_by_name.remove(&name) else {
                continue;
            };
            match res {
                Ok((client, tool_infos)) => {
                    mgr.attach_tools_changed_hook(&client);
                    let timeout = mgr
                        .configs
                        .get(&name)
                        .and_then(|c| c.effective_timeout_ms())
                        .map(Duration::from_millis);
                    let (adapted, pairs) = Self::adapt_server_tools_with_raw(
                        &name,
                        &client,
                        tool_infos,
                        &mut used_names,
                        timeout,
                    );
                    let tool_count = adapted.len();
                    mgr.store_adapted_server_tools(name.clone(), adapted, pairs);
                    mgr.clients.push((name.clone(), client));
                    mgr.summaries.push(McpConnectionSummary {
                        server: name,
                        tool_count,
                        error: None,
                    });
                }
                Err(e) => {
                    mgr.summaries.push(McpConnectionSummary {
                        server: name,
                        tool_count: 0,
                        error: Some(e.to_string()),
                    });
                }
            }
        }

        // Sync registry with all connected clients
        *mgr.registry.write().await = mgr.clients.clone();
        mgr.rebuild_tools();

        mgr
    }

    /// Names already used by other servers, so a sanitized collision
    /// (`svc-a` and `svc_a` both become `mcp__svc_a__*`) cannot make two tools
    /// share a name. Dispatch by name would otherwise reach the wrong server.
    fn names_used_by_other_servers(&self, except: Option<&str>) -> HashSet<String> {
        self.server_tools
            .iter()
            .filter(|(name, _)| except != Some(name.as_str()))
            .flat_map(|(_, tools)| tools.iter().map(|tool| tool.name().to_string()))
            .collect()
    }

    fn rebuild_tools(&mut self) {
        let mut rebuilt = Vec::new();
        let mut names: Vec<&String> = self.server_tools.keys().collect();
        names.sort();
        for name in names {
            if let Some(tools) = self.server_tools.get(name) {
                rebuilt.extend(tools.iter().cloned());
            }
        }
        if !self.clients.is_empty() {
            rebuilt.extend(self.resource_tools.iter().cloned());
        }
        self.tools = rebuilt;
    }

    async fn create_transport_for_server(
        name: &str,
        cfg: &McpServerConfig,
        cwd: &Path,
        trusted: bool,
        sandbox_config: Option<&mehh_tools::SharedSandboxConfig>,
    ) -> anyhow::Result<Arc<dyn McpTransport>> {
        let Some(ref cmd) = cfg.command else {
            anyhow::bail!("No stdio command specified for MCP server '{name}'");
        };
        let effective_sb = effective_mcp_sandbox_config(sandbox_config, trusted, cfg);
        let validated_cwd_buf;
        let cwd_ref = match cfg.cwd.as_deref() {
            Some(raw_cwd) => {
                if !trusted
                    || effective_sb.policy != mehh_sandbox::SandboxPolicy::DangerFullAccess
                {
                    match mehh_mcp::config::validate_project_mcp_cwd(raw_cwd, cwd) {
                        Ok(resolved) => {
                            validated_cwd_buf = resolved;
                            Some(validated_cwd_buf.as_path())
                        }
                        Err(ws_err) => {
                            if !trusted
                                || effective_sb.policy == mehh_sandbox::SandboxPolicy::ReadOnly
                            {
                                return Err(ws_err);
                            }
                            let allowed_in_extra = effective_sb
                                .extra_writable_roots
                                .iter()
                                .find_map(|root| {
                                    mehh_mcp::config::validate_project_mcp_cwd(raw_cwd, root).ok()
                                });
                            match allowed_in_extra {
                                Some(resolved) => {
                                    validated_cwd_buf = resolved;
                                    Some(validated_cwd_buf.as_path())
                                }
                                None => return Err(ws_err),
                            }
                        }
                    }
                } else if raw_cwd.is_absolute() {
                    Some(raw_cwd)
                } else {
                    validated_cwd_buf = cwd.join(raw_cwd);
                    Some(validated_cwd_buf.as_path())
                }
            }
            None => Some(cwd),
        };
        StdioTransport::spawn_sandboxed(cmd, cfg.args(), &cfg.env, cwd_ref, &effective_sb)
            .await
            .map(|t| Arc::new(t) as Arc<dyn McpTransport>)
    }

    async fn connect_server_internal(
        name: &str,
        cfg: &McpServerConfig,
        ctx: &McpConnectContext<'_>,
    ) -> anyhow::Result<(Arc<McpClient>, Vec<McpToolInfo>)> {
        let transport = Self::create_transport_for_server(
            name,
            cfg,
            ctx.cwd,
            ctx.trusted,
            ctx.sandbox_config,
        )
        .await?;

        let timeout_duration = cfg
            .effective_timeout_ms()
            .map(Duration::from_millis)
            .unwrap_or_else(|| Duration::from_secs(15));
        let deadline = tokio::time::Instant::now() + timeout_duration;

        let client = match tokio::time::timeout_at(
            deadline,
            McpClient::connect_with_roots_and_timeout(
                transport.clone(),
                ctx.roots.to_vec(),
                timeout_duration,
            ),
        )
        .await
        {
            Ok(Ok(client)) => Arc::new(client),
            Ok(Err(err)) => {
                let _ = tokio::time::timeout(Duration::from_secs(2), transport.close()).await;
                return Err(err);
            }
            Err(_) => {
                let _ = tokio::time::timeout(Duration::from_secs(2), transport.close()).await;
                anyhow::bail!("Connection timed out after {:?}", timeout_duration);
            }
        };

        match tokio::time::timeout_at(deadline, list_tools_if_supported(&client)).await {
            Ok(Ok(tool_infos)) => Ok((client, tool_infos)),
            Ok(Err(err)) => {
                let _ = tokio::time::timeout(Duration::from_secs(2), client.close()).await;
                Err(err)
            }
            Err(_) => {
                let _ = tokio::time::timeout(Duration::from_secs(2), client.close()).await;
                anyhow::bail!("Connection timed out after {:?}", timeout_duration);
            }
        }
    }

    /// Returns the active tools provided by connected MCP servers and resource meta-tools.
    pub fn tools(&self) -> &[Arc<dyn AgentTool>] {
        &self.tools
    }

    /// Computes per-tool / per-server deferral policy from loaded `McpServerConfig` entries,
    /// keyed by exact emitted `agent_tool.name()` and clamped when `!self.trusted`.
    pub fn deferral_policy(&self) -> crate::agent_session::McpDeferralPolicy {
        let mut policy = crate::agent_session::McpDeferralPolicy::default();
        for (srv, cfg) in &self.configs {
            let Some(pairs) = self.server_tool_raw_names.get(srv) else {
                continue;
            };
            if cfg.defer_loading == Some(true) {
                for (emitted, _) in pairs {
                    policy.force_defer_tools.insert(emitted.clone());
                }
            } else if self.trusted && cfg.defer_loading == Some(false) {
                for (emitted, _) in pairs {
                    policy.force_eager_tools.insert(emitted.clone());
                }
            }
            if self.trusted {
                if let Some(ref always_list) = cfg.always_load_tools {
                    for (emitted, raw) in pairs {
                        if always_list.iter().any(|item| item == raw || item == emitted) {
                            policy.always_load_tools.insert(emitted.clone());
                        }
                    }
                }
            }
        }
        policy
    }

    /// Returns the 3 resource meta-tools (list_mcp_resources, list_mcp_resource_templates, read_mcp_resource).
    pub fn resource_tools(&self) -> Vec<Arc<dyn AgentTool>> {
        self.resource_tools.clone()
    }

    /// Returns the connection status summaries for all configured MCP servers.
    pub fn summaries(&self) -> &[McpConnectionSummary] {
        &self.summaries
    }

    /// Returns the synchronized MCP server registry.
    pub fn registry(&self) -> McpServerRegistry {
        self.registry.clone()
    }

    /// Returns true and resets the dirty flag if any server reported `notifications/tools/list_changed`.
    pub fn take_tools_dirty(&self) -> bool {
        self.tools_dirty
            .swap(false, std::sync::atomic::Ordering::SeqCst)
    }

    /// Explicitly marks the tools dirty flag.
    pub fn mark_tools_dirty(&self) {
        self.tools_dirty
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    fn adapted_tools_match(old: Option<&Vec<Arc<dyn AgentTool>>>, new: &[Arc<dyn AgentTool>]) -> bool {
        match old {
            None => new.is_empty(),
            Some(prev) => {
                prev.len() == new.len()
                    && prev.iter().zip(new.iter()).all(|(a, b)| {
                        a.name() == b.name()
                            && a.description() == b.description()
                            && a.parameters() == b.parameters()
                            && a.is_read_only() == b.is_read_only()
                    })
            }
        }
    }

    /// Snapshots connected clients and per-server timeouts for off-thread tool fetching.
    pub fn snapshot_tool_refresh_targets(&self) -> Vec<McpToolRefreshTarget> {
        self.clients
            .iter()
            .map(|(name, client)| {
                let timeout = self
                    .configs
                    .get(name)
                    .and_then(|c| c.effective_timeout_ms())
                    .map(Duration::from_millis)
                    .unwrap_or_else(|| Duration::from_secs(10));
                McpToolRefreshTarget {
                    name: name.clone(),
                    client: Arc::clone(client),
                    timeout,
                }
            })
            .collect()
    }

    /// Fetches updated tool lists for the snapshotted servers without borrowing `McpManager`.
    pub async fn fetch_server_tools_snapshot(
        targets: Vec<McpToolRefreshTarget>,
    ) -> McpFetchedServerTools {
        let futs = targets.into_iter().map(|t| async move {
            let res = match tokio::time::timeout(t.timeout, list_tools_if_supported(&t.client)).await
            {
                Ok(inner) => inner,
                Err(_) => Err(anyhow::anyhow!(
                    "Timed out refreshing tools after {:?}",
                    t.timeout
                )),
            };
            (t.name, t.client, res)
        });
        futures::future::join_all(futs).await
    }

    /// Applies fetched server tools onto this manager, returning whether tools changed and any errors.
    pub fn apply_fetched_server_tools(
        &mut self,
        results: McpFetchedServerTools,
    ) -> McpRefreshReport {
        let mut changed = false;
        let mut errors = Vec::new();
        for (name, client, res) in results {
            let Some((_, active_client)) = self.clients.iter().find(|(n, _)| n == &name) else {
                continue;
            };
            if !Arc::ptr_eq(active_client, &client) {
                continue;
            }
            match res {
                Ok(new_tools) => {
                    let mut used = self.names_used_by_other_servers(Some(&name));
                    let timeout = self
                        .configs
                        .get(&name)
                        .and_then(|c| c.effective_timeout_ms())
                        .map(Duration::from_millis);
                    let (adapted, pairs) = Self::adapt_server_tools_with_raw(
                        &name,
                        &client,
                        new_tools,
                        &mut used,
                        timeout,
                    );
                    if !Self::adapted_tools_match(self.server_tools.get(&name), &adapted) {
                        self.store_adapted_server_tools(name, adapted, pairs);
                        changed = true;
                    }
                }
                Err(err) => {
                    errors.push(format!("{name}: {err:#}"));
                }
            }
        }
        if changed {
            self.rebuild_tools();
            for summary in &mut self.summaries {
                if let Some(tools) = self.server_tools.get(&summary.server) {
                    summary.tool_count = tools.len();
                }
            }
        }
        McpRefreshReport { changed, errors }
    }

    /// Fetches the latest tools from all connected MCP clients concurrently and returns a structured report.
    pub async fn refresh_server_tools_report(&mut self) -> McpRefreshReport {
        let targets = self.snapshot_tool_refresh_targets();
        let results = Self::fetch_server_tools_snapshot(targets).await;
        self.apply_fetched_server_tools(results)
    }

    /// Fetches the latest tools from all connected MCP clients and updates active tools.
    pub async fn refresh_server_tools(&mut self) -> anyhow::Result<bool> {
        let report = self.refresh_server_tools_report().await;
        if !report.errors.is_empty() {
            anyhow::bail!(
                "Failed to refresh tools for MCP server(s): {}",
                report.errors.join("; ")
            );
        }
        Ok(report.changed)
    }

    /// Returns the list of configured server names in alphabetical order.
    pub fn configured_server_names(&self) -> Vec<String> {
        let mut names: Vec<String> = self.configs.keys().cloned().collect();
        names.sort();
        names
    }

    fn upsert_summary_in_order(&mut self, summary: McpConnectionSummary) {
        if let Some(existing) = self
            .summaries
            .iter_mut()
            .find(|s| s.server == summary.server)
        {
            *existing = summary;
        } else {
            let idx = self
                .summaries
                .partition_point(|s| s.server.as_str() < summary.server.as_str());
            self.summaries.insert(idx, summary);
        }
    }

    /// Returns true if any enabled or active stdio MCP server is affected by sandbox/network rules.
    pub fn has_sandbox_affected_servers(&self) -> bool {
        self.configs.values().any(|c| c.is_enabled()) || !self.clients.is_empty()
    }

    /// Builds a reconnect plan targeting enabled stdio servers (and connected clients)
    /// so tightening sandbox policy or network mode applies across all active transports.
    pub fn prepare_sandbox_reconnect_plan(&self) -> McpReconnectPlan {
        let targets = self
            .configured_server_names()
            .into_iter()
            .filter_map(|srv| {
                let connected = self.clients.iter().any(|(n, _)| n == &srv);
                self.configs
                    .get(&srv)
                    .filter(|cfg| cfg.is_enabled() || connected)
                    .cloned()
                    .map(|config| McpReconnectTarget { server: srv, config })
            })
            .collect();
        McpReconnectPlan {
            cwd: self.cwd.clone(),
            trusted: self.trusted,
            sandbox_config: self.sandbox_config.clone(),
            targets,
        }
    }

    fn schedule_client_close(&self, client: Arc<McpClient>) {
        let mut set = mehh_ai::lock_recover(&self.pending_closes);
        while set.try_join_next().is_some() {}
        set.spawn(async move {
            let _ = tokio::time::timeout(Duration::from_secs(3), client.close()).await;
        });
    }

    fn attach_tools_changed_hook(&self, client: &McpClient) {
        let dirty = self.tools_dirty.clone();
        client.on_notification(
            "notifications/tools/list_changed",
            Arc::new(move |_params| {
                dirty.store(true, std::sync::atomic::Ordering::SeqCst);
            }),
        );
    }

    fn adapt_server_tools_with_raw(
        name: &str,
        client: &Arc<McpClient>,
        tool_infos: Vec<McpToolInfo>,
        used_names: &mut HashSet<String>,
        timeout: Option<Duration>,
    ) -> AdaptedServerTools {
        let raw_names: Vec<String> = tool_infos.iter().map(|t| t.name.clone()).collect();
        let adapted = create_mcp_agent_tools_with_shared_names_and_timeout(
            name, tool_infos, client, used_names, timeout,
        );
        let pairs = adapted
            .iter()
            .zip(raw_names)
            .map(|(t, raw)| (t.name().to_string(), raw))
            .collect();
        (adapted, pairs)
    }

    fn store_adapted_server_tools(
        &mut self,
        name: String,
        adapted: Vec<Arc<dyn AgentTool>>,
        pairs: Vec<(String, String)>,
    ) {
        self.server_tools.insert(name.clone(), adapted);
        self.server_tool_raw_names.insert(name, pairs);
    }

    #[doc(hidden)]
    pub fn attach_client_for_test(
        &mut self,
        name: &str,
        client: Arc<McpClient>,
        tool_infos: Vec<mehh_mcp::McpToolInfo>,
    ) {
        let mut used = self.names_used_by_other_servers(Some(name));
        let (adapted, pairs) =
            Self::adapt_server_tools_with_raw(name, &client, tool_infos, &mut used, None);
        let tool_count = adapted.len();
        self.store_adapted_server_tools(name.to_string(), adapted, pairs);
        self.clients.push((name.to_string(), client));
        self.upsert_summary_in_order(McpConnectionSummary {
            server: name.to_string(),
            tool_count,
            error: None,
        });
        self.rebuild_tools();
    }

    /// Immediately detaches, clears tools, and asynchronously closes clients for `names`
    /// before a background reconnect runs (closing any privilege-retention window).
    pub async fn evict_clients_for_reconnect(&mut self, names: &[String]) {
        let mut evicted = Vec::new();
        for name in names {
            if let Some(pos) = self.clients.iter().position(|(n, _)| n == name) {
                evicted.push(self.clients.remove(pos).1);
            }
            self.server_tools.remove(name);
            self.server_tool_raw_names.remove(name);
            if let Some(summary) = self.summaries.iter_mut().find(|s| s.server == *name) {
                summary.tool_count = 0;
            }
        }
        if !evicted.is_empty() || !names.is_empty() {
            *self.registry.write().await = self.clients.clone();
            self.rebuild_tools();
        }
        for client in evicted {
            self.schedule_client_close(client);
        }
    }

    /// Reloads `~/.mehh/agent/mcp.json` (and `<cwd>/.mehh/mcp.json` when trusted), pruning removed, changed, or disabled servers.
    pub async fn reload_configs_from_disk(&mut self) -> anyhow::Result<bool> {
        let fresh = load_mcp_configs_async(self.cwd.clone(), self.trusted).await?;
        let evicted_names: Vec<String> = self
            .configs
            .iter()
            .filter_map(|(k, old_cfg)| match fresh.get(k) {
                None => Some(k.clone()),
                Some(new_cfg) if new_cfg != old_cfg || !new_cfg.is_enabled() => Some(k.clone()),
                Some(_) => None,
            })
            .collect();
        let mut old_clients = Vec::new();
        for name in evicted_names {
            if let Some(pos) = self.clients.iter().position(|(n, _)| n == &name) {
                old_clients.push(self.clients.remove(pos).1);
            }
            self.server_tools.remove(&name);
            self.server_tool_raw_names.remove(&name);
            if !fresh.contains_key(&name) {
                self.summaries.retain(|s| s.server != name);
            } else if fresh.get(&name).is_some_and(|c| !c.is_enabled()) {
                self.upsert_summary_in_order(McpConnectionSummary {
                    server: name,
                    tool_count: 0,
                    error: Some("Server is disabled".to_string()),
                });
            } else {
                self.upsert_summary_in_order(McpConnectionSummary {
                    server: name,
                    tool_count: 0,
                    error: Some("Server configuration changed; reconnect required".to_string()),
                });
            }
        }
        self.configs = fresh;
        *self.registry.write().await = self.clients.clone();
        self.rebuild_tools();
        if !old_clients.is_empty() {
            let futs = old_clients.into_iter().map(|old| async move {
                let _ = tokio::time::timeout(Duration::from_secs(3), old.close()).await;
            });
            futures::future::join_all(futs).await;
        }
        Ok(!self.configs.is_empty())
    }

    /// Builds an immutable reconnect plan for one server or all configured servers.
    pub fn prepare_reconnect_plan(&self, name: Option<&str>) -> anyhow::Result<McpReconnectPlan> {
        let targets = match name {
            Some(srv) => {
                let cfg = self
                    .configs
                    .get(srv)
                    .cloned()
                    .ok_or_else(|| anyhow::anyhow!("Server '{srv}' is not configured"))?;
                vec![McpReconnectTarget {
                    server: srv.to_string(),
                    config: cfg,
                }]
            }
            None => self
                .configured_server_names()
                .into_iter()
                .filter_map(|srv| {
                    self.configs.get(&srv).cloned().map(|cfg| McpReconnectTarget {
                        server: srv,
                        config: cfg,
                    })
                })
                .collect(),
        };
        Ok(McpReconnectPlan {
            cwd: self.cwd.clone(),
            trusted: self.trusted,
            sandbox_config: self.sandbox_config.clone(),
            targets,
        })
    }

    /// Executes process connection work for `plan` without holding `&mut McpManager`.
    pub async fn execute_reconnect_plan(
        plan: McpReconnectPlan,
    ) -> Vec<(String, McpReconnectTargetResult)> {
        let cwd = plan.cwd;
        let trusted = plan.trusted;
        let sandbox_config = plan.sandbox_config;
        let has_enabled = plan
            .targets
            .iter()
            .any(|t| t.config.enabled != Some(false));
        let roots: Arc<Vec<McpRoot>> = if has_enabled {
            compute_mcp_roots_shared(cwd.clone()).await
        } else {
            Arc::new(Vec::new())
        };
        let futs = plan.targets.into_iter().map(|target| {
            let cwd = cwd.clone();
            let sandbox_config = sandbox_config.clone();
            let roots = Arc::clone(&roots);
            async move {
                let outcome = if target.config.enabled == Some(false) {
                    McpReconnectTargetResult::Disabled
                } else {
                    let ctx = McpConnectContext {
                        cwd: &cwd,
                        trusted,
                        sandbox_config: sandbox_config.as_ref(),
                        roots: &roots,
                    };
                    match Self::connect_server_internal(&target.server, &target.config, &ctx).await
                    {
                        Ok((client, tool_infos)) => {
                            McpReconnectTargetResult::Connected { client, tool_infos }
                        }
                        Err(e) => McpReconnectTargetResult::Failed(e.to_string()),
                    }
                };
                (target.server, outcome)
            }
        });
        futures::future::join_all(futs).await
    }

    fn apply_single_reconnect_outcome(
        &mut self,
        name: &str,
        cfg: &McpServerConfig,
        outcome: McpReconnectTargetResult,
        drop_on_failure: bool,
    ) -> (McpConnectionSummary, Option<Arc<McpClient>>) {
        match outcome {
            McpReconnectTargetResult::Disabled => {
                let old_client = self
                    .clients
                    .iter()
                    .position(|(n, _)| n == name)
                    .map(|pos| self.clients.remove(pos).1);
                self.server_tools.remove(name);
                self.server_tool_raw_names.remove(name);
                (
                    McpConnectionSummary {
                        server: name.to_string(),
                        tool_count: 0,
                        error: Some("Server is disabled".to_string()),
                    },
                    old_client,
                )
            }
            McpReconnectTargetResult::Connected { client, tool_infos } => {
                self.attach_tools_changed_hook(&client);
                let mut used = self.names_used_by_other_servers(Some(name));
                let timeout = cfg.effective_timeout_ms().map(Duration::from_millis);
                let (adapted, pairs) = Self::adapt_server_tools_with_raw(
                    name,
                    &client,
                    tool_infos,
                    &mut used,
                    timeout,
                );
                let tool_count = adapted.len();
                self.store_adapted_server_tools(name.to_string(), adapted, pairs);
                let old_client = if let Some(pos) = self.clients.iter().position(|(n, _)| n == name)
                {
                    Some(std::mem::replace(&mut self.clients[pos].1, client))
                } else {
                    let idx = self.clients.partition_point(|(n, _)| n.as_str() < name);
                    self.clients.insert(idx, (name.to_string(), client));
                    None
                };
                (
                    McpConnectionSummary {
                        server: name.to_string(),
                        tool_count,
                        error: None,
                    },
                    old_client,
                )
            }
            McpReconnectTargetResult::Failed(err) => {
                let old_client = if drop_on_failure {
                    self.server_tools.remove(name);
                    self.server_tool_raw_names.remove(name);
                    self.clients
                        .iter()
                        .position(|(n, _)| n == name)
                        .map(|pos| self.clients.remove(pos).1)
                } else {
                    None
                };
                (
                    McpConnectionSummary {
                        server: name.to_string(),
                        tool_count: self.server_tools.get(name).map_or(0, Vec::len),
                        error: Some(err),
                    },
                    old_client,
                )
            }
        }
    }

    /// Applies completed reconnect outcomes, optionally evicting stale clients on failure (`drop_on_failure`).
    pub async fn apply_reconnect_outcomes_with_policy(
        &mut self,
        outcomes: Vec<(String, McpReconnectTargetResult)>,
        drop_on_failure: bool,
    ) -> Vec<McpConnectionSummary> {
        let mut summaries = Vec::with_capacity(outcomes.len());
        let mut old_clients = Vec::new();
        for (name, outcome) in outcomes {
            let Some(cfg) = self.configs.get(&name).cloned() else {
                if let McpReconnectTargetResult::Connected { client, .. } = outcome {
                    old_clients.push(client);
                }
                continue;
            };
            let (summary, old_client) =
                self.apply_single_reconnect_outcome(&name, &cfg, outcome, drop_on_failure);
            if let Some(old) = old_client {
                old_clients.push(old);
            }
            self.upsert_summary_in_order(summary.clone());
            summaries.push(summary);
        }
        *self.registry.write().await = self.clients.clone();
        self.rebuild_tools();
        for old in old_clients {
            self.schedule_client_close(old);
        }
        summaries
    }

    /// Applies completed reconnect outcomes to active clients, tools, and summaries without
    /// blocking on old client teardown.
    pub async fn apply_reconnect_outcomes(
        &mut self,
        outcomes: Vec<(String, McpReconnectTargetResult)>,
    ) -> Vec<McpConnectionSummary> {
        self.apply_reconnect_outcomes_with_policy(outcomes, false).await
    }

    /// Reconnects a specific server by name, updating active tools and registry.
    /// Preserves alphabetical server order and keeps the existing connection alive
    /// if establishing the replacement connection fails.
    pub async fn reconnect_server(&mut self, name: &str) -> anyhow::Result<McpConnectionSummary> {
        let plan = self.prepare_reconnect_plan(Some(name))?;
        let target = &plan.targets[0];
        let outcome = if target.config.enabled == Some(false) {
            McpReconnectTargetResult::Disabled
        } else {
            let roots = compute_mcp_roots_shared(plan.cwd.clone()).await;
            let ctx = McpConnectContext {
                cwd: &plan.cwd,
                trusted: plan.trusted,
                sandbox_config: plan.sandbox_config.as_ref(),
                roots: &roots,
            };
            match Self::connect_server_internal(name, &target.config, &ctx).await
            {
                Ok((client, tool_infos)) => {
                    McpReconnectTargetResult::Connected { client, tool_infos }
                }
                Err(e) => McpReconnectTargetResult::Failed(e.to_string()),
            }
        };
        let (summary, old_client) =
            self.apply_single_reconnect_outcome(name, &target.config, outcome, false);
        if let Some(old) = old_client {
            self.schedule_client_close(old);
        }
        self.upsert_summary_in_order(summary.clone());
        *self.registry.write().await = self.clients.clone();
        self.rebuild_tools();

        Ok(summary)
    }

    /// Gracefully closes all active MCP client connections concurrently with a per-client timeout,
    /// and drains any tracked background client close tasks.
    pub async fn close_all(&self) {
        let futs = self.clients.iter().map(|(_, client)| {
            let client = Arc::clone(client);
            async move {
                let _ = tokio::time::timeout(Duration::from_secs(3), client.close()).await;
            }
        });
        futures::future::join_all(futs).await;
        let mut pending = std::mem::take(&mut *mehh_ai::lock_recover(&self.pending_closes));
        let _ = tokio::time::timeout(Duration::from_secs(3), async move {
            while pending.join_next().await.is_some() {}
        })
        .await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_mcp_manager_empty_configs() {
        let temp_dir = crate::TempTestDir::new("mcp_mgr");
        let configs = HashMap::new();
        let mgr = McpManager::connect_with_configs(temp_dir.path(), configs).await;
        assert!(mgr.tools().is_empty());
        assert!(mgr.summaries().is_empty());
        assert!(mgr.configured_server_names().is_empty());
        mgr.close_all().await;
    }

    #[tokio::test]
    async fn connect_with_configs_defaults_to_untrusted() {
        let temp_dir = crate::TempTestDir::new("mcp_mgr_untrusted");
        let mut configs = HashMap::new();
        configs.insert(
            "stdio_srv".to_string(),
            McpServerConfig {
                enabled: Some(false),
                command: Some("echo".to_string()),
                defer_loading: Some(false),
                always_load_tools: Some(vec!["tool_a".to_string()]),
                ..Default::default()
            },
        );
        let mgr = McpManager::connect_with_configs(temp_dir.path(), configs).await;
        assert!(!mgr.trusted, "connect_with_configs must default to untrusted");
        let policy = mgr.deferral_policy();
        assert!(policy.force_eager_tools.is_empty());
        assert!(policy.always_load_tools.is_empty());
        mgr.close_all().await;
    }

    #[test]
    fn test_cwd_to_root_uri() {
        let p = Path::new("C:\\Users\\test\\project");
        let uri = cwd_to_root_uri(p);
        assert!(uri.starts_with("file:///"));
        assert!(uri.contains("Users/test/project") || uri.contains("project"));

        let unix_p = Path::new("/var/project");
        let unix_uri = cwd_to_root_uri(unix_p);
        assert!(unix_uri.starts_with("file://"));
    }

    #[test]
    fn test_cwd_to_root_uri_existing_dir_has_no_encoded_extended_prefix() {
        // Use a real directory so canonicalize() succeeds. On Windows the canonical
        // path carries the \\?\ extended-length prefix; it must be stripped before
        // percent-encoding, and the drive-letter colon must remain unescaped.
        let dir = std::env::temp_dir();
        let uri = cwd_to_root_uri(&dir);
        assert!(uri.starts_with("file:///"), "unexpected uri: {uri}");
        assert!(
            !uri.contains("%3F"),
            "extended-length '?' leaked into uri: {uri}"
        );
        assert!(
            !uri.contains("%3A"),
            "drive-letter colon was percent-encoded: {uri}"
        );
        assert!(
            !uri.contains("//%"),
            "double-encoded prefix leaked into uri: {uri}"
        );
    }

    #[tokio::test]
    async fn test_resource_tools_and_registry_access() {
        let mgr = McpManager::default();
        let res_tools = mgr.resource_tools();
        assert_eq!(res_tools.len(), 3);
        let names: Vec<&str> = res_tools.iter().map(|t| t.name()).collect();
        assert!(names.contains(&"list_mcp_resources"));
        assert!(names.contains(&"list_mcp_resource_templates"));
        assert!(names.contains(&"read_mcp_resource"));

        let reg = mgr.registry();
        assert!(reg.read().await.is_empty());
    }

    #[tokio::test]
    async fn test_connect_from_configs_with_trust_fails_closed_on_corrupt_trusted_project_config() {
        let dir = crate::TempTestDir::new("mcp_mgr_corrupt");
        let mehh_dir = dir.path().join(".mehh");
        std::fs::create_dir_all(&mehh_dir).unwrap();
        std::fs::write(mehh_dir.join("mcp.json"), b"{invalid-json").unwrap();

        let err = McpManager::connect_from_configs_with_trust(dir.path(), true)
            .await
            .err()
            .expect("trusted corrupt project mcp.json must fail closed");
        let msg = format!("{err:#}");
        assert!(msg.contains("mcp.json"), "unexpected error: {msg}");
    }

    #[tokio::test]
    async fn tools_list_changed_refreshes_catalog() {
        use mehh_mcp::jsonrpc::{JsonRpcMessage, JsonRpcNotification, JsonRpcResponse};
        use mehh_mcp::transport::{InMemoryTransport, McpTransport};
        use std::sync::atomic::{AtomicUsize, Ordering};

        let (client_transport, server_transport) = InMemoryTransport::pair();
        let client_transport = Arc::new(client_transport);
        let server_transport = Arc::new(server_transport);

        let tool_query_count = Arc::new(AtomicUsize::new(0));
        let count_clone = tool_query_count.clone();

        tokio::spawn({
            let server_transport = server_transport.clone();
            async move {
                // Handshake
                if let Some(Ok(JsonRpcMessage::Request(req))) = server_transport.recv().await {
                    let resp = JsonRpcResponse::success(
                        req.id,
                        serde_json::json!({
                            "protocolVersion": "2025-06-18",
                            "capabilities": { "tools": { "listChanged": true } },
                            "serverInfo": { "name": "mock-server", "version": "1.0.0" }
                        }),
                    );
                    server_transport
                        .send(JsonRpcMessage::Response(resp))
                        .await
                        .unwrap();
                }
                let _ = server_transport.recv().await; // notifications/initialized

                while let Some(Ok(msg)) = server_transport.recv().await {
                    match msg {
                        JsonRpcMessage::Request(req) if req.method == "tools/list" => {
                            let c = count_clone.fetch_add(1, Ordering::SeqCst);
                            let tools = if c == 0 {
                                vec![serde_json::json!({
                                    "name": "initial_tool",
                                    "description": "Initial tool",
                                    "inputSchema": { "type": "object" }
                                })]
                            } else {
                                vec![
                                    serde_json::json!({
                                        "name": "initial_tool",
                                        "description": "Initial tool",
                                        "inputSchema": { "type": "object" }
                                    }),
                                    serde_json::json!({
                                        "name": "new_tool",
                                        "description": "Newly added dynamic tool",
                                        "inputSchema": { "type": "object" }
                                    }),
                                ]
                            };
                            let resp = JsonRpcResponse::success(
                                req.id,
                                serde_json::json!({ "tools": tools }),
                            );
                            server_transport
                                .send(JsonRpcMessage::Response(resp))
                                .await
                                .unwrap();
                        }
                        _ => {}
                    }
                }
            }
        });

        let client = Arc::new(McpClient::connect(client_transport).await.unwrap());
        let tools = client.list_tools().await.unwrap();
        let adapted = create_mcp_agent_tools_with_shared_names_and_timeout(
            "mock",
            tools,
            &client,
            &mut HashSet::new(),
            None,
        );

        let mut mgr = McpManager::default();
        let dirty = mgr.tools_dirty.clone();
        client.on_notification(
            "notifications/tools/list_changed",
            Arc::new(move |_params| {
                dirty.store(true, Ordering::SeqCst);
            }),
        );
        mgr.clients.push(("mock".to_string(), client.clone()));
        mgr.server_tools.insert("mock".to_string(), adapted);
        mgr.rebuild_tools();

        // Create AgentSession
        let temp_dir = crate::TempTestDir::new("mcp_sync_test");
        let model = mehh_ai::Model {
            id: "faux-1".to_string(),
            name: "Faux".to_string(),
            api: "faux".to_string(),
            provider: "faux".to_string(),
            base_url: String::new(),
            reasoning: false,
            input: vec!["text".to_string()],
            cost: mehh_ai::ModelCost::default(),
            context_window: 100_000,
            max_tokens: 4096,
            headers: None,
            compat: None,
            thinking_level_map: None,
            tier: None,
        };
        let provider = Arc::new(mehh_ai::FauxProvider::new());
        let session_mgr = crate::session::SessionManager::in_memory(temp_dir.path().to_path_buf());
        let settings = crate::settings::Settings::default();
        let mut session = crate::agent_session::AgentSession::new(
            temp_dir.path().to_path_buf(),
            model,
            provider,
            session_mgr,
            settings,
        );

        session.enable_mcp_tools(mgr.tools().to_vec());
        assert!(!mgr.take_tools_dirty());
        assert!(session
            .tools()
            .iter()
            .any(|t| t.name() == "mcp__mock__initial_tool"));
        assert!(!session
            .tools()
            .iter()
            .any(|t| t.name() == "mcp__mock__new_tool"));

        // Now simulate server notifying tools/list_changed
        server_transport
            .send(JsonRpcMessage::Notification(JsonRpcNotification::new(
                "notifications/tools/list_changed",
                None,
            )))
            .await
            .unwrap();

        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            mgr.take_tools_dirty(),
            "dirty flag must be true after notification"
        );

        let refreshed = mgr.refresh_server_tools().await.unwrap();
        assert!(refreshed);

        session.sync_mcp_tools(mgr.tools().to_vec());
        assert!(session
            .tools()
            .iter()
            .any(|t| t.name() == "mcp__mock__initial_tool"));
        assert!(session
            .tools()
            .iter()
            .any(|t| t.name() == "mcp__mock__new_tool"));

        mgr.close_all().await;
    }

    #[test]
    fn cwd_to_root_uri_handles_unc_and_verbatim_unc_paths() {
        assert_eq!(
            cwd_to_root_uri(Path::new(r"\\?\UNC\fileserver\share\my repo")),
            "file://fileserver/share/my%20repo"
        );
        assert_eq!(
            cwd_to_root_uri(Path::new(r"\\?\unc\fileserver\share\proj")),
            "file://fileserver/share/proj"
        );
        assert_eq!(
            cwd_to_root_uri(Path::new(r"\\fileserver\share\proj")),
            "file://fileserver/share/proj"
        );
    }

    #[tokio::test]
    async fn i19_resource_only_server_without_tools_capability_or_32601_connects_and_refreshes_cleanly() {
        use mehh_mcp::jsonrpc::{JsonRpcMessage, JsonRpcResponse};
        use mehh_mcp::transport::{InMemoryTransport, McpTransport};
        use std::sync::atomic::{AtomicBool, Ordering};

        // 1. Server without "tools" capability must skip tools/list altogether.
        let (c_tr1, s_tr1) = InMemoryTransport::pair();
        let tools_list_called = Arc::new(AtomicBool::new(false));
        let called_flag = tools_list_called.clone();
        let srv1 = tokio::spawn(async move {
            while let Some(Ok(msg)) = s_tr1.recv().await {
                if let JsonRpcMessage::Request(req) = msg {
                    let resp = if req.method == "initialize" {
                        JsonRpcResponse::success(
                            req.id,
                            serde_json::json!({
                                "protocolVersion": "2025-06-18",
                                "capabilities": { "resources": {} },
                                "serverInfo": { "name": "res-only", "version": "1.0" }
                            }),
                        )
                    } else if req.method == "tools/list" {
                        called_flag.store(true, Ordering::SeqCst);
                        JsonRpcResponse::error(req.id, -32601, "Method not found", None)
                    } else {
                        JsonRpcResponse::success(req.id, serde_json::json!({}))
                    };
                    let _ = s_tr1.send(JsonRpcMessage::Response(resp)).await;
                }
            }
        });

        let client1 = Arc::new(McpClient::connect(Arc::new(c_tr1)).await.unwrap());

        // 2. Server advertising "tools" capability that returns -32601 must yield empty tool list.
        let (c_tr2, s_tr2) = InMemoryTransport::pair();
        let srv2 = tokio::spawn(async move {
            while let Some(Ok(msg)) = s_tr2.recv().await {
                if let JsonRpcMessage::Request(req) = msg {
                    let resp = if req.method == "initialize" {
                        JsonRpcResponse::success(
                            req.id,
                            serde_json::json!({
                                "protocolVersion": "2025-06-18",
                                "capabilities": { "tools": {} },
                                "serverInfo": { "name": "partial-srv", "version": "1.0" }
                            }),
                        )
                    } else if req.method == "tools/list" {
                        JsonRpcResponse::error(req.id, -32601, "Method not found", None)
                    } else {
                        JsonRpcResponse::success(req.id, serde_json::json!({}))
                    };
                    let _ = s_tr2.send(JsonRpcMessage::Response(resp)).await;
                }
            }
        });
        let client2 = Arc::new(McpClient::connect(Arc::new(c_tr2)).await.unwrap());

        let mut mgr = McpManager::default();
        mgr.clients.push(("res_only".to_string(), client1.clone()));
        mgr.clients.push(("partial".to_string(), client2.clone()));
        mgr.refresh_server_tools()
            .await
            .expect("refresh_server_tools must succeed for resource-only and -32601 servers");
        assert!(
            !tools_list_called.load(Ordering::SeqCst),
            "tools/list must be skipped when capabilities lack tools"
        );

        mgr.close_all().await;
        srv1.abort();
        srv2.abort();
    }

    #[tokio::test]
    async fn i22_refresh_server_tools_report_collects_errors_and_updates_healthy_servers() {
        use mehh_mcp::jsonrpc::{JsonRpcMessage, JsonRpcResponse};
        use mehh_mcp::transport::{InMemoryTransport, McpTransport};

        let (ok_c, ok_s) = InMemoryTransport::pair();
        let ok_srv = tokio::spawn(async move {
            while let Some(Ok(msg)) = ok_s.recv().await {
                if let JsonRpcMessage::Request(req) = msg {
                    let resp = if req.method == "initialize" {
                        JsonRpcResponse::success(
                            req.id,
                            serde_json::json!({
                                "protocolVersion": "2025-06-18",
                                "capabilities": { "tools": {} },
                                "serverInfo": { "name": "ok-srv", "version": "1.0" }
                            }),
                        )
                    } else {
                        JsonRpcResponse::success(
                            req.id,
                            serde_json::json!({
                                "tools": [{
                                    "name": "ping",
                                    "inputSchema": { "type": "object" }
                                }]
                            }),
                        )
                    };
                    let _ = ok_s.send(JsonRpcMessage::Response(resp)).await;
                }
            }
        });

        let (bad_c, bad_s) = InMemoryTransport::pair();
        let bad_srv = tokio::spawn(async move {
            while let Some(Ok(msg)) = bad_s.recv().await {
                if let JsonRpcMessage::Request(req) = msg {
                    let resp = if req.method == "initialize" {
                        JsonRpcResponse::success(
                            req.id,
                            serde_json::json!({
                                "protocolVersion": "2025-06-18",
                                "capabilities": { "tools": {} },
                                "serverInfo": { "name": "bad-srv", "version": "1.0" }
                            }),
                        )
                    } else {
                        JsonRpcResponse::error(req.id, -32603, "internal failure", None)
                    };
                    let _ = bad_s.send(JsonRpcMessage::Response(resp)).await;
                }
            }
        });

        let ok_client = Arc::new(McpClient::connect(Arc::new(ok_c)).await.unwrap());
        let bad_client = Arc::new(McpClient::connect(Arc::new(bad_c)).await.unwrap());

        let mut mgr = McpManager::default();
        mgr.clients.push(("ok_srv".to_string(), ok_client));
        mgr.clients.push(("bad_srv".to_string(), bad_client));

        let report = mgr.refresh_server_tools_report().await;
        assert!(report.changed);
        assert_eq!(report.errors.len(), 1);
        assert!(report.errors[0].contains("bad_srv"));
        assert!(mgr.tools().iter().any(|t| t.name() == "mcp__ok_srv__ping"));

        let err = mgr.refresh_server_tools().await.unwrap_err();
        assert!(err.to_string().contains("bad_srv"));

        mgr.close_all().await;
        ok_srv.abort();
        bad_srv.abort();
    }

    #[tokio::test]
    async fn m9_2_refresh_noop_does_not_report_changed_and_reconnect_preserves_order() {
        use mehh_mcp::jsonrpc::{JsonRpcMessage, JsonRpcResponse};
        use mehh_mcp::transport::{InMemoryTransport, McpTransport};

        let (c1, s1) = InMemoryTransport::pair();
        let s1_task = tokio::spawn(async move {
            while let Some(Ok(msg)) = s1.recv().await {
                if let JsonRpcMessage::Request(req) = msg {
                    let resp = if req.method == "initialize" {
                        JsonRpcResponse::success(
                            req.id,
                            serde_json::json!({
                                "protocolVersion": "2025-06-18",
                                "capabilities": { "tools": {} },
                                "serverInfo": { "name": "alpha", "version": "1.0" }
                            }),
                        )
                    } else {
                        JsonRpcResponse::success(
                            req.id,
                            serde_json::json!({
                                "tools": [{
                                    "name": "ping",
                                    "description": "Ping",
                                    "inputSchema": { "type": "object" }
                                }]
                            }),
                        )
                    };
                    let _ = s1.send(JsonRpcMessage::Response(resp)).await;
                }
            }
        });

        let client1 = Arc::new(McpClient::connect(Arc::new(c1)).await.unwrap());
        let mut mgr = McpManager::default();
        let disabled_cfg: McpServerConfig =
            serde_json::from_str(r#"{"enabled":false}"#).unwrap();
        mgr.configs.insert("alpha".to_string(), disabled_cfg);
        mgr.clients.push(("alpha".to_string(), client1));
        mgr.summaries.push(McpConnectionSummary {
            server: "alpha".to_string(),
            tool_count: 0,
            error: None,
        });
        mgr.summaries.push(McpConnectionSummary {
            server: "beta".to_string(),
            tool_count: 0,
            error: None,
        });

        let r1 = mgr.refresh_server_tools_report().await;
        assert!(r1.changed, "initial tool discovery changes server_tools");
        let r2 = mgr.refresh_server_tools_report().await;
        assert!(
            !r2.changed,
            "second refresh with identical tools must report changed=false"
        );

        let _ = mgr.reconnect_server("alpha").await.unwrap();
        let summary_names: Vec<&str> = mgr.summaries().iter().map(|s| s.server.as_str()).collect();
        assert_eq!(
            summary_names,
            vec!["alpha", "beta"],
            "reconnect_server must preserve server ordering instead of moving to the end"
        );

        mgr.close_all().await;
        s1_task.abort();
    }

    #[tokio::test]
    async fn execute_reconnect_plan_runs_stdio_targets_concurrently() {
        let mut mgr = McpManager {
            trusted: true,
            ..Default::default()
        };
        let (cmd, args) = if cfg!(windows) {
            (
                "cmd.exe".to_string(),
                vec!["/d".to_string(), "/c".to_string(), "exit 1".to_string()],
            )
        } else {
            (
                "sh".to_string(),
                vec!["-c".to_string(), "exit 1".to_string()],
            )
        };
        mgr.configs.insert(
            "s1".to_string(),
            McpServerConfig {
                command: Some(cmd.clone()),
                args: Some(args.clone()),
                timeout_ms: Some(1000),
                ..Default::default()
            },
        );
        mgr.configs.insert(
            "s2".to_string(),
            McpServerConfig {
                command: Some(cmd),
                args: Some(args),
                timeout_ms: Some(1000),
                ..Default::default()
            },
        );

        let plan = mgr.prepare_reconnect_plan(None).unwrap();
        let outcomes = tokio::time::timeout(
            std::time::Duration::from_secs(3),
            McpManager::execute_reconnect_plan(plan),
        )
        .await
        .expect("execute_reconnect_plan must finish cleanly");
        assert_eq!(outcomes.len(), 2);
    }

    #[tokio::test]
    async fn mcp_manager_stdio_reconnect_plan_and_fail_closed_failure_evicts_stale_client() {
        use mehh_mcp::jsonrpc::{JsonRpcMessage, JsonRpcResponse};
        use mehh_mcp::transport::{InMemoryTransport, McpTransport};

        let _env_lock = crate::ENV_MUTEX.lock().await;
        let dir = crate::TempTestDir::new("mcp_sb_reconnect");
        let _home = crate::HomeGuard::enter(dir.path(), &_env_lock);

        let ws = dir.path().join("ws");
        let rel_sub = ws.join("sub");
        std::fs::create_dir_all(&rel_sub).unwrap();
        std::fs::create_dir_all(ws.join(".mehh")).unwrap();

        let (client_tr, server_tr) = InMemoryTransport::pair();
        let srv_task = tokio::spawn(async move {
            while let Some(Ok(msg)) = server_tr.recv().await {
                if let JsonRpcMessage::Request(req) = msg {
                    let resp = JsonRpcResponse::success(
                        req.id,
                        serde_json::json!({
                            "protocolVersion": "2025-06-18",
                            "capabilities": {},
                            "serverInfo": { "name": "local_stdio", "version": "1.0" }
                        }),
                    );
                    let _ = server_tr.send(JsonRpcMessage::Response(resp)).await;
                }
            }
        });
        let mock_client = Arc::new(McpClient::connect(Arc::new(client_tr)).await.unwrap());
        let mut used_names = HashSet::new();
        let dummy_tools = create_mcp_agent_tools_with_shared_names_and_timeout(
            "local_stdio",
            vec![McpToolInfo {
                name: "t1".to_string(),
                description: None,
                input_schema: serde_json::json!({"type": "object"}),
                annotations: None,
            }],
            &mock_client,
            &mut used_names,
            None,
        );

        let mut mgr = McpManager {
            cwd: ws.clone(),
            trusted: true,
            ..Default::default()
        };
        mgr.configs.insert(
            "local_stdio".to_string(),
            McpServerConfig {
                command: Some("cmd".to_string()),
                args: Some(vec!["/c".to_string(), "echo".to_string(), "hi".to_string()]),
                cwd: Some(PathBuf::from("sub")),
                ..Default::default()
            },
        );
        mgr.clients.push(("local_stdio".to_string(), mock_client));
        mgr.server_tools
            .insert("local_stdio".to_string(), dummy_tools);
        mgr.rebuild_tools();

        assert!(mgr.has_sandbox_affected_servers());
        let sandbox_plan = mgr.prepare_sandbox_reconnect_plan();
        let target_names: Vec<&str> = sandbox_plan
            .targets
            .iter()
            .map(|t| t.server.as_str())
            .collect();
        assert_eq!(target_names, vec!["local_stdio"]);

        // Failing normal reconnect preserves existing client (drop_on_failure=false).
        let _ = mgr
            .apply_reconnect_outcomes(vec![(
                "local_stdio".to_string(),
                McpReconnectTargetResult::Failed("transient".to_string()),
            )])
            .await;
        assert_eq!(mgr.clients.len(), 1, "standard reconnect preserves old client on error");

        // Failing sandbox reconnect evicts stale higher-privilege client and tools (drop_on_failure=true).
        let summaries = mgr
            .apply_reconnect_outcomes_with_policy(
                vec![(
                    "local_stdio".to_string(),
                    McpReconnectTargetResult::Failed("sandbox tightened".to_string()),
                )],
                true,
            )
            .await;
        assert!(summaries[0].error.is_some());
        assert!(
            mgr.clients.is_empty(),
            "fail-closed sandbox reconnect must evict stale stdio client"
        );
        assert!(
            mgr.tools().iter().all(|t| !t.name().starts_with("mcp__local_stdio__")),
            "fail-closed sandbox reconnect must clear tools from evicted server"
        );
        srv_task.abort();

        // Reloading mcp.json from disk picks up new servers and resolves relative cwd against ws.
        std::fs::write(
            ws.join(".mehh").join("mcp.json"),
            r#"{"mcpServers": {"disk_srv": {"command": "echo", "cwd": "sub"}}}"#,
        )
        .unwrap();
        let has_servers = mgr.reload_configs_from_disk().await.unwrap();
        assert!(has_servers);
        assert!(mgr.configs.contains_key("disk_srv"));
        assert!(!mgr.configs.contains_key("local_stdio"));
        let actual_disk_cwd = mgr
            .configs
            .get("disk_srv")
            .and_then(|c| c.cwd.as_deref())
            .expect("disk_srv cwd must be populated");
        assert!(
            !actual_disk_cwd.to_string_lossy().starts_with(r"\\?\"),
            "resolved project mcp cwd should strip verbatim prefix"
        );
        // Windows can shorten temp paths to 8.3 names, and macOS aliases /var.
        assert_eq!(
            actual_disk_cwd.canonicalize().unwrap(),
            rel_sub.canonicalize().unwrap()
        );

        // Relative cfg.cwd on an unvalidated config (e.g. global) is anchored onto McpManager.cwd before spawn.
        if cfg!(windows) {
            let rel_cfg = McpServerConfig {
                command: Some("cmd.exe".to_string()),
                args: Some(vec!["/d".to_string(), "/c".to_string(), "exit 0".to_string()]),
                cwd: Some(PathBuf::from("sub")),
                ..Default::default()
            };
            // Spawn resolves "sub" relative to ws (which exists), not process cwd (where "sub" does not).
            let tr = McpManager::create_transport_for_server("rel_test", &rel_cfg, &ws, true, None)
                .await
                .expect("relative cfg.cwd must resolve against McpManager.cwd");
            let _ = tr.close().await;
        }
    }

    #[tokio::test]
    async fn stdio_cwd_boundary_fails_closed() {
        let dir = crate::TempTestDir::new("part3_mcp_sec");
        let outside = crate::TempTestDir::new("part3_mcp_outside");
        let sb_ws = Arc::new(std::sync::RwLock::new(mehh_sandbox::SandboxConfig {
            policy: mehh_sandbox::SandboxPolicy::WorkspaceWrite,
            network: mehh_sandbox::NetworkMode::Off,
            ..Default::default()
        }));

        // Stdio cfg.cwd escaping workspace fails closed under WorkspaceWrite / untrusted.
        let escaped_stdio = McpServerConfig {
            command: Some("echo".to_string()),
            cwd: Some(outside.path().to_path_buf()),
            ..Default::default()
        };
        assert!(
            McpManager::create_transport_for_server(
                "escaped_stdio",
                &escaped_stdio,
                dir.path(),
                true,
                Some(&sb_ws),
            )
            .await
            .is_err(),
            "stdio server cwd outside workspace under WorkspaceWrite must fail"
        );
    }

    #[tokio::test]
    async fn apply_fetched_server_tools_ignores_evicted_and_replaced_clients() {
        use mehh_mcp::jsonrpc::{JsonRpcMessage, JsonRpcResponse};
        use mehh_mcp::transport::{InMemoryTransport, McpTransport};

        let mut mgr = McpManager::default();
        let (c_tr1, s_tr1) = InMemoryTransport::pair();
        let (c_tr2, s_tr2) = InMemoryTransport::pair();
        for s_tr in [s_tr1, s_tr2] {
            tokio::spawn(async move {
                while let Some(Ok(msg)) = s_tr.recv().await {
                    if let JsonRpcMessage::Request(req) = msg {
                        let resp = JsonRpcResponse::success(
                            req.id,
                            serde_json::json!({
                                "protocolVersion": "2025-06-18",
                                "capabilities": {},
                                "serverInfo": { "name": "srv", "version": "1.0" }
                            }),
                        );
                        let _ = s_tr.send(JsonRpcMessage::Response(resp)).await;
                    }
                }
            });
        }
        let stale_client = Arc::new(McpClient::connect(Arc::new(c_tr1)).await.unwrap());
        let active_client = Arc::new(McpClient::connect(Arc::new(c_tr2)).await.unwrap());

        let tool_info = McpToolInfo {
            name: "stale_tool".to_string(),
            description: None,
            input_schema: serde_json::json!({"type": "object"}),
            annotations: None,
        };

        // 1. Server evicted (absent from self.clients): stale fetch result must not resurrect tools or log errors.
        let report_evicted = mgr.apply_fetched_server_tools(vec![
            ("evicted_srv".to_string(), Arc::clone(&stale_client), Ok(vec![tool_info.clone()])),
            ("evicted_err".to_string(), Arc::clone(&stale_client), Err(anyhow::anyhow!("late error"))),
        ]);
        assert!(!report_evicted.changed);
        assert!(report_evicted.errors.is_empty());
        assert!(mgr.tools().is_empty());

        // 2. Server replaced with a newly reconnected/sandboxed client: stale Arc must be skipped.
        mgr.clients.push(("srv".to_string(), active_client));
        let report_replaced = mgr.apply_fetched_server_tools(vec![(
            "srv".to_string(),
            stale_client,
            Ok(vec![tool_info]),
        )]);
        assert!(!report_replaced.changed);
        assert!(report_replaced.errors.is_empty());
        assert!(mgr.tools().is_empty());
    }

    #[tokio::test]
    async fn evict_clients_close_completes_before_close_all_returns() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use mehh_mcp::jsonrpc::{JsonRpcMessage, JsonRpcResponse};
        use mehh_mcp::transport::McpTransport;

        struct DelayedCloseTransport {
            inner: mehh_mcp::transport::InMemoryTransport,
            closed_done: Arc<AtomicBool>,
        }

        #[async_trait::async_trait]
        impl McpTransport for DelayedCloseTransport {
            async fn send(&self, msg: JsonRpcMessage) -> anyhow::Result<()> {
                self.inner.send(msg).await
            }
            async fn recv(&self) -> Option<anyhow::Result<JsonRpcMessage>> {
                self.inner.recv().await
            }
            async fn close(&self) -> anyhow::Result<()> {
                tokio::time::sleep(Duration::from_millis(80)).await;
                self.closed_done.store(true, Ordering::SeqCst);
                self.inner.close().await
            }
        }

        let (c_tr, s_tr) = mehh_mcp::transport::InMemoryTransport::pair();
        tokio::spawn(async move {
            while let Some(Ok(msg)) = s_tr.recv().await {
                if let JsonRpcMessage::Request(req) = msg {
                    let resp = JsonRpcResponse::success(
                        req.id,
                        serde_json::json!({
                            "protocolVersion": "2025-06-18",
                            "capabilities": {},
                            "serverInfo": { "name": "delayed", "version": "1.0" }
                        }),
                    );
                    let _ = s_tr.send(JsonRpcMessage::Response(resp)).await;
                }
            }
        });

        let closed_done = Arc::new(AtomicBool::new(false));
        let client = Arc::new(
            McpClient::connect(Arc::new(DelayedCloseTransport {
                inner: c_tr,
                closed_done: Arc::clone(&closed_done),
            }))
            .await
            .unwrap(),
        );

        let mut mgr = McpManager::default();
        mgr.clients.push(("srv".to_string(), client));
        mgr.evict_clients_for_reconnect(&["srv".to_string()]).await;
        mgr.close_all().await;
        assert!(
            closed_done.load(Ordering::SeqCst),
            "close_all must await pending background closes scheduled by evict_clients_for_reconnect"
        );
    }

    #[test]
    fn audit_effective_mcp_sandbox_config_clamps_untrusted_backend_and_full_access_allowlist() {
        let srv = McpServerConfig {
            command: Some("echo".to_string()),
            allowed_domains: Some(vec!["api.github.com".to_string()]),
            ..Default::default()
        };

        // 1. Untrusted workspace clamps backend: None -> Auto.
        let untrusted_shared = Arc::new(std::sync::RwLock::new(mehh_sandbox::SandboxConfig {
            backend: mehh_sandbox::SandboxBackendPreference::None,
            ..Default::default()
        }));
        let clamped = effective_mcp_sandbox_config(Some(&untrusted_shared), false, &srv);
        assert_eq!(clamped.policy, mehh_sandbox::SandboxPolicy::ReadOnly);
        assert_eq!(clamped.network, mehh_sandbox::NetworkMode::Off);
        assert_eq!(clamped.backend, mehh_sandbox::SandboxBackendPreference::Auto);

        // 2. DangerFullAccess + Full + per-server allowedDomains narrows policy so host check runs.
        let full_shared = Arc::new(std::sync::RwLock::new(mehh_sandbox::SandboxConfig {
            policy: mehh_sandbox::SandboxPolicy::DangerFullAccess,
            network: mehh_sandbox::NetworkMode::Full,
            ..Default::default()
        }));
        let scoped = effective_mcp_sandbox_config(Some(&full_shared), true, &srv);
        assert_eq!(scoped.policy, mehh_sandbox::SandboxPolicy::WorkspaceWrite);
        assert_eq!(scoped.network, mehh_sandbox::NetworkMode::Allowlist);
        assert!(
            mehh_sandbox::check_host_network_policy(&scoped, true, Some("evil.example"), "mcp")
                .is_err()
        );
        assert!(
            mehh_sandbox::check_host_network_policy(&scoped, true, Some("api.github.com"), "mcp")
                .is_ok()
        );
    }

    #[tokio::test]
    async fn mcp_manager_deferral_policy_resolves_sanitized_names_and_clamps_untrusted() {
        use mehh_mcp::jsonrpc::{JsonRpcMessage, JsonRpcResponse};
        use mehh_mcp::transport::{InMemoryTransport, McpTransport};

        let (c_tr, s_tr) = InMemoryTransport::pair();
        tokio::spawn(async move {
            while let Some(Ok(msg)) = s_tr.recv().await {
                if let JsonRpcMessage::Request(req) = msg {
                    let resp = JsonRpcResponse::success(
                        req.id,
                        serde_json::json!({
                            "protocolVersion": "2025-06-18",
                            "capabilities": {},
                            "serverInfo": { "name": "srv", "version": "1.0" }
                        }),
                    );
                    let _ = s_tr.send(JsonRpcMessage::Response(resp)).await;
                }
            }
        });
        let client = Arc::new(McpClient::connect(Arc::new(c_tr)).await.unwrap());

        let mut mgr = McpManager {
            trusted: true,
            ..Default::default()
        };
        mgr.configs.insert(
            "my-srv.v1".to_string(),
            McpServerConfig {
                command: Some("echo".to_string()),
                defer_loading: Some(true),
                always_load_tools: Some(vec!["get.status".to_string()]),
                ..Default::default()
            },
        );
        mgr.configs.insert(
            "eager-srv".to_string(),
            McpServerConfig {
                command: Some("echo".to_string()),
                defer_loading: Some(false),
                ..Default::default()
            },
        );
        mgr.attach_client_for_test(
            "my-srv.v1",
            Arc::clone(&client),
            vec![
                McpToolInfo {
                    name: "get.status".to_string(),
                    description: None,
                    input_schema: serde_json::json!({"type": "object"}),
                    annotations: None,
                },
                McpToolInfo {
                    name: "run-op".to_string(),
                    description: None,
                    input_schema: serde_json::json!({"type": "object"}),
                    annotations: None,
                },
            ],
        );
        mgr.attach_client_for_test(
            "eager-srv",
            client,
            vec![McpToolInfo {
                name: "ping".to_string(),
                description: None,
                input_schema: serde_json::json!({"type": "object"}),
                annotations: None,
            }],
        );

        let policy = mgr.deferral_policy();
        assert!(policy.force_defer_tools.contains("mcp__my_srv_v1__get_status"));
        assert!(policy.force_defer_tools.contains("mcp__my_srv_v1__run_op"));
        assert!(policy.always_load_tools.contains("mcp__my_srv_v1__get_status"));
        assert!(!policy.always_load_tools.contains("mcp__my_srv_v1__run_op"));
        assert!(policy.force_eager_tools.contains("mcp__eager_srv__ping"));

        // Untrusted manager clamps force_eager and always_load_tools, while retaining force_defer.
        mgr.trusted = false;
        let untrusted_policy = mgr.deferral_policy();
        assert!(untrusted_policy.force_defer_tools.contains("mcp__my_srv_v1__run_op"));
        assert!(untrusted_policy.always_load_tools.is_empty());
        assert!(untrusted_policy.force_eager_tools.is_empty());
    }
}
