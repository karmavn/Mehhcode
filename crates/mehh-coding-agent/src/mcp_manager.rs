//! MCP server connection management, tool lifecycle, and summaries.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use mehh_agent::AgentTool;
use mehh_mcp::{
    create_mcp_agent_tools_with_shared_names_and_timeout, load_mcp_configs_with_trust,
    ListMcpResourceTemplatesTool, ListMcpResourcesTool, McpAuthEntry, McpAuthStore, McpClient,
    McpRoot, McpServerConfig, McpServerRegistry, McpToolInfo, McpTransport, OAuthTokens,
    ReadMcpResourceTool, StdioTransport, StoredMcpBearerProvider, StreamableHttpTransport,
};

const MAX_OAUTH_RESPONSE_BYTES: usize = 256 * 1024;
const MAX_OAUTH_ERROR_BYTES: usize = 16 * 1024;
const OAUTH_BODY_READ_TIMEOUT: Duration = Duration::from_secs(30);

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
pub(crate) struct McpToolRefreshTarget {
    pub(crate) name: String,
    pub(crate) client: Arc<McpClient>,
    pub(crate) timeout: Duration,
}

pub(crate) type McpFetchedServerTools =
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
    pub auth_store: Arc<McpAuthStore>,
    pub trusted: bool,
    pub sandbox_config: Option<mehh_tools::SharedSandboxConfig>,
    pub sandbox_explicit_network_off: Option<Arc<std::sync::atomic::AtomicBool>>,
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

fn is_loopback_host(host: &str) -> bool {
    let unbracketed = host.trim_start_matches('[').trim_end_matches(']');
    unbracketed.eq_ignore_ascii_case("localhost")
        || unbracketed
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

fn build_oauth_authorize_url(
    authorization_endpoint: &str,
    client_id: &str,
    redirect_uri: &str,
    challenge: &str,
    state: &str,
) -> anyhow::Result<String> {
    let mut url = reqwest::Url::parse(authorization_endpoint)
        .with_context(|| format!("Invalid OAuth authorization endpoint '{authorization_endpoint}'"))?;
    let scheme = url.scheme();
    let is_loopback_http = scheme.eq_ignore_ascii_case("http")
        && url.host_str().is_some_and(is_loopback_host);
    if !scheme.eq_ignore_ascii_case("https") && !is_loopback_http {
        anyhow::bail!(
            "Refusing insecure or non-HTTP OAuth authorization endpoint '{}'",
            authorization_endpoint
        );
    }
    let existing_pairs: Vec<(String, String)> = url
        .query_pairs()
        .filter(|(k, _)| {
            !matches!(
                k.as_ref(),
                "response_type"
                    | "client_id"
                    | "redirect_uri"
                    | "code_challenge"
                    | "code_challenge_method"
                    | "state"
            )
        })
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    {
        let mut qp = url.query_pairs_mut();
        qp.clear();
        for (k, v) in existing_pairs {
            qp.append_pair(&k, &v);
        }
        qp.append_pair("response_type", "code")
            .append_pair("client_id", client_id)
            .append_pair("redirect_uri", redirect_uri)
            .append_pair("code_challenge", challenge)
            .append_pair("code_challenge_method", "S256")
            .append_pair("state", state);
    }
    Ok(url.into())
}

async fn read_bounded_oauth_json_bytes(
    mut resp: reqwest::Response,
    max_bytes: usize,
) -> anyhow::Result<Vec<u8>> {
    if let Some(len) = resp.content_length() {
        if len > max_bytes as u64 {
            anyhow::bail!(
                "OAuth token response Content-Length ({len} bytes) exceeds limit of {max_bytes} bytes"
            );
        }
    }
    let deadline = tokio::time::Instant::now() + OAUTH_BODY_READ_TIMEOUT;
    let mut buf = Vec::new();
    while let Some(chunk) = tokio::time::timeout_at(deadline, resp.chunk())
        .await
        .map_err(|_| anyhow::anyhow!("Timed out reading OAuth token response body"))??
    {
        if buf.len().saturating_add(chunk.len()) > max_bytes {
            anyhow::bail!("OAuth token response body exceeded limit of {max_bytes} bytes");
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

/// Manages MCP client connections, active MCP tools, resource meta-tools, and OAuth storage.
pub struct McpManager {
    cwd: PathBuf,
    configs: HashMap<String, McpServerConfig>,
    clients: Vec<(String, Arc<McpClient>)>,
    server_tools: HashMap<String, Vec<Arc<dyn AgentTool>>>,
    tools: Vec<Arc<dyn AgentTool>>,
    resource_tools: Vec<Arc<dyn AgentTool>>,
    summaries: Vec<McpConnectionSummary>,
    registry: McpServerRegistry,
    auth_store: Arc<McpAuthStore>,
    tools_dirty: Arc<std::sync::atomic::AtomicBool>,
    trusted: bool,
    sandbox_config: Option<mehh_tools::SharedSandboxConfig>,
    sandbox_explicit_network_off: Option<Arc<std::sync::atomic::AtomicBool>>,
    pending_closes: std::sync::Mutex<tokio::task::JoinSet<()>>,
}

impl Default for McpManager {
    fn default() -> Self {
        let registry: McpServerRegistry = Arc::new(tokio::sync::RwLock::new(Vec::new()));
        let auth_store = Arc::new(
            McpAuthStore::try_new_lazy().unwrap_or_else(|_| McpAuthStore::ephemeral()),
        );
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
            tools: Vec::new(),
            resource_tools,
            summaries: Vec::new(),
            registry,
            auth_store,
            tools_dirty: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            trusted: false,
            sandbox_config: None,
            sandbox_explicit_network_off: None,
            pending_closes: std::sync::Mutex::new(tokio::task::JoinSet::new()),
        }
    }
}

fn build_allowed_domains_sandbox_config(
    domains: &[String],
    srv_sandbox: Option<mehh_sandbox::SandboxPolicy>,
) -> mehh_sandbox::SandboxConfig {
    let normalized: Vec<String> = domains
        .iter()
        .filter_map(|d| mehh_sandbox::normalize_domain_pattern(d).ok())
        .collect();
    mehh_sandbox::SandboxConfig {
        policy: srv_sandbox.map_or(mehh_sandbox::SandboxPolicy::WorkspaceWrite, |p| {
            mehh_sandbox::SandboxPolicy::WorkspaceWrite.stricter(p)
        }),
        network: if normalized.is_empty() {
            mehh_sandbox::NetworkMode::Off
        } else {
            mehh_sandbox::NetworkMode::Allowlist
        },
        allowed_domains: normalized,
        ..Default::default()
    }
}

fn effective_mcp_http_sandbox_config_opt(
    shared: Option<&mehh_tools::SharedSandboxConfig>,
    explicit_network_off: Option<&Arc<std::sync::atomic::AtomicBool>>,
    trusted: bool,
    srv: &McpServerConfig,
) -> Option<mehh_sandbox::SandboxConfig> {
    if !trusted {
        return Some(effective_mcp_sandbox_config(shared, false, srv));
    }
    match shared {
        None => srv
            .allowed_domains
            .as_deref()
            .map(|domains| build_allowed_domains_sandbox_config(domains, srv.sandbox)),
        Some(s) => {
            let base = mehh_ai::read_recover(s).clone();
            let is_explicit_off = explicit_network_off
                .is_none_or(|f| f.load(std::sync::atomic::Ordering::Acquire));
            if base.network == mehh_sandbox::NetworkMode::Off && !is_explicit_off {
                if let Some(ref domains) = srv.allowed_domains {
                    let mut cfg = build_allowed_domains_sandbox_config(domains, srv.sandbox);
                    if base.policy != mehh_sandbox::SandboxPolicy::DangerFullAccess {
                        cfg.policy = base.policy.stricter(cfg.policy);
                    }
                    for d in &base.denied_domains {
                        if !cfg.denied_domains.iter().any(|x| x.eq_ignore_ascii_case(d)) {
                            cfg.denied_domains.push(d.clone());
                        }
                    }
                    cfg.allowed_domains.retain(|d| {
                        !cfg.denied_domains
                            .iter()
                            .any(|den| mehh_sandbox::domain_matches_pattern(d, den))
                    });
                    if cfg.network == mehh_sandbox::NetworkMode::Allowlist
                        && cfg.allowed_domains.is_empty()
                    {
                        cfg.network = mehh_sandbox::NetworkMode::Off;
                    }
                    Some(cfg)
                } else if !base.denied_domains.is_empty()
                    && base.policy != mehh_sandbox::SandboxPolicy::DangerFullAccess
                {
                    Some(mehh_sandbox::SandboxConfig {
                        policy: base.policy,
                        network: mehh_sandbox::NetworkMode::Full,
                        denied_domains: base.denied_domains,
                        ..Default::default()
                    })
                } else {
                    None
                }
            } else {
                Some(effective_mcp_sandbox_config(Some(s), true, srv))
            }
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

fn validate_url_against_sandbox_config(
    label: &str,
    raw_url: &str,
    sb: &mehh_sandbox::SandboxConfig,
) -> anyhow::Result<()> {
    let parsed = reqwest::Url::parse(raw_url)
        .with_context(|| format!("Invalid MCP URL '{raw_url}' for '{label}'"))?;
    let host = parsed
        .host_str()
        .ok_or_else(|| anyhow::anyhow!("MCP URL '{raw_url}' for '{label}' has no host"))?;
    let host_unbracketed = host.trim_start_matches('[').trim_end_matches(']');
    mehh_sandbox::check_host_network_policy(
        sb,
        true,
        Some(host_unbracketed),
        &format!("MCP URL for '{label}'"),
    )
    .map_err(|e| anyhow::anyhow!(e))
}

fn validate_mcp_http_url_against_sandbox_with_state(
    name: &str,
    url: &str,
    sandbox_config: Option<&mehh_tools::SharedSandboxConfig>,
    explicit_network_off: Option<&Arc<std::sync::atomic::AtomicBool>>,
    trusted: bool,
    cfg: &McpServerConfig,
) -> anyhow::Result<()> {
    if let Some(effective_sb) =
        effective_mcp_http_sandbox_config_opt(sandbox_config, explicit_network_off, trusted, cfg)
    {
        validate_url_against_sandbox_config(name, url, &effective_sb)?;
    }
    Ok(())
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
    auth_store: &'a Arc<McpAuthStore>,
    trusted: bool,
    sandbox_config: Option<&'a mehh_tools::SharedSandboxConfig>,
    sandbox_explicit_network_off: Option<&'a Arc<std::sync::atomic::AtomicBool>>,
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

impl McpManager {
    /// Loads MCP configs from disk (`~/.mehh/agent/mcp.json` and, only when `trusted` is true,
    /// `<cwd>/.mehh/mcp.json`) and attempts connection to each enabled server.
    /// Fails closed on malformed config JSON or credential store errors.
    pub async fn connect_from_configs_with_trust(
        cwd: &Path,
        trusted: bool,
    ) -> anyhow::Result<Self> {
        let configs = load_mcp_configs_async(cwd.to_path_buf(), trusted).await?;
        let auth_store = Arc::new(McpAuthStore::try_new_lazy()?);
        Ok(Self::connect_with_configs_and_sandbox(cwd, configs, auth_store, trusted, None).await)
    }

    /// Connects from disk configs using live session sandbox state and explicit `network=off` flag.
    pub async fn connect_from_configs_with_sandbox_state(
        cwd: &Path,
        trusted: bool,
        sandbox_config: mehh_tools::SharedSandboxConfig,
        sandbox_explicit_network_off: Option<Arc<std::sync::atomic::AtomicBool>>,
    ) -> anyhow::Result<Self> {
        let configs = load_mcp_configs_async(cwd.to_path_buf(), trusted).await?;
        let auth_store = Arc::new(McpAuthStore::try_new_lazy()?);
        Ok(Self::connect_with_configs_and_sandbox_state(
            cwd,
            configs,
            auth_store,
            trusted,
            Some(sandbox_config),
            sandbox_explicit_network_off,
        )
        .await)
    }

    /// Connects to an already-loaded map of MCP server configs using the given auth store.
    pub async fn connect_with_configs(
        cwd: &Path,
        configs: HashMap<String, McpServerConfig>,
        auth_store: Arc<McpAuthStore>,
    ) -> Self {
        Self::connect_with_configs_and_sandbox_state(cwd, configs, auth_store, true, None, None)
            .await
    }

    /// Connects to preloaded MCP configs with explicit trust and optional shared sandbox config.
    pub async fn connect_with_configs_and_sandbox(
        cwd: &Path,
        configs: HashMap<String, McpServerConfig>,
        auth_store: Arc<McpAuthStore>,
        trusted: bool,
        sandbox_config: Option<mehh_tools::SharedSandboxConfig>,
    ) -> Self {
        Self::connect_with_configs_and_sandbox_state(
            cwd,
            configs,
            auth_store,
            trusted,
            sandbox_config,
            None,
        )
        .await
    }

    /// Connects to preloaded MCP configs with explicit trust, shared sandbox config, and explicit-off state.
    pub async fn connect_with_configs_and_sandbox_state(
        cwd: &Path,
        configs: HashMap<String, McpServerConfig>,
        auth_store: Arc<McpAuthStore>,
        trusted: bool,
        sandbox_config: Option<mehh_tools::SharedSandboxConfig>,
        sandbox_explicit_network_off: Option<Arc<std::sync::atomic::AtomicBool>>,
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
            tools: Vec::new(),
            resource_tools,
            summaries: Vec::new(),
            registry,
            auth_store,
            tools_dirty: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            trusted,
            sandbox_config: sandbox_config.clone(),
            sandbox_explicit_network_off: sandbox_explicit_network_off.clone(),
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
            auth_store: &mgr.auth_store,
            trusted,
            sandbox_config: sandbox_config.as_ref(),
            sandbox_explicit_network_off: sandbox_explicit_network_off.as_ref(),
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
                    let dirty = mgr.tools_dirty.clone();
                    client.on_notification(
                        "notifications/tools/list_changed",
                        Arc::new(move |_params| {
                            dirty.store(true, std::sync::atomic::Ordering::SeqCst);
                        }),
                    );
                    let timeout = mgr
                        .configs
                        .get(&name)
                        .and_then(|c| c.effective_timeout_ms())
                        .map(Duration::from_millis);
                    let adapted = create_mcp_agent_tools_with_shared_names_and_timeout(
                        &name,
                        tool_infos,
                        &client,
                        &mut used_names,
                        timeout,
                    );
                    let tool_count = adapted.len();
                    mgr.server_tools.insert(name.clone(), adapted);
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

    async fn create_transport_for_server_with_state(
        name: &str,
        cfg: &McpServerConfig,
        cwd: &Path,
        auth_store: &Arc<McpAuthStore>,
        trusted: bool,
        sandbox_config: Option<&mehh_tools::SharedSandboxConfig>,
        explicit_network_off: Option<&Arc<std::sync::atomic::AtomicBool>>,
    ) -> anyhow::Result<Arc<dyn McpTransport>> {
        if let Some(ref cmd) = cfg.command {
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
                                    || effective_sb.policy
                                        == mehh_sandbox::SandboxPolicy::ReadOnly
                                {
                                    return Err(ws_err);
                                }
                                let allowed_in_extra = effective_sb
                                    .extra_writable_roots
                                    .iter()
                                    .find_map(|root| {
                                        mehh_mcp::config::validate_project_mcp_cwd(raw_cwd, root)
                                            .ok()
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
        } else if let Some(ref url) = cfg.url {
            let effective_sb = effective_mcp_http_sandbox_config_opt(
                sandbox_config,
                explicit_network_off,
                trusted,
                cfg,
            );
            if let Some(ref sb) = effective_sb {
                validate_url_against_sandbox_config(name, url, sb)?;
                if let Some(ref token_ep) = cfg.oauth_token_endpoint {
                    validate_url_against_sandbox_config(name, token_ep, sb)?;
                }
            }
            let needs_oauth = cfg
                .auth
                .as_deref()
                .is_some_and(|a| a.trim().eq_ignore_ascii_case("oauth"))
                || auth_store
                    .try_get(name, url)
                    .await?
                    .is_some_and(|e| e.tokens.is_some());

            let mut http_transport = StreamableHttpTransport::new(url.clone(), cfg.headers.clone());
            if let Some(sb) = effective_sb {
                http_transport = http_transport.with_sandbox_config(sb);
            }
            if let Some(ms) = cfg.effective_timeout_ms() {
                http_transport = http_transport.with_request_timeout(Duration::from_millis(ms));
            }
            if needs_oauth {
                let sb_clone = sandbox_config.cloned();
                let exp_clone = explicit_network_off.cloned();
                let cfg_clone = cfg.clone();
                let srv_name = name.to_string();
                let url_validator: mehh_mcp::oauth::OAuthUrlValidator =
                    Arc::new(move |target_url| {
                        validate_mcp_http_url_against_sandbox_with_state(
                            &srv_name,
                            target_url,
                            sb_clone.as_ref(),
                            exp_clone.as_ref(),
                            trusted,
                            &cfg_clone,
                        )
                    });
                let bearer_provider = Arc::new(
                    StoredMcpBearerProvider::new(
                        auth_store.clone(),
                        name,
                        url,
                        cfg.oauth_token_endpoint.clone(),
                    )?
                    .with_url_validator(url_validator),
                );
                http_transport = http_transport.with_auth_provider(bearer_provider);
            }
            Ok(Arc::new(http_transport))
        } else {
            anyhow::bail!("Neither command nor url specified for MCP server '{name}'")
        }
    }

    #[cfg(test)]
    async fn create_transport_for_server(
        name: &str,
        cfg: &McpServerConfig,
        cwd: &Path,
        auth_store: &Arc<McpAuthStore>,
        trusted: bool,
        sandbox_config: Option<&mehh_tools::SharedSandboxConfig>,
    ) -> anyhow::Result<Arc<dyn McpTransport>> {
        Self::create_transport_for_server_with_state(
            name,
            cfg,
            cwd,
            auth_store,
            trusted,
            sandbox_config,
            None,
        )
        .await
    }

    async fn connect_server_internal(
        name: &str,
        cfg: &McpServerConfig,
        ctx: &McpConnectContext<'_>,
    ) -> anyhow::Result<(Arc<McpClient>, Vec<McpToolInfo>)> {
        let transport = Self::create_transport_for_server_with_state(
            name,
            cfg,
            ctx.cwd,
            ctx.auth_store,
            ctx.trusted,
            ctx.sandbox_config,
            ctx.sandbox_explicit_network_off,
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
    pub(crate) fn snapshot_tool_refresh_targets(&self) -> Vec<McpToolRefreshTarget> {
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
    pub(crate) async fn fetch_server_tools_snapshot(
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
    pub(crate) fn apply_fetched_server_tools(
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
                    let adapted = create_mcp_agent_tools_with_shared_names_and_timeout(
                        &name,
                        new_tools,
                        &client,
                        &mut used,
                        timeout,
                    );
                    if !Self::adapted_tools_match(self.server_tools.get(&name), &adapted) {
                        self.server_tools.insert(name, adapted);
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

    /// Returns the shared persistent authentication store.
    pub fn auth_store(&self) -> Arc<McpAuthStore> {
        self.auth_store.clone()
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

    /// Returns true if any enabled or active MCP server (stdio or HTTP) is affected by sandbox/network rules.
    pub fn has_sandbox_affected_servers(&self) -> bool {
        self.configs.values().any(|c| c.is_enabled()) || !self.clients.is_empty()
    }

    /// Returns true if any enabled or connected HTTP MCP server is configured.
    pub fn has_http_servers(&self) -> bool {
        self.configs
            .values()
            .any(|c| c.url.is_some() && c.is_enabled())
            || self
                .clients
                .iter()
                .any(|(n, _)| self.configs.get(n).is_some_and(|c| c.url.is_some()))
    }

    /// Builds a reconnect plan targeting enabled stdio and HTTP servers (and connected clients)
    /// so tightening sandbox policy or network mode applies across all transports.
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
            auth_store: self.auth_store.clone(),
            trusted: self.trusted,
            sandbox_config: self.sandbox_config.clone(),
            sandbox_explicit_network_off: self.sandbox_explicit_network_off.clone(),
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

    #[cfg(test)]
    pub(crate) fn attach_client_for_test(
        &mut self,
        name: &str,
        client: Arc<McpClient>,
        tool_infos: Vec<mehh_mcp::McpToolInfo>,
    ) {
        let mut used = self.names_used_by_other_servers(Some(name));
        let adapted = create_mcp_agent_tools_with_shared_names_and_timeout(
            name,
            tool_infos,
            &client,
            &mut used,
            None,
        );
        let tool_count = adapted.len();
        self.server_tools.insert(name.to_string(), adapted);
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

    /// Returns true if any enabled or active stdio MCP server is managed.
    pub fn has_stdio_servers(&self) -> bool {
        self.configs
            .values()
            .any(|c| c.command.is_some() && c.is_enabled())
            || self
                .clients
                .iter()
                .any(|(n, _)| self.configs.get(n).is_some_and(|c| c.command.is_some()))
    }

    /// Builds a reconnect plan targeting enabled stdio MCP servers (whose OS sandbox/proxy is baked at spawn).
    pub fn prepare_stdio_reconnect_plan(&self) -> McpReconnectPlan {
        let targets = self
            .configured_server_names()
            .into_iter()
            .filter_map(|srv| {
                self.configs
                    .get(&srv)
                    .filter(|cfg| cfg.command.is_some() && cfg.is_enabled())
                    .cloned()
                    .map(|config| McpReconnectTarget { server: srv, config })
            })
            .collect();
        McpReconnectPlan {
            cwd: self.cwd.clone(),
            auth_store: self.auth_store.clone(),
            trusted: self.trusted,
            sandbox_config: self.sandbox_config.clone(),
            sandbox_explicit_network_off: self.sandbox_explicit_network_off.clone(),
            targets,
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
            if !fresh.contains_key(&name) {
                self.summaries.retain(|s| s.server != name);
            } else if fresh.get(&name).is_some_and(|c| !c.is_enabled()) {
                self.upsert_summary_in_order(McpConnectionSummary {
                    server: name,
                    tool_count: 0,
                    error: Some("Server is disabled".to_string()),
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
            auth_store: self.auth_store.clone(),
            trusted: self.trusted,
            sandbox_config: self.sandbox_config.clone(),
            sandbox_explicit_network_off: self.sandbox_explicit_network_off.clone(),
            targets,
        })
    }

    /// Builds a reconnect plan restricted to the explicitly named servers (deduplicated, preserving first-seen order).
    pub fn prepare_reconnect_plan_for_servers(
        &self,
        names: &[String],
    ) -> anyhow::Result<McpReconnectPlan> {
        let mut seen = std::collections::HashSet::with_capacity(names.len());
        let mut targets = Vec::new();
        for srv in names {
            if !seen.insert(srv.as_str()) {
                continue;
            }
            let cfg = self
                .configs
                .get(srv)
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("Server '{srv}' is not configured"))?;
            targets.push(McpReconnectTarget {
                server: srv.clone(),
                config: cfg,
            });
        }
        Ok(McpReconnectPlan {
            cwd: self.cwd.clone(),
            auth_store: self.auth_store.clone(),
            trusted: self.trusted,
            sandbox_config: self.sandbox_config.clone(),
            sandbox_explicit_network_off: self.sandbox_explicit_network_off.clone(),
            targets,
        })
    }

    /// Executes network/process connection work for `plan` without holding `&mut McpManager`.
    pub async fn execute_reconnect_plan(
        plan: McpReconnectPlan,
    ) -> Vec<(String, McpReconnectTargetResult)> {
        let cwd = plan.cwd;
        let auth_store = plan.auth_store;
        let trusted = plan.trusted;
        let sandbox_config = plan.sandbox_config;
        let sandbox_explicit_network_off = plan.sandbox_explicit_network_off;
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
            let auth_store = Arc::clone(&auth_store);
            let sandbox_config = sandbox_config.clone();
            let sandbox_explicit_network_off = sandbox_explicit_network_off.clone();
            let roots = Arc::clone(&roots);
            async move {
                let outcome = if target.config.enabled == Some(false) {
                    McpReconnectTargetResult::Disabled
                } else {
                    let ctx = McpConnectContext {
                        cwd: &cwd,
                        auth_store: &auth_store,
                        trusted,
                        sandbox_config: sandbox_config.as_ref(),
                        sandbox_explicit_network_off: sandbox_explicit_network_off.as_ref(),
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
                let dirty = self.tools_dirty.clone();
                client.on_notification(
                    "notifications/tools/list_changed",
                    Arc::new(move |_params| {
                        dirty.store(true, std::sync::atomic::Ordering::SeqCst);
                    }),
                );
                let mut used = self.names_used_by_other_servers(Some(name));
                let timeout = cfg.effective_timeout_ms().map(Duration::from_millis);
                let adapted = create_mcp_agent_tools_with_shared_names_and_timeout(
                    name,
                    tool_infos,
                    &client,
                    &mut used,
                    timeout,
                );
                let tool_count = adapted.len();
                self.server_tools.insert(name.to_string(), adapted);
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
                auth_store: &plan.auth_store,
                trusted: plan.trusted,
                sandbox_config: plan.sandbox_config.as_ref(),
                sandbox_explicit_network_off: plan.sandbox_explicit_network_off.as_ref(),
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

    /// Reconnects all configured servers concurrently.
    pub async fn reconnect_all(&mut self) -> Vec<McpConnectionSummary> {
        let Ok(plan) = self.prepare_reconnect_plan(None) else {
            return Vec::new();
        };
        let outcomes = Self::execute_reconnect_plan(plan).await;
        self.apply_reconnect_outcomes(outcomes).await
    }

    /// Extracts the server URL, auth store, and effective sandbox config for background OAuth login.
    pub fn prepare_server_oauth_with_sandbox(
        &self,
        name: &str,
    ) -> anyhow::Result<(String, Arc<McpAuthStore>, Option<mehh_sandbox::SandboxConfig>)> {
        let cfg = self
            .configs
            .get(name)
            .ok_or_else(|| anyhow::anyhow!("Server '{name}' is not configured"))?;
        let url = cfg
            .url
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("Server '{name}' is not an HTTP server"))?;
        validate_mcp_http_url_against_sandbox_with_state(
            name,
            url,
            self.sandbox_config.as_ref(),
            self.sandbox_explicit_network_off.as_ref(),
            self.trusted,
            cfg,
        )?;
        let sb = effective_mcp_http_sandbox_config_opt(
            self.sandbox_config.as_ref(),
            self.sandbox_explicit_network_off.as_ref(),
            self.trusted,
            cfg,
        );
        Ok((url.clone(), self.auth_store.clone(), sb))
    }

    /// Extracts the server URL and shared auth store for background OAuth login.
    pub fn prepare_server_oauth(&self, name: &str) -> anyhow::Result<(String, Arc<McpAuthStore>)> {
        let (url, store, _) = self.prepare_server_oauth_with_sandbox(name)?;
        Ok((url, store))
    }

    /// Runs OAuth 2.0 PKCE discovery, loopback callback, and token exchange against `auth_store`,
    /// enforcing optional sandbox network allowlist rules on the server and discovered endpoints.
    pub async fn complete_server_oauth_flow_with_sandbox<F>(
        name: &str,
        url: &str,
        auth_store: &McpAuthStore,
        sandbox: Option<&mehh_sandbox::SandboxConfig>,
        on_url: F,
    ) -> anyhow::Result<()>
    where
        F: FnOnce(&str),
    {
        if let Some(sb) = sandbox {
            validate_url_against_sandbox_config(name, url, sb)?;
        }
        let existing_entry = auth_store.try_get(name, url).await?;
        let oauth_validator: Option<mehh_mcp::oauth::OAuthUrlValidator> = sandbox.map(|sb| {
            let sb_owned = sb.clone();
            let name_owned = name.to_string();
            let v: mehh_mcp::oauth::OAuthUrlValidator =
                Arc::new(move |target| validate_url_against_sandbox_config(&name_owned, target, &sb_owned));
            v
        });
        let http_client = mehh_mcp::oauth::oauth_http_client_for_url(url)?;
        let meta = mehh_mcp::oauth::discover_oauth_metadata_with_validator(
            &http_client,
            url,
            oauth_validator.as_ref(),
        )
        .await?;
        if let Some(sb) = sandbox {
            if let Some(ref reg) = meta.registration_endpoint {
                validate_url_against_sandbox_config(name, reg, sb)?;
            }
            validate_url_against_sandbox_config(name, &meta.authorization_endpoint, sb)?;
            validate_url_against_sandbox_config(name, &meta.token_endpoint, sb)?;
        }

        // Bind an ephemeral loopback port for the OAuth callback
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .context("Failed to bind ephemeral loopback listener")?;
        let port = listener
            .local_addr()
            .context("Failed to get local port")?
            .port();
        // The listener stays bound: the callback helper takes ownership so no
        // other process can claim the port between URL printing and accept().

        let redirect_uri = format!("http://127.0.0.1:{port}/callback");

        let (client_id, client_secret) = if meta.registration_endpoint.is_some() {
            mehh_mcp::oauth::register_dynamic_client_for_server(
                url,
                &http_client,
                &meta,
                &redirect_uri,
                "mehh-agent",
            )
            .await?
        } else if let Some(cid) = existing_entry.as_ref().and_then(|e| e.client_id.as_ref()) {
            (
                cid.clone(),
                existing_entry.as_ref().and_then(|e| e.client_secret.clone()),
            )
        } else {
            ("dynamic_client".to_string(), None)
        };

        let (verifier, challenge) = mehh_mcp::oauth::generate_mcp_pkce();
        let state = uuid::Uuid::new_v4().to_string();

        let auth_url = build_oauth_authorize_url(
            &meta.authorization_endpoint,
            &client_id,
            &redirect_uri,
            &challenge,
            &state,
        )?;

        on_url(&auth_url);

        let auth_code =
            mehh_mcp::oauth::run_loopback_callback(listener, &state, Duration::from_secs(120))
                .await?;

        let mut form_params: HashMap<&str, &str> = HashMap::new();
        form_params.insert("grant_type", "authorization_code");
        form_params.insert("code", &auth_code);
        form_params.insert("redirect_uri", &redirect_uri);
        form_params.insert("client_id", &client_id);
        form_params.insert("code_verifier", &verifier);
        if let Some(ref secret) = client_secret {
            form_params.insert("client_secret", secret);
        }

        mehh_mcp::oauth::validate_oauth_request_url_for_server(url, &meta.token_endpoint).await?;
        let token_resp = http_client
            .post(&meta.token_endpoint)
            .header("Accept", "application/json")
            .form(&form_params)
            .send()
            .await
            .context("Failed to POST token request to authorization server")?;

        let status = token_resp.status();
        if !status.is_success() {
            let err_bytes = read_bounded_oauth_json_bytes(token_resp, MAX_OAUTH_ERROR_BYTES)
                .await
                .unwrap_or_default();
            let err_body = String::from_utf8_lossy(&err_bytes);
            let mut secrets: Vec<&str> = vec![auth_code.as_str(), verifier.as_str()];
            if let Some(ref secret) = client_secret {
                secrets.push(secret.as_str());
            }
            let safe_body: String = mehh_mcp::oauth::redact_oauth_error_body(&err_body, &secrets)
                .chars()
                .take(512)
                .collect();
            anyhow::bail!("Token endpoint returned error status ({status}): {safe_body}");
        }

        let body_bytes = read_bounded_oauth_json_bytes(token_resp, MAX_OAUTH_RESPONSE_BYTES).await?;
        let tokens: OAuthTokens = serde_json::from_slice(&body_bytes)
            .context("Failed to parse token response JSON")?;
        if tokens.access_token.trim().is_empty() {
            anyhow::bail!("OAuth token response contained an empty access_token");
        }

        // tokens_expire_at is Unix SECONDS, not milliseconds: it is compared
        // against SystemTime::as_secs() in StoredMcpBearerProvider.
        let expires_at = tokens
            .expires_in
            .map(mehh_mcp::oauth::mcp_token_expiry_seconds);

        let auth_entry = McpAuthEntry {
            server_url: url.to_string(),
            client_id: Some(client_id),
            client_secret,
            tokens: Some(tokens),
            tokens_expire_at: expires_at,
        };

        auth_store.set(name, url, auth_entry).await?;
        Ok(())
    }

    /// Runs OAuth 2.0 PKCE discovery, loopback callback, and token exchange against `auth_store`.
    pub async fn complete_server_oauth_flow<F>(
        name: &str,
        url: &str,
        auth_store: &McpAuthStore,
        on_url: F,
    ) -> anyhow::Result<()>
    where
        F: FnOnce(&str),
    {
        Self::complete_server_oauth_flow_with_sandbox(name, url, auth_store, None, on_url).await
    }

    /// Performs OAuth 2.0 PKCE authentication flow for an HTTP MCP server.
    pub async fn authenticate_server_with_prompt<F>(
        &mut self,
        name: &str,
        on_url: F,
    ) -> anyhow::Result<()>
    where
        F: FnOnce(&str),
    {
        let (url, auth_store, sandbox) = self.prepare_server_oauth_with_sandbox(name)?;
        Self::complete_server_oauth_flow_with_sandbox(
            name,
            &url,
            &auth_store,
            sandbox.as_ref(),
            on_url,
        )
        .await?;
        let summary = self.reconnect_server(name).await?;
        if let Some(err) = summary.error {
            anyhow::bail!("MCP OAuth authenticated but reconnecting '{name}' failed: {err}");
        }
        Ok(())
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
        let store =
            Arc::new(McpAuthStore::try_with_path(temp_dir.path().join("mcp-auth.json")).unwrap());
        let configs = HashMap::new();
        let mgr = McpManager::connect_with_configs(temp_dir.path(), configs, store).await;
        assert!(mgr.tools().is_empty());
        assert!(mgr.summaries().is_empty());
        assert!(mgr.configured_server_names().is_empty());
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
    async fn tools_list_changed_refreshes_catalog_and_codemode() {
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

    #[test]
    fn build_oauth_authorize_url_preserves_existing_query_and_encodes_params() {
        let url = build_oauth_authorize_url(
            "https://auth.example.com/authorize?tenant=acme",
            "client&id=1",
            "http://127.0.0.1:8080/callback",
            "chal+1",
            "st=1",
        )
        .unwrap();
        let parsed = reqwest::Url::parse(&url).unwrap();
        let pairs: HashMap<String, String> = parsed.query_pairs().into_owned().collect();
        assert_eq!(pairs.get("tenant").map(String::as_str), Some("acme"));
        assert_eq!(pairs.get("client_id").map(String::as_str), Some("client&id=1"));
        assert_eq!(pairs.get("response_type").map(String::as_str), Some("code"));
        assert_eq!(pairs.get("state").map(String::as_str), Some("st=1"));
    }

    #[tokio::test]
    async fn read_bounded_oauth_json_bytes_rejects_oversized_body() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 512];
            let _ = sock.read(&mut buf).await;
            let body = vec![b'a'; 2048];
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = sock.write_all(header.as_bytes()).await;
            let _ = sock.write_all(&body).await;
        });

        let resp = reqwest::Client::new()
            .get(format!("http://127.0.0.1:{port}/token"))
            .send()
            .await
            .unwrap();
        let err = read_bounded_oauth_json_bytes(resp, 1024).await.unwrap_err();
        assert!(err.to_string().contains("exceeds limit"));
        let _ = server.await;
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
    async fn i21_complete_oauth_flow_fails_closed_on_corrupt_store_reregisters_dcr_and_reads_error_body() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        // 1. Corrupt auth store fails closed via try_get.
        let dir = crate::TempTestDir::new("i21_oauth");
        let store_path = dir.path().join("mcp-auth.json");
        let store = McpAuthStore::try_with_path(store_path.clone()).unwrap();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let base_url = format!("http://127.0.0.1:{port}");

        // Seed store with an old client_id tied to a previous port, and verify DCR re-registers!
        store
            .set(
                "srv",
                &base_url,
                McpAuthEntry {
                    server_url: base_url.clone(),
                    client_id: Some("stale_old_port_client_id".to_string()),
                    client_secret: Some("old_secret".to_string()),
                    tokens: None,
                    tokens_expire_at: None,
                },
            )
            .await
            .unwrap();

        let seen_dcr_redirect = Arc::new(std::sync::Mutex::new(None::<String>));
        let seen_token_accept = Arc::new(std::sync::Mutex::new(None::<String>));
        let seen_token_client_id = Arc::new(std::sync::Mutex::new(None::<String>));
        let dcr_cb = seen_dcr_redirect.clone();
        let accept_cb = seen_token_accept.clone();
        let cid_cb = seen_token_client_id.clone();

        let base_url_srv = base_url.clone();
        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let dcr_cb = dcr_cb.clone();
                let accept_cb = accept_cb.clone();
                let cid_cb = cid_cb.clone();
                let base_url = base_url_srv.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]).to_string();
                    let first_line = req.lines().next().unwrap_or("");
                    let path = first_line.split_whitespace().nth(1).unwrap_or("");

                    let (status, body) = if path.contains("/.well-known/oauth-authorization-server") {
                        let meta = serde_json::json!({
                            "authorization_endpoint": format!("{base_url}/authorize"),
                            "token_endpoint": format!("{base_url}/token"),
                            "registration_endpoint": format!("{base_url}/register"),
                        });
                        ("200 OK", meta.to_string())
                    } else if path == "/register" {
                        let (_, body_part) = req.split_once("\r\n\r\n").unwrap_or(("", ""));
                        if let Ok(v) = serde_json::from_str::<serde_json::Value>(body_part) {
                            *dcr_cb.lock().unwrap() = v
                                .get("redirect_uris")
                                .and_then(|u| u.get(0))
                                .and_then(|s| s.as_str())
                                .map(str::to_string);
                        }
                        (
                            "200 OK",
                            serde_json::json!({
                                "client_id": "fresh_dcr_client_id",
                                "client_secret": "fresh_dcr_secret"
                            })
                            .to_string(),
                        )
                    } else if path == "/token" {
                        for line in req.lines() {
                            if let Some((k, v)) = line.split_once(':') {
                                if k.eq_ignore_ascii_case("accept") {
                                    *accept_cb.lock().unwrap() = Some(v.trim().to_string());
                                }
                            }
                        }
                        let (_, body_part) = req.split_once("\r\n\r\n").unwrap_or(("", ""));
                        for pair in body_part.split('&') {
                            if let Some((k, v)) = pair.split_once('=') {
                                if k == "client_id" {
                                    *cid_cb.lock().unwrap() = Some(v.to_string());
                                }
                            }
                        }
                        (
                            "400 Bad Request",
                            r#"{"error":"invalid_grant","error_description":"code expired","client_secret":"fresh_dcr_secret"}"#.to_string(),
                        )
                    } else {
                        ("404 Not Found", "{}".to_string())
                    };

                    let resp = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let flow_res = McpManager::complete_server_oauth_flow(
            "srv",
            &format!("http://127.0.0.1:{port}"),
            &store,
            |auth_url| {
                let parsed = reqwest::Url::parse(auth_url).unwrap();
                let pairs: HashMap<String, String> = parsed.query_pairs().into_owned().collect();
                let redir = pairs.get("redirect_uri").unwrap().clone();
                let state = pairs.get("state").unwrap().clone();
                tokio::spawn(async move {
                    let cb_url = format!("{redir}?code=test_code&state={state}");
                    let _ = reqwest::get(cb_url).await;
                });
            },
        )
        .await;

        let err = flow_res.expect_err("400 from token endpoint must fail");
        let err_msg = format!("{err:#}");
        assert!(
            err_msg.contains("invalid_grant") && err_msg.contains("code expired"),
            "token endpoint error body must be surfaced, got: {err_msg}"
        );
        assert!(
            !err_msg.contains("fresh_dcr_secret"),
            "client_secret must be redacted from error, got: {err_msg}"
        );
        assert_eq!(
            seen_token_client_id.lock().unwrap().as_deref(),
            Some("fresh_dcr_client_id"),
            "must register fresh DCR client_id for new ephemeral redirect_uri"
        );
        assert!(
            seen_dcr_redirect.lock().unwrap().is_some(),
            "DCR endpoint must be called with redirect_uri"
        );
        assert_eq!(
            seen_token_accept.lock().unwrap().as_deref(),
            Some("application/json"),
            "token POST must send Accept: application/json"
        );

        // Corrupt the store on disk -> try_get must fail closed after metadata/bind.
        std::fs::write(&store_path, b"{not valid json").unwrap();
        let corrupt_err = McpManager::complete_server_oauth_flow(
            "srv",
            &format!("http://127.0.0.1:{port}"),
            &store,
            |_| {},
        )
        .await
        .expect_err("corrupt auth store must fail closed via try_get");
        assert!(
            format!("{corrupt_err:#}").contains("mcp-auth.json"),
            "expected auth store parse failure, got: {corrupt_err:#}"
        );

        srv.abort();
    }

    #[tokio::test]
    async fn c9_mcp_manager_wires_effective_timeout_ms_into_http_and_tool_calls() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req_str = String::from_utf8_lossy(&buf[..n]).to_string();
                    let (_, body) = req_str.split_once("\r\n\r\n").unwrap_or(("", ""));
                    let parsed: serde_json::Value =
                        serde_json::from_str(body.trim()).unwrap_or_default();
                    let method = parsed.get("method").and_then(|m| m.as_str()).unwrap_or("");
                    let id = parsed.get("id").cloned();

                    let resp_body = match method {
                        "initialize" => serde_json::json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "protocolVersion": "2025-06-18",
                                "capabilities": { "tools": {} },
                                "serverInfo": { "name": "http-srv", "version": "1.0" }
                            }
                        })
                        .to_string(),
                        "notifications/initialized" => {
                            let _ = sock
                                .write_all(b"HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                                .await;
                            return;
                        }
                        "tools/list" => serde_json::json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "tools": [{
                                    "name": "slow_tool",
                                    "inputSchema": { "type": "object" }
                                }]
                            }
                        })
                        .to_string(),
                        "tools/call" => {
                            // Delay longer than configured 120ms timeout.
                            tokio::time::sleep(Duration::from_secs(2)).await;
                            return;
                        }
                        _ => String::new(),
                    };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                        resp_body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let dir = crate::TempTestDir::new("c9_mgr");
        let store = Arc::new(
            McpAuthStore::try_with_path(dir.path().join("mcp-auth.json")).unwrap(),
        );
        let mut configs = HashMap::new();
        configs.insert(
            "http_srv".to_string(),
            McpServerConfig {
                url: Some(format!("http://127.0.0.1:{port}/mcp")),
                timeout_ms: Some(120),
                ..Default::default()
            },
        );
        let mgr = McpManager::connect_with_configs(dir.path(), configs, store).await;
        assert_eq!(mgr.summaries()[0].error, None);

        let tool = mgr
            .tools()
            .iter()
            .find(|t| t.name() == "mcp__http_srv__slow_tool")
            .expect("tool must be registered");
        let start = std::time::Instant::now();
        let err = tool
            .execute(
                "c1",
                serde_json::Map::new(),
                tokio_util::sync::CancellationToken::new(),
                None,
            )
            .await
            .unwrap_err();
        assert!(start.elapsed() < Duration::from_secs(2));
        assert!(
            err.contains("Timed out") || err.contains("timed out"),
            "expected configured 120ms timeout error, got: {err}"
        );

        mgr.close_all().await;
        srv.abort();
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
    async fn wave4a_mcp_oauth_case_insensitive_try_get_and_concurrent_reconnect() {
        let dir = crate::TempTestDir::new("wave4a_mcp_oauth_conc");
        let auth_path = dir.path().join("mcp-auth.json");
        std::fs::write(&auth_path, "{}").unwrap();
        let store = Arc::new(McpAuthStore::try_with_path(auth_path.clone()).unwrap());
        std::fs::write(&auth_path, "{corrupt json").unwrap();

        let mut cfg = McpServerConfig {
            url: Some("https://mcp.example.com/sse".to_string()),
            auth: None,
            ..Default::default()
        };

        let err = match McpManager::create_transport_for_server(
            "srv",
            &cfg,
            dir.path(),
            &store,
            true,
            None,
        )
        .await
        {
            Ok(_) => panic!("corrupt mcp-auth.json must fail closed via try_get"),
            Err(e) => e,
        };
        let _ = err;

        // Case-insensitive " OAuth " attaches OAuth without failing on clean ephemeral store
        cfg.auth = Some(" OAuth ".to_string());
        assert!(McpManager::create_transport_for_server(
            "srv",
            &cfg,
            dir.path(),
            &Arc::new(McpAuthStore::ephemeral()),
            true,
            None,
        )
        .await
        .is_ok());

        // Concurrent reconnect test using two local TCP listeners that synchronize via Barrier.
        // Sequential execution would deadlock waiting for the second socket before first returns.
        let l1 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let l2 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let a1 = l1.local_addr().unwrap();
        let a2 = l2.local_addr().unwrap();
        let barrier = Arc::new(tokio::sync::Barrier::new(2));
        let b1 = barrier.clone();
        let b2 = barrier;

        let t1 = tokio::spawn(async move {
            if let Ok((sock, _)) = l1.accept().await {
                let _ = tokio::time::timeout(std::time::Duration::from_secs(2), b1.wait()).await;
                drop(sock);
            }
        });
        let t2 = tokio::spawn(async move {
            if let Ok((sock, _)) = l2.accept().await {
                let _ = tokio::time::timeout(std::time::Duration::from_secs(2), b2.wait()).await;
                drop(sock);
            }
        });

        let clean_store = Arc::new(McpAuthStore::ephemeral());
        let mut mgr = McpManager {
            trusted: true,
            ..Default::default()
        };
        let c1: McpServerConfig =
            serde_json::from_str(&format!(r#"{{"url":"http://{a1}/mcp","timeout":1000}}"#))
                .unwrap();
        let c2: McpServerConfig =
            serde_json::from_str(&format!(r#"{{"url":"http://{a2}/mcp","timeout":1000}}"#))
                .unwrap();
        mgr.configs.insert("s1".to_string(), c1);
        mgr.configs.insert("s2".to_string(), c2);
        mgr.auth_store = clean_store;

        let plan = mgr.prepare_reconnect_plan(None).unwrap();
        let outcomes = tokio::time::timeout(
            std::time::Duration::from_millis(1_500),
            McpManager::execute_reconnect_plan(plan),
        )
        .await
        .expect("execute_reconnect_plan must connect targets concurrently instead of deadlocking");
        assert_eq!(outcomes.len(), 2);
        let _ = (t1.await, t2.await);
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
        mgr.configs.insert(
            "remote_http".to_string(),
            McpServerConfig {
                url: Some("https://mcp.example.com/sse".to_string()),
                ..Default::default()
            },
        );
        mgr.clients.push(("local_stdio".to_string(), mock_client));
        mgr.server_tools
            .insert("local_stdio".to_string(), dummy_tools);
        mgr.rebuild_tools();

        assert!(mgr.has_stdio_servers());
        let stdio_plan = mgr.prepare_stdio_reconnect_plan();
        let target_names: Vec<&str> = stdio_plan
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
        assert!(!mgr.configs.contains_key("remote_http"));
        let actual_disk_cwd = mgr
            .configs
            .get("disk_srv")
            .and_then(|c| c.cwd.as_deref())
            .expect("disk_srv cwd must be populated");
        assert!(
            !actual_disk_cwd.to_string_lossy().starts_with(r"\\?\"),
            "resolved project mcp cwd should strip verbatim prefix"
        );
        assert_eq!(
            mehh_tools::core::context::normalize_path_for_comparison(actual_disk_cwd),
            mehh_tools::core::context::normalize_path_for_comparison(&rel_sub)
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
            let tr = McpManager::create_transport_for_server(
                "rel_test",
                &rel_cfg,
                &ws,
                &Arc::new(McpAuthStore::ephemeral()),
                true,
                None,
            )
            .await
            .expect("relative cfg.cwd must resolve against McpManager.cwd");
            let _ = tr.close().await;
        }
    }

    #[tokio::test]
    async fn unit3_review_fixes_mcp_manager_http_sandbox_normalization_and_eviction() {
        let srv_cfg = McpServerConfig {
            url: Some("https://mcp.example.com/mcp".to_string()),
            allowed_domains: Some(Vec::new()),
            ..Default::default()
        };
        let sb_shared = Arc::new(std::sync::RwLock::new(mehh_sandbox::SandboxConfig {
            policy: mehh_sandbox::SandboxPolicy::WorkspaceWrite,
            network: mehh_sandbox::NetworkMode::Allowlist,
            allowed_domains: vec!["mcp.example.com".to_string()],
            ..Default::default()
        }));
        let eff = effective_mcp_sandbox_config(Some(&sb_shared), true, &srv_cfg);
        assert_eq!(
            eff.network,
            mehh_sandbox::NetworkMode::Off,
            "empty effective allowed_domains must clamp network to Off"
        );

        // HTTP MCP transport blocked when domain not in allowlist.
        let blocked_http_cfg = McpServerConfig {
            url: Some("https://evil.example/mcp".to_string()),
            ..Default::default()
        };
        let dir = crate::TempTestDir::new("u3_mcp_http_sb");
        let auth = Arc::new(McpAuthStore::ephemeral());
        let blocked_untrusted = McpManager::create_transport_for_server(
            "allowed_url_untrusted",
            &McpServerConfig {
                url: Some("https://mcp.example.com/mcp".to_string()),
                ..Default::default()
            },
            dir.path(),
            &auth,
            false,
            Some(&sb_shared),
        )
        .await;
        assert!(
            blocked_untrusted.is_err(),
            "untrusted workspace with attached sandbox_config must block HTTP MCP"
        );

        let res = McpManager::create_transport_for_server(
            "evil_http",
            &blocked_http_cfg,
            dir.path(),
            &auth,
            true,
            Some(&sb_shared),
        )
        .await;
        assert!(res.is_err(), "HTTP MCP outside sandbox allowlist must fail closed");

        // Untrusted + None sandbox_config + no allowedDomains must still fail closed.
        let untrusted_none = McpManager::create_transport_for_server(
            "untrusted_none",
            &McpServerConfig {
                url: Some("https://mcp.example.com/mcp".to_string()),
                ..Default::default()
            },
            dir.path(),
            &auth,
            false,
            None,
        )
        .await;
        assert!(
            untrusted_none.is_err(),
            "untrusted workspace without sandbox_config must fail closed on HTTP MCP"
        );

        // Trusted + None sandbox_config + per-server allowedDomains validates against server domains.
        let srv_dom_cfg = McpServerConfig {
            url: Some("https://mcp.example.com/mcp".to_string()),
            allowed_domains: Some(vec!["mcp.example.com".to_string()]),
            ..Default::default()
        };
        assert!(
            McpManager::create_transport_for_server("trusted_srv_dom", &srv_dom_cfg, dir.path(), &auth, true, None)
                .await
                .is_ok(),
            "trusted + None + matching allowedDomains must allow HTTP MCP"
        );
        let srv_dom_mismatch = McpServerConfig {
            url: Some("https://evil.example/mcp".to_string()),
            allowed_domains: Some(vec!["mcp.example.com".to_string()]),
            ..Default::default()
        };
        assert!(
            McpManager::create_transport_for_server("trusted_srv_mismatch", &srv_dom_mismatch, dir.path(), &auth, true, None)
                .await
                .is_err(),
            "trusted + None + mismatched allowedDomains must block HTTP MCP"
        );

        // Trusted default WorkspaceWrite + implicit NetworkMode::Off allows HTTP MCP, while explicit Off blocks it.
        let default_sb = Arc::new(std::sync::RwLock::new(mehh_sandbox::SandboxConfig::default()));
        let implicit_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let explicit_flag = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let basic_http = McpServerConfig {
            url: Some("https://mcp.example.com/mcp".to_string()),
            ..Default::default()
        };
        assert!(
            McpManager::create_transport_for_server_with_state(
                "trusted_implicit_off",
                &basic_http,
                dir.path(),
                &auth,
                true,
                Some(&default_sb),
                Some(&implicit_flag),
            )
            .await
            .is_ok(),
            "default trusted session with implicit NetworkMode::Off must allow HTTP MCP"
        );
        assert!(
            McpManager::create_transport_for_server_with_state(
                "trusted_explicit_off",
                &basic_http,
                dir.path(),
                &auth,
                true,
                Some(&default_sb),
                Some(&explicit_flag),
            )
            .await
            .is_err(),
            "explicit NetworkMode::Off must block HTTP MCP"
        );

        // Disallowed oauth_token_endpoint is rejected when sandbox allowlist is active.
        let bad_oauth_ep = McpServerConfig {
            url: Some("https://mcp.example.com/mcp".to_string()),
            oauth_token_endpoint: Some("https://evil.example/oauth/token".to_string()),
            auth: Some("oauth".to_string()),
            ..Default::default()
        };
        assert!(
            McpManager::create_transport_for_server(
                "bad_oauth_ep",
                &bad_oauth_ep,
                dir.path(),
                &auth,
                true,
                Some(&sb_shared),
            )
            .await
            .is_err(),
            "un-allowlisted oauthTokenEndpoint must fail closed"
        );

        // has_sandbox_affected_servers includes configured HTTP MCP server too.
        let mut configs = HashMap::new();
        configs.insert("http_srv".to_string(), blocked_http_cfg);
        let mgr = McpManager::connect_with_configs_and_sandbox(
            dir.path(),
            configs,
            Arc::clone(&auth),
            true,
            Some(sb_shared),
        )
        .await;
        assert!(
            mgr.has_sandbox_affected_servers(),
            "HTTP MCP server must be covered by sandbox reconnect checks"
        );
        let plan = mgr.prepare_sandbox_reconnect_plan();
        assert_eq!(plan.targets.len(), 1);
        assert_eq!(plan.targets[0].server, "http_srv");

        // DangerFullAccess + implicit NetworkMode::Off still honors per-server sandbox/allowedDomains.
        let full_access_implicit_off = Arc::new(std::sync::RwLock::new(mehh_sandbox::SandboxConfig {
            policy: mehh_sandbox::SandboxPolicy::DangerFullAccess,
            network: mehh_sandbox::NetworkMode::Off,
            ..Default::default()
        }));
        let ro_with_domains = McpServerConfig {
            url: Some("https://api.github.com/mcp".to_string()),
            sandbox: Some(mehh_sandbox::SandboxPolicy::ReadOnly),
            allowed_domains: Some(vec!["api.github.com".to_string()]),
            ..Default::default()
        };
        assert!(
            McpManager::create_transport_for_server_with_state(
                "full_ro_allowed",
                &ro_with_domains,
                dir.path(),
                &auth,
                true,
                Some(&full_access_implicit_off),
                Some(&implicit_flag),
            )
            .await
            .is_ok(),
            "DangerFullAccess + implicit Off with per-server ReadOnly + allowedDomains must permit matching host"
        );
        let full_domain_mismatch = McpServerConfig {
            url: Some("https://evil.example/mcp".to_string()),
            allowed_domains: Some(vec!["api.github.com".to_string()]),
            ..Default::default()
        };
        assert!(
            McpManager::create_transport_for_server_with_state(
                "full_dom_mismatch",
                &full_domain_mismatch,
                dir.path(),
                &auth,
                true,
                Some(&full_access_implicit_off),
                Some(&implicit_flag),
            )
            .await
            .is_err(),
            "DangerFullAccess + implicit Off must enforce per-server allowedDomains"
        );
    }

    #[tokio::test]
    async fn part3_mcp_denied_domains_oauth_scheme_and_stdio_cwd_boundary() {
        let dir = crate::TempTestDir::new("part3_mcp_sec");
        let outside = crate::TempTestDir::new("part3_mcp_outside");

        // 1. denied_domains blocks host in Full mode and overrides wildcard in Allowlist mode.
        let sb_full_deny = Arc::new(std::sync::RwLock::new(mehh_sandbox::SandboxConfig {
            policy: mehh_sandbox::SandboxPolicy::WorkspaceWrite,
            network: mehh_sandbox::NetworkMode::Full,
            denied_domains: vec!["blocked.example.com".to_string()],
            ..Default::default()
        }));
        let auth = Arc::new(McpAuthStore::ephemeral());
        let deny_cfg = McpServerConfig {
            url: Some("https://blocked.example.com/mcp".to_string()),
            ..Default::default()
        };
        assert!(
            McpManager::create_transport_for_server(
                "deny_full",
                &deny_cfg,
                dir.path(),
                &auth,
                true,
                Some(&sb_full_deny),
            )
            .await
            .is_err(),
            "denied_domains must block HTTP MCP even under NetworkMode::Full"
        );

        // 2. build_oauth_authorize_url rejects javascript:/http: non-loopback and deduplicates params.
        assert!(build_oauth_authorize_url(
            "javascript:alert(1)",
            "cid",
            "http://127.0.0.1:99/cb",
            "ch",
            "st",
        )
        .is_err());
        assert!(build_oauth_authorize_url(
            "http://evil.example/auth",
            "cid",
            "http://127.0.0.1:99/cb",
            "ch",
            "st",
        )
        .is_err());
        let dedup_url = build_oauth_authorize_url(
            "https://auth.example/oauth?state=evil&foo=bar",
            "cid",
            "http://127.0.0.1:99/cb",
            "ch",
            "real_state",
        )
        .unwrap();
        assert!(!dedup_url.contains("state=evil"), "url={dedup_url}");
        assert!(dedup_url.contains("foo=bar") && dedup_url.contains("state=real_state"));

        // 3. Stdio cfg.cwd escaping workspace fails closed under WorkspaceWrite / untrusted.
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
                &auth,
                true,
                Some(&sb_full_deny),
            )
            .await
            .is_err(),
            "stdio server cwd outside workspace under WorkspaceWrite must fail"
        );
    }

    #[test]
    fn unit4_mcp_http_enforces_denied_domains_in_default_off_and_short_circuits_danger_full_access() {
        let srv_plain = McpServerConfig {
            url: Some("https://evil.example.com/mcp".to_string()),
            ..Default::default()
        };
        let srv_scoped = McpServerConfig {
            url: Some("https://evil.example.com/mcp".to_string()),
            allowed_domains: Some(vec!["*.example.com".to_string()]),
            ..Default::default()
        };
        let sb_default_deny = Arc::new(std::sync::RwLock::new(mehh_sandbox::SandboxConfig {
            policy: mehh_sandbox::SandboxPolicy::WorkspaceWrite,
            network: mehh_sandbox::NetworkMode::Off,
            denied_domains: vec!["evil.example.com".to_string()],
            ..Default::default()
        }));
        let explicit_off = Arc::new(std::sync::atomic::AtomicBool::new(false));

        let cfg_plain = effective_mcp_http_sandbox_config_opt(
            Some(&sb_default_deny),
            Some(&explicit_off),
            true,
            &srv_plain,
        )
        .expect("denied_domains must remain enforced in default NetworkMode::Off");
        assert!(
            validate_url_against_sandbox_config("plain", "https://evil.example.com/mcp", &cfg_plain)
                .is_err()
        );
        assert!(
            validate_url_against_sandbox_config("plain", "https://good.example.com/mcp", &cfg_plain)
                .is_ok()
        );

        let cfg_scoped = effective_mcp_http_sandbox_config_opt(
            Some(&sb_default_deny),
            Some(&explicit_off),
            true,
            &srv_scoped,
        )
        .expect("scoped server config");
        assert!(
            validate_url_against_sandbox_config("scoped", "https://evil.example.com/mcp", &cfg_scoped)
                .is_err()
        );
        assert!(
            validate_url_against_sandbox_config("scoped", "https://api.example.com/mcp", &cfg_scoped)
                .is_ok()
        );

        let dfa = mehh_sandbox::SandboxConfig {
            policy: mehh_sandbox::SandboxPolicy::DangerFullAccess,
            network: mehh_sandbox::NetworkMode::Off,
            denied_domains: vec!["evil.example.com".to_string()],
            ..Default::default()
        };
        assert!(validate_url_against_sandbox_config("dfa", "https://evil.example.com/mcp", &dfa).is_ok());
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
            url: Some("https://evil.example/mcp".to_string()),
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
            validate_url_against_sandbox_config("evil", "https://evil.example/mcp", &scoped)
                .is_err()
        );
        assert!(
            validate_url_against_sandbox_config("ok", "https://api.github.com/mcp", &scoped)
                .is_ok()
        );
    }
}
