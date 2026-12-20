//! Built-in `web_fetch` AgentTool: local-first HTTP fetch + HTML-to-Markdown + automatic keyless fallback.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use mehh_agent::{AgentTool, AgentToolResult, AgentToolUpdateCallback, ToolExecutionMode};
use mehh_ai::http_safety::{
    check_url_host_policy, is_eligible_for_remote_extract, is_private_or_local_ip,
    normalize_and_validate_http_url, DnsPolicy,
};
#[cfg(test)]
use mehh_ai::http_safety::url_contains_potential_secret;
use reqwest::Url;
use serde_json::{json, Map, Value};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::html_markdown::{
    html_to_markdown, html_to_text, looks_like_binary_bytes, looks_like_empty_spa_shell,
    strip_markdown_to_text,
};
use super::mcp_rpc::read_bounded_body;
use super::output::{format_fetch_content_with_options_async, FetchSpillSlot};
use super::router::ProgressFn;
use super::types::{ProviderError, WebProviderChoice};
use super::{LazyWebRuntime, WebRuntime, WebRuntimeHandle};

pub const MAX_FETCH_BYTES: usize = 5 * 1024 * 1024;
pub const MAX_REDIRECTS: usize = 10;
const DEFAULT_BROWSER_UA: &str =
    "Mozilla/5.0 AppleWebKit/537.36 (KHTML, like Gecko); compatible; MehhCode/0.1";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FetchFormat {
    Markdown,
    Text,
    Html,
}

impl FetchFormat {
    fn from_param(raw: Option<&str>) -> Result<Self, String> {
        match raw.unwrap_or("markdown").trim().to_ascii_lowercase().as_str() {
            "markdown" => Ok(Self::Markdown),
            "text" => Ok(Self::Text),
            "html" => Ok(Self::Html),
            other => Err(format!(
                "Unsupported format '{other}': expected 'markdown', 'text', or 'html'"
            )),
        }
    }

    fn accept_header(self) -> &'static str {
        match self {
            Self::Markdown => {
                "text/markdown;q=1.0, text/x-markdown;q=0.9, text/plain;q=0.8, text/html;q=0.7, */*;q=0.1"
            }
            Self::Text => "text/plain;q=1.0, text/markdown;q=0.9, text/html;q=0.8, */*;q=0.1",
            Self::Html => {
                "text/html;q=1.0, application/xhtml+xml;q=0.9, text/plain;q=0.8, text/markdown;q=0.7, */*;q=0.1"
            }
        }
    }

    fn spill_extension(self, content_type: &str) -> &'static str {
        match self {
            Self::Markdown => "md",
            Self::Html => "html",
            Self::Text => {
                if content_type.contains("json") {
                    "json"
                } else {
                    "txt"
                }
            }
        }
    }
}

enum Stage1Outcome {
    Ready {
        content_type: String,
        body: String,
    },
    EmptySpaShell {
        content_type: String,
        rendered: String,
        remote_extract_allowed: bool,
    },
    BlockedHttp {
        status: u16,
        detail: String,
        remote_extract_allowed: bool,
    },
    TerminalError(String),
}

enum Stage2Error {
    Cancelled,
    PolicyBlocked(String),
    Failed(String),
}

const WEB_FETCH_CACHE_MAX_ENTRIES: usize = 32;
const WEB_FETCH_CACHE_MAX_BYTES: usize = 16 * 1024 * 1024;
const WEB_FETCH_CACHE_MAX_ENTRY_BYTES: usize = 8 * 1024 * 1024;
const WEB_FETCH_CACHE_TTL: Duration = Duration::from_secs(3600);

#[derive(Clone)]
struct CachedFetchEntry {
    source: String,
    content_type: String,
    content: String,
    checked_urls: Vec<Url>,
    used_remote_extract: bool,
    spill: FetchSpillSlot,
    inserted_at: Instant,
    bytes: usize,
}

#[derive(Default)]
struct WebFetchCache {
    entries: std::collections::HashMap<(String, FetchFormat), CachedFetchEntry>,
    order: std::collections::VecDeque<(String, FetchFormat)>,
    total_bytes: usize,
}

impl WebFetchCache {
    fn get(&mut self, key: &(String, FetchFormat)) -> Option<CachedFetchEntry> {
        let now = Instant::now();
        if let Some(entry) = self.entries.get(key) {
            if now.duration_since(entry.inserted_at) <= WEB_FETCH_CACHE_TTL {
                return Some(entry.clone());
            }
        }
        self.remove(key);
        None
    }

    fn remove(&mut self, key: &(String, FetchFormat)) {
        if let Some(old) = self.entries.remove(key) {
            self.total_bytes = self.total_bytes.saturating_sub(old.bytes);
        }
        self.order.retain(|k| k != key);
    }

    fn insert(&mut self, key: (String, FetchFormat), entry: CachedFetchEntry) {
        if entry.bytes > WEB_FETCH_CACHE_MAX_ENTRY_BYTES {
            return;
        }
        self.remove(&key);
        while self.entries.len() >= WEB_FETCH_CACHE_MAX_ENTRIES
            || self.total_bytes + entry.bytes > WEB_FETCH_CACHE_MAX_BYTES
        {
            let Some(evict_key) = self.order.pop_front() else {
                break;
            };
            if let Some(old) = self.entries.remove(&evict_key) {
                self.total_bytes = self.total_bytes.saturating_sub(old.bytes);
            }
        }
        self.total_bytes = self.total_bytes.saturating_add(entry.bytes);
        self.order.push_back(key.clone());
        self.entries.insert(key, entry);
    }
}

/// Built-in web fetch tool using local-first HTTP fetch and keyless extract fallback.
#[derive(Clone)]
pub struct WebFetchTool {
    runtime: WebRuntimeHandle,
    sandbox_config: Option<crate::SharedSandboxConfig>,
    sandbox_explicit_network_off: Option<Arc<std::sync::atomic::AtomicBool>>,
    cache: Arc<std::sync::Mutex<WebFetchCache>>,
}

impl WebFetchTool {
    pub fn new(runtime: Result<Arc<WebRuntime>, String>) -> Self {
        Self {
            runtime: WebRuntimeHandle::Eager(runtime),
            sandbox_config: None,
            sandbox_explicit_network_off: None,
            cache: Arc::new(std::sync::Mutex::new(WebFetchCache::default())),
        }
    }

    pub fn from_runtime(runtime: Arc<WebRuntime>) -> Self {
        Self::new(Ok(runtime))
    }

    pub fn lazy(runtime: Arc<LazyWebRuntime>) -> Self {
        Self {
            runtime: WebRuntimeHandle::Lazy(runtime),
            sandbox_config: None,
            sandbox_explicit_network_off: None,
            cache: Arc::new(std::sync::Mutex::new(WebFetchCache::default())),
        }
    }

    pub fn with_sandbox_config(mut self, sandbox_config: crate::SharedSandboxConfig) -> Self {
        self.sandbox_config = Some(sandbox_config);
        self
    }

    pub fn with_sandbox_explicit_network_off(
        mut self,
        flag: Arc<std::sync::atomic::AtomicBool>,
    ) -> Self {
        self.sandbox_explicit_network_off = Some(flag);
        self
    }
}

#[async_trait]
impl AgentTool for WebFetchTool {
    fn name(&self) -> &str {
        "web_fetch"
    }

    fn label(&self) -> &str {
        "Web Fetch"
    }

    fn description(&self) -> &str {
        "Fetch and read live content from an HTTP or HTTPS URL as markdown (default), plain text, or HTML. Use this whenever the user provides a URL or you need full page content from a web_search result. This tool is read-only. Very large responses are truncated inline with the full text saved to a temporary file readable via read."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "url": {
                    "type": "string",
                    "description": "HTTP or HTTPS URL to fetch"
                },
                "format": {
                    "type": "string",
                    "enum": ["markdown", "text", "html"],
                    "description": "Output format (default: markdown)"
                },
                "timeout": {
                    "type": "integer",
                    "description": "Optional timeout in seconds (default: 30, max: 120)"
                },
                "intent": {
                    "type": "string",
                    "description": "Optional question or focus keywords; for long markdown/text pages (> 8000 chars), extracts relevant passages inline while still saving the full page to disk."
                },
                "section": {
                    "type": "string",
                    "description": "Optional heading substring to drill into a specific section (reuses 1h in-memory cache when available)."
                },
                "lines": {
                    "type": "string",
                    "description": "Optional 1-based inclusive line range ('start-end' or 'line') to slice from the page (reuses 1h in-memory cache when available)."
                }
            },
            "required": ["url"]
        })
    }

    fn execution_mode(&self) -> ToolExecutionMode {
        ToolExecutionMode::Parallel
    }

    fn is_read_only(&self) -> Option<bool> {
        Some(true)
    }

    async fn execute(
        &self,
        _tool_call_id: &str,
        params: Map<String, Value>,
        cancel: CancellationToken,
        on_update: Option<AgentToolUpdateCallback>,
    ) -> Result<AgentToolResult, String> {
        if cancel.is_cancelled() {
            return Err("Web fetch aborted".to_string());
        }
        let runtime = self.runtime.resolve()?;
        if !runtime.config.enabled {
            return Err("Web fetch is disabled in settings".to_string());
        }

        let raw_url = params
            .get("url")
            .and_then(|v| v.as_str())
            .ok_or_else(|| "Missing required 'url' parameter".to_string())?;
        let format_raw = match params.get("format") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) => Some(s.as_str()),
            Some(_) => {
                return Err(
                    "Invalid format parameter: expected 'markdown', 'text', or 'html'".to_string(),
                );
            }
        };
        let format = FetchFormat::from_param(format_raw)?;
        let timeout_secs = match params.get("timeout") {
            None | Some(Value::Null) => runtime.config.effective_timeout_seconds(),
            Some(v) => match v.as_u64() {
                Some(t) if (1..=120).contains(&t) => t,
                Some(t) => {
                    return Err(format!(
                        "Invalid timeout {t}: expected integer seconds between 1 and 120"
                    ));
                }
                None => {
                    return Err(
                        "Invalid timeout: expected integer seconds between 1 and 120".to_string(),
                    );
                }
            },
        };

        let sandbox_ctx = SandboxCheckCtx {
            sandbox_config: self.sandbox_config.as_ref(),
            explicit_network_off: self
                .sandbox_explicit_network_off
                .as_ref()
                .is_some_and(|f| f.load(std::sync::atomic::Ordering::Acquire)),
        };
        let url = normalize_and_validate_http_url(raw_url)?;
        check_local_hop_policy(runtime, &sandbox_ctx, &url, false).await?;
        let deadline = Instant::now() + Duration::from_secs(timeout_secs);
        let cache_key = (url.as_str().to_string(), format);
        let cached_opt = mehh_ai::lock_recover(&self.cache)
            .get(&cache_key)
            .filter(|entry| !entry.used_remote_extract || can_use_remote_fallback(runtime, &url, format));

        let (source, content_type, content, spill) = if let Some(entry) = cached_opt {
            for (idx, hop_url) in entry.checked_urls.iter().enumerate() {
                if idx == 0 && hop_url == &url {
                    continue;
                }
                check_local_hop_policy(runtime, &sandbox_ctx, hop_url, idx > 0).await?;
            }
            (entry.source, entry.content_type, entry.content, entry.spill)
        } else if !runtime.config.allow_private_urls {
            let reader = runtime
                .page_reader
                .as_ref()
                .ok_or_else(|| "Mehhsearch page reader unavailable".to_string())?;
            let remaining = deadline.saturating_duration_since(Instant::now());
            let fetched = super::mehhsearch_fetch::fetch_public(
                reader,
                url.as_str(),
                format,
                &cancel,
                remaining,
            )
            .await
            .map_err(|e| format!("Unable to fetch {url}: {e}"))?;
            let mut checked_urls = vec![url.clone()];
            if let Ok(final_parsed) = Url::parse(&fetched.final_url) {
                if !checked_urls
                    .iter()
                    .any(|existing| existing.as_str() == final_parsed.as_str())
                {
                    checked_urls.push(final_parsed);
                }
            }
            let content_type = fetched
                .mime
                .unwrap_or_else(|| fallback_mime_for_format(format).to_string());
            let source = "mehhsearch".to_string();
            let content = fetched.body;
            let bytes = source.len() + content_type.len() + content.len();
            let spill = FetchSpillSlot::default();
            mehh_ai::lock_recover(&self.cache).insert(
                cache_key,
                CachedFetchEntry {
                    source: source.clone(),
                    content_type: content_type.clone(),
                    content: content.clone(),
                    checked_urls,
                    used_remote_extract: false,
                    spill: spill.clone(),
                    inserted_at: Instant::now(),
                    bytes,
                },
            );
            (source, content_type, content, spill)
        } else {
            let (stage1_outcome, mut checked_urls) = run_stage1_local_with_urls(
                runtime,
                &sandbox_ctx,
                &url,
                format,
                deadline,
                &cancel,
            )
            .await;
            if checked_urls.is_empty() {
                checked_urls.push(url.clone());
            }
            let (source, content_type, content) = match stage1_outcome {
                Stage1Outcome::Ready { content_type, body } => {
                    ("local".to_string(), content_type, body)
                }
                Stage1Outcome::TerminalError(msg) => return Err(msg),
                Stage1Outcome::EmptySpaShell {
                    content_type,
                    rendered,
                    remote_extract_allowed,
                } => {
                    if remote_extract_allowed && can_use_remote_fallback(runtime, &url, format) {
                        match run_stage2_extract(
                            runtime,
                            &sandbox_ctx,
                            &url,
                            format,
                            deadline,
                            &cancel,
                            on_update.as_ref(),
                        )
                        .await
                        {
                            Ok((provider_id, extracted, stage2_final_url)) => {
                                if let Some(u) = stage2_final_url {
                                    if !checked_urls
                                        .iter()
                                        .any(|existing| existing.as_str() == u.as_str())
                                    {
                                        checked_urls.push(u);
                                    }
                                }
                                (
                                    provider_id,
                                    if format == FetchFormat::Text {
                                        "text/plain".to_string()
                                    } else {
                                        "text/markdown".to_string()
                                    },
                                    extracted,
                                )
                            }
                            Err(Stage2Error::Cancelled) => {
                                return Err("Web fetch aborted".to_string())
                            }
                            Err(Stage2Error::PolicyBlocked(err)) => return Err(err),
                            Err(Stage2Error::Failed(_)) => {
                                ("local".to_string(), content_type, rendered)
                            }
                        }
                    } else {
                        ("local".to_string(), content_type, rendered)
                    }
                }
                Stage1Outcome::BlockedHttp {
                    status,
                    detail,
                    remote_extract_allowed,
                } => {
                    if remote_extract_allowed && can_use_remote_fallback(runtime, &url, format) {
                        match run_stage2_extract(
                            runtime,
                            &sandbox_ctx,
                            &url,
                            format,
                            deadline,
                            &cancel,
                            on_update.as_ref(),
                        )
                        .await
                        {
                            Ok((provider_id, extracted, stage2_final_url)) => {
                                if let Some(u) = stage2_final_url {
                                    if !checked_urls
                                        .iter()
                                        .any(|existing| existing.as_str() == u.as_str())
                                    {
                                        checked_urls.push(u);
                                    }
                                }
                                (
                                    provider_id,
                                    if format == FetchFormat::Text {
                                        "text/plain".to_string()
                                    } else {
                                        "text/markdown".to_string()
                                    },
                                    extracted,
                                )
                            }
                            Err(Stage2Error::Cancelled) => {
                                return Err("Web fetch aborted".to_string())
                            }
                            Err(Stage2Error::PolicyBlocked(err)) => return Err(err),
                            Err(Stage2Error::Failed(fallback_err)) => {
                                return Err(format!(
                                    "Unable to fetch {url}: {detail}; remote fallback failed ({fallback_err})"
                                ));
                            }
                        }
                    } else {
                        return Err(format!(
                            "Unable to fetch {url}: local request returned HTTP {status} ({detail})"
                        ));
                    }
                }
            };
            let bytes = source.len() + content_type.len() + content.len();
            let used_remote_extract = source != "local" && source != "mehhsearch";
            let spill = FetchSpillSlot::default();
            mehh_ai::lock_recover(&self.cache).insert(
                cache_key,
                CachedFetchEntry {
                    source: source.clone(),
                    content_type: content_type.clone(),
                    content: content.clone(),
                    checked_urls,
                    used_remote_extract,
                    spill: spill.clone(),
                    inserted_at: Instant::now(),
                    bytes,
                },
            );
            (source, content_type, content, spill)
        };

        let intent = params
            .get("intent")
            .filter(|v| !v.is_null())
            .or_else(|| params.get("query").filter(|v| !v.is_null()))
            .and_then(|v| v.as_str())
            .map(str::to_string);
        let section = params
            .get("section")
            .filter(|v| !v.is_null())
            .or_else(|| params.get("heading").filter(|v| !v.is_null()))
            .and_then(|v| v.as_str())
            .map(str::to_string);
        let lines = params
            .get("lines")
            .filter(|v| !v.is_null())
            .and_then(|v| v.as_str())
            .map(str::to_string);

        let ext = format.spill_extension(&content_type).to_string();
        let raw_bytes = content.len();
        let formatted = format_fetch_content_with_options_async(
            content,
            ext,
            intent,
            section,
            lines,
            format != FetchFormat::Html,
            Some(url.as_str()),
            Some(spill),
        )
        .await?;
        let sent_bytes = formatted.text.len();
        Ok(AgentToolResult {
            content: vec![mehh_ai::ToolResultContentBlock::Text(mehh_ai::TextContent {
                text: formatted.text,
                text_signature: None,
            })],
            details: Some(json!({
                "source": source,
                "contentType": content_type,
                "truncated": formatted.truncated,
                "spilledPath": formatted.spilled_path.map(|p| p.to_string_lossy().replace('\\', "/")),
                "contextSavings": {
                    "rawBytes": raw_bytes,
                    "sentBytes": sent_bytes,
                },
            })),
            ..Default::default()
        })
    }
}

fn fallback_mime_for_format(format: FetchFormat) -> &'static str {
    match format {
        FetchFormat::Markdown | FetchFormat::Text => "text/plain",
        FetchFormat::Html => "text/html",
    }
}

fn is_hop_remote_extract_eligible(runtime: &WebRuntime, url: &Url) -> bool {
    #[cfg(test)]
    if runtime.config.allow_remote_extract_for_loopback_tests {
        return !url_contains_potential_secret(url);
    }
    let _ = runtime;
    is_eligible_for_remote_extract(url).is_ok()
}

fn can_use_remote_fallback(runtime: &WebRuntime, url: &Url, format: FetchFormat) -> bool {
    if !runtime.config.fetch_fallback
        || runtime.config.provider == WebProviderChoice::Disabled
        || format == FetchFormat::Html
    {
        return false;
    }
    is_hop_remote_extract_eligible(runtime, url)
}

#[derive(Clone, Copy, Default)]
struct SandboxCheckCtx<'a> {
    sandbox_config: Option<&'a crate::SharedSandboxConfig>,
    explicit_network_off: bool,
}

async fn check_local_hop_policy(
    runtime: &WebRuntime,
    sandbox_ctx: &SandboxCheckCtx<'_>,
    target: &Url,
    is_redirect: bool,
) -> Result<(), String> {
    check_url_host_policy(runtime.config.local_dns_policy(), target)?;
    if let Some(sb) = sandbox_ctx.sandbox_config {
        super::check_sandbox_network_for_url(sb, sandbox_ctx.explicit_network_off, Some(target))?;
    }
    if let Some(ref checker) = runtime.config.url_policy_checker {
        if is_redirect {
            checker.check_redirect_url(target.as_str()).await?;
        } else {
            checker.check_url(target.as_str()).await?;
        }
    }
    Ok(())
}

enum RedirectError {
    Terminal(Stage1Outcome),
    Transient(String),
}

#[allow(clippy::too_many_arguments)]
async fn execute_with_manual_redirects(
    runtime: &WebRuntime,
    sandbox_ctx: &SandboxCheckCtx<'_>,
    start_url: &Url,
    format: FetchFormat,
    user_agent: &str,
    deadline: Instant,
    cancel: &CancellationToken,
    initial_is_redirect: bool,
    skip_initial_policy_check: bool,
) -> Result<(Url, reqwest::Response, bool, Vec<Url>), RedirectError> {
    if !skip_initial_policy_check {
        if let Err(err) =
            check_local_hop_policy(runtime, sandbox_ctx, start_url, initial_is_redirect).await
        {
            return Err(RedirectError::Terminal(Stage1Outcome::TerminalError(err)));
        }
    }
    let mut remote_extract_allowed = is_hop_remote_extract_eligible(runtime, start_url);
    let allow_loopback_test = {
        #[cfg(test)]
        {
            runtime.config.allow_remote_extract_for_loopback_tests
        }
        #[cfg(not(test))]
        {
            false
        }
    };
    let sandbox_check = sandbox_ctx
        .sandbox_config
        .map(|sb| (sb, sandbox_ctx.explicit_network_off));

    let res = super::execute_redirect_loop(
        start_url,
        MAX_REDIRECTS,
        runtime.config.local_dns_policy(),
        sandbox_check,
        runtime.config.url_policy_checker.as_ref(),
        deadline,
        cancel,
        |_hop, url| {
            runtime
                .local_fetch_client
                .get(url.clone())
                .header(reqwest::header::USER_AGENT, user_agent)
                .header(reqwest::header::ACCEPT, format.accept_header())
                .header(reqwest::header::ACCEPT_LANGUAGE, "en-US,en;q=0.9")
        },
        |resp| {
            if let Some(addr) = resp.remote_addr() {
                if !allow_loopback_test && is_private_or_local_ip(addr.ip()) {
                    remote_extract_allowed = false;
                }
            }
        },
    )
    .await
    .map_err(|err| match err {
        super::RedirectLoopError::Cancelled => {
            RedirectError::Terminal(Stage1Outcome::TerminalError("Web fetch aborted".to_string()))
        }
        super::RedirectLoopError::Transport { url, err } => {
            RedirectError::Transient(format!("Unable to fetch {url}: {err}"))
        }
        super::RedirectLoopError::TooManyRedirects { max_redirects, .. } => {
            RedirectError::Terminal(Stage1Outcome::TerminalError(format!(
                "Too many redirects (more than {max_redirects})"
            )))
        }
        super::RedirectLoopError::MissingLocation { status, url } => {
            RedirectError::Terminal(Stage1Outcome::TerminalError(format!(
                "HTTP {status} redirect from {url} is missing a valid Location header"
            )))
        }
        super::RedirectLoopError::InvalidRedirectTarget(e) => {
            RedirectError::Terminal(Stage1Outcome::TerminalError(format!(
                "Invalid redirect URL: {e}"
            )))
        }
        super::RedirectLoopError::RejectedRedirectUrl(msg)
        | super::RedirectLoopError::HostPolicyBlocked(msg)
        | super::RedirectLoopError::UrlPolicyBlocked(msg) => {
            RedirectError::Terminal(Stage1Outcome::TerminalError(msg))
        }
    })?;

    let mut checked_urls = vec![start_url.clone()];
    for hop_url in &res.redirect_urls {
        if let Ok(parsed) = Url::parse(hop_url) {
            remote_extract_allowed &= is_hop_remote_extract_eligible(runtime, &parsed);
            if !checked_urls.contains(&parsed) {
                checked_urls.push(parsed);
            }
        }
    }
    if !checked_urls.contains(&res.final_url) {
        checked_urls.push(res.final_url.clone());
    }

    Ok((res.final_url, res.response, remote_extract_allowed, checked_urls))
}

async fn run_stage1_local_with_urls(
    runtime: &WebRuntime,
    sandbox_ctx: &SandboxCheckCtx<'_>,
    url: &Url,
    format: FetchFormat,
    deadline: Instant,
    cancel: &CancellationToken,
) -> (Stage1Outcome, Vec<Url>) {
    let mut checked_urls = vec![url.clone()];
    let outcome = run_stage1_local_inner(
        runtime,
        sandbox_ctx,
        url,
        format,
        deadline,
        cancel,
        &mut checked_urls,
    )
    .await;
    (outcome, checked_urls)
}

async fn run_stage1_local_inner(
    runtime: &WebRuntime,
    sandbox_ctx: &SandboxCheckCtx<'_>,
    url: &Url,
    format: FetchFormat,
    deadline: Instant,
    cancel: &CancellationToken,
    checked_urls: &mut Vec<Url>,
) -> Stage1Outcome {
    let (mut final_url, mut response, mut remote_extract_allowed, initial_urls) =
        match execute_with_manual_redirects(
            runtime,
            sandbox_ctx,
            url,
            format,
            DEFAULT_BROWSER_UA,
            deadline,
            cancel,
            false,
            true,
        )
        .await
        {
            Ok(ok) => ok,
            Err(RedirectError::Terminal(outcome)) => return outcome,
            Err(RedirectError::Transient(msg)) => return Stage1Outcome::TerminalError(msg),
        };
    for u in initial_urls {
        if !checked_urls.contains(&u) {
            checked_urls.push(u);
        }
    }

    let mut status = response.status().as_u16();
    let is_cf_challenge = status == 403
        && response
            .headers()
            .get("cf-mitigated")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.trim().eq_ignore_ascii_case("challenge"));

    if is_cf_challenge {
        let same_url = final_url == *url;
        match execute_with_manual_redirects(
            runtime,
            sandbox_ctx,
            &final_url,
            format,
            "mehh-code",
            deadline,
            cancel,
            !same_url,
            same_url,
        )
        .await
        {
            Ok((retry_url, retry_resp, retry_remote_allowed, retry_urls)) => {
                final_url = retry_url;
                response = retry_resp;
                remote_extract_allowed &= retry_remote_allowed;
                for u in retry_urls {
                    if !checked_urls.contains(&u) {
                        checked_urls.push(u);
                    }
                }
                status = response.status().as_u16();
            }
            Err(RedirectError::Terminal(outcome)) => return outcome,
            Err(RedirectError::Transient(detail)) => {
                return Stage1Outcome::BlockedHttp {
                    status,
                    detail,
                    remote_extract_allowed,
                };
            }
        }
    }

    if !(200..300).contains(&status) {
        let reason = response
            .status()
            .canonical_reason()
            .unwrap_or("Error")
            .to_string();
        if matches!(status, 403 | 429 | 503) {
            return Stage1Outcome::BlockedHttp {
                status,
                detail: format!("HTTP {status} {reason}"),
                remote_extract_allowed,
            };
        }
        return Stage1Outcome::TerminalError(format!(
            "HTTP {status} {reason} fetching {final_url}"
        ));
    }

    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let mime = content_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();

    if is_disallowed_image_mime(&mime) {
        return Stage1Outcome::TerminalError(format!(
            "Unsupported fetched image content type: {mime}"
        ));
    }
    if !mime.is_empty() && !is_textual_mime(&mime) {
        return Stage1Outcome::TerminalError(format!(
            "Unsupported fetched file content type: {mime}"
        ));
    }

    let bytes = match read_bounded_body(response, MAX_FETCH_BYTES, deadline, cancel).await {
        Ok(b) => b,
        Err(ProviderError::Cancelled) => {
            return Stage1Outcome::TerminalError("Web fetch aborted".to_string());
        }
        Err(err) => return Stage1Outcome::TerminalError(format!("Unable to fetch {final_url}: {err}")),
    };

    if looks_like_binary_bytes(&bytes) {
        return Stage1Outcome::TerminalError(
            "Unsupported binary response payload".to_string(),
        );
    }

    let raw_text = String::from_utf8_lossy(&bytes).into_owned();
    let is_html = mime.contains("text/html")
        || mime.contains("application/xhtml+xml")
        || (mime.is_empty() && looks_like_html_document(&raw_text));

    if !is_html || format == FetchFormat::Html {
        if format == FetchFormat::Text && matches!(mime.as_str(), "text/markdown" | "text/x-markdown") {
            let stripped = tokio::task::spawn_blocking(move || strip_markdown_to_text(&raw_text))
                .await
                .map_err(|e| format!("Markdown conversion task failed: {e}"));
            return match stripped {
                Ok(body) => Stage1Outcome::Ready {
                    content_type: "text/plain".to_string(),
                    body,
                },
                Err(msg) => Stage1Outcome::TerminalError(msg),
            };
        }
        return Stage1Outcome::Ready {
            content_type,
            body: raw_text,
        };
    }

    let base_url = final_url.clone();
    let conversion = tokio::task::spawn_blocking(move || {
        let converted = match format {
            FetchFormat::Markdown => html_to_markdown(&raw_text, Some(&base_url)),
            FetchFormat::Text => html_to_text(&raw_text),
            FetchFormat::Html => unreachable!(),
        };
        let is_empty_spa = looks_like_empty_spa_shell(&raw_text, &converted);
        (converted, is_empty_spa)
    })
    .await;

    let (converted, is_empty_spa) = match conversion {
        Ok(pair) => pair,
        Err(e) => {
            return Stage1Outcome::TerminalError(format!("HTML conversion task failed: {e}"));
        }
    };

    let effective_content_type = match format {
        FetchFormat::Text => "text/plain".to_string(),
        FetchFormat::Markdown => "text/markdown".to_string(),
        FetchFormat::Html => content_type,
    };
    if is_empty_spa {
        return Stage1Outcome::EmptySpaShell {
            content_type: effective_content_type,
            rendered: converted,
            remote_extract_allowed,
        };
    }

    Stage1Outcome::Ready {
        content_type: effective_content_type,
        body: converted,
    }
}

async fn run_stage2_extract(
    runtime: &WebRuntime,
    sandbox_ctx: &SandboxCheckCtx<'_>,
    url: &Url,
    format: FetchFormat,
    deadline: Instant,
    cancel: &CancellationToken,
    on_update: Option<&AgentToolUpdateCallback>,
) -> Result<(String, String, Option<Url>), Stage2Error> {
    if cancel.is_cancelled() {
        return Err(Stage2Error::Cancelled);
    }
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(Stage2Error::Failed(
            "Request timed out before remote fallback".to_string(),
        ));
    }
    let progress_cb: Option<Box<ProgressFn>> = on_update.cloned().map(|cb| {
        let f: Box<ProgressFn> = Box::new(move |msg: &str| {
            cb(AgentToolResult::text(msg.to_string()));
        });
        f
    });

    let extracted = runtime
        .router
        .extract_fallback(
            runtime.config.provider,
            url.as_str(),
            remaining,
            cancel,
            progress_cb.as_deref(),
        )
        .await
        .map_err(|e| match e {
            ProviderError::Cancelled => Stage2Error::Cancelled,
            other => Stage2Error::Failed(other.to_string()),
        })?;

    let stage2_final_url = if let Some(ref final_u) = extracted.page.final_url {
        let parsed_final = normalize_and_validate_http_url(final_u)
            .map_err(|e| Stage2Error::PolicyBlocked(format!("Invalid post-redirect URL from extractor: {e}")))?;
        check_url_host_policy(DnsPolicy::PublicOnly, &parsed_final)
            .map_err(Stage2Error::PolicyBlocked)?;
        if let Some(sb) = sandbox_ctx.sandbox_config {
            super::check_sandbox_network_for_url(
                sb,
                sandbox_ctx.explicit_network_off,
                Some(&parsed_final),
            )
            .map_err(Stage2Error::PolicyBlocked)?;
        }
        if parsed_final.as_str() != url.as_str() {
            if let Some(ref checker) = runtime.config.url_policy_checker {
                checker
                    .check_redirect_url(parsed_final.as_str())
                    .await
                    .map_err(Stage2Error::PolicyBlocked)?;
            }
        }
        Some(parsed_final)
    } else {
        None
    };

    let body = match format {
        FetchFormat::Text => {
            let md = extracted.page.content;
            tokio::task::spawn_blocking(move || strip_markdown_to_text(&md))
                .await
                .map_err(|e| Stage2Error::Failed(format!("Markdown stripping task failed: {e}")))?
        }
        FetchFormat::Markdown | FetchFormat::Html => extracted.page.content,
    };
    Ok((extracted.provider.as_str().to_string(), body, stage2_final_url))
}

fn is_disallowed_image_mime(mime: &str) -> bool {
    mime.starts_with("image/") && mime != "image/svg+xml" && mime != "image/vnd.fastbidsheet"
}

fn is_textual_mime(mime: &str) -> bool {
    mime.starts_with("text/")
        || matches!(
            mime,
            "application/json"
                | "application/xml"
                | "application/xhtml+xml"
                | "application/javascript"
                | "application/x-javascript"
                | "application/ecmascript"
                | "image/svg+xml"
                | "image/vnd.fastbidsheet"
        )
        || mime.ends_with("+json")
        || mime.ends_with("+xml")
}

fn looks_like_html_document(text: &str) -> bool {
    let prefix = text.trim_start();
    let end = crate::core::output::floor_char_boundary(prefix, 256);
    let lower = prefix[..end].to_ascii_lowercase();
    lower.starts_with("<!doctype html") || lower.starts_with("<html")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::web::{ProviderId, UrlPolicyChecker, WebConfig};
    use mehh_ai::ToolResultContentBlock;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    struct DenyUrlChecker(String);

    #[async_trait]
    impl UrlPolicyChecker for DenyUrlChecker {
        async fn check_url(&self, url: &str) -> Result<(), String> {
            if url.contains(&self.0) {
                Err(format!("Denied by policy: {url}"))
            } else {
                Ok(())
            }
        }
    }

    async fn spawn_one_shot_server(
        responses: Vec<Vec<u8>>,
    ) -> (std::net::SocketAddr, Arc<std::sync::Mutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let reqs = Arc::new(std::sync::Mutex::new(Vec::new()));
        let reqs_clone = reqs.clone();
        tokio::spawn(async move {
            for resp in responses {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = [0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                reqs_clone
                    .lock()
                    .unwrap()
                    .push(String::from_utf8_lossy(&buf[..n]).into_owned());
                let _ = sock.write_all(&resp).await;
            }
        });
        (addr, reqs)
    }

    fn http_resp(status: &str, headers: &str, body: &[u8]) -> Vec<u8> {
        let mut out = format!(
            "HTTP/1.1 {status}\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        )
        .into_bytes();
        out.extend_from_slice(body);
        out
    }

    #[tokio::test]
    async fn test_local_fetch_markdown_text_html() {
        let html = b"<h1>Hello</h1><p>World <strong>rust</strong></p>";
        let md_body = b"# Raw Markdown";
        let (addr, reqs) = spawn_one_shot_server(vec![
            http_resp("200 OK", "Content-Type: text/html; charset=utf-8\r\n", html),
            http_resp("200 OK", "Content-Type: text/html\r\n", html),
            http_resp("200 OK", "Content-Type: text/html\r\n", html),
            http_resp("200 OK", "Content-Type: text/markdown\r\n", md_body),
        ])
        .await;

        let cfg = WebConfig {
            allow_private_urls: true,
            fetch_fallback: false,
            ..Default::default()
        };
        let tool = WebFetchTool::from_runtime(Arc::new(WebRuntime::for_tests(cfg)));

        let mut p1 = Map::new();
        p1.insert("url".into(), json!(format!("http://{addr}/page")));
        let r1 = tool
            .execute("f1", p1, CancellationToken::new(), None)
            .await
            .unwrap();
        let t1 = match &r1.content[0] {
            ToolResultContentBlock::Text(t) => t.text.as_str(),
            _ => panic!(),
        };
        assert!(t1.contains("# Hello\n\nWorld **rust**"));

        let mut p2 = Map::new();
        p2.insert("url".into(), json!(format!("http://{addr}/page")));
        p2.insert("format".into(), json!("text"));
        let r2 = tool
            .execute("f2", p2, CancellationToken::new(), None)
            .await
            .unwrap();
        let t2 = match &r2.content[0] {
            ToolResultContentBlock::Text(t) => t.text.as_str(),
            _ => panic!(),
        };
        assert!(t2.contains("Hello") && !t2.contains("**"));

        let mut p3 = Map::new();
        p3.insert("url".into(), json!(format!("http://{addr}/page")));
        p3.insert("format".into(), json!("html"));
        let r3 = tool
            .execute("f3", p3, CancellationToken::new(), None)
            .await
            .unwrap();
        let t3 = match &r3.content[0] {
            ToolResultContentBlock::Text(t) => t.text.as_str(),
            _ => panic!(),
        };
        assert!(t3.contains("<h1>Hello</h1>"));

        let mut p4 = Map::new();
        p4.insert("url".into(), json!(format!("http://{addr}/md")));
        let r4 = tool
            .execute("f4", p4, CancellationToken::new(), None)
            .await
            .unwrap();
        let t4 = match &r4.content[0] {
            ToolResultContentBlock::Text(t) => t.text.as_str(),
            _ => panic!(),
        };
        assert_eq!(t4, "# Raw Markdown");
        assert!(reqs.lock().unwrap()[0].to_ascii_lowercase().contains("text/markdown;q=1.0"));
    }

    #[tokio::test]
    async fn test_cloudflare_challenge_retries_with_honest_ua() {
        let (addr, reqs) = spawn_one_shot_server(vec![
            http_resp("403 Forbidden", "cf-mitigated: challenge\r\n", b"challenge"),
            http_resp("200 OK", "Content-Type: text/plain\r\n", b"passed challenge"),
        ])
        .await;

        let cfg = WebConfig {
            allow_private_urls: true,
            fetch_fallback: false,
            ..Default::default()
        };
        let tool = WebFetchTool::from_runtime(Arc::new(WebRuntime::for_tests(cfg)));
        let mut params = Map::new();
        params.insert("url".into(), json!(format!("http://{addr}/cf")));
        let res = tool
            .execute("cf", params, CancellationToken::new(), None)
            .await
            .unwrap();
        let txt = match &res.content[0] {
            ToolResultContentBlock::Text(t) => t.text.as_str(),
            _ => panic!(),
        };
        assert_eq!(txt, "passed challenge");
        assert!(reqs.lock().unwrap()[1].contains("mehh-code\r\n"));
    }

    #[tokio::test]
    async fn test_redirect_limit_and_ssrf_and_policy_blocks() {
        // 1. 11 redirects exceed MAX_REDIRECTS (10)
        let mut redirs = Vec::new();
        for i in 0..11 {
            redirs.push(http_resp(
                "302 Found",
                &format!("Location: /hop{}\r\n", i + 1),
                b"",
            ));
        }
        let (addr1, _) = spawn_one_shot_server(redirs).await;
        let tool1 = WebFetchTool::from_runtime(Arc::new(WebRuntime::for_tests(WebConfig {
            allow_private_urls: true,
            ..Default::default()
        })));
        let mut p1 = Map::new();
        p1.insert("url".into(), json!(format!("http://{addr1}/start")));
        let e1 = tool1
            .execute("r1", p1, CancellationToken::new(), None)
            .await
            .unwrap_err();
        assert!(e1.contains("Too many redirects"));

        // 2. PublicOnly blocks localhost/private upfront and blocks redirect to metadata IP
        //    without invoking Stage 2 remote fallback.
        let (addr2, _) = spawn_one_shot_server(vec![
            http_resp(
                "302 Found",
                "Location: http://169.254.169.254/latest/meta-data\r\n",
                b"",
            ),
            http_resp(
                "302 Found",
                "Location: //169.254.169.254/latest/meta-data\r\n",
                b"",
            ),
        ])
        .await;
        let (spy_addr, spy_reqs) = spawn_one_shot_server(vec![]).await;
        let mut meta_cfg = WebConfig {
            allow_private_urls: true,
            fetch_fallback: true,
            provider: WebProviderChoice::Fixed(ProviderId::Keenable),
            allow_remote_extract_for_loopback_tests: true,
            ..Default::default()
        };
        meta_cfg.endpoints.keenable_base = format!("http://{spy_addr}");
        let tool_meta = WebFetchTool::from_runtime(Arc::new(WebRuntime::for_tests(meta_cfg)));
        let mut p2 = Map::new();
        p2.insert("url".into(), json!(format!("http://{addr2}/start")));
        let e2 = tool_meta
            .execute("r2", p2, CancellationToken::new(), None)
            .await
            .unwrap_err();
        assert!(e2.contains("Blocked private or restricted IP"));

        let mut p2b = Map::new();
        p2b.insert("url".into(), json!(format!("http://{addr2}/proto-rel")));
        let e2b = tool_meta
            .execute("r2b", p2b, CancellationToken::new(), None)
            .await
            .unwrap_err();
        assert!(e2b.contains("Blocked private or restricted IP"));
        assert!(spy_reqs.lock().unwrap().is_empty());

        // PublicOnly also rejects protocol-relative redirect resolved to 127.0.0.1.
        let public_rt = WebRuntime::for_tests(WebConfig {
            allow_private_urls: false,
            ..Default::default()
        });
        let joined_loopback = Url::parse("https://example.com/start")
            .unwrap()
            .join("//127.0.0.1:9/admin")
            .unwrap();
        assert!(
            check_local_hop_policy(
                &public_rt,
                &SandboxCheckCtx::default(),
                &joined_loopback,
                true
            )
            .await
            .is_err()
        );

        // 3. Policy checker blocks redirect hop without invoking Stage 2
        let (addr3, _) = spawn_one_shot_server(vec![http_resp(
            "302 Found",
            "Location: /blocked-secret-admin\r\n",
            b"",
        )])
        .await;
        let mut pol_cfg = WebConfig {
            allow_private_urls: true,
            fetch_fallback: true,
            provider: WebProviderChoice::Fixed(ProviderId::Keenable),
            allow_remote_extract_for_loopback_tests: true,
            ..Default::default()
        }
        .with_url_policy_checker(Arc::new(DenyUrlChecker("blocked-secret-admin".into())));
        pol_cfg.endpoints.keenable_base = format!("http://{spy_addr}");
        let tool_pol = WebFetchTool::from_runtime(Arc::new(WebRuntime::for_tests(pol_cfg)));
        let mut p3 = Map::new();
        p3.insert("url".into(), json!(format!("http://{addr3}/start")));
        let e3 = tool_pol
            .execute("r3", p3, CancellationToken::new(), None)
            .await
            .unwrap_err();
        assert!(e3.contains("Denied by policy"));
        assert!(spy_reqs.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn test_stage2_fallback_on_403_and_spa_shell() {
        let (local_addr, _) = spawn_one_shot_server(vec![
            http_resp("403 Forbidden", "Content-Type: text/html\r\n", b"WAF blocked"),
            http_resp(
                "200 OK",
                "Content-Type: text/html\r\n",
                b"<html><body><div id=\"root\"></div><script src=\"/app.js\"></script></body></html>",
            ),
            http_resp("404 Not Found", "Content-Type: text/plain\r\n", b"missing"),
            http_resp("403 Forbidden", "Content-Type: text/html\r\n", b"WAF"),
            http_resp("403 Forbidden", "Content-Type: text/html\r\n", b"WAF"),
            http_resp("403 Forbidden", "Content-Type: text/html\r\n", b"WAF"),
        ])
        .await;

        let (ext_addr, ext_reqs) = spawn_one_shot_server(vec![
            http_resp(
                "200 OK",
                "Content-Type: application/json\r\n",
                json!({ "url": "https://docs.rs/final", "title": "Docs", "content": "# Extracted" })
                    .to_string()
                    .as_bytes(),
            ),
            http_resp(
                "200 OK",
                "Content-Type: application/json\r\n",
                json!({ "url": "https://docs.rs/spa", "title": "SPA", "content": "# SPA Content" })
                    .to_string()
                    .as_bytes(),
            ),
            http_resp(
                "200 OK",
                "Content-Type: application/json\r\n",
                json!({ "url": "http://127.0.0.1:9/ssrf", "title": "Bad", "content": "leak" })
                    .to_string()
                    .as_bytes(),
            ),
        ])
        .await;

        let mut cfg = WebConfig {
            allow_private_urls: true,
            fetch_fallback: true,
            provider: WebProviderChoice::Fixed(ProviderId::Keenable),
            allow_remote_extract_for_loopback_tests: true,
            ..Default::default()
        };
        cfg.endpoints.keenable_base = format!("http://{ext_addr}");
        let tool = WebFetchTool::from_runtime(Arc::new(WebRuntime::for_tests(cfg)));

        // 1. 403 triggers fallback
        let mut p1 = Map::new();
        p1.insert("url".into(), json!(format!("http://{local_addr}/403")));
        let r1 = tool
            .execute("s1", p1, CancellationToken::new(), None)
            .await
            .unwrap();
        assert_eq!(r1.details.as_ref().unwrap()["source"], "keenable");

        // 2. Empty SPA HTML triggers fallback
        let mut p2 = Map::new();
        p2.insert("url".into(), json!(format!("http://{local_addr}/spa")));
        let r2 = tool
            .execute("s2", p2, CancellationToken::new(), None)
            .await
            .unwrap();
        assert_eq!(r2.details.as_ref().unwrap()["source"], "keenable");

        // 3. 404 does NOT trigger fallback
        let mut p3 = Map::new();
        p3.insert("url".into(), json!(format!("http://{local_addr}/404")));
        assert!(tool
            .execute("s3", p3, CancellationToken::new(), None)
            .await
            .is_err());

        // 4. format == "html" does NOT trigger fallback
        let mut p4 = Map::new();
        p4.insert("url".into(), json!(format!("http://{local_addr}/html403")));
        p4.insert("format".into(), json!("html"));
        assert!(tool
            .execute("s4", p4, CancellationToken::new(), None)
            .await
            .is_err());

        // 5. Secret-bearing URL does NOT trigger fallback
        let mut p5 = Map::new();
        p5.insert(
            "url".into(),
            json!(format!("http://{local_addr}/secret?token=secret123")),
        );
        assert!(tool
            .execute("s5", p5, CancellationToken::new(), None)
            .await
            .is_err());

        // 6. Stage 2 final_url pointing to 127.0.0.1 is rejected by PublicOnly policy
        let mut p6 = Map::new();
        p6.insert("url".into(), json!(format!("http://{local_addr}/ssrf-final")));
        assert!(tool
            .execute("s6", p6, CancellationToken::new(), None)
            .await
            .is_err());

        assert_eq!(ext_reqs.lock().unwrap().len(), 3);
    }

    #[tokio::test]
    async fn test_mime_gate_and_5mib_cap() {
        let oversized = vec![b'a'; MAX_FETCH_BYTES + 1024];
        let (addr, _) = spawn_one_shot_server(vec![
            http_resp("200 OK", "Content-Type: image/png\r\n", b"png"),
            http_resp("200 OK", "Content-Type: application/pdf\r\n", b"%PDF-1.4"),
            http_resp("200 OK", "", b"%PDF-1.7 binary"),
            http_resp("200 OK", "Content-Type: text/plain\r\n", &oversized),
        ])
        .await;

        let tool = WebFetchTool::from_runtime(Arc::new(WebRuntime::for_tests(WebConfig {
            allow_private_urls: true,
            fetch_fallback: false,
            ..Default::default()
        })));

        for (i, path) in ["img", "pdf", "sniff", "huge"].iter().enumerate() {
            let mut p = Map::new();
            p.insert("url".into(), json!(format!("http://{addr}/{path}")));
            assert!(
                tool.execute(&format!("m{i}"), p, CancellationToken::new(), None)
                    .await
                    .is_err(),
                "expected rejection for {path}"
            );
        }
    }

    #[tokio::test]
    async fn test_stage2_blocks_post_redirect_secret_and_propagates_cancel_on_spa() {
        let (local_addr, _) = spawn_one_shot_server(vec![
            http_resp("302 Found", "Location: /auth?token=SECRET_XYZ\r\n", b""),
            http_resp("403 Forbidden", "Content-Type: text/html\r\n", b"WAF"),
            http_resp(
                "200 OK",
                "Content-Type: text/html\r\n",
                b"<html><body><div id=\"root\"></div><script></script></body></html>",
            ),
        ])
        .await;

        let ext_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ext_addr = ext_listener.local_addr().unwrap();
        let ext_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let ext_hits_bg = ext_hits.clone();
        let (accepted_tx, accepted_rx) = tokio::sync::oneshot::channel::<()>();
        let mut accepted_tx = Some(accepted_tx);
        tokio::spawn(async move {
            if let Ok((mut sock, _)) = ext_listener.accept().await {
                ext_hits_bg.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                if let Some(tx) = accepted_tx.take() {
                    let _ = tx.send(());
                }
                let mut buf = [0u8; 1024];
                let _ = sock.read(&mut buf).await;
                tokio::time::sleep(Duration::from_secs(5)).await;
            }
        });

        let mut cfg = WebConfig {
            allow_private_urls: true,
            fetch_fallback: true,
            provider: WebProviderChoice::Fixed(ProviderId::Keenable),
            allow_remote_extract_for_loopback_tests: true,
            ..Default::default()
        };
        cfg.endpoints.keenable_base = format!("http://{ext_addr}");
        let tool = WebFetchTool::from_runtime(Arc::new(WebRuntime::for_tests(cfg)));

        // Redirect onto ?token=SECRET_XYZ must NOT invoke Stage 2 remote fallback.
        let mut p1 = Map::new();
        p1.insert("url".into(), json!(format!("http://{local_addr}/clean")));
        assert!(tool
            .execute("sec_redir", p1, CancellationToken::new(), None)
            .await
            .is_err());
        assert_eq!(ext_hits.load(std::sync::atomic::Ordering::SeqCst), 0);

        // Cancellation during Stage 2 on EmptySpaShell must return Err, not Ok.
        let cancel = CancellationToken::new();
        let c_bg = cancel.clone();
        tokio::spawn(async move {
            let _ = accepted_rx.await;
            c_bg.cancel();
        });
        let mut p2 = Map::new();
        p2.insert("url".into(), json!(format!("http://{local_addr}/spa")));
        let err = tool
            .execute("spa_cancel", p2, cancel, None)
            .await
            .expect_err("cancelled Stage 2 on SPA must fail instead of returning empty shell");
        assert_eq!(ext_hits.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert!(err.to_ascii_lowercase().contains("abort"), "got: {err}");
    }

    #[tokio::test]
    async fn test_redirect_missing_location_and_invalid_param_types() {
        let (addr, _) = spawn_one_shot_server(vec![http_resp(
            "302 Found",
            "Content-Type: text/plain\r\n",
            b"redirecting without location",
        )])
        .await;
        let tool = WebFetchTool::from_runtime(Arc::new(WebRuntime::for_tests(WebConfig {
            allow_private_urls: true,
            fetch_fallback: false,
            ..Default::default()
        })));

        let mut p1 = Map::new();
        p1.insert("url".into(), json!(format!("http://{addr}/noloc")));
        assert!(tool
            .execute("noloc", p1, CancellationToken::new(), None)
            .await
            .is_err());

        let mut p2 = Map::new();
        p2.insert("url".into(), json!(format!("http://{addr}/x")));
        p2.insert("timeout".into(), json!(-5));
        assert!(tool
            .execute("bad_t", p2, CancellationToken::new(), None)
            .await
            .is_err());

        let mut p3 = Map::new();
        p3.insert("url".into(), json!(format!("http://{addr}/x")));
        p3.insert("format".into(), json!(123));
        assert!(tool
            .execute("bad_f", p3, CancellationToken::new(), None)
            .await
            .is_err());
    }

    #[tokio::test]
    async fn test_stage2_policy_blocked_on_spa_returns_error() {
        let (local_addr, _) = spawn_one_shot_server(vec![http_resp(
            "200 OK",
            "Content-Type: text/html\r\n",
            b"<html><body><div id=\"root\"></div><script></script></body></html>",
        )])
        .await;
        let (ext_addr, _) = spawn_one_shot_server(vec![http_resp(
            "200 OK",
            "Content-Type: application/json\r\n",
            json!({ "url": "http://127.0.0.1:9/ssrf", "title": "Bad", "content": "leak" })
                .to_string()
                .as_bytes(),
        )])
        .await;

        let mut cfg = WebConfig {
            allow_private_urls: true,
            fetch_fallback: true,
            provider: WebProviderChoice::Fixed(ProviderId::Keenable),
            allow_remote_extract_for_loopback_tests: true,
            ..Default::default()
        };
        cfg.endpoints.keenable_base = format!("http://{ext_addr}");
        let tool = WebFetchTool::from_runtime(Arc::new(WebRuntime::for_tests(cfg)));

        let mut params = Map::new();
        params.insert("url".into(), json!(format!("http://{local_addr}/spa")));
        let err = tool
            .execute("spa_policy", params, CancellationToken::new(), None)
            .await
            .expect_err("Stage 2 policy block on SPA shell must fail closed");
        let lower = err.to_ascii_lowercase();
        assert!(
            lower.contains("policy") || lower.contains("private") || lower.contains("loopback") || lower.contains("restricted"),
            "got: {err}"
        );
    }

    #[tokio::test]
    async fn stage1_fetch_rejects_non_2xx_304_response() {
        let (addr, _) = spawn_one_shot_server(vec![http_resp(
            "304 Not Modified",
            "Content-Type: text/plain\r\n",
            b"cached",
        )])
        .await;
        let cfg = WebConfig {
            allow_private_urls: true,
            ..Default::default()
        };
        let tool = WebFetchTool::from_runtime(Arc::new(WebRuntime::for_tests(cfg)));
        let mut params = Map::new();
        params.insert("url".into(), json!(format!("http://{addr}/item")));
        let err = tool
            .execute("f304", params, CancellationToken::new(), None)
            .await
            .expect_err("304 non-2xx response must be rejected");
        assert!(err.contains("304"), "got: {err}");
    }

    #[tokio::test]
    async fn fetch_text_format_sets_text_plain_and_cf_retry_transient_falls_back() {
        let (addr_txt, _) = spawn_one_shot_server(vec![http_resp(
            "200 OK",
            "Content-Type: text/html; charset=utf-8\r\n",
            b"<html><body><p>Hello world</p></body></html>",
        )])
        .await;
        let tool_txt = WebFetchTool::from_runtime(Arc::new(WebRuntime::for_tests(WebConfig {
            allow_private_urls: true,
            ..Default::default()
        })));
        let mut p_txt = Map::new();
        p_txt.insert("url".into(), json!(format!("http://{addr_txt}/page")));
        p_txt.insert("format".into(), json!("text"));
        let res_txt = tool_txt
            .execute("ftext", p_txt, CancellationToken::new(), None)
            .await
            .unwrap();
        assert_eq!(
            res_txt.details.as_ref().and_then(|d| d.get("contentType")).and_then(|v| v.as_str()),
            Some("text/plain")
        );

        // CF challenge retry transient error falls back to remote extract (Stage 2) instead of TerminalError.
        let (addr_cf, _) = spawn_one_shot_server(vec![http_resp(
            "403 Forbidden",
            "cf-mitigated: challenge\r\n",
            b"challenge",
        )])
        .await;
        let (addr_ext, _) = spawn_one_shot_server(vec![http_resp(
            "200 OK",
            "Content-Type: application/json\r\n",
            br#"{"url":"https://example.com","title":"Docs","content":"Extracted ok"}"#,
        )])
        .await;
        let mut cfg = WebConfig {
            allow_private_urls: true,
            fetch_fallback: true,
            provider: WebProviderChoice::Fixed(ProviderId::Keenable),
            allow_remote_extract_for_loopback_tests: true,
            ..Default::default()
        };
        cfg.endpoints.keenable_base = format!("http://{addr_ext}");
        let tool_cf = WebFetchTool::from_runtime(Arc::new(WebRuntime::for_tests(cfg)));
        let mut p_cf = Map::new();
        p_cf.insert("url".into(), json!(format!("http://{addr_cf}/cf")));
        let res_cf = tool_cf
            .execute("cf_fallback", p_cf, CancellationToken::new(), None)
            .await
            .expect("transient CF retry failure must fall back to remote extract");
        let txt = match &res_cf.content[0] {
            ToolResultContentBlock::Text(t) => t.text.as_str(),
            _ => panic!(),
        };
        assert!(txt.contains("Extracted ok"), "got: {txt}");
    }

    #[tokio::test]
    async fn direct_with_sandbox_config_blocks_3xx_redirect_to_denied_domain() {
        let (addr_dest, _) = spawn_one_shot_server(vec![http_resp(
            "200 OK",
            "Content-Type: text/plain\r\n",
            b"secret",
        )])
        .await;
        let loc_hdr = format!("Location: http://evil.test:{}/secret\r\n", addr_dest.port());
        let (addr_src, _) = spawn_one_shot_server(vec![http_resp(
            "302 Found",
            &loc_hdr,
            b"",
        )])
        .await;

        let sb = mehh_sandbox::SandboxConfig {
            policy: mehh_sandbox::SandboxPolicy::WorkspaceWrite,
            network: mehh_sandbox::NetworkMode::Full,
            denied_domains: vec!["evil.test".to_string()],
            ..Default::default()
        };
        let sb_shared = Arc::new(std::sync::RwLock::new(sb));

        let tool = WebFetchTool::from_runtime(Arc::new(WebRuntime::for_tests(WebConfig {
            allow_private_urls: true,
            ..Default::default()
        })))
        .with_sandbox_config(sb_shared);

        let mut p = Map::new();
        p.insert("url".into(), json!(format!("http://{addr_src}/start")));
        let err = tool
            .execute("redir_sb", p, CancellationToken::new(), None)
            .await
            .expect_err("3xx redirect to denied domain must be blocked by sandbox_config");
        assert!(
            err.to_lowercase().contains("denied") || err.to_lowercase().contains("not allowed"),
            "got: {err}"
        );
    }

    #[tokio::test]
    async fn select_coding_tools_web_fetch_checks_initial_url_once() {
        let dir = crate::TempTestDir::new("wf_initial_url_once");
        let (addr, _) = spawn_one_shot_server(vec![http_resp(
            "200 OK",
            "Content-Type: text/plain\r\n",
            b"ok body",
        )])
        .await;

        let sb = Arc::new(std::sync::RwLock::new(mehh_sandbox::SandboxConfig {
            policy: mehh_sandbox::SandboxPolicy::WorkspaceWrite,
            network: mehh_sandbox::NetworkMode::Full,
            ..Default::default()
        }));
        let explicit_net_off = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let web = WebConfig {
            allow_private_urls: true,
            ..Default::default()
        };
        let opts = crate::ToolRuntimeOptions {
            web,
            sandbox_config: sb,
            sandbox_explicit_network_off: explicit_net_off,
            ..crate::ToolRuntimeOptions::default()
        };
        let tools = crate::select_coding_tools_with_options(
            dir.path().to_path_buf(),
            Some(&["web_fetch".to_string()]),
            &[],
            opts,
        )
        .unwrap();
        let wf = tools
            .into_iter()
            .find(|t| t.name() == "web_fetch")
            .expect("web_fetch selected");

        let checks = std::sync::atomic::AtomicUsize::new(0);
        let url = format!("http://{addr}/hello");
        let mut p = Map::new();
        p.insert("url".into(), json!(url));
        let (res, count) = crate::web::SANDBOX_URL_CHECK_COUNT
            .scope(checks, async move {
                let res = wf.execute("wf_once", p, CancellationToken::new(), None).await;
                let count = crate::web::SANDBOX_URL_CHECK_COUNT
                    .with(|c| c.load(std::sync::atomic::Ordering::Relaxed));
                (res, count)
            })
            .await;
        res.expect("fetch should succeed");
        assert_eq!(
            count, 1,
            "select_coding_tools_with_options web_fetch must check initial URL sandbox policy once, got {count}"
        );
    }

    #[tokio::test]
    async fn b8_reuse_spill() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let md = format!("# Intro\n{}\n## Details\nTarget line\n{}\n", "intro text ".repeat(1500), "tail text ".repeat(1500));
        let srv = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let _ = sock.read(&mut [0u8; 1024]).await.unwrap();
            sock.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: text/markdown\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{md}", md.len()).as_bytes()).await.unwrap();
        });
        let dir = crate::TempTestDir::new("wf_reuse_spill");
        let sb = Arc::new(std::sync::RwLock::new(mehh_sandbox::SandboxConfig {
            policy: mehh_sandbox::SandboxPolicy::WorkspaceWrite,
            network: mehh_sandbox::NetworkMode::Full, ..Default::default()
        }));
        let off = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let tool = crate::select_coding_tools_with_options(dir.path().to_path_buf(), Some(&["web_fetch".into()]), &[], crate::ToolRuntimeOptions {
            web: WebConfig { enabled: true, allow_private_urls: true, ..Default::default() },
            sandbox_config: sb.clone(), sandbox_explicit_network_off: off.clone(), ..Default::default()
        }).unwrap().into_iter().find(|t| t.name() == "web_fetch").unwrap();
        let url = format!("http://{addr}/docs");
        let fetch = |extra: Option<(&str, &str)>| {
            let mut args = Map::new();
            args.insert("url".into(), json!(url));
            if let Some((key, value)) = extra { args.insert(key.into(), json!(value)); }
            tool.execute("spill", args, CancellationToken::new(), None)
        };
        let get_path = |result: AgentToolResult| std::path::PathBuf::from(result.details.unwrap()["spilledPath"].as_str().unwrap());
        let initial = get_path(fetch(None).await.unwrap());
        let section = get_path(fetch(Some(("section", "Details"))).await.unwrap());
        let lines = get_path(fetch(Some(("lines", "1-2"))).await.unwrap());
        assert_eq!(section, initial);
        assert_eq!(lines, initial);
        let original = std::fs::read(&initial).unwrap();
        let modified = vec![b'X'; original.len()];
        std::fs::write(&initial, &modified).unwrap();
        let repaired = get_path(fetch(None).await.unwrap());
        assert_eq!(std::fs::read(&repaired).unwrap(), original, "cache hit must return the original page");
        assert_ne!(repaired, initial);
        assert_eq!(std::fs::read(&initial).unwrap(), modified, "do not overwrite a replaced file");
        std::fs::remove_file(&initial).unwrap();
        std::fs::remove_file(&repaired).unwrap();
        let recreated = get_path(fetch(None).await.unwrap());
        assert!(recreated.is_file());
        #[cfg(unix)]
        let recreated = {
            let sentinel = dir.path().join("sentinel");
            std::fs::write(&sentinel, b"unchanged").unwrap();
            std::fs::remove_file(&recreated).unwrap();
            std::os::unix::fs::symlink(&sentinel, &recreated).unwrap();
            let after_link = get_path(fetch(None).await.unwrap());
            assert_ne!(after_link, recreated);
            assert!(std::fs::symlink_metadata(&after_link).unwrap().is_file());
            assert_eq!(std::fs::read(&sentinel).unwrap(), b"unchanged");
            std::fs::remove_file(recreated).unwrap();
            after_link
        };
        off.store(true, std::sync::atomic::Ordering::Release);
        sb.write().unwrap().network = mehh_sandbox::NetworkMode::Off;
        assert!(fetch(None).await.is_err());
        std::fs::remove_file(recreated).unwrap();
        srv.await.unwrap();
    }

    #[tokio::test]
    async fn web_fetch_caches_page_with_structural_map_and_revalidates_sandbox_policy_on_cache_hit() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hits_srv = Arc::clone(&hits);

        let mut big_md = String::from("# Intro\n");
        big_md.push_str(&"Paragraph intro text. ".repeat(250));
        big_md.push_str("\n\n## Details\nTarget section body line 1.\nTarget section body line 2.\n");
        big_md.push_str(&"Trailing filler text. ".repeat(250));
        let html_body = format!("<html><body><pre>{big_md}</pre></body></html>");

        let srv = tokio::spawn(async move {
            for _ in 0..2 {
                if let Ok((mut sock, _)) = listener.accept().await {
                    let mut buf = [0u8; 1024];
                    let _ = sock.read(&mut buf).await;
                    hits_srv.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/markdown; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        big_md.len(),
                        big_md
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                    let _ = sock.shutdown().await;
                }
            }
            let _ = html_body;
        });

        let dir = crate::TempTestDir::new("wf_cache_test");
        let sb = Arc::new(std::sync::RwLock::new(mehh_sandbox::SandboxConfig {
            policy: mehh_sandbox::SandboxPolicy::WorkspaceWrite,
            network: mehh_sandbox::NetworkMode::Full,
            ..Default::default()
        }));
        let explicit_net_off = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let opts = crate::ToolRuntimeOptions {
            web: WebConfig {
                enabled: true,
                allow_private_urls: true,
                ..Default::default()
            },
            sandbox_config: Arc::clone(&sb),
            sandbox_explicit_network_off: Arc::clone(&explicit_net_off),
            ..crate::ToolRuntimeOptions::default()
        };
        let tool = crate::select_coding_tools_with_options(
            dir.path().to_path_buf(),
            Some(&["web_fetch".to_string()]),
            &[],
            opts,
        )
        .unwrap()
        .into_iter()
        .find(|t| t.name() == "web_fetch")
        .expect("web_fetch");
        let url = format!("http://{addr}/docs");

        // 1. First fetch without intent/section/lines returns structural map.
        let mut p1 = Map::new();
        p1.insert("url".into(), json!(url));
        let r1 = tool.execute("wf1", p1, CancellationToken::new(), None).await.unwrap();
        let t1 = match &r1.content[0] {
            mehh_ai::ToolResultContentBlock::Text(t) => &t.text,
            _ => panic!("expected text"),
        };
        assert!(t1.contains("--- map (L"), "expected structural map: {t1}");
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 1);

        // 2. Second fetch with section="Details" serves from 1h cache (still 1 HTTP hit!).
        let mut p2 = Map::new();
        p2.insert("url".into(), json!(url));
        p2.insert("section".into(), json!("Details"));
        let r2 = tool.execute("wf2", p2, CancellationToken::new(), None).await.unwrap();
        let t2 = match &r2.content[0] {
            mehh_ai::ToolResultContentBlock::Text(t) => &t.text,
            _ => panic!("expected text"),
        };
        assert!(t2.contains("Target section body line 1"), "expected section slice: {t2}");
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 1, "must serve from cache");

        // 3. Missing section prepends a clear notice alongside map/preview.
        let mut p_missing = Map::new();
        p_missing.insert("url".into(), json!(url));
        p_missing.insert("section".into(), json!("NonexistentHeading"));
        let r_missing = tool
            .execute("wf_missing", p_missing, CancellationToken::new(), None)
            .await
            .unwrap();
        let t_missing = match &r_missing.content[0] {
            mehh_ai::ToolResultContentBlock::Text(t) => &t.text,
            _ => panic!("expected text"),
        };
        assert!(
            t_missing.contains("not found"),
            "missing section must inform caller: {t_missing}"
        );

        // 3b. Valid `lines` slice serves from cache; out-of-bounds `lines` returns an error.
        let mut p_lines = Map::new();
        p_lines.insert("url".into(), json!(url));
        p_lines.insert("lines".into(), json!("1-2"));
        let r_lines = tool
            .execute("wf_lines", p_lines, CancellationToken::new(), None)
            .await
            .unwrap();
        let t_lines = match &r_lines.content[0] {
            mehh_ai::ToolResultContentBlock::Text(t) => &t.text,
            _ => panic!("expected text"),
        };
        assert!(t_lines.contains("[Lines 1-2]"), "got: {t_lines}");
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 1);

        let mut p_oob = Map::new();
        p_oob.insert("url".into(), json!(url));
        p_oob.insert("lines".into(), json!("999-1000"));
        let r_oob = tool
            .execute("wf_oob", p_oob, CancellationToken::new(), None)
            .await;
        assert!(r_oob.is_err(), "out-of-bounds lines range must error");

        // 4. Switching sandbox to NetworkMode::Off blocks the cached hit!
        explicit_net_off.store(true, std::sync::atomic::Ordering::Release);
        sb.write().unwrap().network = mehh_sandbox::NetworkMode::Off;
        let mut p3 = Map::new();
        p3.insert("url".into(), json!(url));
        p3.insert("lines".into(), json!("1-5"));
        let r3 = tool.execute("wf3", p3, CancellationToken::new(), None).await;
        assert!(r3.is_err(), "NetworkMode::Off must block cached hit");

        srv.abort();
    }

    #[tokio::test]
    async fn public_fetch_routes_via_mehhsearch_checks_twice_aliases_and_spills() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let long_tail = "TAILMARKERBEYOND20K";
        let big_html = format!(
            "<html><body><main><h1>Overview</h1><p>{}</p><h2>Details</h2><p>{} {long_tail}</p></main></body></html>",
            "alpha ".repeat(2_000),
            "beta ".repeat(2_200),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seen = hits.clone();
        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = [0u8; 2048];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let path = req
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("/");
                let resp = if path == "/robots.txt" {
                    let body = "User-agent: *\nAllow: /\n";
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                } else {
                    seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{big_html}",
                        big_html.len()
                    )
                };
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });

        struct SpyChecker {
            calls: Arc<std::sync::atomic::AtomicUsize>,
        }
        #[async_trait]
        impl crate::web::UrlPolicyChecker for SpyChecker {
            async fn check_url(&self, _url: &str) -> Result<(), String> {
                self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(())
            }
        }
        let check_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let checker: Arc<dyn crate::web::UrlPolicyChecker> = Arc::new(SpyChecker {
            calls: check_calls.clone(),
        });
        let cfg = WebConfig {
            allow_private_urls: false,
            url_policy_checker: Some(checker.clone()),
            ..Default::default()
        };
        let mut outgoing = mehhsearch::settings::Outgoing::default();
        outgoing.destination_policy = Some(mehhsearch::network::DestinationPolicySlot::new(
            Arc::new(crate::web::backend::AdapterDestinationPolicy::new(
                mehh_ai::http_safety::DnsPolicy::PublicOnly,
                Some(checker),
            )),
        ));
        let mut rt = WebRuntime::for_tests(cfg);
        rt.page_reader = Some(
            mehhsearch::fetch::PageReader::new(&outgoing, &[("example.test".into(), addr)])
                .unwrap(),
        );
        let tool = WebFetchTool::from_runtime(Arc::new(rt));
        let url = format!("http://example.test:{}/big", addr.port());

        // 1. Fresh public fetch routes through mehhsearch, checks policy twice
        //    (adapter initial + PageReader hop-0), and spills content > 20k chars.
        let mut p = Map::new();
        p.insert("url".into(), json!(url));
        let res = tool
            .execute("wf_pub_1", p, CancellationToken::new(), None)
            .await
            .unwrap();
        let details = res.details.as_ref().unwrap();
        assert_eq!(details["source"], "mehhsearch");
        assert_eq!(details["contentType"], "text/markdown");
        assert_eq!(details["truncated"], true);
        assert_eq!(
            check_calls.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "public path deliberately checks initial URL at adapter and hop-0 in PageReader"
        );
        let spill_path = details["spilledPath"].as_str().unwrap();
        let spilled = std::fs::read_to_string(spill_path).unwrap();
        assert!(spilled.contains(long_tail));
        let _ = std::fs::remove_file(spill_path);

        // 2. Cached mehhsearch entry is reusable without refetching; `heading` alias works
        //    and canonical `section` takes precedence when both are supplied.
        let mut p_alias = Map::new();
        p_alias.insert("url".into(), json!(url));
        p_alias.insert("heading".into(), json!("Details"));
        let r_alias = tool
            .execute("wf_pub_alias", p_alias, CancellationToken::new(), None)
            .await
            .unwrap();
        let t_alias = match &r_alias.content[0] {
            mehh_ai::ToolResultContentBlock::Text(t) => &t.text,
            _ => panic!("expected text"),
        };
        assert!(t_alias.contains("[Section \"Details\""), "{t_alias}");
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 1);

        let mut p_prec = Map::new();
        p_prec.insert("url".into(), json!(url));
        p_prec.insert("section".into(), json!("Overview"));
        p_prec.insert("heading".into(), json!("Details"));
        let r_prec = tool
            .execute("wf_pub_prec", p_prec, CancellationToken::new(), None)
            .await
            .unwrap();
        let t_prec = match &r_prec.content[0] {
            mehh_ai::ToolResultContentBlock::Text(t) => &t.text,
            _ => panic!("expected text"),
        };
        assert!(t_prec.contains("[Section \"Overview\""), "{t_prec}");

        assert_eq!(fallback_mime_for_format(FetchFormat::Markdown), "text/plain");
        assert_eq!(fallback_mime_for_format(FetchFormat::Text), "text/plain");
        assert_eq!(fallback_mime_for_format(FetchFormat::Html), "text/html");

        srv.abort();
    }
}
