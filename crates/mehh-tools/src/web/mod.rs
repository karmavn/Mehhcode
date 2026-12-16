//! Built-in keyless web search and hybrid local-first web fetch tools.

pub mod fetch_tool;
pub mod html_markdown;
pub mod mcp_rpc;
pub mod native;
pub mod output;
pub mod providers;
pub mod router;
pub mod search_tool;
pub mod types;

use std::sync::{Arc, OnceLock};
use std::time::Duration;

use async_trait::async_trait;
use mehh_ai::http_safety::{
    build_safe_http_client, normalize_and_validate_http_url, normalized_url_host, DnsPolicy,
};

pub use fetch_tool::WebFetchTool;
pub use native::NativeEndpoints;
pub use providers::WebEndpoints;
pub use router::WebRouter;
pub use search_tool::WebSearchTool;
pub use types::{ProviderId, WebProviderChoice};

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

#[async_trait]
impl UrlPolicyChecker for SandboxUrlPolicyChecker {
    async fn check_url(&self, url: &str) -> Result<(), String> {
        let parsed = normalize_and_validate_http_url(url)
            .map_err(|e| format!("Invalid URL for sandbox policy check: {e}"))?;
        let explicit_off = self
            .explicit_network_off
            .load(std::sync::atomic::Ordering::Acquire);
        check_sandbox_network_for_url(&self.sandbox, explicit_off, Some(&parsed))?;
        if let Some(ref inner) = self.inner {
            inner.check_url(parsed.as_str()).await?;
        }
        Ok(())
    }

    async fn check_redirect_url(&self, url: &str) -> Result<(), String> {
        let parsed = normalize_and_validate_http_url(url)
            .map_err(|e| format!("Invalid URL for sandbox policy check: {e}"))?;
        let explicit_off = self
            .explicit_network_off
            .load(std::sync::atomic::Ordering::Acquire);
        check_sandbox_network_for_url(&self.sandbox, explicit_off, Some(&parsed))?;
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
        status: u16,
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
        let resp = match mcp_rpc::send_cancellable_request(req, deadline, cancel).await {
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
                return Err(RedirectLoopError::TooManyRedirects {
                    max_redirects,
                    status,
                });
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

    Err(RedirectLoopError::TooManyRedirects {
        max_redirects,
        status: 302,
    })
}

/// Configuration for the built-in `web_search` and `web_fetch` tools.
#[derive(Clone)]
pub struct WebConfig {
    pub enabled: bool,
    pub provider: WebProviderChoice,
    pub allow_private_urls: bool,
    pub fetch_fallback: bool,
    pub timeout_seconds: u64,
    pub endpoints: WebEndpoints,
    pub url_policy_checker: Option<Arc<dyn UrlPolicyChecker>>,
    #[cfg(test)]
    pub(crate) allow_remote_extract_for_loopback_tests: bool,
}

impl Default for WebConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            provider: WebProviderChoice::Auto,
            allow_private_urls: false,
            fetch_fallback: true,
            timeout_seconds: 30,
            endpoints: WebEndpoints::production(),
            url_policy_checker: None,
            #[cfg(test)]
            allow_remote_extract_for_loopback_tests: false,
        }
    }
}

impl std::fmt::Debug for WebConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WebConfig")
            .field("enabled", &self.enabled)
            .field("provider", &self.provider)
            .field("allow_private_urls", &self.allow_private_urls)
            .field("fetch_fallback", &self.fetch_fallback)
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

/// Shared runtime backing `web_search` and `web_fetch` within an agent session (and child subagents).
pub struct WebRuntime {
    pub config: WebConfig,
    pub local_fetch_client: reqwest::Client,
    pub router: WebRouter,
}

/// Deferred initializer for [`WebRuntime`] so CLI startup pays zero HTTP/TLS setup unless a web tool runs.
pub struct LazyWebRuntime {
    config: WebConfig,
    cell: OnceLock<Result<Arc<WebRuntime>, String>>,
}

impl LazyWebRuntime {
    pub fn new(config: WebConfig) -> Self {
        Self {
            config,
            cell: OnceLock::new(),
        }
    }

    pub fn get(&self) -> Result<&Arc<WebRuntime>, String> {
        self.cell
            .get_or_init(|| {
                WebRuntime::try_new(self.config.clone())
                    .map(Arc::new)
                    .map_err(|e| e.to_string())
            })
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
    pub(crate) fn resolve(&self) -> Result<&Arc<WebRuntime>, String> {
        match self {
            Self::Eager(res) => res.as_ref().map_err(Clone::clone),
            Self::Lazy(lazy) => lazy.get(),
        }
    }
}

impl WebRuntime {
    /// Builds hardened HTTP clients and shared router; fails closed if client setup fails.
    pub fn try_new(config: WebConfig) -> anyhow::Result<Self> {
        let local_policy = config.local_dns_policy();
        let local_client = build_safe_http_client(
            local_policy,
            Duration::from_secs(15),
            None,
        )?;
        let router_client = if local_policy == DnsPolicy::PublicOnly {
            local_client.clone()
        } else {
            build_safe_http_client(
                DnsPolicy::PublicOnly,
                Duration::from_secs(15),
                None,
            )?
        };
        let router = WebRouter::with_native_config(
            config.endpoints.clone(),
            router_client.clone(),
            router_client,
            DnsPolicy::PublicOnly,
            config.url_policy_checker.clone(),
        );
        Ok(Self {
            config,
            local_fetch_client: local_client,
            router,
        })
    }

    #[cfg(test)]
    pub(crate) fn for_tests(config: WebConfig) -> Self {
        let local_client = build_safe_http_client(
            config.local_dns_policy(),
            Duration::from_secs(5),
            None,
        )
        .unwrap();
        let router_client = build_safe_http_client(
            DnsPolicy::AllowPrivate,
            Duration::from_secs(5),
            None,
        )
        .unwrap();
        let router = WebRouter::with_native_config(
            config.endpoints.clone(),
            router_client.clone(),
            router_client,
            DnsPolicy::AllowPrivate,
            config.url_policy_checker.clone(),
        );
        Self {
            config,
            local_fetch_client: local_client,
            router,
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
    async fn test_try_new_router_blocks_loopback_even_when_allow_private_urls_is_true() {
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

        let mut cfg = WebConfig {
            provider: WebProviderChoice::Fixed(ProviderId::Mehh),
            allow_private_urls: true,
            ..Default::default()
        };
        let port = addr.port();
        let loopback = format!("http://localhost:{port}/");
        cfg.endpoints.native.ddg_html = loopback.clone();
        cfg.endpoints.native.bing_html = loopback.clone();
        cfg.endpoints.native.wikipedia_api = loopback;

        let runtime = WebRuntime::try_new(cfg).unwrap();
        let cancel = CancellationToken::new();
        let err = runtime
            .router
            .search(
                WebProviderChoice::Fixed(ProviderId::Mehh),
                "what is ssrf",
                Duration::from_secs(3),
                &cancel,
                None,
            )
            .await
            .unwrap_err();
        assert!(err.should_failover());
        assert!(!accepted.load(Ordering::SeqCst));
    }
}
