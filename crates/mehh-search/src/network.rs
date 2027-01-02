//! HTTP layer, ported from `searx/network/`.
//!
//! Responsibilities kept from upstream: rotating user agents, per request
//! timeout, a redirect limit, retries on transport errors and a
//! response cache. Transports are direct-only in the embedded fork:
//! configured and ambient proxies never route engine traffic.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use reqwest::dns::Resolve;
use reqwest::header::{HeaderMap, HeaderValue};
use sha2::{Digest, Sha256};
use tracing::debug;

use crate::cache::{Cache, CachedResponse};
use crate::engine::{EngineRequest, EngineResponse, FailureKind, Method};
use crate::settings::Settings;

const USER_AGENT_OS: &[&str] = &[
    "Windows NT 10.0; Win64; x64",
    "X11; Linux x86_64",
    "Macintosh; Intel Mac OS X 10.15",
    "X11; Ubuntu; Linux x86_64",
];
const USER_AGENT_VERSIONS: &[&str] = &["157.0", "156.0", "155.0", "154.0"];
const USER_AGENT_TEMPLATE: &str =
    "Mozilla/5.0 ({os}; rv:{version}) Gecko/20100101 Firefox/{version}";

#[derive(Debug, thiserror::Error)]
pub enum NetworkError {
    #[error("request timed out")]
    Timeout,
    #[error("response exceeds the {0} byte decoded body limit")]
    TooLarge(usize),
    #[error("http status {status}")]
    Status {
        status: u16,
        body: String,
        response: Box<EngineResponse>,
    },
    #[error("transport error: {0}")]
    Transport(String),
    #[error("request could not be built: {0}")]
    Build(String),
}

impl NetworkError {
    /// Map a network error onto the framework failure kinds.
    pub fn failure_kind(&self) -> FailureKind {
        match self {
            Self::Timeout => FailureKind::Timeout,
            Self::TooLarge(_) => FailureKind::Other,
            Self::Build(_) => FailureKind::Other,
            Self::Transport(_) => FailureKind::Other,
            Self::Status { status, body, .. } => classify_status(*status, body),
        }
    }
}

/// Async destination-policy hook consulted by the funnel for the initial
/// URL (`is_redirect` = false) and every redirect hop (true), before any
/// cache return and before sending. Fail closed: an `Err` aborts the
/// request without contacting the destination.
pub trait DestinationPolicy: Send + Sync {
    fn check<'a>(
        &'a self,
        url: &'a reqwest::Url,
        is_redirect: bool,
    ) -> futures::future::BoxFuture<'a, Result<(), String>>;
}

/// Cloneable handle to a [`DestinationPolicy`], stored in
/// [`crate::settings::Outgoing::destination_policy`].
#[derive(Clone)]
pub struct DestinationPolicySlot(Arc<dyn DestinationPolicy>);

impl DestinationPolicySlot {
    pub fn new(policy: Arc<dyn DestinationPolicy>) -> Self {
        Self(policy)
    }

    pub async fn check(&self, url: &reqwest::Url, is_redirect: bool) -> Result<(), String> {
        self.0.check(url, is_redirect).await
    }
}

impl std::fmt::Debug for DestinationPolicySlot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("DestinationPolicySlot(..)")
    }
}

/// Classify an HTTP status (with a body excerpt) the way upstream does.
pub fn classify_status(status: u16, body: &str) -> FailureKind {
    let lowered = body.to_lowercase();
    let captcha = lowered.contains("captcha")
        || lowered.contains("anomaly")
        || lowered.contains("unusual traffic")
        || lowered.contains("are you a robot");
    match status {
        403 if captcha => FailureKind::Captcha,
        401..=403 => FailureKind::AccessDenied,
        429 => FailureKind::TooManyRequests,
        500..=599 => FailureKind::Http,
        _ => FailureKind::Http,
    }
}

/// The HTTP client used by every engine.
pub struct Network {
    client: reqwest::Client,
    outgoing: crate::settings::Outgoing,
    user_agents: Vec<String>,
    suffix: String,
    retries: u32,
    counter: AtomicUsize,
    /// Fixed, honest User-Agent used instead of the rotating pool.
    identified: Option<String>,
    /// The honest User-Agent sent to hosts that publish an API policy, even
    /// when the instance as a whole does not identify itself.
    api_agent: String,
    /// Minimum pause between two requests to one host.
    host_spacing: Duration,
    /// Per-domain exceptions to `host_spacing` (domain, pause).
    host_spacing_overrides: Vec<(String, Duration)>,
    /// Earliest start of the next request per host.
    host_slots: std::sync::Mutex<std::collections::HashMap<String, tokio::time::Instant>>,
    /// Hosts of the enabled engine endpoints (base_url and search_url).
    engine_hosts: Arc<std::collections::BTreeSet<String>>,
}

/// Decoded body bytes accepted from one engine response.
///
/// An engine answer is parsed whole, so an unbounded body is operator-visible
/// memory: one hostile or compromised upstream could inflate the process by
/// the size of its reply. 8 MiB is far above any real search answer.
const ENGINE_MAX_BODY_BYTES: usize = 8 * 1024 * 1024;

/// Whether two URLs are the same origin (scheme, host, effective port).
fn is_same_origin(previous: Option<&reqwest::Url>, target: &reqwest::Url) -> bool {
    previous.is_some_and(|from| {
        from.scheme() == target.scheme()
            && from
                .host_str()
                .zip(target.host_str())
                .is_some_and(|(a, b)| a.eq_ignore_ascii_case(b))
            && from.port_or_known_default() == target.port_or_known_default()
    })
}

/// Whether an engine redirect may follow from `previous` to `target`.
///
/// Same-origin hops are routine canonicalisation and keep a private endpoint
/// working. Everything else has to be public, and another configured engine
/// is a trusted destination but never a redirect target.
fn redirect_allowed(
    previous: Option<&reqwest::Url>,
    target: &reqwest::Url,
    engine_hosts: &std::collections::BTreeSet<String>,
) -> bool {
    if is_same_origin(previous, target) {
        return true;
    }
    let host = target
        .host_str()
        .map(|host| host.trim_end_matches('.').to_ascii_lowercase());
    if host.is_some_and(|host| engine_hosts.contains(&host)) {
        return false;
    }
    crate::fetch::is_fetchable(target)
}

/// Hand the shared resolver to reqwest, whose builder wants a sized type.
struct SharedResolver(Arc<dyn Resolve>);

impl Resolve for SharedResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        self.0.resolve(name)
    }
}

/// The hosts of the engine endpoints the operator enabled.
///
/// Those names are trusted configuration: a self-hosted engine may answer
/// with a private address. Only enabled engines qualify, and only the host
/// is kept. Redirects, result URLs, media and MCP reads never consult this
/// list; a redirect that crosses origins to one of these hosts is refused.
fn configured_engine_hosts(settings: &Settings) -> Vec<String> {
    let mut hosts: Vec<String> = Vec::new();
    for engine in settings.enabled_engines() {
        for template in [engine.base_url.as_deref(), engine.search_url.as_deref()]
            .into_iter()
            .flatten()
        {
            // A template holds placeholders such as {query}; replacing them
            // keeps the authority intact and lets one parse cover both shapes.
            let expanded = template
                .replace("{query}", "x")
                .replace("{pageno}", "1")
                .replace("{language}", "en")
                .replace("{locale}", "en")
                .replace("{time_range}", "")
                .replace("{safesearch}", "0");
            let Ok(url) = reqwest::Url::parse(&expanded) else {
                continue;
            };
            if let Some(host) = url.host_str() {
                let host = host.trim_end_matches('.').to_ascii_lowercase();
                if !host.is_empty() && !hosts.iter().any(|known| known == &host) {
                    hosts.push(host);
                }
            }
        }
    }
    hosts
}

/// Build the single direct-only funnel client. Proxies are never consulted:
/// `no_proxy()` disables environment proxies, and the validating resolver
/// (when given) sees every destination. Redirects are followed manually by
/// [`Network::send`] so each hop can run the destination policy.
fn build_client(
    outgoing: &crate::settings::Outgoing,
    resolver: Option<Arc<dyn Resolve>>,
) -> Result<reqwest::Client, NetworkError> {
    let (request, maximum) = outgoing
        .checked_timeouts()
        .map_err(|e| NetworkError::Build(e.to_string()))?;
    let mut builder = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .timeout(maximum.max(Duration::from_secs(1)))
        .connect_timeout((request / 2).clamp(Duration::from_secs(1), Duration::from_secs(5)))
        .pool_max_idle_per_host(outgoing.pool_maxsize)
        .danger_accept_invalid_certs(!outgoing.verify)
        .user_agent(default_user_agent());
    if let Some(path) = &outgoing.ca_bundle {
        let pem = std::fs::read(path)
            .map_err(|e| NetworkError::Build(format!("cannot read CA bundle {path}: {e}")))?;
        let certificates = reqwest::Certificate::from_pem_bundle(&pem)
            .map_err(|e| NetworkError::Build(format!("invalid CA bundle: {e}")))?;
        if certificates.is_empty() {
            return Err(NetworkError::Build(
                "CA bundle contains no certificates".into(),
            ));
        }
        for certificate in certificates {
            builder = builder.add_root_certificate(certificate);
        }
    }
    if !outgoing.enable_http2 {
        builder = builder.http1_only();
    }
    if let Some(resolver) = resolver {
        builder = builder.dns_resolver(Arc::new(SharedResolver(resolver)));
    }
    builder
        .build()
        .map_err(|error| NetworkError::Build(error.to_string()))
}

impl Network {
    pub fn from_settings(settings: &Settings) -> Result<Self, NetworkError> {
        let outgoing = &settings.outgoing;
        // With engine hosts untrusted, every name goes through the public
        // resolver — a private engine endpoint is then unreachable by DNS
        // rule even before destination policy runs.
        let hosts = if settings.search.trust_engine_hosts {
            configured_engine_hosts(settings)
        } else {
            Vec::new()
        };
        let resolver = crate::fetch::validated_resolver(hosts.clone());
        let engine_hosts = Arc::new(hosts.into_iter().collect::<std::collections::BTreeSet<_>>());
        let client = build_client(outgoing, Some(resolver))?;
        Ok(Self {
            client,
            engine_hosts,
            outgoing: outgoing.clone(),
            user_agents: build_user_agents(),
            suffix: outgoing.useragent_suffix.clone(),
            retries: outgoing.retries,
            counter: AtomicUsize::new(0),
            api_agent: identified_user_agent(&outgoing.contact),
            identified: outgoing
                .identified_ua
                .then(|| identified_user_agent(&outgoing.contact)),
            host_spacing: Duration::from_millis(outgoing.host_spacing_ms),
            host_spacing_overrides: outgoing
                .host_spacing_overrides
                .iter()
                .map(|(domain, millis)| {
                    (
                        domain.trim().trim_start_matches('.').to_lowercase(),
                        Duration::from_millis(*millis),
                    )
                })
                .collect(),
            host_slots: std::sync::Mutex::new(std::collections::HashMap::new()),
        })
    }

    /// The pause between two requests to `host`: the most specific override
    /// (exact host or a parent domain), else the general spacing.
    fn spacing_for(&self, host: &str) -> Duration {
        self.host_spacing_overrides
            .iter()
            .filter(|(domain, _)| {
                host == domain
                    || host
                        .strip_suffix(domain.as_str())
                        .is_some_and(|rest| rest.ends_with('.'))
            })
            .max_by_key(|(domain, _)| domain.len())
            .map_or(self.host_spacing, |(_, spacing)| *spacing)
    }

    /// Reserve this host's next request slot and wait for it.
    ///
    /// Returns `Timeout` when the slot starts after the request's own budget,
    /// so a busy host is skipped instead of being asked early.
    async fn wait_for_host_slot(&self, url: &str, budget: Duration) -> Result<(), NetworkError> {
        if self.host_spacing.is_zero() && self.host_spacing_overrides.is_empty() {
            return Ok(());
        }
        let Some(host) = reqwest::Url::parse(url)
            .ok()
            .and_then(|parsed| parsed.host_str().map(str::to_lowercase))
        else {
            return Ok(());
        };
        let spacing = self.spacing_for(&host);
        if spacing.is_zero() {
            return Ok(());
        }
        let now = tokio::time::Instant::now();
        let slot = {
            let Ok(mut slots) = self.host_slots.lock() else {
                return Ok(());
            };
            let next = slots.get(&host).copied().unwrap_or(now).max(now);
            if next.saturating_duration_since(now) >= budget {
                return Err(NetworkError::Timeout);
            }
            slots.insert(host, next + spacing);
            next
        };
        tokio::time::sleep_until(slot).await;
        Ok(())
    }

    /// A different user agent on every call, like upstream's rotation.
    pub fn user_agent(&self) -> String {
        if let Some(identified) = &self.identified {
            return identified.clone();
        }
        if self.user_agents.is_empty() {
            return default_user_agent();
        }
        let index = self.counter.fetch_add(1, Ordering::Relaxed) % self.user_agents.len();
        format!("{} {}", self.user_agents[index], self.suffix)
            .trim()
            .to_string()
    }

    fn default_headers(&self) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(
            reqwest::header::ACCEPT,
            HeaderValue::from_static(
                "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8",
            ),
        );
        headers.insert(
            reqwest::header::ACCEPT_LANGUAGE,
            HeaderValue::from_static("en-US,en;q=0.7"),
        );
        headers.insert(
            reqwest::header::HeaderName::from_static("dnt"),
            HeaderValue::from_static("1"),
        );
        if let Ok(value) = HeaderValue::from_str(&self.user_agent()) {
            headers.insert(reqwest::header::USER_AGENT, value);
        }
        headers
    }

    /// Fetch a request, using the cache when one is given.
    pub async fn fetch(
        &self,
        request: EngineRequest,
        timeout: Duration,
        cache: Option<&Cache>,
        proxy: Option<&str>,
    ) -> Result<EngineResponse, NetworkError> {
        self.fetch_inner(
            request,
            timeout,
            cache,
            proxy,
            Some(ENGINE_MAX_BODY_BYTES),
        )
        .await
    }

    /// Re-run destination policy over a stored redirect chain: the first
    /// hop is an initial URL, every later hop a redirect. Entries cached
    /// before chains were recorded have an empty chain and fail closed
    /// when a policy is set: there is no recorded hop to revalidate.
    async fn check_redirect_chain(&self, chain: &[String]) -> Result<(), NetworkError> {
        let Some(slot) = &self.outgoing.destination_policy else {
            return Ok(());
        };
        if chain.is_empty() {
            return Err(NetworkError::Build(
                "cached response has no recorded redirect chain to revalidate".into(),
            ));
        }
        for (index, raw) in chain.iter().enumerate() {
            let url = reqwest::Url::parse(raw)
                .map_err(|error| NetworkError::Build(error.to_string()))?;
            slot.check(&url, index > 0)
                .await
                .map_err(NetworkError::Build)?;
        }
        Ok(())
    }

    async fn fetch_inner(
        &self,
        request: EngineRequest,
        timeout: Duration,
        cache: Option<&Cache>,
        proxy: Option<&str>,
        max_bytes: Option<usize>,
    ) -> Result<EngineResponse, NetworkError> {
        let deadline = tokio::time::Instant::now()
            .checked_add(timeout)
            .ok_or_else(|| NetworkError::Build("request timeout exceeds representable instant".into()))?;
        // Direct-only transport: the per-request proxy argument is
        // ignored; the adapter clears proxy settings besides.
        let client = self.client.clone();
        // Destination policy runs before any cache return and before
        // sending: a denied initial URL never reaches the cache lookup
        // result or the wire.
        if let Some(slot) = &self.outgoing.destination_policy {
            let initial = reqwest::Url::parse(&request.url)
                .map_err(|error| NetworkError::Build(error.to_string()))?;
            slot.check(&initial, false)
                .await
                .map_err(NetworkError::Build)?;
        }
        let cache_key = cache
            .map(|_| request_cache_key(&request, proxy))
            .transpose()?;
        // The fast path needs no request lock. On a miss, only one caller for
        // this cache and full request identity contacts the origin at a time.
        let (_request_guard, mut stale) =
            if let (Some(cache), Some(key)) = (cache, cache_key.as_deref()) {
                if let Some(cached) = tokio::time::timeout_at(deadline, cache.get(key))
                    .await
                    .map_err(|_| NetworkError::Timeout)?
                {
                    self.check_redirect_chain(&cached.redirect_chain).await?;
                    return Ok(cached_response(cached));
                }
                let guard = tokio::time::timeout_at(deadline, cache.request_lock(key).lock_owned())
                    .await
                    .map_err(|_| NetworkError::Timeout)?;
                // A previous caller may have populated the cache while we waited.
                if let Some(cached) = tokio::time::timeout_at(deadline, cache.get(key))
                    .await
                    .map_err(|_| NetworkError::Timeout)?
                {
                    self.check_redirect_chain(&cached.redirect_chain).await?;
                    debug!(url = %request.url, "cache hit");
                    return Ok(cached_response(cached));
                }
                // An expired entry is still stored: its validators let the
                // origin answer 304 instead of resending the whole body.
                let stale = tokio::time::timeout_at(deadline, cache.get_with_stale(key))
                    .await
                    .map_err(|_| NetworkError::Timeout)?;
                (Some(guard), stale)
            } else {
                (None, None)
            };
        // Only GET requests are revalidated; POST results are refetched.
        let mut revalidation = if request.method == Method::Get {
            stale.as_ref().and_then(Revalidation::from_stale)
        } else {
            None
        };
        // A stale entry whose stored chain is now denied must fail before
        // any revalidation request is sent.
        if revalidation.is_some() {
            if let Some(stale) = &stale {
                self.check_redirect_chain(&stale.redirect_chain).await?;
            }
        }

        let mut attempt = 0;
        loop {
            attempt += 1;
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return Err(NetworkError::Timeout);
            }
            let outcome = match tokio::time::timeout_at(
                deadline,
                self.send(
                    client.clone(),
                    &request,
                    remaining,
                    max_bytes,
                    revalidation.as_ref(),
                ),
            )
            .await
            {
                Ok(outcome) => outcome,
                Err(_) => return Err(NetworkError::Timeout),
            };
            match outcome {
                Ok((response, redirect_chain)) => {
                    if response.status == 304 && revalidation.is_some() {
                        // The origin confirms the stale body is unchanged:
                        // extend its TTL and reuse it without a download.
                        if let Some(stale) = stale.take() {
                            if stale.final_url != response.final_url {
                                revalidation = None;
                                continue;
                            }
                            // The stored chain is rechecked on the 304
                            // path too: a hop denied since the fetch
                            // fails the hit instead of serving it.
                            self.check_redirect_chain(&stale.redirect_chain).await?;
                            if let (Some(cache), Some(key)) = (cache, cache_key.as_deref()) {
                                if tokio::time::timeout_at(deadline, cache.refresh(key))
                                    .await
                                    .is_err()
                                {
                                    debug!(url = %request.url, "cache refresh timed out");
                                }
                            }
                            debug!(url = %request.url, "304 not modified, reusing cached response");
                            return Ok(cached_response(stale));
                        }
                    }
                    if let (Some(cache), Some(key)) = (cache, cache_key.as_deref()) {
                        if response.status == 200
                            && !response.body.is_empty()
                            && tokio::time::timeout_at(
                                deadline,
                                cache.set(
                                    key,
                                    CachedResponse {
                                        status: response.status,
                                        final_url: response.final_url.clone(),
                                        headers: response.headers.clone(),
                                        body: std::sync::Arc::new(response.body.clone()),
                                        etag: validator(&response.headers, "etag"),
                                        last_modified: validator(
                                            &response.headers,
                                            "last-modified",
                                        ),
                                        redirect_chain,
                                    },
                                ),
                            )
                            .await
                            .is_err()
                        {
                            debug!(url = %request.url, "cache write timed out");
                        }
                    }
                    // A 429 usually clears within a second. Retrying once keeps
                    // a good engine (Yahoo! JAPAN, Bing) alive instead of
                    // suspending it for minutes.
                    if response.status == 429 && attempt <= self.retries {
                        // Retry-After を尊重する（RFC 9110）。無ければ従来どおり 700ms。
                        // 上流の制限を回避するためではなく、指示された時間だけ待つ。
                        let backoff = parse_retry_after(&response.headers)
                            .unwrap_or(Duration::from_millis(700));
                        if tokio::time::Instant::now() + backoff < deadline {
                            debug!(url = %request.url, ?backoff, "rate limited, retrying after Retry-After pause");
                            tokio::time::sleep(backoff).await;
                            continue;
                        }
                    }
                    if response.status >= 400 {
                        return Err(NetworkError::Status {
                            status: response.status,
                            body: String::from_utf8_lossy(
                                &response.body[..response.body.len().min(4096)],
                            )
                            .to_string(),
                            response: Box::new(response),
                        });
                    }
                    return Ok(response);
                }
                Err(error) if attempt <= self.retries && is_retryable(&error) => {
                    // never retry a timeout: the engine deadline already elapsed
                    if matches!(error, NetworkError::Timeout) {
                        return Err(error);
                    }
                    let backoff = Duration::from_millis(250 * attempt as u64);
                    if tokio::time::Instant::now() + backoff >= deadline {
                        return Err(error);
                    }
                    debug!(url = %request.url, %error, "retrying request");
                    tokio::time::sleep(backoff).await;
                }
                Err(error) => return Err(error),
            }
        }
    }

    /// Send one request, following redirects manually so every hop runs
    /// the sync `redirect_allowed` rule and the async destination policy
    /// before it is contacted. Returns the response and the full chain
    /// of visited URLs (initial first) for the response cache.
    async fn send(
        &self,
        client: reqwest::Client,
        request: &EngineRequest,
        timeout: Duration,
        max_bytes: Option<usize>,
        revalidation: Option<&Revalidation>,
    ) -> Result<(EngineResponse, Vec<String>), NetworkError> {
        let mut method = match request.method {
            Method::Get => reqwest::Method::GET,
            Method::Post => reqwest::Method::POST,
        };
        self.wait_for_host_slot(&request.url, timeout).await?;
        let mut headers = self.default_headers();
        // Hosts that publish an API policy ask clients to name themselves, so
        // they never see the browser-like rotation.
        if is_documented_api_host(&request.url) {
            if let Ok(value) = HeaderValue::from_str(&self.api_agent) {
                headers.insert(reqwest::header::USER_AGENT, value);
            }
        }
        for (name, value) in request.headers.iter() {
            headers.insert(name.clone(), value.clone());
        }
        if !request.cookies.is_empty() {
            let cookie = request
                .cookies
                .iter()
                .map(|(name, value)| format!("{name}={value}"))
                .collect::<Vec<_>>()
                .join("; ");
            if let Ok(value) = HeaderValue::from_str(&cookie) {
                headers.insert(reqwest::header::COOKIE, value);
            }
        }

        if let Some(revalidation) = revalidation {
            if let Some(etag) = &revalidation.etag {
                if let Ok(value) = HeaderValue::from_str(etag) {
                    headers.insert(reqwest::header::IF_NONE_MATCH, value);
                }
            }
            if let Some(last_modified) = &revalidation.last_modified {
                if let Ok(value) = HeaderValue::from_str(last_modified) {
                    headers.insert(reqwest::header::IF_MODIFIED_SINCE, value);
                }
            }
        }

        let deadline = tokio::time::Instant::now()
            .checked_add(timeout)
            .ok_or_else(|| NetworkError::Build("request timeout exceeds representable instant".into()))?;
        let mut current_url = reqwest::Url::parse(&request.url)
            .map_err(|error| NetworkError::Build(error.to_string()))?;
        let mut chain = vec![current_url.to_string()];
        let mut send_body = true;

        for hop in 0..=self.outgoing.max_redirects {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return Err(NetworkError::Timeout);
            }
            let mut builder = client
                .request(method.clone(), current_url.clone())
                .headers(headers.clone());
            if send_body {
                if let Some(json) = &request.json {
                    builder = builder.json(json);
                } else if request.method == Method::Post {
                    builder = builder.form(&request.form);
                }
            }

            enum SendOutcome {
                Redirect { status: u16, location: String },
                Body(EngineResponse),
            }

            let attempt_url = current_url.clone();
            let attempt = async {
                let mut response = builder.send().await.map_err(|error| {
                    if error.is_timeout() {
                        NetworkError::Timeout
                    } else {
                        NetworkError::Transport(error.to_string())
                    }
                })?;
                let status = response.status().as_u16();
                let mut response_headers = BTreeMap::new();
                for (name, value) in response.headers().iter() {
                    if let Ok(value) = value.to_str() {
                        response_headers.insert(name.as_str().to_lowercase(), value.to_string());
                    }
                }
                if matches!(status, 301 | 302 | 303 | 307 | 308) {
                    if let Some(location) = response_headers
                        .get("location")
                        .filter(|location| !location.trim().is_empty())
                        .cloned()
                    {
                        return Ok(SendOutcome::Redirect { status, location });
                    }
                }
                let body = if let Some(limit) = max_bytes {
                    let mut body = Vec::new();
                    while let Some(chunk) = response
                        .chunk()
                        .await
                        .map_err(|error| NetworkError::Transport(error.to_string()))?
                    {
                        if chunk.len() > limit - body.len() {
                            return Err(NetworkError::TooLarge(limit));
                        }
                        body.extend_from_slice(&chunk);
                    }
                    body
                } else {
                    response
                        .bytes()
                        .await
                        .map_err(|error| NetworkError::Transport(error.to_string()))?
                        .to_vec()
                };
                Ok(SendOutcome::Body(EngineResponse {
                    status,
                    final_url: attempt_url.to_string(),
                    headers: response_headers,
                    body,
                }))
            };

            let outcome = match tokio::time::timeout(remaining, attempt).await {
                Ok(result) => result?,
                Err(_) => return Err(NetworkError::Timeout),
            };
            match outcome {
                SendOutcome::Body(response) => return Ok((response, chain)),
                SendOutcome::Redirect { status, location } => {
                    if hop >= self.outgoing.max_redirects {
                        return Err(NetworkError::Transport("too many redirects".into()));
                    }
                    let target = current_url
                        .join(&location)
                        .map_err(|error| NetworkError::Build(error.to_string()))?;
                    if !redirect_allowed(Some(&current_url), &target, &self.engine_hosts) {
                        return Err(NetworkError::Transport(
                            "redirect target is not an allowed destination".into(),
                        ));
                    }
                    if let Some(slot) = &self.outgoing.destination_policy {
                        slot.check(&target, true)
                            .await
                            .map_err(NetworkError::Build)?;
                    }
                    // Method/body semantics: 303 always becomes a bodyless
                    // GET; 301/302 turn POST into GET; 307/308 resend the
                    // method and body unchanged.
                    match status {
                        303 => {
                            method = reqwest::Method::GET;
                            send_body = false;
                        }
                        301 | 302 if method == reqwest::Method::POST => {
                            method = reqwest::Method::GET;
                            send_body = false;
                        }
                        _ => {}
                    }
                    if !is_same_origin(Some(&current_url), &target) {
                        headers = self.default_headers();
                        if is_documented_api_host(target.as_str()) {
                            if let Ok(value) = HeaderValue::from_str(&self.api_agent) {
                                headers.insert(reqwest::header::USER_AGENT, value);
                            }
                        }
                    }
                    current_url = target;
                    chain.push(current_url.to_string());
                }
            }
        }
        Err(NetworkError::Transport("too many redirects".into()))
    }
}

fn cached_response(cached: CachedResponse) -> EngineResponse {
    EngineResponse {
        status: cached.status,
        final_url: cached.final_url,
        headers: cached.headers,
        body: cached.body.as_ref().clone(),
    }
}

/// Validators from a stale cache entry, sent as conditional GET headers.
struct Revalidation {
    etag: Option<String>,
    last_modified: Option<String>,
}

impl Revalidation {
    fn from_stale(stale: &CachedResponse) -> Option<Self> {
        let etag = stale.etag.clone().filter(|value| !value.is_empty());
        let last_modified = stale
            .last_modified
            .clone()
            .filter(|value| !value.is_empty());
        if etag.is_none() && last_modified.is_none() {
            None
        } else {
            Some(Self {
                etag,
                last_modified,
            })
        }
    }
}

/// A cache validator from a response header, when present and non-empty.
fn validator(headers: &BTreeMap<String, String>, name: &str) -> Option<String> {
    headers
        .get(name)
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

/// `Retry-After`（RFC 9110 §10.2.3）を待機時間に変換する。
///
/// 秒数形式（`"120"`）に対応する。HTTP-date 形式は手軽に解釈できないため
/// パース不能扱いとし、呼び出し側のフォールバック（700ms）に任せる。
/// 異常に大きい値は 60 秒に頭打ちにする（サーバー設定ミスや悪意ある値で
/// 起動を長時間止めない。deadline が尽きればそもそもリトライしない）。
///
/// これは「待つべき秒数」のヒントであり、上流への礼儀（制限を尊重し、
/// 規制を回避しない）を守るためのもの。リトライ回数は増やさない。
fn parse_retry_after(headers: &BTreeMap<String, String>) -> Option<Duration> {
    let value = headers.get("retry-after")?.trim();
    let secs: u64 = value.parse().ok()?;
    Some(Duration::from_secs(secs.min(60)))
}

fn request_cache_key(request: &EngineRequest, proxy: Option<&str>) -> Result<String, NetworkError> {
    let mut headers: Vec<_> = request
        .headers
        .iter()
        .map(|(name, value)| (name.as_str(), value.as_bytes()))
        .collect();
    headers.sort_by_key(|(name, _)| *name);
    let identity = serde_json::to_vec(&(
        request.method,
        &request.url,
        headers,
        &request.cookies,
        &request.form,
        &request.json,
        proxy.map(str::trim),
    ))
    .map_err(|error| NetworkError::Build(error.to_string()))?;
    use std::fmt::Write;
    let mut key = String::with_capacity(64);
    for byte in Sha256::digest(identity) {
        write!(&mut key, "{byte:02x}").map_err(|error| NetworkError::Build(error.to_string()))?;
    }
    Ok(key)
}

fn is_retryable(error: &NetworkError) -> bool {
    match error {
        NetworkError::Transport(_) => true,
        // a timeout already consumed the whole engine budget
        NetworkError::Timeout => false,
        NetworkError::Status { status, .. } => *status == 429 || *status >= 500,
        NetworkError::Build(_) | NetworkError::TooLarge(_) => false,
    }
}

/// Documented API hosts where Mehhsearch uses its identified User-Agent.
const DOCUMENTED_API_SUFFIXES: &[&str] = &[
    "wikipedia.org",
    "wikidata.org",
    "wikimedia.org",
    "wikibooks.org",
    "wikinews.org",
    "wikiquote.org",
    "wikisource.org",
    "wikiversity.org",
    "wikivoyage.org",
    "wiktionary.org",
    "api.github.com",
    "crates.io",
    "pypi.org",
    "registry.npmjs.org",
    "api.npms.io",
    "api.crossref.org",
    "api.openalex.org",
    "api.semanticscholar.org",
    "api.stackexchange.com",
    "export.arxiv.org",
    "api.openverse.org",
    "api.openverse.engineering",
    "nominatim.openstreetmap.org",
    "photon.komoot.io",
    "api.open-meteo.com",
    "geocoding-api.open-meteo.com",
    "api.mwmbl.org",
    "api2.marginalia-search.com",
    "qiita.com",
    "hn.algolia.com",
    "www.ebi.ac.uk",
];

/// Whether the URL points at a host with a published API policy.
pub fn is_documented_api_host(url: &str) -> bool {
    let Some(host) = reqwest::Url::parse(url)
        .ok()
        .and_then(|parsed| parsed.host_str().map(str::to_lowercase))
    else {
        return false;
    };
    DOCUMENTED_API_SUFFIXES
        .iter()
        .any(|suffix| host == *suffix || host.ends_with(&format!(".{suffix}")))
}

/// The User-Agent of an instance that identifies itself (`identified_ua`).
pub fn identified_user_agent(contact: &str) -> String {
    let base = format!("mehhsearch/{}", env!("CARGO_PKG_VERSION"));
    match contact.trim() {
        "" => base,
        contact => format!("{base} ({contact})"),
    }
}

/// The default user agent, mirroring upstream's `searxng_useragent`.
pub fn default_user_agent() -> String {
    build_user_agents()
        .into_iter()
        .next()
        .unwrap_or_else(|| "mehhsearch".to_string())
}

/// Build the user agent pool like upstream's `data/useragents.json`.
fn build_user_agents() -> Vec<String> {
    let mut agents = Vec::new();
    for os in USER_AGENT_OS {
        for version in USER_AGENT_VERSIONS {
            agents.push(
                USER_AGENT_TEMPLATE
                    .replace("{os}", os)
                    .replace("{version}", version),
            );
        }
    }
    agents
}

#[cfg(test)]
mod tests {
    use super::*;




    #[tokio::test]
    async fn cached_responses_respect_request_cookies_headers_and_forms() {
        use axum::{Router, routing::post};
        use std::sync::Arc;

        let calls = Arc::new(AtomicUsize::new(0));
        let requests = Arc::clone(&calls);
        let app = Router::new().route(
            "/",
            post(move |headers: HeaderMap, body: String| {
                requests.fetch_add(1, Ordering::Relaxed);
                async move {
                    format!(
                        "{}|{}|{}",
                        headers[reqwest::header::COOKIE].to_str().unwrap(),
                        headers[reqwest::header::ACCEPT_LANGUAGE].to_str().unwrap(),
                        body
                    )
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let network = Network::from_settings(&Settings::defaults()).unwrap();
        let cache = Cache::default();

        for (safe, language, form, expected) in [
            ("off", "ja", vec![], "safesearch=off|ja|"),
            ("strict", "ja", vec![], "safesearch=strict|ja|"),
            ("strict", "en", vec![], "safesearch=strict|en|"),
            (
                "strict",
                "en",
                vec![("q", "cats&safe=0"), ("safe", "2")],
                "safesearch=strict|en|q=cats%26safe%3D0&safe=2",
            ),
            (
                "strict",
                "en",
                vec![("q", "cats"), ("safe", "0&safe=2")],
                "safesearch=strict|en|q=cats&safe=0%26safe%3D2",
            ),
        ] {
            let request = EngineRequest::post(&url)
                .cookie("safesearch", safe)
                .header("Accept-Language", language)
                .header("Accept", "text/plain")
                .form(
                    form.into_iter()
                        .map(|(key, value)| (key.into(), value.into()))
                        .collect(),
                );
            let response = network
                .fetch(request, Duration::from_secs(2), Some(&cache), None)
                .await
                .unwrap();
            assert_eq!(response.text(), expected);
        }
        let repeated = EngineRequest::post(&url)
            .header("Accept", "text/plain")
            .header("Accept-Language", "en")
            .cookie("safesearch", "strict");
        let response = network
            .fetch(repeated, Duration::from_secs(2), Some(&cache), None)
            .await
            .unwrap();
        assert_eq!(response.text(), "safesearch=strict|en|");
        assert_eq!(calls.load(Ordering::Relaxed), 5);
        server.abort();
    }

    /// (If-None-Match, If-Modified-Since) as seen by a test origin.
    type ConditionalHeaders = (Option<String>, Option<String>);

    /// Conditional request headers observed by a test origin.
    #[derive(Clone, Default)]
    struct Observed(std::sync::Arc<std::sync::Mutex<Vec<ConditionalHeaders>>>);

    impl Observed {
        fn record(&self, headers: &HeaderMap) {
            let value = |name: &str| {
                headers
                    .get(name)
                    .and_then(|value| value.to_str().ok())
                    .map(str::to_string)
            };
            self.0
                .lock()
                .unwrap()
                .push((value("if-none-match"), value("if-modified-since")));
        }

        fn at(&self, index: usize) -> ConditionalHeaders {
            self.0.lock().unwrap()[index].clone()
        }
    }

    #[tokio::test]
    async fn changed_redirect_target_is_refetched_without_stale_validators() {
        use axum::extract::Path;
        use axum::response::{IntoResponse, Redirect};
        use axum::{Router, routing::get};
        use std::sync::Arc;

        let redirects = Arc::new(AtomicUsize::new(0));
        let counter = redirects.clone();
        let observed = Observed::default();
        let seen = observed.clone();
        let app = Router::new()
            .route(
                "/feed",
                get(move || {
                    let first = counter.fetch_add(1, Ordering::SeqCst) == 0;
                    async move { Redirect::temporary(if first { "/old" } else { "/new" }) }
                }),
            )
            .route(
                "/{version}",
                get(move |Path(version): Path<String>, headers: HeaderMap| {
                    seen.record(&headers);
                    async move {
                        if headers.contains_key("if-none-match")
                            || headers.contains_key("if-modified-since")
                        {
                            axum::http::StatusCode::NOT_MODIFIED.into_response()
                        } else {
                            (
                                [
                                    ("etag", "\"shared\""),
                                    ("last-modified", "Thu, 01 Jan 2026 00:00:00 GMT"),
                                ],
                                version,
                            )
                                .into_response()
                        }
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let url = format!("{base}/feed");
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut settings = Settings::defaults();
        settings.outgoing.retries = 0;
        let network = Network::from_settings(&settings).unwrap();
        let cache = Cache::memory(Duration::from_millis(250), 8 * 1024 * 1024);
        let fetch = || {
            network.fetch(
                EngineRequest::get(&url),
                Duration::from_secs(2),
                Some(&cache),
                None,
            )
        };

        let first = fetch().await.unwrap();
        assert_eq!(first.text(), "old");
        assert_eq!(first.final_url, format!("{base}/old"));
        tokio::time::sleep(Duration::from_millis(400)).await;

        let second = fetch().await.unwrap();
        assert_eq!(second.text(), "new");
        assert_eq!(second.final_url, format!("{base}/new"));
        assert_eq!(observed.at(0), (None, None));
        assert_eq!(
            observed.at(1),
            (
                Some("\"shared\"".into()),
                Some("Thu, 01 Jan 2026 00:00:00 GMT".into())
            )
        );
        assert_eq!(observed.at(2), (None, None));
        assert_eq!(fetch().await.unwrap().text(), "new");
        assert_eq!(redirects.load(Ordering::SeqCst), 3);
        server.abort();
    }

    #[tokio::test]
    async fn not_modified_reuses_the_stale_body_and_extends_the_ttl() {
        use axum::response::IntoResponse;
        use axum::{Router, routing::get};
        use std::sync::Arc;

        let hits = Arc::new(AtomicUsize::new(0));
        let observed = Observed::default();
        let counter = Arc::clone(&hits);
        let seen = observed.clone();
        let app = Router::new().route(
            "/",
            get(move |headers: HeaderMap| {
                let counter = Arc::clone(&counter);
                let seen = seen.clone();
                async move {
                    counter.fetch_add(1, Ordering::SeqCst);
                    seen.record(&headers);
                    if headers.contains_key("if-none-match") {
                        axum::http::StatusCode::NOT_MODIFIED.into_response()
                    } else {
                        (
                            [
                                (axum::http::header::ETAG, "\"v1\""),
                                (
                                    axum::http::header::LAST_MODIFIED,
                                    "Thu, 01 Jan 2026 00:00:00 GMT",
                                ),
                            ],
                            "content-v1",
                        )
                            .into_response()
                    }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let network = Network::from_settings(&Settings::defaults()).unwrap();
        let cache = Cache::memory(Duration::from_millis(250), 8 * 1024 * 1024);

        let first = network
            .fetch(
                EngineRequest::get(&url),
                Duration::from_secs(2),
                Some(&cache),
                None,
            )
            .await
            .unwrap();
        assert_eq!(first.text(), "content-v1");
        assert_eq!(observed.at(0), (None, None));

        // Let the entry expire so the next fetch revalidates.
        tokio::time::sleep(Duration::from_millis(400)).await;
        let second = network
            .fetch(
                EngineRequest::get(&url),
                Duration::from_secs(2),
                Some(&cache),
                None,
            )
            .await
            .unwrap();
        assert_eq!(second.text(), "content-v1");
        assert_eq!(
            observed.at(1),
            (
                Some("\"v1\"".into()),
                Some("Thu, 01 Jan 2026 00:00:00 GMT".into())
            )
        );

        // The 304 extended the TTL, so this one is a plain cache hit.
        let third = network
            .fetch(
                EngineRequest::get(&url),
                Duration::from_secs(2),
                Some(&cache),
                None,
            )
            .await
            .unwrap();
        assert_eq!(third.text(), "content-v1");
        assert_eq!(hits.load(Ordering::SeqCst), 2);
        server.abort();
    }

    #[tokio::test]
    async fn entries_without_validators_are_refetched_in_full() {
        use axum::{Router, routing::get};
        use std::sync::Arc;

        let hits = Arc::new(AtomicUsize::new(0));
        let observed = Observed::default();
        let counter = Arc::clone(&hits);
        let seen = observed.clone();
        let app = Router::new().route(
            "/",
            get(move |headers: HeaderMap| {
                let counter = Arc::clone(&counter);
                let seen = seen.clone();
                async move {
                    let hit = counter.fetch_add(1, Ordering::SeqCst) + 1;
                    seen.record(&headers);
                    format!("content-v{hit}")
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let network = Network::from_settings(&Settings::defaults()).unwrap();
        let cache = Cache::memory(Duration::from_millis(250), 8 * 1024 * 1024);

        let first = network
            .fetch(
                EngineRequest::get(&url),
                Duration::from_secs(2),
                Some(&cache),
                None,
            )
            .await
            .unwrap();
        assert_eq!(first.text(), "content-v1");
        assert_eq!(observed.at(0), (None, None));

        tokio::time::sleep(Duration::from_millis(400)).await;
        let second = network
            .fetch(
                EngineRequest::get(&url),
                Duration::from_secs(2),
                Some(&cache),
                None,
            )
            .await
            .unwrap();
        assert_eq!(second.text(), "content-v2");
        // Without validators there is nothing to revalidate with.
        assert_eq!(observed.at(1), (None, None));
        assert_eq!(hits.load(Ordering::SeqCst), 2);
        server.abort();
    }

    #[tokio::test]
    async fn last_modified_alone_sends_if_modified_since() {
        use axum::response::IntoResponse;
        use axum::{Router, routing::get};
        use std::sync::Arc;

        let hits = Arc::new(AtomicUsize::new(0));
        let observed = Observed::default();
        let counter = Arc::clone(&hits);
        let seen = observed.clone();
        let app = Router::new().route(
            "/",
            get(move |headers: HeaderMap| {
                let counter = Arc::clone(&counter);
                let seen = seen.clone();
                async move {
                    counter.fetch_add(1, Ordering::SeqCst);
                    seen.record(&headers);
                    if headers.contains_key("if-modified-since") {
                        axum::http::StatusCode::NOT_MODIFIED.into_response()
                    } else {
                        (
                            [(
                                axum::http::header::LAST_MODIFIED,
                                "Thu, 01 Jan 2026 00:00:00 GMT",
                            )],
                            "content-v1",
                        )
                            .into_response()
                    }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let network = Network::from_settings(&Settings::defaults()).unwrap();
        let cache = Cache::memory(Duration::from_millis(250), 8 * 1024 * 1024);

        let first = network
            .fetch(
                EngineRequest::get(&url),
                Duration::from_secs(2),
                Some(&cache),
                None,
            )
            .await
            .unwrap();
        assert_eq!(first.text(), "content-v1");

        tokio::time::sleep(Duration::from_millis(400)).await;
        let second = network
            .fetch(
                EngineRequest::get(&url),
                Duration::from_secs(2),
                Some(&cache),
                None,
            )
            .await
            .unwrap();
        assert_eq!(second.text(), "content-v1");
        assert_eq!(
            observed.at(1),
            (None, Some("Thu, 01 Jan 2026 00:00:00 GMT".into()))
        );
        assert_eq!(hits.load(Ordering::SeqCst), 2);
        server.abort();
    }

    #[tokio::test]
    async fn both_validators_are_sent_and_new_content_replaces_the_cache() {
        use axum::response::IntoResponse;
        use axum::{Router, routing::get};
        use std::sync::Arc;

        let hits = Arc::new(AtomicUsize::new(0));
        let observed = Observed::default();
        let counter = Arc::clone(&hits);
        let seen = observed.clone();
        let app = Router::new().route(
            "/",
            get(move |headers: HeaderMap| {
                let counter = Arc::clone(&counter);
                let seen = seen.clone();
                async move {
                    let hit = counter.fetch_add(1, Ordering::SeqCst) + 1;
                    seen.record(&headers);
                    let if_none_match = headers.get("if-none-match").and_then(|v| v.to_str().ok());
                    if if_none_match == Some("\"v2\"") {
                        axum::http::StatusCode::NOT_MODIFIED.into_response()
                    } else if hit == 1 {
                        (
                            [
                                (axum::http::header::ETAG, "\"v1\""),
                                (
                                    axum::http::header::LAST_MODIFIED,
                                    "Thu, 01 Jan 2026 00:00:00 GMT",
                                ),
                            ],
                            "content-v1",
                        )
                            .into_response()
                    } else {
                        (
                            [
                                (axum::http::header::ETAG, "\"v2\""),
                                (
                                    axum::http::header::LAST_MODIFIED,
                                    "Fri, 02 Jan 2026 00:00:00 GMT",
                                ),
                            ],
                            "content-v2",
                        )
                            .into_response()
                    }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let network = Network::from_settings(&Settings::defaults()).unwrap();
        let cache = Cache::memory(Duration::from_millis(250), 8 * 1024 * 1024);

        let first = network
            .fetch(
                EngineRequest::get(&url),
                Duration::from_secs(2),
                Some(&cache),
                None,
            )
            .await
            .unwrap();
        assert_eq!(first.text(), "content-v1");
        assert_eq!(observed.at(0), (None, None));

        tokio::time::sleep(Duration::from_millis(400)).await;
        let second = network
            .fetch(
                EngineRequest::get(&url),
                Duration::from_secs(2),
                Some(&cache),
                None,
            )
            .await
            .unwrap();
        // The content changed: both validators go out and the new body wins.
        assert_eq!(second.text(), "content-v2");
        assert_eq!(
            observed.at(1),
            (
                Some("\"v1\"".into()),
                Some("Thu, 01 Jan 2026 00:00:00 GMT".into())
            )
        );

        // The replacement kept its own validators for the next revalidation.
        tokio::time::sleep(Duration::from_millis(400)).await;
        let third = network
            .fetch(
                EngineRequest::get(&url),
                Duration::from_secs(2),
                Some(&cache),
                None,
            )
            .await
            .unwrap();
        assert_eq!(third.text(), "content-v2");
        assert_eq!(
            observed.at(2),
            (
                Some("\"v2\"".into()),
                Some("Fri, 02 Jan 2026 00:00:00 GMT".into())
            )
        );
        assert_eq!(hits.load(Ordering::SeqCst), 3);
        server.abort();
    }

    #[tokio::test]
    async fn a_fully_cleared_cache_fetches_without_conditional_headers() {
        use axum::response::IntoResponse;
        use axum::{Router, routing::get};
        use std::sync::Arc;

        let hits = Arc::new(AtomicUsize::new(0));
        let observed = Observed::default();
        let counter = Arc::clone(&hits);
        let seen = observed.clone();
        let app = Router::new().route(
            "/",
            get(move |headers: HeaderMap| {
                let counter = Arc::clone(&counter);
                let seen = seen.clone();
                async move {
                    counter.fetch_add(1, Ordering::SeqCst);
                    seen.record(&headers);
                    ([(axum::http::header::ETAG, "\"v1\"")], "content-v1").into_response()
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let network = Network::from_settings(&Settings::defaults()).unwrap();
        let cache = Cache::memory(Duration::from_millis(250), 8 * 1024 * 1024);

        let first = network
            .fetch(
                EngineRequest::get(&url),
                Duration::from_secs(2),
                Some(&cache),
                None,
            )
            .await
            .unwrap();
        assert_eq!(first.text(), "content-v1");
        assert_eq!(observed.at(0), (None, None));

        // Nothing is left to revalidate after the entry is gone: the fetch
        // behaves exactly like the pre-conditional-GET path.
        cache.clear().await;
        let second = network
            .fetch(
                EngineRequest::get(&url),
                Duration::from_secs(2),
                Some(&cache),
                None,
            )
            .await
            .unwrap();
        assert_eq!(second.text(), "content-v1");
        assert_eq!(observed.at(1), (None, None));
        assert_eq!(hits.load(Ordering::SeqCst), 2);
        server.abort();
    }

    #[test]
    fn invalid_ca_bundle_fails_instead_of_disabling_verification() {
        let mut outgoing = crate::settings::Outgoing::default();
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), b"not a certificate").unwrap();
        outgoing.ca_bundle = Some(file.path().to_string_lossy().into_owned());
        assert!(build_client(&outgoing, None).is_err());
        outgoing.ca_bundle = Some("/nonexistent/mehhsearch-ca.pem".into());
        assert!(build_client(&outgoing, None).is_err());
        assert!(outgoing.verify);
    }




    #[test]
    fn user_agents_are_diverse_and_plausible() {
        let network = Network {
            client: reqwest::Client::new(),
            outgoing: crate::settings::Outgoing::default(),
            user_agents: build_user_agents(),
            suffix: String::new(),
            retries: 0,
            counter: AtomicUsize::new(0),
            api_agent: identified_user_agent(""),
            identified: None,
            host_spacing: Duration::ZERO,
            host_spacing_overrides: Vec::new(),
            host_slots: std::sync::Mutex::new(std::collections::HashMap::new()),
            engine_hosts: Arc::new(std::collections::BTreeSet::new()),
        };
        let first = network.user_agent();
        let second = network.user_agent();
        assert!(first.starts_with("Mozilla/5.0"));
        assert_ne!(first, second);
    }





    #[test]
    fn captcha_pages_are_recognised() {
        assert_eq!(
            classify_status(403, "please solve the captcha"),
            FailureKind::Captcha
        );
        assert_eq!(classify_status(403, "denied"), FailureKind::AccessDenied);
        assert_eq!(classify_status(429, ""), FailureKind::TooManyRequests);
        assert_eq!(classify_status(500, ""), FailureKind::Http);
    }

    fn network_with(configure: impl FnOnce(&mut crate::settings::Outgoing)) -> Network {
        let mut settings = Settings::default();
        configure(&mut settings.outgoing);
        Network::from_settings(&settings).expect("network")
    }

    #[test]
    fn documented_api_hosts_are_recognised_exactly() {
        assert!(is_documented_api_host(
            "https://en.wikipedia.org/w/api.php?x=1"
        ));
        assert!(is_documented_api_host("https://crates.io/api/v1/crates"));
        assert!(is_documented_api_host(
            "https://api.github.com/search/repositories"
        ));
        assert!(is_documented_api_host(
            "https://api2.marginalia-search.com/search"
        ));
        assert!(is_documented_api_host("https://qiita.com/api/v2/items"));
        assert!(!is_documented_api_host("https://github.com/search"));
        assert!(!is_documented_api_host("https://evilcrates.io/"));
        assert!(!is_documented_api_host("https://www.bing.com/search"));
    }

    #[test]
    fn an_identified_instance_always_sends_the_same_honest_user_agent() {
        let network = network_with(|outgoing| {
            outgoing.identified_ua = true;
            outgoing.contact = "ops@example.org".into();
        });
        let first = network.user_agent();
        assert_eq!(first, network.user_agent());
        assert!(first.starts_with("mehhsearch/"), "{first}");
        assert!(first.contains("ops@example.org"));
        assert!(!first.contains("Mozilla"));
        // The default stays the rotating pool.
        assert!(network_with(|_| {}).user_agent().starts_with("Mozilla/5.0"));
    }

    #[test]
    fn a_domain_can_have_its_own_spacing() {
        let network = network_with(|outgoing| {
            outgoing.host_spacing_ms = 1100;
            outgoing
                .host_spacing_overrides
                .insert("wikipedia.org".into(), 200);
            outgoing
                .host_spacing_overrides
                .insert("ja.wikipedia.org".into(), 0);
        });
        assert_eq!(
            network.spacing_for("en.wikipedia.org"),
            Duration::from_millis(200)
        );
        assert_eq!(network.spacing_for("ja.wikipedia.org"), Duration::ZERO);
        assert_eq!(
            network.spacing_for("crates.io"),
            Duration::from_millis(1100)
        );
        assert_eq!(
            network.spacing_for("notwikipedia.org"),
            Duration::from_millis(1100)
        );
    }

    #[tokio::test]
    async fn requests_to_one_host_are_spaced_and_a_busy_host_is_skipped() {
        let network = network_with(|outgoing| outgoing.host_spacing_ms = 200);
        let budget = Duration::from_secs(5);
        let started = std::time::Instant::now();
        network
            .wait_for_host_slot("https://api.example.org/a", budget)
            .await
            .unwrap();
        // A different host does not wait.
        network
            .wait_for_host_slot("https://other.example.org/a", budget)
            .await
            .unwrap();
        assert!(started.elapsed() < Duration::from_millis(100));
        network
            .wait_for_host_slot("https://api.example.org/b", budget)
            .await
            .unwrap();
        assert!(started.elapsed() >= Duration::from_millis(190));
        // The next slot is 200 ms away: a 50 ms budget gives up instead.
        let result = network
            .wait_for_host_slot("https://api.example.org/c", Duration::from_millis(50))
            .await;
        assert!(matches!(result, Err(NetworkError::Timeout)));
    }
    // -------------------------------------------------------------------------
    // Retry-After（429 の待機時間の指示。RFC 9110 §10.2.3）
    // -------------------------------------------------------------------------

    #[test]
    fn retry_after_seconds_is_honoured() {
        let mut headers = BTreeMap::new();
        headers.insert("retry-after".to_string(), "3".to_string());
        assert_eq!(parse_retry_after(&headers), Some(Duration::from_secs(3)));
    }

    #[test]
    fn retry_after_is_capped_at_a_minute() {
        let mut headers = BTreeMap::new();
        // サーバー設定ミスや悪意ある値で起動を長時間止めない。
        headers.insert("retry-after".to_string(), "86400".to_string());
        assert_eq!(parse_retry_after(&headers), Some(Duration::from_secs(60)));
    }

    #[test]
    fn retry_after_http_date_falls_back() {
        let mut headers = BTreeMap::new();
        // HTTP-date 形式は解釈しない。呼び出し側の 700ms フォールバックに任せる。
        headers.insert(
            "retry-after".to_string(),
            "Wed, 21 Oct 2026 07:28:00 GMT".to_string(),
        );
        assert_eq!(parse_retry_after(&headers), None);
    }

    #[test]
    fn retry_after_missing_is_none() {
        assert_eq!(parse_retry_after(&BTreeMap::new()), None);
        let mut headers = BTreeMap::new();
        headers.insert("retry-after".to_string(), "".to_string());
        assert_eq!(parse_retry_after(&headers), None);
    }

    /// 429 + Retry-After: 0 なら即リトライして成功する（待機なしで 1 回だけやり直す）。
    #[tokio::test]
    async fn rate_limited_request_retries_once() {
        use axum::response::IntoResponse;
        use axum::{Router, routing::get};
        use std::sync::Arc;

        let calls = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&calls);
        let app = Router::new().route(
            "/",
            get(move || {
                let counter = Arc::clone(&counter);
                async move {
                    if counter.fetch_add(1, Ordering::SeqCst) == 0 {
                        (
                            axum::http::StatusCode::TOO_MANY_REQUESTS,
                            [(axum::http::header::RETRY_AFTER, "0")],
                        )
                            .into_response()
                    } else {
                        "ok".into_response()
                    }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let network = Network::from_settings(&Settings::defaults()).unwrap();
        let response = network
            .fetch(
                EngineRequest::get(format!("http://{addr}/")),
                Duration::from_secs(5),
                None,
                None,
            )
            .await
            .unwrap();
        assert_eq!(response.status, 200);
        assert_eq!(
            calls.load(Ordering::Relaxed),
            2,
            "429 のあと 1 回だけリトライする"
        );
        server.abort();
    }

    #[test]
    fn engine_redirects_may_not_leave_for_a_private_destination() {
        let engine = reqwest::Url::parse("https://engine.example/search?q=x").unwrap();
        for (target, expected) in [
            ("https://engine.example/search?q=y", true),
            ("https://engine.example:443/other", true),
            ("https://cdn.example/answer.json", true),
            ("http://engine.example/other", true),
            // A public host on another port is a destination the resolver can
            // validate, so it is allowed; only private ports are not exempt.
            ("https://engine.example:8443/other", true),
            ("https://127.0.0.1/secret", false),
            ("https://169.254.169.254/latest/meta-data/", false),
            ("http://10.1.2.3/admin", false),
            ("http://localhost:8080/", false),
            ("http://[::1]/", false),
            ("file:///etc/passwd", false),
        ] {
            let target = reqwest::Url::parse(target).unwrap();
            assert_eq!(
                allowed_by_default(Some(&engine), &target),
                expected,
                "{target}"
            );
        }
        // A configured private endpoint keeps working while the redirect stays
        // on its own origin, but a hop onto another loopback port is another
        // service and is refused.
        let private = reqwest::Url::parse("http://127.0.0.1:8080/api").unwrap();
        assert!(allowed_by_default(
            Some(&private),
            &reqwest::Url::parse("http://127.0.0.1:8080/api/v2").unwrap()
        ));
        assert!(!allowed_by_default(
            Some(&private),
            &reqwest::Url::parse("http://127.0.0.1:9090/admin").unwrap()
        ));
    }

    #[tokio::test]
    async fn engine_redirects_to_private_targets_are_refused() {
        use axum::Router;
        use axum::response::Redirect;

        // The engine answers 302 onto a host that is not its own. The client
        // has to refuse the hop before it connects anywhere.
        let app =
            Router::new().fallback(|| async { Redirect::temporary("http://10.255.255.1/secret") });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let network = Network::from_settings(&Settings::defaults()).unwrap();
        let refused = network
            .fetch(
                EngineRequest::get(format!("http://{addr}/search")),
                Duration::from_secs(5),
                None,
                None,
            )
            .await;
        server.abort();
        let message = match refused {
            Err(NetworkError::Transport(message)) => message,
            other => panic!("the redirect has to be refused: {other:?}"),
        };
        assert!(message.contains("redirect"), "{message}");
    }

    #[tokio::test]
    async fn engine_bodies_are_cut_at_the_engine_limit() {
        use axum::Router;

        let app = Router::new().fallback(|| async { "A".repeat(ENGINE_MAX_BODY_BYTES + 1) });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let network = Network::from_settings(&Settings::defaults()).unwrap();
        let result = network
            .fetch(
                EngineRequest::get(format!("http://{addr}/search")),
                Duration::from_secs(10),
                None,
                None,
            )
            .await;
        server.abort();
        assert!(
            matches!(result, Err(NetworkError::TooLarge(ENGINE_MAX_BODY_BYTES))),
            "{result:?}"
        );
    }
    #[test]
    fn only_enabled_engine_hosts_are_exempt() {
        let mut settings = crate::settings::Settings::defaults();
        let mut primary =
            crate::settings::EngineConfig::new("self hosted", "json_engine", "sh", &["general"]);
        primary.base_url = Some("https://Search.Internal./api".into());
        let mut templated =
            crate::settings::EngineConfig::new("templated", "json_engine", "tp", &["general"]);
        templated.search_url = Some("http://engine.lan:8080/search?q={query}&p={pageno}".into());
        let mut disabled =
            crate::settings::EngineConfig::new("disabled", "json_engine", "dis", &["general"]);
        disabled.base_url = Some("http://off.internal/".into());
        disabled.disabled = Some(true);
        settings.engines = vec![primary, templated, disabled];

        let hosts = configured_engine_hosts(&settings);
        assert!(hosts.contains(&"search.internal".to_string()), "{hosts:?}");
        assert!(hosts.contains(&"engine.lan".to_string()), "{hosts:?}");
        assert!(
            !hosts.contains(&"off.internal".to_string()),
            "disabled engines are not exempt: {hosts:?}"
        );
    }

    #[test]
    fn redirects_crossing_origins_are_restricted() {
        use std::collections::BTreeSet;
        let engine = reqwest::Url::parse("https://engine.example/search").unwrap();
        let same = reqwest::Url::parse("https://engine.example/next").unwrap();
        let public = reqwest::Url::parse("https://other.example/next").unwrap();
        let trusted = reqwest::Url::parse("http://engine.lan/search").unwrap();
        let mut hosts = BTreeSet::new();
        hosts.insert("engine.lan".to_string());

        assert!(redirect_allowed(Some(&engine), &same, &hosts));
        assert!(redirect_allowed(Some(&engine), &public, &hosts));
        assert!(
            !redirect_allowed(Some(&engine), &trusted, &hosts),
            "another configured engine is not a redirect target"
        );
    }

    #[tokio::test]
    async fn cross_origin_redirect_rebuilds_headers_dropping_custom_and_revalidation_headers() {
        use axum::Router;
        use axum::http::HeaderMap;
        use axum::response::Redirect;
        use axum::routing::get;
        use std::sync::{Arc, Mutex};

        let first_headers = Arc::new(Mutex::new(HeaderMap::new()));
        let second_headers = Arc::new(Mutex::new(HeaderMap::new()));
        let seen_first = Arc::clone(&first_headers);
        let seen_second = Arc::clone(&second_headers);

        let listener_b = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr_b = listener_b.local_addr().unwrap();
        let target_url = format!("http://origin-b.test:{}/target", addr_b.port());
        let app_b = Router::new().route(
            "/target",
            get(move |headers: HeaderMap| {
                let seen_second = Arc::clone(&seen_second);
                async move {
                    *seen_second.lock().unwrap() = headers;
                    "ok"
                }
            }),
        );
        let server_b = tokio::spawn(async move {
            axum::serve(listener_b, app_b).await.unwrap();
        });

        let listener_a = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr_a = listener_a.local_addr().unwrap();
        let app_a = Router::new().route(
            "/start",
            get(move |headers: HeaderMap| {
                let seen_first = Arc::clone(&seen_first);
                let target_url = target_url.clone();
                async move {
                    *seen_first.lock().unwrap() = headers;
                    Redirect::temporary(&target_url)
                }
            }),
        );
        let server_a = tokio::spawn(async move {
            axum::serve(listener_a, app_a).await.unwrap();
        });

        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .resolve("origin-a.test", addr_a)
            .resolve("origin-b.test", addr_b)
            .build()
            .unwrap();
        let network = Network::from_settings(&Settings::defaults()).unwrap();
        let request = EngineRequest::get(format!("http://origin-a.test:{}/start", addr_a.port()))
            .header("X-API-Key", "secret-key")
            .header("Authorization", "Bearer token")
            .cookie("sid", "abc");
        let revalidation = Revalidation {
            etag: Some("\"v1\"".into()),
            last_modified: Some("Wed, 01 Jan 2025 00:00:00 GMT".into()),
        };

        let (response, chain) = network
            .send(client, &request, Duration::from_secs(5), None, Some(&revalidation))
            .await
            .unwrap();
        server_a.abort();
        server_b.abort();

        assert_eq!(response.status, 200);
        assert_eq!(chain.len(), 2);

        let h1 = first_headers.lock().unwrap();
        assert_eq!(h1.get("x-api-key").and_then(|v| v.to_str().ok()), Some("secret-key"));
        assert_eq!(h1.get(reqwest::header::IF_NONE_MATCH).and_then(|v| v.to_str().ok()), Some("\"v1\""));

        let h2 = second_headers.lock().unwrap();
        assert!(!h2.contains_key("x-api-key"), "X-API-Key leaked across origins: {h2:?}");
        assert!(!h2.contains_key(reqwest::header::AUTHORIZATION));
        assert!(!h2.contains_key(reqwest::header::COOKIE));
        assert!(!h2.contains_key(reqwest::header::IF_NONE_MATCH));
        assert!(!h2.contains_key(reqwest::header::IF_MODIFIED_SINCE));
        assert!(h2.contains_key(reqwest::header::USER_AGENT));
    }

    /// The redirect rule with no configured engine hosts.
    fn allowed_by_default(previous: Option<&reqwest::Url>, target: &reqwest::Url) -> bool {
        redirect_allowed(previous, target, &std::collections::BTreeSet::new())
    }
}
