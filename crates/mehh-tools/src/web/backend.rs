//! Mehhsearch-backed search/research backends: settings hardening, the
//! destination-policy adapter, response classification, and the search
//! memo + single-flight wrapper ported from the legacy router.

use std::collections::HashMap;
use std::hash::Hash;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use futures::future::BoxFuture;
use mehh_ai::http_safety::{check_url_host_policy, DnsPolicy};
use mehhsearch::aggregator::{SearchRequest, SearchResponse, Searcher};
use mehhsearch::network::{DestinationPolicy, DestinationPolicySlot};
use mehhsearch::research::{CancelHandle, EventSink, ResearchEvent, ResearchRequest, execute};
use mehhsearch::settings::{FetchProvider, PageRendererFallback, Profile, Settings};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use super::types::{ProgressFn, SearchHit};
use super::UrlPolicyChecker;

const SEARCH_MEMO_TTL: Duration = Duration::from_secs(15 * 60);
const SEARCH_MEMO_MAX_ENTRIES: usize = 128;
// Single-flight worker timeout floor/ceiling: a short-timeout leader still
// gets a usable window and extreme workers stay bounded; a follower whose
// own deadline outlives the worker result re-joins on a fresh worker (see
// `search`) instead of inheriting the leader's cap.
const SINGLE_FLIGHT_WORKER_FLOOR: Duration = Duration::from_secs(60);
const SINGLE_FLIGHT_WORKER_CEILING: Duration = Duration::from_secs(300);
const RESEARCH_TOKEN_CAP: usize = 16_000;
const RESEARCH_DEPTH: u8 = 2;
const RESEARCH_CANCEL_GRACE: Duration = Duration::from_millis(250);

// NOTE: Tokio task-locals do not cross `JoinSet::spawn` (`official_sites`).
// `hardened_settings` forces `official_sites = false`, and `lookup_memo_allowed`
// fails closed whenever `destination_policy` is set with zero recorded URLs.
tokio::task_local! {
    static RECORDED_DESTINATIONS: Arc<Mutex<Vec<(reqwest::Url, bool)>>>;
}

/// Outcome of one backend search: normalized hits plus the engine
/// problems worth surfacing. Answers and corrections (answerers, the
/// unit-converter plugin) pass through untouched.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct BackendOutcome {
    pub hits: Vec<SearchHit>,
    pub unresponsive: Vec<String>,
    pub answers: Vec<String>,
    pub corrections: Vec<String>,
    /// True when served from the search memo instead of a fresh search.
    pub cached: bool,
}

/// Markdown research report plus the number of sources it gathered.
/// The markdown is raw: formatting/spill happens exactly once in the
/// `web_research` tool.
#[derive(Debug, Clone, PartialEq)]
pub struct ResearchOutcome {
    pub markdown: String,
    pub source_count: usize,
}

#[async_trait]
pub trait SearchBackend: Send + Sync {
    async fn search(
        &self,
        query: &str,
        max_results: usize,
        timeout: Duration,
        cancel: &CancellationToken,
        progress: &ProgressFn,
    ) -> Result<BackendOutcome, String>;
}

#[async_trait]
pub trait ResearchBackend: Send + Sync {
    async fn research(
        &self,
        query: &str,
        max_sources: usize,
        max_queries: usize,
        timeout: Duration,
        cancel: &CancellationToken,
        progress: &ProgressFn,
    ) -> Result<ResearchOutcome, String>;
}

/// Deduplicate hits by URL (first occurrence wins) and cap the count.
pub fn dedupe_truncate(hits: Vec<SearchHit>, max: usize) -> Vec<SearchHit> {
    if max == 0 {
        return Vec::new();
    }
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for hit in hits {
        if seen.insert(hit.url.clone()) {
            out.push(hit);
            if out.len() >= max {
                break;
            }
        }
    }
    out
}

/// Classify a raw engine response into a backend outcome.
///
/// - `error` set, or zero engines attempted (including bang-redirect-only
///   responses), or every attempted engine unresponsive -> `Err`.
/// - At least one engine answered, even with zero hits -> `Ok` (empty).
/// - Otherwise `Ok` with deduplicated hits; answers/corrections carried
///   through untouched.
pub fn classify_response(resp: &SearchResponse) -> Result<BackendOutcome, String> {
    if let Some(error) = &resp.error {
        return Err(error.clone());
    }
    let attempted = resp.engines.len();
    if attempted == 0 {
        return Err("mehhsearch attempted no engines".to_string());
    }
    let unresponsive: Vec<String> = resp
        .unresponsive_engines
        .iter()
        .map(|engine| engine.engine.clone())
        .collect();
    if unresponsive.len() >= attempted {
        return Err(format!(
            "mehhsearch engines unavailable: {}",
            unresponsive.join(", ")
        ));
    }
    let hits = resp
        .results
        .iter()
        .map(|result| SearchHit {
            url: result.url.clone(),
            title: (!result.title.trim().is_empty()).then(|| result.title.clone()),
            published: result.published_date.clone(),
            content: (!result.content.trim().is_empty()).then(|| result.content.clone()),
        })
        .collect();
    Ok(BackendOutcome {
        hits: dedupe_truncate(hits, usize::MAX),
        unresponsive,
        answers: resp.answers.clone(),
        corrections: resp.corrections.clone(),
        cached: false,
    })
}

/// Production destination policy for the engine funnel: public-only host
/// policy plus the live [`UrlPolicyChecker`] (sandbox rules and friends),
/// failing closed on any error. Initial URLs dispatch to `check_url`,
/// redirect hops to `check_redirect_url`.
pub struct AdapterDestinationPolicy {
    dns_policy: DnsPolicy,
    checker: Option<Arc<dyn UrlPolicyChecker>>,
}

impl AdapterDestinationPolicy {
    pub fn new(dns_policy: DnsPolicy, checker: Option<Arc<dyn UrlPolicyChecker>>) -> Self {
        Self { dns_policy, checker }
    }
}

impl DestinationPolicy for AdapterDestinationPolicy {
    fn check<'a>(
        &'a self,
        url: &'a reqwest::Url,
        is_redirect: bool,
    ) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async move {
            check_url_host_policy(self.dns_policy, url)?;
            if let Some(checker) = &self.checker {
                if is_redirect {
                    checker.check_redirect_url(url.as_str()).await?;
                } else {
                    checker.check_url(url.as_str()).await?;
                }
            }
            let _ = RECORDED_DESTINATIONS.try_with(|recorded| {
                mehh_ai::lock_recover(recorded).push((url.clone(), is_redirect));
            });
            Ok(())
        })
    }
}

/// Apply the embedded hardening profile to operator settings. The result
/// is the only settings shape the production backends ever run with:
/// no local indexes, no official-site lookups or embeddings, direct
/// fetching only, engine hosts untrusted, no proxies, memory response
/// cache, static renderer fallback, deep pages on, and no LLM research
/// planner (the deterministic pipeline still runs evidence).
pub fn hardened_settings(
    mut settings: Settings,
    checker: Option<Arc<dyn UrlPolicyChecker>>,
) -> Settings {
    settings.search.local_index_path.clear();
    settings.search.wikipedia_index_path.clear();
    settings.search.official_sites = false;
    settings.search.embedding_url.clear();
    settings.fetch.provider = FetchProvider::Direct;
    settings.search.trust_engine_hosts = false;
    settings.search.raw_content_max_bytes = 5 * 1024 * 1024;
    settings.search.deep_pages = 2;
    settings.cache.backend = "memory".to_string();
    settings.search.page_renderer_fallback = PageRendererFallback::Static;
    settings.outgoing.proxies.clear();
    settings.outgoing.using_tor_proxy = false;
    for engine in &mut settings.engines {
        engine.proxy = None;
    }
    settings.research.enabled = false;
    settings.research.base_url.clear();
    settings.research.api_key.clear();
    settings.research.model.clear();
    settings.outgoing.destination_policy = Some(DestinationPolicySlot::new(Arc::new(
        AdapterDestinationPolicy::new(DnsPolicy::PublicOnly, checker),
    )));
    settings
}

/// Load the embedded operator settings: the explicit override path from
/// `MEHHSEARCH_SETTINGS_PATH` (or the legacy `SEARXNG_SETTINGS_PATH`
/// alias), laid over the standard profile.
pub fn load_embedded_settings() -> Result<Settings, String> {
    let path = Settings::path_from_env();
    Settings::load_profile(path.as_deref(), Profile::Standard).map_err(|e| e.to_string())
}

/// Search backend over a shared [`Searcher`], with the router's memo and
/// single-flight behavior: normalized-query memo (15-min TTL, 128
/// entries, empty outcomes never cached), concurrent identical calls
/// coalesce onto one engine search, and a follower's cancel or timeout
/// never disturbs the shared leader.
pub struct MehhsearchBackend {
    searcher: Arc<Searcher>,
    memo: Arc<Mutex<HashMap<MemoKey, MemoEntry>>>,
    in_flight: Arc<Mutex<HashMap<MemoKey, Arc<InFlightSlot>>>>,
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct MemoKey {
    normalized_query: String,
    max_results: usize,
}

struct MemoEntry {
    outcome: BackendOutcome,
    checked_destinations: Vec<(reqwest::Url, bool)>,
    inserted_at: Instant,
}

struct InFlightSlot {
    rx: watch::Receiver<Option<Result<BackendOutcome, String>>>,
    progress_rx: watch::Receiver<String>,
    waiters: AtomicUsize,
    worker_cancel: CancellationToken,
}

impl MehhsearchBackend {
    pub fn new(searcher: Arc<Searcher>) -> Self {
        Self {
            searcher,
            memo: Arc::new(Mutex::new(HashMap::new())),
            in_flight: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    async fn lookup_memo_allowed(&self, key: &MemoKey) -> Option<BackendOutcome> {
        let (outcome, destinations) = {
            let now = Instant::now();
            let mut memo = mehh_ai::lock_recover(&self.memo);
            match memo.get(key) {
                Some(entry) if now.duration_since(entry.inserted_at) < SEARCH_MEMO_TTL => {
                    (entry.outcome.clone(), entry.checked_destinations.clone())
                }
                Some(_) => {
                    memo.remove(key);
                    return None;
                }
                None => return None,
            }
        };
        if let Some(slot) = &self.searcher.settings.outgoing.destination_policy {
            if destinations.is_empty() {
                // Fail closed: never serve a memoized hit whose checked URLs were not captured.
                mehh_ai::lock_recover(&self.memo).remove(key);
                return None;
            }
            for (url, is_redirect) in &destinations {
                if slot.check(url, *is_redirect).await.is_err() {
                    mehh_ai::lock_recover(&self.memo).remove(key);
                    return None;
                }
            }
        }
        Some(outcome)
    }

    fn acquire_or_join(
        &self,
        key: MemoKey,
        query: String,
        max_results: usize,
        timeout: Duration,
    ) -> Arc<InFlightSlot> {
        {
            let mut map = mehh_ai::lock_recover(&self.in_flight);
            if let Some(existing) = map.get(&key) {
                if !existing.worker_cancel.is_cancelled() {
                    existing.waiters.fetch_add(1, Ordering::AcqRel);
                    return existing.clone();
                }
            }
            let (tx, rx) = watch::channel(None);
            let (progress_tx, progress_rx) = watch::channel(String::new());
            let worker_cancel = CancellationToken::new();
            let slot = Arc::new(InFlightSlot {
                rx,
                progress_rx,
                waiters: AtomicUsize::new(1),
                worker_cancel: worker_cancel.clone(),
            });
            map.insert(key.clone(), slot.clone());
            drop(map);

            let searcher = self.searcher.clone();
            let memo = self.memo.clone();
            let in_flight = self.in_flight.clone();
            let slot_for_worker = slot.clone();
            tokio::spawn(async move {
                let cleanup = WorkerCleanupGuard {
                    key: key.clone(),
                    slot: slot_for_worker,
                    in_flight,
                };
                let _ = progress_tx.send("Searching via Mehhsearch…".to_string());
                let worker_timeout = timeout
                    .max(SINGLE_FLIGHT_WORKER_FLOOR)
                    .min(SINGLE_FLIGHT_WORKER_CEILING);
                let result = run_search(
                    &searcher,
                    &query,
                    max_results,
                    worker_timeout,
                    &worker_cancel,
                )
                .await;
                let tx_result = match result {
                    Ok((mut outcome, checked_destinations)) => {
                        let _ = progress_tx.send(format!(
                            "Found {} result(s) via Mehhsearch",
                            outcome.hits.len()
                        ));
                        if !outcome.hits.is_empty() {
                            let mut fresh = outcome.clone();
                            store_memo_entry(&memo, key, &mut fresh, checked_destinations);
                        }
                        outcome.cached = false;
                        Ok(outcome)
                    }
                    Err(error) => Err(error),
                };
                drop(cleanup);
                let _ = tx.send(Some(tx_result));
            });
            slot
        }
    }
}

fn store_memo_entry(
    memo: &Arc<Mutex<HashMap<MemoKey, MemoEntry>>>,
    key: MemoKey,
    outcome: &mut BackendOutcome,
    checked_destinations: Vec<(reqwest::Url, bool)>,
) {
    outcome.cached = false;
    let now = Instant::now();
    let mut guard = mehh_ai::lock_recover(memo);
    guard.retain(|_, entry| now.duration_since(entry.inserted_at) < SEARCH_MEMO_TTL);
    if !guard.contains_key(&key) && guard.len() >= SEARCH_MEMO_MAX_ENTRIES {
        if let Some(oldest) = guard
            .iter()
            .min_by_key(|(_, entry)| entry.inserted_at)
            .map(|(k, _)| k.clone())
        {
            guard.remove(&oldest);
        }
    }
    guard.insert(
        key,
        MemoEntry {
            outcome: outcome.clone(),
            checked_destinations,
            inserted_at: now,
        },
    );
}

struct WaiterGuard {
    key: MemoKey,
    slot: Arc<InFlightSlot>,
    in_flight: Arc<Mutex<HashMap<MemoKey, Arc<InFlightSlot>>>>,
}

impl Drop for WaiterGuard {
    fn drop(&mut self) {
        let mut map = mehh_ai::lock_recover(&self.in_flight);
        let prev = self.slot.waiters.fetch_sub(1, Ordering::AcqRel);
        if prev == 1 {
            self.slot.worker_cancel.cancel();
            if map
                .get(&self.key)
                .is_some_and(|entry| Arc::ptr_eq(entry, &self.slot))
            {
                map.remove(&self.key);
            }
        }
    }
}

struct WorkerCleanupGuard {
    key: MemoKey,
    slot: Arc<InFlightSlot>,
    in_flight: Arc<Mutex<HashMap<MemoKey, Arc<InFlightSlot>>>>,
}

impl Drop for WorkerCleanupGuard {
    fn drop(&mut self) {
        let mut map = mehh_ai::lock_recover(&self.in_flight);
        if map
            .get(&self.key)
            .is_some_and(|entry| Arc::ptr_eq(entry, &self.slot))
        {
            map.remove(&self.key);
        }
    }
}

fn emit_progress_if_new(
    progress_rx: &mut watch::Receiver<String>,
    last: &mut String,
    progress: &ProgressFn,
) {
    let borrowed = progress_rx.borrow_and_update();
    if !borrowed.is_empty() && borrowed.as_str() != last.as_str() {
        last.clear();
        last.push_str(&borrowed);
        drop(borrowed);
        progress(last);
    }
}

async fn run_search(
    searcher: &Searcher,
    query: &str,
    max_results: usize,
    timeout: Duration,
    cancel: &CancellationToken,
) -> Result<(BackendOutcome, Vec<(reqwest::Url, bool)>), String> {
    let parsed = mehhsearch::Query::parse(query, &searcher.registry, &[]);
    let mut request = SearchRequest::new(parsed);
    request.max_results = Some(max_results);
    request.timeout_limit = Some(timeout.as_secs_f64());
    let recorded = Arc::new(Mutex::new(Vec::new()));
    // `Searcher::search` takes no cancel token; bound it ourselves.
    let response = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err("cancelled".to_string()),
        _ = tokio::time::sleep(timeout) => return Err("timed out".to_string()),
        response = RECORDED_DESTINATIONS.scope(recorded.clone(), searcher.search(request)) => response,
    };
    let mut outcome = classify_response(&response)?;
    outcome.hits = dedupe_truncate(outcome.hits, max_results);
    let mut checked_destinations = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for entry in mehh_ai::lock_recover(&recorded).drain(..) {
        if seen.insert((entry.0.as_str().to_string(), entry.1)) {
            checked_destinations.push(entry);
        }
    }
    Ok((outcome, checked_destinations))
}

fn normalize_query(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for word in raw.split_whitespace() {
        if !out.is_empty() {
            out.push(' ');
        }
        if word.bytes().all(|b| !b.is_ascii_uppercase()) && word.is_ascii() {
            out.push_str(word);
        } else {
            for ch in word.chars() {
                for lc in ch.to_lowercase() {
                    out.push(lc);
                }
            }
        }
    }
    out
}

#[async_trait]
impl SearchBackend for MehhsearchBackend {
    async fn search(
        &self,
        query: &str,
        max_results: usize,
        timeout: Duration,
        cancel: &CancellationToken,
        progress: &ProgressFn,
    ) -> Result<BackendOutcome, String> {
        if cancel.is_cancelled() {
            return Err("cancelled".to_string());
        }
        let key = MemoKey {
            normalized_query: normalize_query(query),
            max_results,
        };
        let deadline = tokio::time::Instant::now() + timeout;
        let memo_hit = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err("cancelled".to_string()),
            _ = tokio::time::sleep_until(deadline) => return Err("timed out".to_string()),
            hit = self.lookup_memo_allowed(&key) => hit,
        };
        if let Some(mut hit) = memo_hit {
            // Memo hits are progress-silent, matching the legacy router.
            hit.cached = true;
            return Ok(hit);
        }

        let mut slot =
            self.acquire_or_join(key.clone(), query.to_string(), max_results, timeout);
        let mut _guard = WaiterGuard {
            key: key.clone(),
            slot: slot.clone(),
            in_flight: self.in_flight.clone(),
        };

        let mut rejoins = 0u8;
        const MAX_TIMEOUT_REJOINS: u8 = 2;
        loop {
            let mut rx = slot.rx.clone();
            let mut progress_rx = slot.progress_rx.clone();
            let mut progress_open = true;
            let mut last_progress = String::new();
            let sleep = tokio::time::sleep_until(deadline);
            tokio::pin!(sleep);
            let result = loop {
                emit_progress_if_new(&mut progress_rx, &mut last_progress, progress);
                if let Some(result) = rx.borrow_and_update().clone() {
                    break result;
                }
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return Err("cancelled".to_string()),
                    _ = &mut sleep => return Err("timed out".to_string()),
                    changed = progress_rx.changed(), if progress_open => {
                        emit_progress_if_new(&mut progress_rx, &mut last_progress, progress);
                        if changed.is_err() {
                            progress_open = false;
                        }
                    }
                    changed = rx.changed() => {
                        if changed.is_err() {
                            emit_progress_if_new(&mut progress_rx, &mut last_progress, progress);
                            if let Some(result) = rx.borrow().clone() {
                                break result;
                            }
                            return Err("mehhsearch search task terminated unexpectedly".to_string());
                        }
                    }
                }
            };
            // The shared worker runs under its leader's floored/ceiled
            // timeout; a follower whose own deadline is still ahead re-joins
            // on a fresh worker instead of inheriting that cap.
            if result == Err("timed out".to_string())
                && rejoins < MAX_TIMEOUT_REJOINS
                && !cancel.is_cancelled()
                && tokio::time::Instant::now() < deadline
            {
                rejoins = rejoins.saturating_add(1);
                let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                slot = self.acquire_or_join(
                    key.clone(),
                    query.to_string(),
                    max_results,
                    remaining,
                );
                _guard = WaiterGuard {
                    key: key.clone(),
                    slot: slot.clone(),
                    in_flight: self.in_flight.clone(),
                };
                continue;
            }
            return result;
        }
    }
}

/// Error-stub search backend: carries the settings/searcher build failure
/// reason so every search call fails with it instead of silently working.
pub struct ErrorSearchBackend {
    reason: String,
}

impl ErrorSearchBackend {
    pub fn new(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
        }
    }
}

#[async_trait]
impl SearchBackend for ErrorSearchBackend {
    async fn search(
        &self,
        _query: &str,
        _max_results: usize,
        _timeout: Duration,
        _cancel: &CancellationToken,
        _progress: &ProgressFn,
    ) -> Result<BackendOutcome, String> {
        Err(self.reason.clone())
    }
}

/// Error-stub research backend, twin of [`ErrorSearchBackend`].
pub struct ErrorResearchBackend {
    reason: String,
}

impl ErrorResearchBackend {
    pub fn new(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
        }
    }
}

#[async_trait]
impl ResearchBackend for ErrorResearchBackend {
    async fn research(
        &self,
        _query: &str,
        _max_sources: usize,
        _max_queries: usize,
        _timeout: Duration,
        _cancel: &CancellationToken,
        _progress: &ProgressFn,
    ) -> Result<ResearchOutcome, String> {
        Err(self.reason.clone())
    }
}

/// Research backend over the engine's deterministic research pipeline.
/// The LLM planner stays disabled by the hardened settings; evidence is
/// always produced at depth 2 across the clamped source/query bounds.
pub struct MehhsearchResearchBackend {
    searcher: Arc<Searcher>,
}

impl MehhsearchResearchBackend {
    pub fn new(searcher: Arc<Searcher>) -> Self {
        Self { searcher }
    }
}

#[async_trait]
impl ResearchBackend for MehhsearchResearchBackend {
    async fn research(
        &self,
        query: &str,
        max_sources: usize,
        max_queries: usize,
        timeout: Duration,
        cancel: &CancellationToken,
        progress: &ProgressFn,
    ) -> Result<ResearchOutcome, String> {
        if cancel.is_cancelled() {
            return Err("cancelled".to_string());
        }
        let deadline = tokio::time::Instant::now() + timeout;
        // Wait for a research slot up to the deadline or cancellation instead of failing
        // instant-busy: concurrent research calls are legitimate.
        let acquire_fut = self.searcher.research_slots.clone().acquire_owned();
        let permit = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err("cancelled".to_string()),
            _ = tokio::time::sleep_until(deadline) => return Err("timed out".to_string()),
            res = acquire_fut => match res {
                Ok(permit) => permit,
                Err(_) => return Err("mehhsearch research slots closed".to_string()),
            },
        };
        let _permit = permit;

        let research_settings = &self.searcher.settings.research;
        let engine_cap = if research_settings.deadline == 0 {
            timeout.as_secs()
        } else {
            research_settings.deadline.min(timeout.as_secs())
        };
        let options = ResearchRequest {
            question: query.to_string(),
            max_queries: Some(max_queries.clamp(1, 8)),
            max_sources: Some(max_sources.clamp(1, 20)),
            depth: Some(RESEARCH_DEPTH),
            include_evidence: Some(true),
            timeout_secs: Some(engine_cap.max(1)),
            max_tokens: Some(RESEARCH_TOKEN_CAP),
            ..Default::default()
        }
        .resolve(research_settings)
        .map_err(|error| error.to_string())?;

        let (handle, token) = CancelHandle::new();
        let (tx, mut events) = tokio::sync::mpsc::channel(64);
        let mut exec = Box::pin(execute(
            &self.searcher,
            &options,
            token,
            EventSink::new(tx),
        ));
        let sleep = tokio::time::sleep_until(deadline);
        tokio::pin!(sleep);
        let grace_sleep = tokio::time::sleep(Duration::ZERO);
        tokio::pin!(grace_sleep);
        let mut deadline_fired = false;
        let mut events_open = true;
        let report = loop {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    handle.cancel();
                    return Err("cancelled".to_string());
                }
                _ = &mut sleep, if !deadline_fired => {
                    deadline_fired = true;
                    handle.cancel();
                    grace_sleep.as_mut().reset(tokio::time::Instant::now() + RESEARCH_CANCEL_GRACE);
                }
                _ = &mut grace_sleep, if deadline_fired => {
                    return Err("timed out".to_string());
                }
                event = events.recv(), if events_open => {
                    match event {
                        Some(ResearchEvent::Stage { stage: _, name, state }) => {
                            progress(&format!("Research {name}: {state:?}"));
                        }
                        None => events_open = false,
                        Some(_) => {}
                    }
                }
                report = &mut exec => break report,
            }
        };

        if deadline_fired && report.sources.is_empty() {
            return Err("timed out".to_string());
        }
        Ok(ResearchOutcome {
            markdown: render_report_markdown(&report),
            source_count: report.sources.len(),
        })
    }
}

/// Render the raw markdown report: findings (synthesis when present,
/// otherwise per-source quoted bullets), the source list, and any
/// warnings. Returned unformatted; the tool formats exactly once.
fn render_report_markdown(report: &mehhsearch::research::ResearchReport) -> String {
    let mut out = String::new();
    out.push_str(&format!("# Research: {}\n\n", report.question));
    if report.status != mehhsearch::research::ResearchStatus::Complete
        || report.truncated
        || report.budget_usage.budget_exhausted
    {
        let status_label = match report.status {
            mehhsearch::research::ResearchStatus::Complete => "partial",
            mehhsearch::research::ResearchStatus::Partial => "partial",
            mehhsearch::research::ResearchStatus::Cancelled => "cancelled",
        };
        let reason = report
            .stop_reason
            .as_deref()
            .filter(|r| !r.trim().is_empty())
            .or_else(|| report.budget_usage.budget_exhausted.then_some("budget_exhausted"))
            .or_else(|| report.truncated.then_some("truncated"));
        match reason {
            Some(reason) => out.push_str(&format!(
                "> Status: {status_label} (stopped due to: {reason}) — results may be incomplete.\n\n"
            )),
            None => out.push_str(&format!(
                "> Status: {status_label} — results may be incomplete.\n\n"
            )),
        }
    }
    out.push_str("## Findings\n\n");
    match report.report.as_deref().filter(|text| !text.trim().is_empty()) {
        Some(text) => {
            out.push_str(text.trim());
            out.push('\n');
        }
        None => {
            for source in &report.sources {
                let quote = report
                    .evidence
                    .as_ref()
                    .and_then(|evidence| {
                        evidence
                            .quotes
                            .iter()
                            .find(|quote| quote.source_id == source.source_id)
                    })
                    .map(|quote| quote.quote.as_str());
                let excerpt = match quote {
                    Some(quote) => quote.to_string(),
                    None => {
                        let mut excerpt = String::with_capacity(284);
                        let mut count = 0usize;
                        let mut truncated = false;
                        'words: for word in source.content.split_whitespace() {
                            if count > 0 {
                                if count >= 280 {
                                    truncated = true;
                                    break;
                                }
                                excerpt.push(' ');
                                count += 1;
                            }
                            for ch in word.chars() {
                                if count >= 280 {
                                    truncated = true;
                                    break 'words;
                                }
                                excerpt.push(ch);
                                count += 1;
                            }
                        }
                        if truncated {
                            excerpt.push('…');
                        }
                        excerpt
                    }
                };
                out.push_str(&format!(
                    "- [{}] {} ({}): {}\n",
                    source.source_id, source.title, source.url, excerpt
                ));
            }
        }
    }
    out.push_str("\n## Sources\n\n");
    for source in &report.sources {
        out.push_str(&format!(
            "- [{}] {} — {}\n",
            source.source_id, source.title, source.url
        ));
    }
    if !report.warnings.is_empty() {
        out.push_str("\n## Warnings\n\n");
        for warning in &report.warnings {
            out.push_str(&format!("- {warning}\n"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use mehhsearch::results::UnresponsiveEngine;
    use mehhsearch::settings::EngineConfig;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn response_with(
        engines: &[&str],
        unresponsive: &[&str],
        results: Vec<mehhsearch::results::SearchResult>,
    ) -> SearchResponse {
        let registry = mehhsearch::engine::EngineRegistry::default();
        let query = mehhsearch::Query::parse("rust", &registry, &[]);
        let mut response = SearchResponse::new(&query);
        response.engines = engines.iter().map(|e| e.to_string()).collect();
        response.unresponsive_engines = unresponsive
            .iter()
            .map(|engine| UnresponsiveEngine {
                engine: engine.to_string(),
                error_type: "access denied".to_string(),
                suspended: false,
            })
            .collect();
        response.results = results;
        response
    }

    fn hit(url: &str) -> SearchHit {
        SearchHit {
            url: url.to_string(),
            title: None,
            published: None,
            content: None,
        }
    }

    #[test]
    fn classify_table() {
        // Explicit request error wins.
        let mut resp = response_with(&["a"], &[], vec![]);
        resp.error = Some("boom".to_string());
        assert_eq!(classify_response(&resp).unwrap_err(), "boom");

        // Zero attempted engines (incl. bang redirect-only) is an error.
        let resp = response_with(&[], &[], vec![]);
        assert!(classify_response(&resp).is_err());

        // Every attempted engine unresponsive is an error.
        let resp = response_with(&["a"], &["a"], vec![]);
        assert!(classify_response(&resp).is_err());

        // One success with zero hits is Ok(empty).
        let resp = response_with(&["a"], &[], vec![]);
        let outcome = classify_response(&resp).unwrap();
        assert!(outcome.hits.is_empty());
        assert!(outcome.unresponsive.is_empty());

        // Partial failure keeps hits, answers, corrections, names.
        let mut result = mehhsearch::results::SearchResult::new(
            "https://example.com/a".to_string(),
            "A".to_string(),
        );
        result.content = "snippet".to_string();
        result.published_date = Some("2024-01-01".to_string());
        let mut resp = response_with(&["a", "b"], &["b"], vec![result]);
        resp.answers = vec!["42".to_string()];
        resp.corrections = vec!["did you mean rust".to_string()];
        let outcome = classify_response(&resp).unwrap();
        assert_eq!(outcome.hits.len(), 1);
        assert_eq!(outcome.hits[0].url, "https://example.com/a");
        assert_eq!(outcome.hits[0].title.as_deref(), Some("A"));
        assert_eq!(outcome.hits[0].published.as_deref(), Some("2024-01-01"));
        assert_eq!(outcome.hits[0].content.as_deref(), Some("snippet"));
        assert_eq!(outcome.unresponsive, ["b"]);
        assert_eq!(outcome.answers, ["42"]);
        assert_eq!(outcome.corrections, ["did you mean rust"]);
        assert!(!outcome.cached);
    }

    #[test]
    fn dedupe_truncate_preserves_order_and_caps() {
        let hits = vec![
            hit("https://example.com/1"),
            hit("https://example.com/2"),
            hit("https://example.com/1"),
            hit("https://example.com/3"),
        ];
        assert_eq!(
            dedupe_truncate(hits.clone(), 10),
            vec![
                hit("https://example.com/1"),
                hit("https://example.com/2"),
                hit("https://example.com/3"),
            ]
        );
        assert_eq!(dedupe_truncate(hits, 2).len(), 2);
    }

    #[test]
    fn hardened_settings_pin_the_embedded_profile() {
        let mut settings = Settings::defaults();
        settings.search.local_index_path = "index-docs".to_string();
        settings.search.wikipedia_index_path = "index-wikipedia".to_string();
        settings.search.official_sites = true;
        settings.search.embedding_url = "http://127.0.0.1:9/embed".to_string();
        settings.fetch.provider = FetchProvider::DeepSeek;
        settings.search.trust_engine_hosts = true;
        settings.search.raw_content_max_bytes = 1024;
        settings.search.deep_pages = 0;
        settings.cache.backend = "valkey".to_string();
        settings.outgoing
            .proxies
            .insert("http".to_string(), "http://127.0.0.1:8080".to_string());
        settings.engines[0].proxy = Some("http://127.0.0.1:8080".to_string());
        settings.research.enabled = true;
        settings.research.base_url = "http://127.0.0.1:9".to_string();
        settings.research.api_key = "secret".to_string();
        settings.research.model = "some-model".to_string();

        let hardened = hardened_settings(settings, None);
        assert!(hardened.search.local_index_path.is_empty());
        assert!(hardened.search.wikipedia_index_path.is_empty());
        assert!(!hardened.search.official_sites);
        assert!(hardened.search.embedding_url.is_empty());
        assert_eq!(hardened.fetch.provider, FetchProvider::Direct);
        assert!(!hardened.search.trust_engine_hosts);
        assert_eq!(hardened.search.raw_content_max_bytes, 5 * 1024 * 1024);
        assert_eq!(hardened.search.deep_pages, 2);
        assert_eq!(hardened.cache.backend, "memory");
        assert_eq!(
            hardened.search.page_renderer_fallback,
            PageRendererFallback::Static
        );
        assert!(hardened.outgoing.proxies.is_empty());
        assert!(!hardened.outgoing.using_tor_proxy);
        assert!(hardened.engines.iter().all(|e| e.proxy.is_none()));
        assert!(!hardened.research.enabled);
        assert!(hardened.research.base_url.is_empty());
        assert!(hardened.research.api_key.is_empty());
        assert!(hardened.research.model.is_empty());
        assert!(hardened.outgoing.destination_policy.is_some());
    }

    // --- loopback engine server (raw HTTP/1.1, one response per accept) ---

    async fn spawn_engine_server(delay: Duration) -> (String, Arc<AtomicUsize>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = calls.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                seen.fetch_add(1, Ordering::Relaxed);
                let delay = delay;
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let _ = socket.read(&mut buf).await;
                    if !delay.is_zero() {
                        tokio::time::sleep(delay).await;
                    }
                    let body = r#"[{"url":"https://example.com/one","title":[{"value":"One"}],"extract":[{"value":"First"}]},{"url":"https://example.com/two","title":[{"value":"Two"}],"extract":[{"value":"Second"}]}]"#;
                    let response = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = socket.write_all(response.as_bytes()).await;
                });
            }
        });
        (format!("http://{address}"), calls)
    }

    fn loopback_settings(base_url: &str, policy: DnsPolicy) -> Settings {
        let mut settings = Settings::defaults();
        settings.search.wikipedia_index_path.clear();
        settings.search.local_index_path.clear();
        settings.search.site_scoped_retry = false;
        settings.search.autocomplete = "none".into();
        settings.search.embedding_url.clear();
        settings.server.secret_key = "test".into();
        let mut engine = EngineConfig::new("mwmbl", "mwmbl", "mwm", &["general"]);
        engine.base_url = Some(format!("{base_url}/api/v1"));
        settings.engines = vec![engine];
        settings.outgoing.destination_policy = Some(DestinationPolicySlot::new(Arc::new(
            AdapterDestinationPolicy::new(policy, None),
        )));
        settings
    }

    fn collector() -> (Arc<Mutex<Vec<String>>>, Arc<ProgressFn>) {
        let messages = Arc::new(Mutex::new(Vec::new()));
        let seen = messages.clone();
        let progress: Arc<ProgressFn> = Arc::new(move |msg: &str| {
            seen.lock().unwrap().push(msg.to_string());
        });
        (messages, progress)
    }

    #[tokio::test]
    async fn production_policy_blocks_loopback_engine_without_contacting_it() {
        let (base_url, calls) = spawn_engine_server(Duration::ZERO).await;
        let settings = loopback_settings(&base_url, DnsPolicy::PublicOnly);
        let backend = MehhsearchBackend::new(Arc::new(Searcher::new(settings).unwrap()));
        let (_messages, progress) = collector();
        let result = backend
            .search(
                "ownership",
                10,
                Duration::from_secs(5),
                &CancellationToken::new(),
                &*progress,
            )
            .await;
        assert!(result.is_err(), "{result:?}");
        assert_eq!(calls.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn memo_hit_skips_engine_and_is_progress_silent() {
        let (base_url, calls) = spawn_engine_server(Duration::ZERO).await;
        let settings = loopback_settings(&base_url, DnsPolicy::AllowPrivate);
        let backend = MehhsearchBackend::new(Arc::new(Searcher::new(settings).unwrap()));
        let (messages, progress) = collector();
        let first = backend
            .search(
                "Rust Ownership",
                10,
                Duration::from_secs(5),
                &CancellationToken::new(),
                &*progress,
            )
            .await
            .unwrap();
        assert!(!first.cached);
        assert_eq!(first.hits.len(), 2);
        assert_eq!(
            messages.lock().unwrap().clone(),
            [
                "Searching via Mehhsearch…",
                "Found 2 result(s) via Mehhsearch"
            ]
        );
        assert_eq!(calls.load(Ordering::Relaxed), 1);

        let (second_messages, progress2) = collector();
        let second = backend
            .search(
                "  rust   ownership ",
                10,
                Duration::from_secs(5),
                &CancellationToken::new(),
                &*progress2,
            )
            .await
            .unwrap();
        assert!(second.cached);
        assert_eq!(second.hits, first.hits);
        assert!(second_messages.lock().unwrap().is_empty());
        assert_eq!(calls.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn single_flight_coalesces_concurrent_identical_searches() {
        let (base_url, calls) = spawn_engine_server(Duration::from_millis(300)).await;
        let settings = loopback_settings(&base_url, DnsPolicy::AllowPrivate);
        let backend = Arc::new(MehhsearchBackend::new(Arc::new(
            Searcher::new(settings).unwrap(),
        )));
        let (_m1, p1) = collector();
        let (_m2, p2) = collector();
        let b1 = backend.clone();
        let first = tokio::spawn(async move {
            b1.search(
                "ownership",
                10,
                Duration::from_secs(5),
                &CancellationToken::new(),
                &*p1,
            )
            .await
        });
        let second = backend
            .search(
                "ownership",
                10,
                Duration::from_secs(5),
                &CancellationToken::new(),
                &*p2,
            )
            .await
            .unwrap();
        let first = first.await.unwrap().unwrap();
        assert_eq!(first.hits, second.hits);
        assert_eq!(calls.load(Ordering::Relaxed), 1);
    }

    struct TogglePolicyChecker {
        deny: std::sync::atomic::AtomicBool,
    }

    #[async_trait]
    impl UrlPolicyChecker for TogglePolicyChecker {
        async fn check_url(&self, _url: &str) -> Result<(), String> {
            if self.deny.load(Ordering::Acquire) {
                Err("blocked by tightened policy".to_string())
            } else {
                Ok(())
            }
        }
    }

    #[tokio::test]
    async fn memo_entry_is_evicted_when_policy_tightens_mid_session() {
        let (base_url, calls) = spawn_engine_server(Duration::ZERO).await;
        let checker = Arc::new(TogglePolicyChecker {
            deny: std::sync::atomic::AtomicBool::new(false),
        });
        let mut settings = loopback_settings(&base_url, DnsPolicy::AllowPrivate);
        settings.outgoing.destination_policy = Some(DestinationPolicySlot::new(Arc::new(
            AdapterDestinationPolicy::new(DnsPolicy::AllowPrivate, Some(checker.clone())),
        )));
        let backend = MehhsearchBackend::new(Arc::new(Searcher::new(settings).unwrap()));
        let (_m1, p1) = collector();
        let first = backend
            .search(
                "rust ownership",
                10,
                Duration::from_secs(5),
                &CancellationToken::new(),
                &*p1,
            )
            .await
            .unwrap();
        assert!(!first.cached);
        assert_eq!(first.hits.len(), 2);
        assert_eq!(calls.load(Ordering::Relaxed), 1);

        checker.deny.store(true, Ordering::Release);
        let (_m2, p2) = collector();
        let second = backend
            .search(
                "rust ownership",
                10,
                Duration::from_secs(5),
                &CancellationToken::new(),
                &*p2,
            )
            .await;
        assert!(
            second.is_err(),
            "tightened policy must not serve stale memo hit: {second:?}"
        );
        assert_eq!(
            calls.load(Ordering::Relaxed),
            1,
            "tightened policy must block re-search without contacting denied engine"
        );
    }

    #[tokio::test]
    async fn single_flight_follower_is_not_truncated_by_shorter_leader_timeout() {
        let (base_url, calls) = spawn_engine_server(Duration::from_millis(300)).await;
        let settings = loopback_settings(&base_url, DnsPolicy::AllowPrivate);
        let backend = Arc::new(MehhsearchBackend::new(Arc::new(
            Searcher::new(settings).unwrap(),
        )));
        let (_m1, p1) = collector();
        let (_m2, p2) = collector();
        let b1 = backend.clone();
        let leader = tokio::spawn(async move {
            b1.search(
                "ownership timeout",
                10,
                Duration::from_millis(80),
                &CancellationToken::new(),
                &*p1,
            )
            .await
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        let follower = backend
            .search(
                "ownership timeout",
                10,
                Duration::from_secs(5),
                &CancellationToken::new(),
                &*p2,
            )
            .await;
        let leader_res = leader.await.unwrap();
        assert!(
            leader_res.is_err(),
            "leader with 80ms timeout must time out: {leader_res:?}"
        );
        let follower_outcome = follower.expect("follower with 5s timeout must succeed");
        assert_eq!(follower_outcome.hits.len(), 2);
        assert_eq!(calls.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn memo_policy_check_respects_timeout_and_cancellation() {
        struct SlowPolicyChecker;
        #[async_trait]
        impl UrlPolicyChecker for SlowPolicyChecker {
            async fn check_url(&self, _url: &str) -> Result<(), String> {
                tokio::time::sleep(Duration::from_secs(5)).await;
                Ok(())
            }
        }

        let (base_url, _calls) = spawn_engine_server(Duration::ZERO).await;
        let mut settings = loopback_settings(&base_url, DnsPolicy::AllowPrivate);
        settings.outgoing.destination_policy = Some(DestinationPolicySlot::new(Arc::new(
            AdapterDestinationPolicy::new(DnsPolicy::AllowPrivate, Some(Arc::new(SlowPolicyChecker))),
        )));
        let backend = MehhsearchBackend::new(Arc::new(Searcher::new(settings).unwrap()));
        let key = MemoKey {
            normalized_query: normalize_query("slow memo"),
            max_results: 10,
        };
        let mut outcome = BackendOutcome::default();
        store_memo_entry(
            &backend.memo,
            key,
            &mut outcome,
            vec![(reqwest::Url::parse(&base_url).unwrap(), false)],
        );

        let (_m1, p1) = collector();
        let err = backend
            .search(
                "slow memo",
                10,
                Duration::from_millis(60),
                &CancellationToken::new(),
                &*p1,
            )
            .await
            .unwrap_err();
        assert_eq!(err, "timed out");

        let cancel = CancellationToken::new();
        let cancel_clone = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(40)).await;
            cancel_clone.cancel();
        });
        let (_m2, p2) = collector();
        let err = backend
            .search("slow memo", 10, Duration::from_secs(5), &cancel, &*p2)
            .await
            .unwrap_err();
        assert_eq!(err, "cancelled");
    }

    #[test]
    fn render_report_markdown_surfaces_partial_status_and_stop_reason() {
        let mut report = mehhsearch::research::ResearchReport {
            question: "rust async".to_string(),
            status: mehhsearch::research::ResearchStatus::Partial,
            stop_reason: Some("request_budget".to_string()),
            ..Default::default()
        };
        report.budget_usage.budget_exhausted = true;
        let md = render_report_markdown(&report);
        assert!(md.contains("Status: partial"), "{md}");
        assert!(md.contains("request_budget"), "{md}");

        let complete = mehhsearch::research::ResearchReport {
            question: "rust async".to_string(),
            ..Default::default()
        };
        assert!(!render_report_markdown(&complete).contains("Status:"));
    }

    #[tokio::test]
    async fn research_enforces_hard_deadline_and_releases_permit() {
        let (base_url, _calls) = spawn_engine_server(Duration::from_secs(30)).await;
        let mut settings = loopback_settings(&base_url, DnsPolicy::AllowPrivate);
        settings.research.deadline = 60;
        let searcher = Arc::new(Searcher::new(settings).unwrap());
        let backend = MehhsearchResearchBackend::new(Arc::clone(&searcher));
        let (_m, progress) = collector();

        let started = Instant::now();
        let err = backend
            .research(
                "hung query",
                4,
                2,
                Duration::from_millis(60),
                &CancellationToken::new(),
                &*progress,
            )
            .await
            .unwrap_err();
        assert_eq!(err, "timed out");
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "research must not wait past hard deadline+grace, took {:?}",
            started.elapsed()
        );
        // Research permit must be released immediately once `research` returns.
        assert!(searcher.research_slots.clone().try_acquire_owned().is_ok());
    }
}
