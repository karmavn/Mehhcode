//! Built-in keyless web search and hybrid local-first web fetch tools.

pub mod backend;
pub mod fetch_tool;
pub mod html_markdown;
pub mod mehhsearch_fetch;
pub mod output;
pub(crate) mod passages;
pub mod research_tool;
pub mod search_tool;
pub mod types;

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use mehh_ai::http_safety::{
    build_safe_http_client, normalize_and_validate_http_url, normalized_url_host, DnsPolicy,
};

pub use fetch_tool::WebFetchTool;
pub use research_tool::WebResearchTool;
pub use search_tool::WebSearchTool;
pub use types::WebProviderChoice;

pub(crate) fn parse_clamped_int(
    value: Option<&serde_json::Value>,
    param_name: &str,
    default: usize,
    min: usize,
    max: usize,
) -> Result<usize, String> {
    match value {
        None | Some(serde_json::Value::Null) => Ok(default),
        Some(serde_json::Value::Number(n)) => {
            if let Some(v) = n.as_u64() {
                Ok((v.min(max as u64) as usize).max(min))
            } else if n.as_i64().is_some() {
                Ok(min)
            } else {
                Err(format!("Invalid '{param_name}' parameter: expected integer"))
            }
        }
        Some(_) => Err(format!("Invalid '{param_name}' parameter: expected integer")),
    }
}

/// Dependency-inverted async policy hook invoked on initial URL, every redirect hop,
/// and any post-redirect URL returned by remote extract providers.
#[async_trait]
pub trait UrlPolicyChecker: Send + Sync {
    async fn check_url(&self, url: &str) -> Result<(), String>;

    /// Policy check for redirect hops and post-redirect URLs. Defaults to [`Self::check_url`];
    /// implementations with interactive approval rules override this to fail closed on `AskBefore`.
    async fn check_redirect_url(&self, url: &str) -> Result<(), String> {
        self.check_url(url).await
    }
}

#[cfg(test)]
tokio::task_local! {
    pub(crate) static SANDBOX_URL_CHECK_COUNT: std::sync::atomic::AtomicUsize;
}

/// Checks live [`crate::SharedSandboxConfig`] network rules for web requests.
/// When `explicit_network_off` is `false`, default `NetworkMode::Off` only isolates sandboxed
/// subprocesses (`bash`/`powershell`) so built-in host web tools stay available unless
/// `denied_domains` matches. When `url` is `Some`, also enforces `allowed_domains` (for
/// `Allowlist`) and `denied_domains`.
pub fn check_sandbox_network_for_url(
    sandbox: &crate::SharedSandboxConfig,
    explicit_network_off: bool,
    url: Option<&reqwest::Url>,
) -> Result<(), String> {
    #[cfg(test)]
    let _ = SANDBOX_URL_CHECK_COUNT.try_with(|c| {
        c.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    });
    let cfg = mehh_ai::read_recover(sandbox);
    let host = match url {
        Some(u) => Some(
            normalized_url_host(u)
                .ok_or_else(|| "Blocked by sandbox network policy: URL has no host".to_string())?,
        ),
        None => None,
    };
    mehh_sandbox::check_host_network_policy(&cfg, explicit_network_off, host.as_deref(), "Web access")
}

/// [`UrlPolicyChecker`] decorator enforcing live [`crate::SharedSandboxConfig`]
/// network isolation (`NetworkMode::Off` when explicit, `Allowlist`, `denied_domains`) on every
/// web URL, redirect hop, and remote extract target before delegating to `inner`.
pub struct SandboxUrlPolicyChecker {
    sandbox: crate::SharedSandboxConfig,
    explicit_network_off: Arc<std::sync::atomic::AtomicBool>,
    inner: Option<Arc<dyn UrlPolicyChecker>>,
}

impl SandboxUrlPolicyChecker {
    pub fn new(
        sandbox: crate::SharedSandboxConfig,
        explicit_network_off: Arc<std::sync::atomic::AtomicBool>,
        inner: Option<Arc<dyn UrlPolicyChecker>>,
    ) -> Self {
        Self {
            sandbox,
            explicit_network_off,
            inner,
        }
    }
}

impl SandboxUrlPolicyChecker {
    async fn check_sandbox(&self, url: &str) -> Result<reqwest::Url, String> {
        let parsed = normalize_and_validate_http_url(url)
            .map_err(|e| format!("Invalid URL for sandbox policy check: {e}"))?;
        let explicit_off = self
            .explicit_network_off
            .load(std::sync::atomic::Ordering::Acquire);
        check_sandbox_network_for_url(&self.sandbox, explicit_off, Some(&parsed))?;
        Ok(parsed)
    }
}

#[async_trait]
impl UrlPolicyChecker for SandboxUrlPolicyChecker {
    async fn check_url(&self, url: &str) -> Result<(), String> {
        let parsed = self.check_sandbox(url).await?;
        if let Some(ref inner) = self.inner {
            inner.check_url(parsed.as_str()).await?;
        }
        Ok(())
    }

    async fn check_redirect_url(&self, url: &str) -> Result<(), String> {
        let parsed = self.check_sandbox(url).await?;
        if let Some(ref inner) = self.inner {
            inner.check_redirect_url(parsed.as_str()).await?;
        }
        Ok(())
    }
}

pub(crate) struct RedirectLoopResult {
    pub final_url: reqwest::Url,
    pub response: reqwest::Response,
    pub redirect_urls: Vec<String>,
}

pub(crate) enum RedirectLoopError {
    Cancelled,
    Transport {
        url: String,
        err: Box<types::ProviderError>,
    },
    TooManyRedirects {
        max_redirects: usize,
    },
    MissingLocation {
        status: u16,
        url: String,
    },
    InvalidRedirectTarget(String),
    RejectedRedirectUrl(String),
    HostPolicyBlocked(String),
    UrlPolicyBlocked(String),
}

/// Shared manual HTTP redirect loop validating DNS/SSRF policy, optional sandbox policy, and
/// `UrlPolicyChecker::check_redirect_url` on each 3xx hop before following it.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn execute_redirect_loop<F, O>(
    start_url: &reqwest::Url,
    max_redirects: usize,
    dns_policy: DnsPolicy,
    sandbox_check: Option<(&crate::SharedSandboxConfig, bool)>,
    url_policy_checker: Option<&Arc<dyn UrlPolicyChecker>>,
    deadline: tokio::time::Instant,
    cancel: &tokio_util::sync::CancellationToken,
    mut build_request: F,
    mut on_response: O,
) -> Result<RedirectLoopResult, RedirectLoopError>
where
    F: FnMut(usize, &reqwest::Url) -> reqwest::RequestBuilder,
    O: FnMut(&reqwest::Response),
{
    let mut current = start_url.clone();
    let mut redirect_urls = Vec::new();

    for hop in 0..=max_redirects {
        let req = build_request(hop, &current);
        let resp = match send_cancellable_request(req, deadline, cancel).await {
            Ok(r) => r,
            Err(types::ProviderError::Cancelled) => return Err(RedirectLoopError::Cancelled),
            Err(err) => {
                return Err(RedirectLoopError::Transport {
                    url: current.to_string(),
                    err: Box::new(err),
                });
            }
        };
        on_response(&resp);

        let status = resp.status().as_u16();
        if matches!(status, 301 | 302 | 303 | 307 | 308) {
            if hop >= max_redirects {
                return Err(RedirectLoopError::TooManyRedirects { max_redirects });
            }
            let Some(loc) = resp
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
            else {
                return Err(RedirectLoopError::MissingLocation {
                    status,
                    url: current.to_string(),
                });
            };
            let next_raw = current
                .join(&loc)
                .map_err(|e| RedirectLoopError::InvalidRedirectTarget(e.to_string()))?;
            let next = normalize_and_validate_http_url(next_raw.as_str())
                .map_err(RedirectLoopError::RejectedRedirectUrl)?;
            mehh_ai::http_safety::check_url_host_policy(dns_policy, &next)
                .map_err(RedirectLoopError::HostPolicyBlocked)?;
            if let Some((sb, explicit_off)) = sandbox_check {
                check_sandbox_network_for_url(sb, explicit_off, Some(&next))
                    .map_err(RedirectLoopError::UrlPolicyBlocked)?;
            }
            if let Some(checker) = url_policy_checker {
                checker
                    .check_redirect_url(next.as_str())
                    .await
                    .map_err(RedirectLoopError::UrlPolicyBlocked)?;
            }
            let next_str = next.as_str().to_string();
            if !redirect_urls.iter().any(|existing| existing == &next_str) {
                redirect_urls.push(next_str);
            }
            current = next;
            continue;
        }

        return Ok(RedirectLoopResult {
            final_url: current,
            response: resp,
            redirect_urls,
        });
    }

    Err(RedirectLoopError::TooManyRedirects { max_redirects })
}

/// Executes an HTTP request builder under cancellation and total deadline.
pub async fn send_cancellable_request(
    req: reqwest::RequestBuilder,
    deadline: tokio::time::Instant,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<reqwest::Response, types::ProviderError> {
    if cancel.is_cancelled() {
        return Err(types::ProviderError::Cancelled);
    }
    let resp = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(types::ProviderError::Cancelled),
        _ = tokio::time::sleep_until(deadline) => {
            return Err(types::ProviderError::VendorUnavailable {
                detail: "Request timed out".to_string(),
            });
        }
        res = req.send() => res,
    };

    resp.map_err(|err| types::ProviderError::VendorUnavailable {
        detail: format!("HTTP request failed: {err}"),
    })
}

/// Reads a `reqwest::Response` body up to `max_bytes`, respecting `deadline` and `cancel`.
pub async fn read_bounded_body(
    mut response: reqwest::Response,
    max_bytes: usize,
    deadline: tokio::time::Instant,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<Vec<u8>, types::ProviderError> {
    if let Some(len) = response.content_length() {
        if len > max_bytes as u64 {
            return Err(types::ProviderError::VendorUnavailable {
                detail: format!("Response exceeded {max_bytes} byte limit"),
            });
        }
    }

    let initial_cap = response
        .content_length()
        .map(|l| (l as usize).min(max_bytes).min(256 * 1024))
        .unwrap_or_else(|| max_bytes.min(16 * 1024));
    let mut buf = Vec::with_capacity(initial_cap);
    let sleep = tokio::time::sleep_until(deadline);
    tokio::pin!(sleep);
    loop {
        let next_chunk = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(types::ProviderError::Cancelled),
            _ = &mut sleep => {
                return Err(types::ProviderError::VendorUnavailable {
                    detail: "Request timed out while reading response body".to_string(),
                });
            }
            res = response.chunk() => res,
        };

        match next_chunk {
            Ok(Some(chunk)) => {
                if buf.len().saturating_add(chunk.len()) > max_bytes {
                    return Err(types::ProviderError::VendorUnavailable {
                        detail: format!("Response exceeded {max_bytes} byte limit"),
                    });
                }
                buf.extend_from_slice(&chunk);
            }
            Ok(None) => break,
            Err(err) => {
                return Err(types::ProviderError::VendorUnavailable {
                    detail: format!("Failed reading response body: {err}"),
                });
            }
        }
    }

    Ok(buf)
}

/// Configuration for the built-in `web_search`, `web_fetch`, and `web_research` tools.
#[derive(Clone)]
pub struct WebConfig {
    pub enabled: bool,
    pub provider: WebProviderChoice,
    pub allow_private_urls: bool,
    pub timeout_seconds: u64,
    pub url_policy_checker: Option<Arc<dyn UrlPolicyChecker>>,
}

impl Default for WebConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            provider: WebProviderChoice::Mehhsearch,
            allow_private_urls: false,
            timeout_seconds: 30,
            url_policy_checker: None,
        }
    }
}

impl std::fmt::Debug for WebConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WebConfig")
            .field("enabled", &self.enabled)
            .field("provider", &self.provider)
            .field("allow_private_urls", &self.allow_private_urls)
            .field("timeout_seconds", &self.timeout_seconds)
            .field("has_url_policy_checker", &self.url_policy_checker.is_some())
            .finish()
    }
}

impl WebConfig {
    pub fn with_url_policy_checker(mut self, checker: Arc<dyn UrlPolicyChecker>) -> Self {
        self.url_policy_checker = Some(checker);
        self
    }

    pub fn effective_timeout_seconds(&self) -> u64 {
        self.timeout_seconds.clamp(1, 120)
    }

    pub fn local_dns_policy(&self) -> DnsPolicy {
        if self.allow_private_urls {
            DnsPolicy::AllowPrivate
        } else {
            DnsPolicy::PublicOnly
        }
    }
}

/// Shared runtime backing `web_search`, `web_fetch`, and `web_research` within an agent session (and child subagents).
pub struct WebRuntime {
    pub config: WebConfig,
    pub local_fetch_client: reqwest::Client,
    /// Mehhsearch-backed search (memo + single-flight in `backend`).
    pub search_backend: Arc<dyn backend::SearchBackend>,
    /// Mehhsearch-backed research (deterministic pipeline, LLM off).
    pub research_backend: Arc<dyn backend::ResearchBackend>,
    /// Engine page reader, built independently of the searcher so public
    /// fetches keep working when searcher construction fails. `None`
    /// only when settings loading itself failed (runtime construction
    /// already failed in that case).
    pub page_reader: Option<mehhsearch::fetch::PageReader>,
}

/// Deferred initializer for [`WebRuntime`] so CLI startup pays zero HTTP/TLS setup unless a web tool runs.
pub struct LazyWebRuntime {
    config: WebConfig,
    cell: tokio::sync::OnceCell<Result<Arc<WebRuntime>, String>>,
}

impl LazyWebRuntime {
    pub fn new(config: WebConfig) -> Self {
        Self {
            config,
            cell: tokio::sync::OnceCell::new(),
        }
    }

    pub async fn get(&self) -> Result<&Arc<WebRuntime>, String> {
        self.cell
            .get_or_init(|| async {
                let cfg = self.config.clone();
                tokio::task::spawn_blocking(move || {
                    WebRuntime::try_new(cfg).map(Arc::new).map_err(|e| e.to_string())
                })
                .await
                .unwrap_or_else(|e| Err(format!("Web runtime init task failed: {e}")))
            })
            .await
            .as_ref()
            .map_err(Clone::clone)
    }
}

#[derive(Clone)]
pub(crate) enum WebRuntimeHandle {
    Eager(Result<Arc<WebRuntime>, String>),
    Lazy(Arc<LazyWebRuntime>),
}

impl WebRuntimeHandle {
    pub(crate) async fn resolve(&self) -> Result<&Arc<WebRuntime>, String> {
        match self {
            Self::Eager(res) => res.as_ref().map_err(Clone::clone),
            Self::Lazy(lazy) => lazy.get().await,
        }
    }
}

impl WebRuntime {
    /// Builds hardened HTTP clients and shared router; fails closed if client setup fails.
    ///
    /// Mehhsearch settings load failure fails the whole runtime (every web
    /// tool dead, as with a client-build failure today). A later
    /// searcher-construction failure degrades only search/research to
    /// error stubs carrying the reason; the independent page reader (and
    /// thus public fetch) keeps working.
    pub fn try_new(config: WebConfig) -> anyhow::Result<Self> {
        let settings = backend::load_embedded_settings()
            .map_err(|error| anyhow::anyhow!("mehhsearch settings: {error}"))?;
        Self::try_new_with_settings(config, settings)
    }

    pub(crate) fn try_new_with_settings(
        config: WebConfig,
        settings: mehhsearch::settings::Settings,
    ) -> anyhow::Result<Self> {
        let local_policy = config.local_dns_policy();
        let local_client = build_safe_http_client(local_policy, Duration::from_secs(15), None)?;
        let hardened = backend::hardened_settings(settings, config.url_policy_checker.clone());
        // Built independently of the searcher, mirroring the aggregator's
        // own construction, so public fetch survives a searcher failure.
        let page_reader = mehhsearch::fetch::PageReader::from_settings(
            &hardened.outgoing,
            &hardened.fetch,
            &[],
        )
        .map_err(|error| anyhow::anyhow!("mehhsearch page reader: {error}"))?
        .with_max_body_bytes(hardened.search.raw_content_max_bytes)
        .with_renderer(
            hardened.search.page_renderer_command.clone(),
            hardened.search.page_renderer_fallback,
        )
        .with_cache_ttl(Duration::from_secs(hardened.cache.ttl.max(1)));
        Ok(Self::assemble(
            config,
            local_client,
            Some(page_reader),
            mehhsearch::aggregator::Searcher::new(hardened),
        ))
    }

    /// Assemble the runtime around an already-built (or failed) searcher.
    /// Searcher failure degrades search/research to error stubs carrying
    /// the reason; the page reader is passed through untouched.
    fn assemble(
        config: WebConfig,
        local_fetch_client: reqwest::Client,
        page_reader: Option<mehhsearch::fetch::PageReader>,
        searcher: Result<mehhsearch::aggregator::Searcher, String>,
    ) -> Self {
        let (search_backend, research_backend): (
            Arc<dyn backend::SearchBackend>,
            Arc<dyn backend::ResearchBackend>,
        ) = match searcher {
            Ok(searcher) => {
                let searcher = Arc::new(searcher);
                (
                    Arc::new(backend::MehhsearchBackend::new(searcher.clone())),
                    Arc::new(backend::MehhsearchResearchBackend::new(searcher)),
                )
            }
            Err(reason) => {
                let reason = format!("mehhsearch unavailable: {reason}");
                (
                    Arc::new(backend::ErrorSearchBackend::new(reason.clone())),
                    Arc::new(backend::ErrorResearchBackend::new(reason)),
                )
            }
        };
        Self {
            config,
            local_fetch_client,
            search_backend,
            research_backend,
            page_reader,
        }
    }

    /// Searcher-free test runtime: fake backends plus a plain loopback
    /// page reader, so loopback fetch tests pay no settings load.
    #[cfg(test)]
    pub(crate) fn for_tests(config: WebConfig) -> Self {
        Self::for_tests_with_backends(config, None, None)
    }

    #[cfg(test)]
    pub(crate) fn for_tests_with_backend(
        config: WebConfig,
        search: Arc<dyn backend::SearchBackend>,
    ) -> Self {
        Self::for_tests_with_backends(config, Some(search), None)
    }

    #[cfg(test)]
    pub(crate) fn for_tests_with_research(
        config: WebConfig,
        research: Arc<dyn backend::ResearchBackend>,
    ) -> Self {
        Self::for_tests_with_backends(config, None, Some(research))
    }

    #[cfg(test)]
    fn for_tests_with_backends(
        config: WebConfig,
        search: Option<Arc<dyn backend::SearchBackend>>,
        research: Option<Arc<dyn backend::ResearchBackend>>,
    ) -> Self {
        let local_client = build_safe_http_client(
            config.local_dns_policy(),
            Duration::from_secs(5),
            None,
        )
        .unwrap();
        Self {
            config,
            local_fetch_client: local_client,
            search_backend: search.unwrap_or_else(|| {
                Arc::new(backend::ErrorSearchBackend::new(
                    "search backend not configured",
                ))
            }),
            research_backend: research.unwrap_or_else(|| {
                Arc::new(backend::ErrorResearchBackend::new(
                    "research backend not configured",
                ))
            }),
            page_reader: Some(
                mehhsearch::fetch::PageReader::new(
                    &mehhsearch::settings::Outgoing::default(),
                    &[],
                )
                .unwrap(),
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio_util::sync::CancellationToken;

    #[tokio::test]
    async fn test_try_new_search_blocks_loopback_even_when_allow_private_urls_is_true() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let accepted = Arc::new(AtomicBool::new(false));
        let accepted_clone = accepted.clone();
        tokio::spawn(async move {
            if let Ok((mut sock, _)) = listener.accept().await {
                accepted_clone.store(true, Ordering::SeqCst);
                let mut buf = [0u8; 1024];
                let _ = sock.read(&mut buf).await;
                let _ = sock.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n").await;
            }
        });

        let mut settings = mehhsearch::settings::Settings::defaults();
        let mut engine = mehhsearch::settings::EngineConfig::new("mwmbl", "mwmbl", "mwm", &["general"]);
        engine.base_url = Some(format!("http://127.0.0.1:{}/api/v1", addr.port()));
        settings.engines = vec![engine];

        let cfg = WebConfig {
            provider: WebProviderChoice::Mehhsearch,
            allow_private_urls: true,
            ..Default::default()
        };
        let runtime = WebRuntime::try_new_with_settings(cfg, settings).unwrap();
        let cancel = CancellationToken::new();
        let noop = |_: &str| {};
        let err = runtime
            .search_backend
            .search("what is ssrf", 10, Duration::from_secs(3), &cancel, &noop)
            .await
            .unwrap_err();
        assert!(!err.is_empty());
        assert!(!accepted.load(Ordering::SeqCst));
    }

    static ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    fn env_lock() -> tokio::sync::MutexGuard<'static, ()> {
        ENV_LOCK.blocking_lock()
    }

    #[tokio::test]
    async fn lazy_runtime_constructs_on_first_get() {
        let _env_lock = ENV_LOCK.lock().await;
        let lazy = LazyWebRuntime::new(WebConfig::default());
        // Construction is deferred: nothing is loaded or built yet, and the
        // first `get()` resolves a complete runtime.
        let runtime = lazy.get().await.unwrap();
        assert!(runtime.page_reader.is_some());
    }

    #[test]
    fn malformed_settings_file_fails_try_new() {
        let _env_lock = env_lock();
        let dir = crate::TempTestDir::new("mehhsearch_settings_test");
        let path = dir.path().join("settings.toml");
        std::fs::write(&path, "[unclosed").unwrap();
        struct EnvGuard(Option<String>);
        impl Drop for EnvGuard {
            fn drop(&mut self) {
                match self.0.take() {
                    Some(value) => std::env::set_var("MEHHSEARCH_SETTINGS_PATH", value),
                    None => std::env::remove_var("MEHHSEARCH_SETTINGS_PATH"),
                }
            }
        }
        let _guard = EnvGuard(std::env::var("MEHHSEARCH_SETTINGS_PATH").ok());
        std::env::set_var("MEHHSEARCH_SETTINGS_PATH", &path);
        let result = WebRuntime::try_new(WebConfig::default());
        drop(_guard);
        let error = match result {
            Ok(_) => panic!("malformed settings must fail try_new"),
            Err(error) => error,
        };
        assert!(
            error.to_string().contains("mehhsearch settings"),
            "{error}"
        );
    }

    #[test]
    fn for_tests_with_backend_variants_wire_the_given_backends() {
        let runtime = WebRuntime::for_tests_with_backend(
            WebConfig::default(),
            Arc::new(backend::ErrorSearchBackend::new("injected search")),
        );
        assert!(runtime.page_reader.is_some());
        let runtime = WebRuntime::for_tests_with_research(
            WebConfig::default(),
            Arc::new(backend::ErrorResearchBackend::new("injected research")),
        );
        assert!(runtime.page_reader.is_some());
    }

    #[tokio::test]
    async fn searcher_build_failure_is_isolated_to_the_backends() {
        // Injected via the assemble seam: a real searcher cannot be made
        // to fail on demand (the registry skips bad engines silently).
        let local_client =
            build_safe_http_client(DnsPolicy::AllowPrivate, Duration::from_secs(5), None).unwrap();
        let runtime = WebRuntime::assemble(
            WebConfig::default(),
            local_client,
            Some(
                mehhsearch::fetch::PageReader::new(
                    &mehhsearch::settings::Outgoing::default(),
                    &[],
                )
                .unwrap(),
            ),
            Err("injected searcher failure".to_string()),
        );
        // The independent page reader survives searcher construction failure.
        assert!(runtime.page_reader.is_some());
        let progress: Arc<super::types::ProgressFn> = Arc::new(|_| {});
        let search_error = runtime
            .search_backend
            .search(
                "anything",
                5,
                Duration::from_secs(2),
                &CancellationToken::new(),
                &*progress,
            )
            .await
            .unwrap_err();
        assert!(
            search_error.contains("mehhsearch unavailable"),
            "{search_error}"
        );
        let research_error = runtime
            .research_backend
            .research(
                "anything",
                5,
                3,
                Duration::from_secs(2),
                &CancellationToken::new(),
                &*progress,
            )
            .await
            .unwrap_err();
        assert!(
            research_error.contains("mehhsearch unavailable"),
            "{research_error}"
        );
    }
}
