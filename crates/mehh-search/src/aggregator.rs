//! Search orchestration, ported from `searx/search/processors/online.py` and
//! `searx/search/__init__.py`: engine selection, concurrent execution,
//! per engine timeouts, suspensions, caching and result merging.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::cache::Cache;
use crate::engine::state::{EngineSnapshot, EngineStates};
use crate::engine::{EngineHandle, EngineItem, EngineRegistry, FailureKind};
use crate::localindex::LocalIndex;
#[cfg(test)]
use crate::localindex::Hit;
use crate::metrics::Metrics;
use crate::network::Network;
use crate::plugins::{PluginContext, PluginManager, UserInfo};
use crate::query::{Query, QueryUnderstanding, TimeRange};
use crate::results::{
    DedupPolicy, Infobox, RankingOptions, ResultContainer, SearchResult, Timing,
    UnresponsiveEngine, is_local_source,
};
use crate::settings::{SearchMode, Settings};

mod execution;
mod selection;

/// Resolve the effective search timeout in seconds. A non-finite or
/// non-positive override — reachable through the library API, which
/// bypasses the HTTP validation — falls back to the configured limit.
fn resolve_timeout_limit(requested: Option<f64>, configured: f64) -> f64 {
    requested
        .filter(|value| value.is_finite() && *value > 0.0)
        .unwrap_or(configured)
}

/// Everything the searcher needs to know about one search request.
#[derive(Debug, Clone)]
pub struct SearchRequest {
    pub query: Query,
    pub pageno: u32,
    pub categories: Vec<String>,
    pub engines: Vec<String>,
    pub disabled_engines: Vec<String>,
    pub time_range: Option<TimeRange>,
    pub safesearch: u8,
    pub language: String,
    pub timeout_limit: Option<f64>,
    pub enabled_plugins: Vec<String>,
    pub disabled_plugins: Vec<String>,
    pub locale: String,
    pub user: UserInfo,
    /// Keep at most this many results (agent-facing extension).
    pub max_results: Option<usize>,
    /// Keep only results whose host matches one of these domains.
    pub include_domains: Vec<String>,
    /// Drop results whose host matches one of these domains.
    pub exclude_domains: Vec<String>,
    /// Fetch the page text for the top results and return it as raw_content.
    pub include_raw_content: bool,
    /// Explicit Accept-Language preference for fetched page content.
    pub accept_language: crate::fetch::AcceptLanguage,
    /// How the selected engines are started.
    pub strategy: crate::settings::SearchStrategy,
    /// Set once the site-scoped second pass already ran, so it cannot recurse.
    pub site_retry_done: bool,
    /// Fail the request when explicit engine names do not exist, instead of
    /// SearXNG-compatible silent fallback to the default set.
    pub strict_engines: bool,
    /// Return each result's score components and the query analysis.
    pub explain: bool,
    /// Which sources may answer; `None` uses the configured mode.
    pub mode: Option<SearchMode>,
}

impl SearchRequest {
    /// A request with the defaults for a query, used by the API and tests.
    pub fn new(query: Query) -> Self {
        Self {
            pageno: 1,
            categories: query.selected_categories(),
            engines: Vec::new(),
            disabled_engines: query.disabled_engines.clone(),
            time_range: None,
            safesearch: query.safesearch,
            language: query.engine_language(),
            timeout_limit: query.timeout_limit,
            enabled_plugins: Vec::new(),
            disabled_plugins: Vec::new(),
            locale: query.locale.clone(),
            user: UserInfo::default(),
            max_results: None,
            include_domains: Vec::new(),
            exclude_domains: Vec::new(),
            include_raw_content: false,
            accept_language: crate::fetch::AcceptLanguage::default(),
            strategy: crate::settings::SearchStrategy::Parallel,
            site_retry_done: false,
            strict_engines: false,
            explain: false,
            mode: None,
            query,
        }
    }

    /// The script detector returns "en" for *any* unrecognized script.
    /// Only a requested locale or a positive script match is evidence.
    fn prefers_language_support(&self, inferred: &str) -> bool {
        let requested = self.query.languages.first().map(String::as_str);
        let locale = match requested {
            Some("all") => return false,
            Some("auto") => "",
            Some(language) => language,
            None if !self.locale.is_empty() => &self.locale,
            None if self.language != inferred => &self.language,
            None => "",
        };
        if locale.is_empty() || locale == "auto" {
            return matches!(inferred, "ja" | "ko");
        }
        let tag = locale.replace('_', "-");
        crate::locales::LOCALE_TAGS
            .iter()
            .any(|known| known.eq_ignore_ascii_case(&tag))
    }

    fn explicit_engines(&self) -> Vec<String> {
        if self.engines.is_empty() {
            self.query.engine_ref_names()
        } else {
            self.engines.clone()
        }
    }

    fn is_single_source(&self) -> bool {
        let engines = self.explicit_engines();
        engines
            .first()
            .is_some_and(|first| engines.iter().all(|name| name.eq_ignore_ascii_case(first)))
    }

    fn is_general_search(&self) -> bool {
        self.engines.is_empty()
            && !self.query.specific
            && self.query.engine_refs.is_empty()
            && self.categories.iter().all(|category| {
                crate::categories::normalize(category) == crate::categories::GENERAL
            })
    }

    /// Drops every external engine the request names. A request that names
    /// only external engines then means the default set, like unknown names do.
    fn keep_local_sources(&mut self) {
        self.engines = self.explicit_engines();
        self.engines.retain(|name| is_local_source(name));
        self.query.engine_refs.clear();
        self.query.specific = false;
    }
}

/// The result of a search, mirroring the fields of upstream's JSON response.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchResponse {
    pub query: String,
    pub search_query: String,
    pub number_of_results: u64,
    pub results: Vec<SearchResult>,
    /// Upstream's JSON API emits an array of `{"answer": ...}` objects.
    #[serde(serialize_with = "serialize_answers")]
    pub answers: Vec<String>,
    pub corrections: Vec<String>,
    pub infoboxes: Vec<Infobox>,
    pub suggestions: Vec<String>,
    /// Upstream's JSON API emits `[engine, translated error]` pairs.
    #[serde(serialize_with = "serialize_unresponsive")]
    pub unresponsive_engines: Vec<UnresponsiveEngine>,
    pub timings: Vec<Timing>,
    pub redirect_url: Option<String>,
    pub engine_data: BTreeMap<String, BTreeMap<String, String>>,
    pub engines: Vec<String>,
    pub pageno: u32,
    pub paging: bool,
    /// Set when the request itself could not be served (no engine, ...).
    pub error: Option<String>,
    /// The query analysis, only when the request asked for an explanation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub query_understanding: Option<QueryUnderstanding>,
    /// The mode that ran, when one was chosen or an explanation was asked for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub search_mode: Option<SearchMode>,
    /// Whether `local_first` needed external engines; set with `search_mode`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_used: Option<bool>,
}

impl SearchResponse {
    pub fn new(query: &Query) -> Self {
        Self {
            query: query.full_query(),
            search_query: query.query_text(),
            number_of_results: 0,
            results: Vec::new(),
            answers: Vec::new(),
            corrections: Vec::new(),
            infoboxes: Vec::new(),
            suggestions: Vec::new(),
            unresponsive_engines: Vec::new(),
            timings: Vec::new(),
            redirect_url: None,
            engine_data: BTreeMap::new(),
            engines: Vec::new(),
            pageno: 1,
            paging: false,
            error: None,
            query_understanding: None,
            search_mode: None,
            fallback_used: None,
        }
    }

}

/// The outcome of one engine run.
struct EngineOutcome {
    engine: String,
    weight: f64,
    items: Result<Vec<EngineItem>, FailureKind>,
    elapsed: Duration,
    suspended: bool,
    /// Overrides the reported error type. The circuit breaker skips an engine
    /// without a `FailureKind` of its own, and "unexpected error" would hide
    /// the reason from the result page.
    reason: Option<&'static str>,
}

#[derive(Clone, Default)]
struct IndexSnapshot {
    local: Option<Arc<LocalIndex>>,
    wiki: Option<Arc<LocalIndex>>,
}

impl IndexSnapshot {
    fn handles(self) -> (IndexHandle, IndexHandle) {
        let snapshot = Arc::new(std::sync::RwLock::new(self));
        (
            IndexHandle {
                snapshot: Arc::clone(&snapshot),
                select: |indexes| &indexes.local,
            },
            IndexHandle {
                snapshot,
                select: |indexes| &indexes.wiki,
            },
        )
    }
}

/// Provides access to one index in the current snapshot.
pub struct IndexHandle {
    snapshot: Arc<std::sync::RwLock<IndexSnapshot>>,
    select: fn(&IndexSnapshot) -> &Option<Arc<LocalIndex>>,
}

impl IndexHandle {
    fn snapshot(&self) -> IndexSnapshot {
        self.snapshot
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    pub fn get(&self) -> Option<Arc<LocalIndex>> {
        let indexes = self
            .snapshot
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        (self.select)(&indexes).clone()
    }

    pub fn is_some(&self) -> bool {
        self.get().is_some()
    }
}

/// Runs searches against the configured engines.
pub struct Searcher {
    pub settings: Arc<Settings>,
    pub registry: Arc<EngineRegistry>,
    pub network: Arc<Network>,
    embed_client: reqwest::Client,
    /// Checked, bounded page fetcher shared by optional raw-content requests.
    pub page_reader: crate::fetch::PageReader,
    pub cache: Arc<Cache>,
    pub states: Arc<EngineStates>,
    pub metrics: Arc<Metrics>,
    pub plugins: Arc<PluginManager>,
    /// Our own BM25 index, when one is configured and opened.
    pub local_index: IndexHandle,
    /// The Wikipedia index built from the dump, when configured.
    pub wiki_index: IndexHandle,
    index_reload: std::sync::Mutex<()>,
    /// Permits of `research.max_concurrency`, shared by HTTP and every MCP session.
    pub research_slots: Arc<tokio::sync::Semaphore>,
}

/// Extra weight for a source the query names ("... arxiv", "... npm").
const ROUTED_WEIGHT: f64 = 2.0;

/// Largest lift a local-index hit's semantic score may add to its merge
/// weight. Kept below 1.0: the merge is a position fusion, and the semantic
/// score refines it instead of replacing it.
#[cfg(test)]
const SEMANTIC_MERGE_LIFT: f64 = 0.5;

/// Per-item merge weights for local-index hits.
///
/// The merge scores a source by position, so a semantic score that only
/// reordered the hits would disappear from the number the caller sees. Each
/// hit's weight is lifted by its cosine similarity instead, and never above
/// the previous hit's weight. Non-increasing weights keep the blended order
/// intact, because weight / position stays descending.
#[cfg(test)]
fn semantic_weights(hits: &[Hit]) -> Vec<f64> {
    let mut weights = Vec::with_capacity(hits.len());
    let mut previous = f64::INFINITY;
    for hit in hits {
        let weight = match hit.semantic {
            Some(cosine) => {
                // Only a positive similarity argues for the page; a cosine at
                // or below zero is no evidence and takes no lift.
                let similarity = if cosine.is_finite() {
                    f64::from(cosine).clamp(0.0, 1.0)
                } else {
                    0.0
                };
                (1.0 + SEMANTIC_MERGE_LIFT * similarity).min(previous)
            }
            None => 1.0,
        };
        previous = weight;
        weights.push(weight);
    }
    weights
}

/// Upper bound of the page bodies fetched for one search response.
///
/// Each body is buffered in memory; the shipped default is 5.
const MAX_RAW_CONTENT_LIMIT: usize = 10;

/// Keep at most MAX hits per host, best first.
#[cfg(test)]
fn cap_per_host(hits: Vec<Hit>, max: usize) -> Vec<Hit> {
    let hosts: std::collections::HashSet<_> = hits
        .iter()
        .filter_map(|hit| {
            url::Url::parse(&hit.url)
                .ok()?
                .host_str()
                .map(str::to_owned)
        })
        .collect();
    if hosts.len() <= 1 {
        return hits;
    }
    let mut counts: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    hits.into_iter()
        .filter(|hit| {
            let host = url::Url::parse(&hit.url)
                .ok()
                .and_then(|parsed| parsed.host_str().map(str::to_string))
                .unwrap_or_default();
            let count = counts.entry(host).or_insert(0);
            if *count >= max {
                return false;
            }
            *count += 1;
            true
        })
        .collect()
}

/// The embedded fork ships without a real local index, so no index ever
/// opens: both handles stay `None` and index searches never run.
// trimmed for Mehhcode embedded use
fn open_index_at(_path: &str) -> Result<Option<Arc<LocalIndex>>, String> {
    Ok(None)
}

fn research_slots(settings: &Settings) -> Arc<tokio::sync::Semaphore> {
    let permits = settings.research.max_concurrency.max(1);
    Arc::new(tokio::sync::Semaphore::new(permits))
}

impl Searcher {
    pub fn new(mut settings: Settings) -> Result<Self, String> {
        settings.ensure_secret_key()?;
        let registry = EngineRegistry::from_settings(&settings)?;
        let network = Network::from_settings(&settings).map_err(|error| error.to_string())?;
        let cache = match settings.cache.backend.as_str() {
            "valkey" | "redis" => Cache::valkey(
                &settings.cache.url,
                Duration::from_secs(settings.cache.ttl.max(1)),
            ),
            _ => Cache::memory(
                Duration::from_secs(settings.cache.ttl.max(1)),
                settings.cache.max_bytes.max(1024),
            ),
        };
        let page_reader =
            crate::fetch::PageReader::from_settings(&settings.outgoing, &settings.fetch, &[])?
                .with_max_body_bytes(settings.search.raw_content_max_bytes)
                .with_renderer(
                    settings.search.page_renderer_command.clone(),
                    settings.search.page_renderer_fallback,
                )
                .with_cache_ttl(Duration::from_secs(settings.cache.ttl.max(1)));
        let (local_index, wiki_index) = IndexSnapshot {
            local: open_index_at(&settings.search.local_index_path).unwrap_or_default(),
            wiki: open_index_at(&settings.search.wikipedia_index_path).unwrap_or_default(),
        }
        .handles();
        let embed_client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(15))
            .build()
            .map_err(|error| error.to_string())?;
        Ok(Self {
            embed_client,
            page_reader,
            local_index,
            wiki_index,
            index_reload: std::sync::Mutex::new(()),
            research_slots: research_slots(&settings),
            plugins: Arc::new(PluginManager::from_settings(&settings)),
            settings: Arc::new(settings),
            registry: Arc::new(registry),
            network: Arc::new(network),
            cache: Arc::new(cache),
            states: Arc::new(EngineStates::new()),
            metrics: Arc::new(Metrics::new()),
        })
    }

    /// Open the configured local indexes again, without a restart.
    ///
    /// Commits to an open index are already picked up; this is for an index
    /// that was built, replaced or removed. It reads from disk, so async
    /// callers should use a blocking task.
    pub fn reload_local_indexes(&self) {
        self.reload_indexes_with(open_index_at);
    }

    fn reload_indexes_with(&self, open: impl Fn(&str) -> Result<Option<Arc<LocalIndex>>, String>) {
        let _reload = self
            .index_reload
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let previous = self.local_index.snapshot();
        let search = &self.settings.search;
        let next = IndexSnapshot {
            local: open(&search.local_index_path).unwrap_or(previous.local),
            wiki: open(&search.wikipedia_index_path).unwrap_or(previous.wiki),
        };
        *self
            .local_index
            .snapshot
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = next;
    }

    /// Returns whether either index is open in the current snapshot.
    pub fn has_open_index(&self) -> bool {
        let indexes = self.local_index.snapshot();
        indexes.local.is_some() || indexes.wiki.is_some()
    }

    /// Whether this instance must stay off the network: by setting, or because
    /// it has no external engine.
    pub fn is_local_only(&self) -> bool {
        self.settings.search.default_mode() == SearchMode::LocalOnly || self.registry.is_empty()
    }

    /// The mode a request runs in. A local-only instance cannot be widened per
    /// request.
    fn effective_mode(&self, request: &SearchRequest) -> SearchMode {
        let configured = self.settings.search.default_mode();
        match request.mode {
            None => configured,
            Some(_) if self.is_local_only() => SearchMode::LocalOnly,
            Some(mode) => mode,
        }
    }

    fn result_container(&self, explain: bool) -> ResultContainer {
        let mut container = ResultContainer::new();
        container.set_dedup(DedupPolicy {
            url_variants: self.settings.search.dedup_fuzzy,
            near_duplicates: self.settings.search.dedup_fuzzy,
        });
        container.set_explain(explain);
        container
    }

    /// Compare a bounded sample of organic hits. Raw relevance is independent
    /// of engine weight, position fusion and inferred intent, so the ranking
    /// cannot reward itself. Empty answers are handled by the rest policy.
    fn weight_by_quality(&self, outcomes: &mut [EngineOutcome], terms: &[String]) {
        if terms.is_empty() || outcomes.len() < 2 {
            return;
        }
        let mut samples = Vec::new();
        for outcome in outcomes {
            let Ok(items) = &outcome.items else { continue };
            let mut sum = 0.0;
            let mut count = 0;
            for result in items
                .iter()
                .filter_map(|item| match item {
                    EngineItem::Result(result) => Some(result),
                    _ => None,
                })
                .take(5)
            {
                sum += crate::results::relevance_score(result, terms);
                count += 1;
            }
            if count > 0 {
                samples.push((outcome, sum / f64::from(count)));
            }
        }
        if samples.len() < 2 {
            return;
        }
        let mean = samples.iter().map(|(_, score)| score).sum::<f64>() / samples.len() as f64;
        for (outcome, score) in samples {
            outcome.weight *= self.states.observe_quality(&outcome.engine, score - mean);
        }
    }

    /// Run a search: this is the entry point used by the web layer.
    pub async fn search(&self, request: SearchRequest) -> SearchResponse {
        let started = std::time::Instant::now();
        let response = self.search_inner(request).await;
        self.metrics.record_search_duration(started.elapsed());
        response
    }

    async fn search_inner(&self, mut request: SearchRequest) -> SearchResponse {
        Metrics::incr(&self.metrics.searches, 1);
        let context = PluginContext {
            search_query: request.query.query_text(),
            locale: if request.locale.is_empty() {
                self.settings.search.default_lang.clone()
            } else {
                request.locale.clone()
            },
            base_url: self.settings.base_url(),
            user: request.user.clone(),
        };
        self.plugins.pre_search(
            &mut request.query,
            &context,
            &request.enabled_plugins,
            &request.disabled_plugins,
        );

        let mut response = SearchResponse::new(&request.query);
        response.pageno = request.pageno;

        // External bang: hand the query over to another service.
        if let Some(bang) = request.query.external_bang.clone() {
            if let Some(definition) = crate::external_bangs::lookup(&bang) {
                response.redirect_url = Some(crate::external_bangs::expand_url(
                    definition.url,
                    &request.query.query_text(),
                ));
                response.engines = Vec::new();
                return response;
            }
        }
        let understanding = request.query.understanding();
        response.query_understanding = request.explain.then(|| understanding.clone());
        // Inferred recency influences ranking. Only explicit ranges restrict providers.
        request.time_range = request.time_range.or(request.query.time_range);
        let mode = self.effective_mode(&request);
        if request.mode.is_some()
            || request.explain
            || !matches!(self.settings.search.mode, None | Some(SearchMode::Hybrid))
        {
            response.search_mode = Some(mode);
            response.fallback_used = Some(false);
        }
        if request.strict_engines {
            let explicit = request.explicit_engines();
            let unknown: Vec<&str> = explicit
                .iter()
                .filter(|name| {
                    let external = mode != SearchMode::LocalOnly;
                    !(is_local_source(name) || external && self.registry.get(name).is_some())
                })
                .map(String::as_str)
                .collect();
            if !unknown.is_empty() {
                response.error = Some(format!("unknown engines: {}", unknown.join(", "),));
                return response;
            }
        }
        let mut engines = if mode == SearchMode::LocalOnly {
            request.keep_local_sources();
            Vec::new()
        } else {
            self.select_engines(&request)
        };
        let indexes = self.local_index.snapshot();
        let local_index = indexes
            .local
            .filter(|_| self.index_is_selected(&request, "local_index", mode));
        let wiki_index = indexes
            .wiki
            .filter(|_| self.index_is_selected(&request, "wikipedia_index", mode));
        if engines.is_empty() && local_index.is_none() && wiki_index.is_none() {
            response.error = Some("no engine selected for this request".to_string());
            return response;
        }
        // Some upstream online processors only apply when the query carries
        // their own syntax (for example currency conversion or a translation
        // language pair). Skip those engines before requests and failure
        // accounting instead of reporting an unrelated general query as an
        // engine failure.
        engines.retain(|engine| engine.is_applicable(&request.query));

        // Adaptive routing: healthiest engines first. Degraded or slow
        // engines stay in the set — as fallback — but move to the back, so
        // the staged and bounded strategies spend their first tiers on
        // providers that are actually answering.
        self.rank_engines_by_health(
            &mut engines,
            &understanding,
            request.prefers_language_support(&understanding.language),
        );

        // All providers share one deadline; completed results are retained.
        // `try_from_secs_f64` keeps an unrepresentable configured value
        // (settings validation normally rejects those) from panicking here.
        let budget = Duration::try_from_secs_f64(
            resolve_timeout_limit(request.timeout_limit, self.settings.search.timeout_limit)
                .max(0.1),
        )
        .unwrap_or(Duration::from_millis(100));
        let now = Instant::now();
        let deadline = now + budget;
        let single_source = request.is_single_source();
        // Relevance re-ranking only applies when the response merges several
        // engines (the general search). A single pinned engine keeps the
        // engine's own order, which preserves exact SearXNG overlap@10.
        let relevance_weight = if single_source {
            0.0
        } else {
            self.settings.search.relevance_weight
        };
        // Canonical-site boost: naming a site means "that site's own page".
        let query_text = request.query.query_text();
        let authority_weight = if single_source {
            0.0
        } else {
            self.settings.search.authority_weight
        };
        // Agreement and title/snippet match are merged-result terms: a single
        // pinned engine keeps its own order, exactly like relevance above.
        let ranking = RankingOptions {
            relevance: relevance_weight,
            authority: authority_weight,
            consensus: if single_source {
                0.0
            } else {
                self.settings.search.consensus_weight
            },
            text_match: if single_source {
                0.0
            } else {
                self.settings.search.text_match_weight
            },
        };
        let query_terms = crate::results::query_terms(&query_text);
        let close = |container: &mut ResultContainer| {
            container.close_with_understanding(
                |engine| self.registry.weight_of(engine),
                &query_terms,
                &query_text,
                &ranking,
                Some(&understanding),
                |_, _| {},
            );
        };
        // The embedded fork ships with no open local index, so external engines
        // answer whenever the mode is not LocalOnly.
        let external_allowed = mode != SearchMode::LocalOnly;
        // A general search that names a specialised source ("... arxiv",
        // "... github") also asks that source, without the site's name.
        let routed = external_allowed
            .then(|| self.site_routes(&request, &engines))
            .flatten();
        if mode == SearchMode::LocalFirst && (!engines.is_empty() || routed.is_some()) {
            response.fallback_used = response.fallback_used.map(|_| true);
        }
        // The official-site lookup starts as soon as Wikipedia has answered,
        // not after the slowest engine.
        let official_tasks = std::sync::Mutex::new(tokio::task::JoinSet::new());
        let start_official = |outcome: &EngineOutcome| {
            if let Ok(mut tasks) = official_tasks.lock() {
                self.start_official_lookup(&request, outcome, &mut tasks);
            }
        };
        let main = async {
            match request.strategy {
                crate::settings::SearchStrategy::Parallel
                    if self.settings.search.early_stop_grace > 0.0 =>
                {
                    self.run_parallel_bounded(&engines, &request, deadline, &start_official)
                        .await
                }
                crate::settings::SearchStrategy::Parallel => {
                    futures::future::join_all(engines.iter().map(|engine| async {
                        let outcome = self.run_engine_catching(engine, &request, deadline).await;
                        start_official(&outcome);
                        outcome
                    }))
                    .await
                }
                crate::settings::SearchStrategy::Staged => {
                    self.run_staged(&engines, &request, deadline).await
                }
            }
        };
        let extra =
            async {
                match &routed {
                    Some((routed_engines, routed_request)) => {
                        futures::future::join_all(routed_engines.iter().map(|engine| {
                            self.run_engine_catching(engine, routed_request, deadline)
                        }))
                        .await
                    }
                    None => Vec::new(),
                }
            };
        let (mut outcomes, extra_outcomes) = futures::join!(main, extra);
        // Named routes search different terms. Compare only providers that
        // answered the same main query, once per search, before fusion.
        if !single_source && !request.site_retry_done {
            self.weight_by_quality(&mut outcomes, &query_terms);
        }
        // The query named these sources: their own results are what was asked for.
        outcomes.extend(extra_outcomes.into_iter().map(|mut outcome| {
            outcome.weight *= ROUTED_WEIGHT;
            outcome
        }));

        // Staged searches did not start the lookup while running.
        for outcome in &outcomes {
            start_official(outcome);
        }
        let mut official_tasks = official_tasks
            .into_inner()
            .unwrap_or_else(|error| error.into_inner());

        // Remember which engines answered before the outcomes are consumed;
        // the deep-page pass only asks those again.
        let healthy: BTreeMap<String, f64> = outcomes
            .iter()
            .filter(|outcome| outcome.items.is_ok())
            .map(|outcome| (outcome.engine.clone(), outcome.weight))
            .collect();

        let mut container = self.result_container(request.explain);
        for outcome in outcomes {
            response.engines.push(outcome.engine.clone());
            match outcome.items {
                Ok(items) => container.extend(&outcome.engine, outcome.weight, items),
                Err(kind) => {
                    let error_type = outcome.reason.unwrap_or_else(|| kind.error_type());
                    container.add_unresponsive_engine(
                        &outcome.engine,
                        error_type,
                        outcome.suspended,
                    );
                }
            }
            container.add_timing(&outcome.engine, outcome.elapsed.as_secs_f64(), 0.0);
        }

        // Extra result pages: coverage, not ranking, is what limits recall for
        // documentation questions, so page 2 is worth fetching when asked for.
        let deep_pages = self.settings.search.deep_pages;
        if deep_pages > 0 && !single_source && Instant::now() < deadline {
            let paging: Vec<EngineHandle> = engines
                .iter()
                .filter(|engine| engine.paging() && healthy.contains_key(engine.name()))
                .cloned()
                .collect();
            for extra in 1..=deep_pages {
                if paging.is_empty() || Instant::now() >= deadline {
                    break;
                }
                let mut deeper = request.clone();
                deeper.pageno = request.pageno.saturating_add(extra);
                let page_outcomes = futures::future::join_all(
                    paging
                        .iter()
                        .map(|engine| self.run_engine_catching(engine, &deeper, deadline)),
                )
                .await;
                for outcome in page_outcomes {
                    if let Ok(items) = outcome.items {
                        container.extend_from_page(
                            &outcome.engine,
                            healthy[&outcome.engine],
                            items,
                            extra,
                        );
                    }
                }
            }
        }

        if !official_tasks.is_empty() {
            // It started with Wikipedia's answer; give it a little more time,
            // never past the search deadline.
            let wait =
                deadline
                    .saturating_duration_since(Instant::now())
                    .min(Duration::from_millis(
                        self.settings.search.official_sites_wait_ms,
                    ));
            let found = tokio::time::timeout(wait, official_tasks.join_next()).await;
            if let Ok(Some(Ok(found))) = found {
                let items: Vec<EngineItem> = found.into_iter().map(EngineItem::Result).collect();
                response.engines.push("official site".to_string());
                container.extend(
                    "official site",
                    self.settings.search.official_sites_weight,
                    items,
                );
            } else {
                official_tasks.abort_all();
            }
        }

        close(&mut container);

        let mut results = container.ordered().to_vec();
        for result in &mut results {
            self.plugins.on_result(
                result,
                &context,
                &request.enabled_plugins,
                &request.disabled_plugins,
            );
        }

        // Local-only searches never contact an embeddings service.
        if !engines.is_empty() && !single_source && !self.settings.search.embedding_url.is_empty() {
            results = self.rerank_by_embedding(&request.query, results).await;
        }

        // Site-scoped second pass: when the query names a known site but that
        // site barely shows up, search within it explicitly. Metasearch engines
        // answer "python dict get method" with a tutorial page; asking for a
        // site-scoped query surfaces the reference page itself.
        if external_allowed && !request.site_retry_done {
            results = self.site_scoped_retry(&request, results).await;
        }

        // Both passes above sort by score, so spreading hosts has to come last.
        // Named engines, categories and domains are the caller's own choice.
        if request.is_general_search() && request.include_domains.is_empty() {
            results = crate::results::diversify_for_query(
                results,
                self.settings.search.max_results_per_domain,
                &query_text,
                &understanding,
            );
        }

        crate::results::filter_results(
            &mut results,
            &request.include_domains,
            &request.exclude_domains,
            request.max_results,
        );
        if request.include_raw_content && mode == SearchMode::LocalOnly {
            for result in &mut results {
                result.raw_content_status = Some("not_requested".into());
                result.raw_content_error = Some("local_only searches do not fetch pages".into());
            }
        } else if request.include_raw_content {
            self.attach_raw_content(&mut results, &request.accept_language)
                .await;
        }

        response.number_of_results = container.number_of_results();
        response.paging = container.paging;
        response.answers = container.answers.clone();
        response.corrections = container.corrections.iter().cloned().collect();
        response.infoboxes = container.infoboxes.clone();
        response.suggestions = container.suggestions.iter().cloned().collect();
        response.unresponsive_engines = container.unresponsive_engines.clone();
        response.timings = container.timings.clone();
        response.engine_data = container.engine_data.clone();
        response.results = results;

        if request.query.redirect_to_first_result {
            if let Some(first) = response.results.first() {
                response.redirect_url = Some(first.url.clone());
            }
        }

        self.plugins.post_search(
            &mut response,
            &context,
            &request.enabled_plugins,
            &request.disabled_plugins,
        );
        // Upstream answerers (statistics, random, weather) answer in front of
        // the results; they run after the plugins like upstream's answerers.
        let answer_context = crate::answerers::AnswerContext {
            locale: context.locale.clone(),
            base_url: context.base_url.clone(),
            network: (!engines.is_empty()).then(|| Arc::clone(&self.network)),
        };
        let answers = crate::answerers::ask(
            &crate::answerers::all(),
            &response.search_query,
            &answer_context,
        )
        .await;
        response.answers.extend(answers);
        Metrics::incr(&self.metrics.results, response.results.len() as u64);
        response
    }

    /// Fetch readable page text for the first few results (raw content).
    /// Run a site-scoped search when the site named in the query is missing
    /// from the first pass, and splice its best pages into the results.
    async fn site_scoped_retry(
        &self,
        request: &SearchRequest,
        mut results: Vec<SearchResult>,
    ) -> Vec<SearchResult> {
        if !self.settings.search.site_scoped_retry || !request.is_general_search() {
            return results;
        }
        let text = request.query.query_text();
        let Some(host) = crate::results::canonical_host_for_query(&text) else {
            return results;
        };
        // Only the top of the list matters: a docs page buried at rank 40 does
        // not answer the query, even if the site is technically present.
        let present = results
            .iter()
            .take(3)
            .filter(|result| {
                crate::results::host_of(&result.url)
                    .is_some_and(|h| h == host || h.ends_with(&format!(".{host}")))
            })
            .count();
        if present >= 2 {
            return results;
        }

        let scoped = format!("site:{host} {text}");
        let mut second = request.clone();
        second.query = request.query.with_query(&scoped);
        second.site_retry_done = true;
        if self.effective_mode(request) == SearchMode::LocalFirst {
            // The indexes were already found wanting; ask the engines too.
            second.mode = Some(SearchMode::Hybrid);
        }
        second.timeout_limit = Some(
            request
                .timeout_limit
                .unwrap_or(self.settings.search.timeout_limit)
                .min(2.0),
        );
        second.include_raw_content = false;
        second.max_results = None;
        let response = Box::pin(self.search(second)).await;
        tracing::debug!(
            host,
            present,
            second_results = response.results.len(),
            "site-scoped second pass ran"
        );

        let reference = results.first().map(|result| result.score).unwrap_or(1.0);
        let discount_scale = if reference <= 0.0 {
            reference.abs().max(1.0)
        } else {
            reference.abs()
        };
        let terms = crate::results::query_terms(&text);
        // Pick the pages of this site that best match the original query, not
        // merely the ones the scoped pass happened to rank first.
        let mut candidates: Vec<SearchResult> = response
            .results
            .into_iter()
            .filter(|candidate| {
                crate::results::host_of(&candidate.url)
                    .is_some_and(|h| h == host || h.ends_with(&format!(".{host}")))
            })
            .collect();
        candidates.sort_by(|a, b| {
            crate::results::relevance_score(b, &terms)
                .partial_cmp(&crate::results::relevance_score(a, &terms))
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        let mut added = 0usize;
        let mut updated = false;
        let mut by_key: std::collections::HashMap<String, usize> = results
            .iter()
            .enumerate()
            .map(|(index, result)| (crate::results::dedup_key(&result.url), index))
            .collect();
        for candidate in candidates {
            if added >= 3 {
                break;
            }
            let key = crate::results::dedup_key(&candidate.url);
            if let Some(index) = by_key.get(&key).copied() {
                let score = reference - 0.05 * discount_scale;
                let existing = &mut results[index];
                if score > existing.score {
                    updated |= promote(existing, score);
                }
                existing.merge_provenance(candidate);
                continue;
            }
            let mut promoted = candidate;
            let discount = 0.05 + 0.10 * added as f64;
            if !promote(&mut promoted, reference - discount * discount_scale) {
                continue;
            }
            by_key.insert(key, results.len());
            results.push(promoted);
            added += 1;
        }
        if added > 0 || updated {
            tracing::debug!(
                host,
                added,
                updated,
                "site-scoped second pass changed ranking"
            );
            results.sort_by(|a, b| {
                b.score
                    .partial_cmp(&a.score)
                    .unwrap_or(std::cmp::Ordering::Equal)
            });
        }
        results
    }

    /// Re-rank the top results by cosine similarity between the query and each
    /// result's title + snippet, using an OpenAI-compatible embeddings endpoint.
    ///
    /// Returns the input unchanged when the endpoint fails (degrades to the
    /// position + relevance ranking).
    async fn rerank_by_embedding(
        &self,
        query: &Query,
        mut results: Vec<SearchResult>,
    ) -> Vec<SearchResult> {
        let settings = &self.settings.search;
        let topk = results.len().min(settings.embedding_topk);
        if topk < 2 {
            return results;
        }
        let mut texts = vec![query.query_text()];
        for result in &results[..topk] {
            let snippet: String = result.content.chars().take(240).collect();
            texts.push(format!("{} {snippet}", result.title));
        }
        let vectors = match self.embed(&texts).await {
            Ok(vectors) if vectors.len() == texts.len() => vectors,
            Ok(_) | Err(_) => {
                tracing::warn!("embedding re-ranking skipped (bad response)");
                return results;
            }
        };
        let query_vec = &vectors[0];
        for (index, result) in results.iter_mut().take(topk).enumerate() {
            let cosine = dot(query_vec, &vectors[index + 1]);
            let lift = settings.embedding_weight * cosine;
            let score = result.score + lift;
            if !score.is_finite() {
                continue;
            }
            result.score = score;
            if let Some(breakdown) = &mut result.score_breakdown {
                breakdown.embedding += lift;
            }
        }
        results[..topk].sort_by(|a, b| {
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        results
    }

    /// Ask the embeddings endpoint for one vector per input text.
    async fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, String> {
        let base = self.settings.search.embedding_url.trim_end_matches('/');
        let url = if base.ends_with("/embeddings") {
            base.to_string()
        } else if base.ends_with("/v1") {
            format!("{base}/embeddings")
        } else {
            format!("{base}/v1/embeddings")
        };
        let body = serde_json::json!({
            "model": self.settings.search.embedding_model,
            "input": texts,
        });
        let mut response = self
            .embed_client
            .post(&url)
            .json(&body)
            .send()
            .await
            .map_err(|error| error.to_string())?;
        let status = response.status();
        if !status.is_success() {
            return Err(format!("embeddings http {}", status.as_u16()));
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|error| error.to_string())? {
            if chunk.len() > 16 * 1024 * 1024 - bytes.len() {
                return Err("embeddings response too large".to_string());
            }
            bytes.extend_from_slice(&chunk);
        }
        let payload: serde_json::Value =
            serde_json::from_slice(&bytes).map_err(|error| error.to_string())?;
        let mut data = payload
            .get("data")
            .and_then(|value| value.as_array())
            .cloned()
            .ok_or_else(|| "embeddings: missing data".to_string())?;
        data.sort_by_key(|item| item.get("index").and_then(|v| v.as_u64()).unwrap_or(0));
        data.iter()
            .map(|item| {
                item.get("embedding")
                    .and_then(|v| v.as_array())
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|v| v.as_f64())
                            .map(|v| v as f32)
                            .collect()
                    })
                    .ok_or_else(|| "embeddings: missing vector".to_string())
            })
            .collect()
    }

    async fn attach_raw_content(
        &self,
        results: &mut [SearchResult],
        language: &crate::fetch::AcceptLanguage,
    ) {
        // Every fetched body is buffered, so the fan-out stays small even
        // when a settings file asks for an unbounded page count.
        let limit = self
            .settings
            .search
            .raw_content_limit
            .clamp(1, MAX_RAW_CONTENT_LIMIT);
        let count = results.len().min(limit);
        let texts = futures::future::join_all(
            results
                .iter()
                .take(count)
                .map(|result| self.page_text(&result.url, language)),
        )
        .await;
        for (result, (page, error)) in results.iter_mut().zip(texts) {
            match (page, error) {
                (Some(page), _) => {
                    result.raw_content = Some(page.text.to_string());
                    result.raw_content_truncated = Some(page.source_truncated);
                    result.raw_content_status =
                        Some(page.status.unwrap_or_else(|| "ok".to_string()));
                    result.raw_content_error = page.error;
                }
                (None, Some(error)) => {
                    result.raw_content_status =
                        Some(crate::fetch::classify_fetch_error(&error).to_string());
                    result.raw_content_error = Some(error);
                }
                (None, None) => {
                    result.raw_content_status = Some("unknown".into());
                }
            }
        }
        for result in results.iter_mut().skip(count) {
            result.raw_content_status = Some("not_requested".into());
        }
    }

    /// Optional page reads use the same DNS, redirect, body and concurrency
    /// checks as MCP. Unchecked engine-response cache entries are not reused.
    /// Returns the extracted page or the reader's error so callers can report
    /// why a body is missing.
    async fn page_text(
        &self,
        url: &str,
        language: &crate::fetch::AcceptLanguage,
    ) -> (Option<crate::fetch::PageContent>, Option<String>) {
        match self
            .page_reader
            .read_with_language(url, self.settings.search.raw_content_chars.max(1), language)
            .await
        {
            Ok(page) => (Some(page), None),
            Err(error) => {
                tracing::debug!(url, %error, "raw content unavailable");
                (None, Some(error))
            }
        }
    }

    /// Engine statistics for `/stats`.
    pub fn engine_snapshots(&self) -> Vec<EngineSnapshot> {
        self.states
            .snapshot_configured(&self.registry.names(), self.registry.failed())
    }
}

/// Applies a site-scoped score when its adjustment can represent it.
fn promote(result: &mut SearchResult, score: f64) -> bool {
    let lift = score - result.score;
    // Use the same rounded sum as the explanation.
    let recombined = result.score + lift;
    if !recombined.is_finite() || (recombined - score).abs() > 1e-9 {
        return false;
    }
    if let Some(breakdown) = &mut result.score_breakdown {
        breakdown.site_promotion += lift;
    }
    result.score = recombined;
    true
}

/// Reject a parsed response that looks fabricated or unrelated.
///
/// Upstream SearXNG issue #6358: a blocked upstream can answer with HTTP 200
/// and placeholder content that still parses. Dropping such an engine is
/// better than poisoning the merged result set.
fn check_quality(
    engine: &str,
    query: &crate::query::Query,
    items: Vec<crate::engine::EngineItem>,
) -> Result<Vec<crate::engine::EngineItem>, FailureKind> {
    if let Some(suspicion) = crate::quality::inspect(query, &items) {
        tracing::warn!(
            %engine,
            reason = suspicion.reason(),
            "discarding a suspicious engine response"
        );
        return Err(FailureKind::Suspicious);
    }
    Ok(items)
}

/// `[{"answer": "..."}]`, the shape upstream uses for answers.
fn serialize_answers<S>(answers: &[String], serializer: S) -> Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    use serde::Serialize;
    #[derive(Serialize)]
    struct Answer<'a> {
        answer: &'a str,
    }
    answers
        .iter()
        .map(|answer| Answer { answer })
        .collect::<Vec<_>>()
        .serialize(serializer)
}

/// `[[engine, "Translated error"]]`, the shape upstream uses.
/// The label shown for an engine that did not answer (JSON, feeds and HTML).
pub fn unresponsive_text(error_type: &str, suspended: bool) -> String {
    let mut text = match error_type {
        "timeout" => "Timeout".to_string(),
        "access denied" => "Access denied".to_string(),
        "captcha" => "CAPTCHA".to_string(),
        "too many requests" => "Too many requests".to_string(),
        "http error" => "HTTP error".to_string(),
        "parsing error" => "Parsing error".to_string(),
        "suspended" => "Suspended".to_string(),
        "resting" => "Resting: no results lately".to_string(),
        "circuit open" => "Circuit open: skipped after repeated failures".to_string(),
        "circuit half-open" => "Circuit half-open: trial in progress".to_string(),
        "engine panicked" => "Engine panicked".to_string(),
        _ => "Unexpected error".to_string(),
    };
    // A resting engine and an open circuit already say why they are out of
    // the rotation; prefixing "Suspended:" would only repeat that.
    let explains_itself = error_type == "resting" || error_type.starts_with("circuit ");
    if suspended && !explains_itself && text != "Suspended" {
        text = format!("Suspended: {text}");
    }
    text
}

fn serialize_unresponsive<S>(
    engines: &[UnresponsiveEngine],
    serializer: S,
) -> Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    use serde::Serialize;
    let mut pairs: Vec<(String, String)> = engines
        .iter()
        .map(|engine| {
            let text = unresponsive_text(&engine.error_type, engine.suspended);
            (engine.engine.clone(), text)
        })
        .collect();
    pairs.sort();
    pairs.serialize(serializer)
}

/// Cosine similarity of two equally sized vectors.
fn dot(a: &[f32], b: &[f32]) -> f64 {
    if a.is_empty() || a.len() != b.len() {
        return 0.0;
    }
    let mut dot = 0.0f64;
    let mut norm_a = 0.0f64;
    let mut norm_b = 0.0f64;
    for (x, y) in a.iter().zip(b) {
        let x = *x as f64;
        let y = *y as f64;
        dot += x * y;
        norm_a += x * x;
        norm_b += y * y;
    }
    if norm_a == 0.0 || norm_b == 0.0 {
        0.0
    } else {
        let cosine = dot / (norm_a.sqrt() * norm_b.sqrt());
        if cosine.is_finite() {
            cosine.clamp(-1.0, 1.0)
        } else {
            0.0
        }
    }
}

#[cfg(test)]
mod orchestration_tests;
#[cfg(test)]
mod tests {
    #[test]
    fn unresponsive_labels_distinguish_resting_from_suspended() {
        assert_eq!(
            unresponsive_text("resting", true),
            "Resting: no results lately"
        );
        assert_eq!(
            unresponsive_text("parsing error", true),
            "Suspended: Parsing error"
        );
        assert_eq!(unresponsive_text("timeout", false), "Timeout");
        assert_eq!(
            unresponsive_text("engine panicked", false),
            "Engine panicked"
        );
        assert_eq!(
            unresponsive_text("circuit open", true),
            "Circuit open: skipped after repeated failures"
        );
        assert_eq!(
            unresponsive_text("circuit half-open", true),
            "Circuit half-open: trial in progress"
        );
        assert_eq!(
            unresponsive_text("anything else", false),
            "Unexpected error"
        );
    }

    use super::*;


    #[test]
    fn invalid_timeout_limit_overrides_fall_back_to_the_configured_value() {
        assert_eq!(resolve_timeout_limit(Some(2.5), 3.0), 2.5);
        assert_eq!(resolve_timeout_limit(None, 3.0), 3.0);
        for value in [f64::INFINITY, f64::NEG_INFINITY, f64::NAN, 0.0, -1.0] {
            assert_eq!(
                resolve_timeout_limit(Some(value), 3.0),
                3.0,
                "timeout_limit {value} must fall back"
            );
        }
    }

    #[test]
    fn cosine_similarity_behaves_as_expected() {
        assert!((dot(&[1.0f32, 0.0], &[1.0f32, 0.0]) - 1.0).abs() < 1e-6);
        assert!((dot(&[1.0f32, 0.0], &[0.0f32, 1.0])).abs() < 1e-6);
        assert_eq!(dot(&[], &[1.0]), 0.0);
        assert_eq!(dot(&[1.0f32], &[1.0, 0.0]), 0.0);
    }
}
