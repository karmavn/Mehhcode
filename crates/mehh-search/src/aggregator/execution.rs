use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::engine::state::{CircuitAdmission, CircuitState};
use crate::engine::{EngineHandle, EngineItem, FailureKind};
use crate::metrics::Metrics;
use crate::results::SearchResult;

use super::{check_quality, EngineOutcome, SearchRequest, Searcher};

/// Longest wait for the Wikidata official-site lookup.
const OFFICIAL_SITE_BUDGET: Duration = Duration::from_millis(1500);

/// Result label for an engine the circuit breaker left out of the rotation.
fn circuit_reason(state: CircuitState) -> &'static str {
    match state {
        CircuitState::HalfOpen => "circuit half-open",
        _ => "circuit open",
    }
}

fn failure_kind_from_error_type(error_type: &str) -> FailureKind {
    match error_type {
        "timeout" => FailureKind::Timeout,
        "access denied" => FailureKind::AccessDenied,
        "captcha" => FailureKind::Captcha,
        "too many requests" => FailureKind::TooManyRequests,
        "http error" => FailureKind::Http,
        "parsing error" => FailureKind::Parse,
        "suspicious response" => FailureKind::Suspicious,
        "resting" => FailureKind::Resting,
        _ => FailureKind::Other,
    }
}

/// How long an engine may run, given the whole-search deadline.
///
/// The engine's own timeout is the ceiling; the search deadline may cut it short.
/// Returns `None` when the deadline has already passed (do not run at all).
pub(super) fn engine_budget(
    engine_timeout: Duration,
    deadline: Instant,
    now: Instant,
) -> Option<Duration> {
    let remaining = deadline.saturating_duration_since(now);
    if remaining.is_zero() {
        return None;
    }
    Some(engine_timeout.min(remaining))
}

/// An engine that answered within the latency EWMA usually answers within
/// this multiple of it; the engine's own timeout stays the ceiling.
const ADAPTIVE_TIMEOUT_FACTOR: f64 = 2.0;

/// Lower clamp of the adaptive per-engine timeout, so a fast engine is not
/// cut off before it can answer.
#[cfg(test)]
pub(super) const MIN_ADAPTIVE_TIMEOUT: Duration = Duration::from_millis(500);
#[cfg(not(test))]
const MIN_ADAPTIVE_TIMEOUT: Duration = Duration::from_millis(500);

/// Adaptive per-engine timeout: the observed latency EWMA scaled by
/// [`ADAPTIVE_TIMEOUT_FACTOR`], clamped into `[MIN_ADAPTIVE_TIMEOUT,
/// engine_timeout]` (an engine timeout below the floor is its own floor),
/// and finally cut by the whole-search deadline through [`engine_budget`].
/// `ewma_secs == 0` (the engine never answered) keeps the engine's own
/// timeout. Returns `None` when the deadline has already passed.
pub(super) fn adaptive_engine_budget(
    ewma_secs: f64,
    engine_timeout: Duration,
    deadline: Instant,
    now: Instant,
) -> Option<Duration> {
    let adaptive = if ewma_secs > 0.0 {
        Duration::try_from_secs_f64(ewma_secs * ADAPTIVE_TIMEOUT_FACTOR).unwrap_or(engine_timeout)
    } else {
        engine_timeout
    };
    let floor = MIN_ADAPTIVE_TIMEOUT.min(engine_timeout);
    engine_budget(adaptive.clamp(floor, engine_timeout), deadline, now)
}

impl Searcher {
    /// Start the official-site lookup for the articles Wikipedia returned.
    pub(super) fn start_official_lookup(
        &self,
        request: &SearchRequest,
        outcome: &EngineOutcome,
        tasks: &mut tokio::task::JoinSet<Vec<SearchResult>>,
    ) {
        if !self.settings.search.official_sites
            || !request.is_general_search()
            || outcome.engine != "wikipedia"
            || !tasks.is_empty()
        {
            return;
        }
        let Ok(items) = &outcome.items else {
            return;
        };
        let articles: Vec<crate::official::Article> = items
            .iter()
            .filter_map(|item| match item {
                EngineItem::Result(result) => crate::official::article_of(&result.url),
                _ => None,
            })
            .take(crate::official::MAX_ARTICLES)
            .collect();
        if articles.is_empty() {
            return;
        }
        let network = Arc::clone(&self.network);
        let kinds = crate::official::kinds_for(&request.query.query_text());
        let locale = request.language.clone();
        let cache = Arc::clone(&self.cache);
        let reader = self.page_reader.clone();
        tasks.spawn(async move {
            crate::official::lookup_cached(
                &network,
                &cache,
                &reader,
                &articles,
                &kinds,
                OFFICIAL_SITE_BUDGET,
                &locale,
            )
            .await
        });
    }

    /// Run one engine, turning a panic into a recorded failure instead of
    /// losing the whole search. Engine futures run inside `join_all` /
    /// `FuturesUnordered`, so a panic in `build_request`, `parse` or
    /// `check_quality` would otherwise unwind through the search task,
    /// discard every sibling engine's results and — because `record_failure`
    /// never ran — leave the breaker blind to a provider that now panics on
    /// every query. Offline engines already get this isolation for free from
    /// `spawn_blocking`'s `JoinError`; network engines get it here.
    pub(super) async fn run_engine_catching(
        &self,
        engine: &EngineHandle,
        request: &SearchRequest,
        deadline: Instant,
    ) -> EngineOutcome {
        use futures::FutureExt;
        let outcome = std::panic::AssertUnwindSafe(self.run_engine(engine, request, deadline))
            .catch_unwind()
            .await;
        match outcome {
            Ok(outcome) => outcome,
            Err(_) => {
                tracing::warn!(engine = %engine.name(), "engine run panicked");
                self.states.record_failure(
                    engine.name(),
                    FailureKind::Other,
                    &self.settings.search,
                );
                EngineOutcome {
                    engine: engine.name().to_string(),
                    weight: engine.weight(),
                    items: Err(FailureKind::Other),
                    elapsed: Duration::ZERO,
                    suspended: false,
                    reason: Some("engine panicked"),
                }
            }
        }
    }

    async fn run_engine(
        &self,
        engine: &EngineHandle,
        request: &SearchRequest,
        deadline: Instant,
    ) -> EngineOutcome {
        let name = engine.name().to_string();
        let weight = engine.weight();

        if let Some((remaining, reason)) = self.states.suspension(&name) {
            let kind = failure_kind_from_error_type(reason.as_deref().unwrap_or("suspended"));
            tracing::debug!(engine = %name, remaining = ?remaining, "engine suspended, skipping");
            return EngineOutcome {
                engine: name,
                weight,
                items: Err(kind),
                elapsed: Duration::ZERO,
                suspended: true,
                reason: None,
            };
        }

        // engine ごとの timeout は観測レイテンシから動的に決め、残り時間で上限を切る。
        // 締め切りを過ぎていれば走らせない。
        let now = Instant::now();
        let Some(timeout) = adaptive_engine_budget(
            self.states.latency_ewma(&name),
            engine.timeout(),
            deadline,
            now,
        ) else {
            return EngineOutcome {
                engine: name,
                weight,
                items: Err(FailureKind::Timeout),
                elapsed: Duration::ZERO,
                suspended: false,
                reason: None,
            };
        };

        // The circuit is the softer layer behind the suspension check: an
        // engine the window judged unhealthy waits here until its trial.
        // The budget check above runs first so a trial is never consumed by a
        // search that will not start the engine.
        match self.states.circuit_admission(&name, &self.settings.search) {
            CircuitAdmission::Allow | CircuitAdmission::Trial => {}
            CircuitAdmission::Skip { state, remaining } => {
                tracing::debug!(
                    engine = %name,
                    circuit = state.as_str(),
                    remaining = ?remaining,
                    "engine circuit open, skipping"
                );
                return EngineOutcome {
                    engine: name,
                    weight,
                    items: Err(FailureKind::Other),
                    elapsed: Duration::ZERO,
                    suspended: true,
                    reason: Some(circuit_reason(state)),
                };
            }
        }

        let started = Instant::now();

        Metrics::incr(&self.metrics.engine_requests, 1);
        let items = self.run_engine_inner(engine, request, timeout).await;
        let elapsed = started.elapsed();

        match &items {
            Ok(items) => {
                self.states
                    .record_success(&name, items.len(), elapsed, &self.settings.search)
            }
            Err(kind) => {
                Metrics::incr(&self.metrics.engine_errors, 1);
                if *kind == FailureKind::Timeout {
                    Metrics::incr(&self.metrics.engine_timeouts, 1);
                }
                self.states
                    .record_failure(&name, *kind, &self.settings.search);
            }
        }

        EngineOutcome {
            engine: name,
            weight,
            items,
            elapsed,
            suspended: false,
            reason: None,
        }
    }

    async fn run_engine_inner(
        &self,
        engine: &EngineHandle,
        request: &SearchRequest,
        timeout: Duration,
    ) -> Result<Vec<EngineItem>, FailureKind> {
        let mut query = std::borrow::Cow::Borrowed(&request.query);
        if engine.time_range_support() && request.time_range != query.time_range {
            query.to_mut().time_range = request.time_range;
        }
        let query = query.as_ref();
        // Database backed engines do their work on a blocking thread; the HTTP
        // path below only applies to network engines.
        if engine.is_offline() {
            let handle = Arc::clone(engine);
            let offline_query = query.clone();
            let pageno = request.pageno;
            let joined = tokio::time::timeout(
                timeout,
                tokio::task::spawn_blocking(move || handle.search_offline(&offline_query, pageno)),
            )
            .await;
            return match joined {
                Ok(Ok(Ok(items))) => check_quality(engine.name(), query, items),
                Ok(Ok(Err(error))) => Err(FailureKind::from(&error)),
                Ok(Err(_)) => Err(FailureKind::Other),
                Err(_) => Err(FailureKind::Timeout),
            };
        }
        let engine_request = engine
            .build_request(query, request.pageno)
            .map_err(|error| FailureKind::from(&error))?;
        let response = self
            .network
            .fetch(engine_request, timeout, Some(&self.cache), engine.proxy())
            .await
            .map_err(|error| {
                tracing::debug!(engine = %engine.name(), %error, "engine request failed");
                error.failure_kind()
            })?;
        let items = engine.parse(&response, query).map_err(|error| {
            tracing::debug!(engine = %engine.name(), %error, "engine response rejected");
            FailureKind::from(&error)
        })?;
        check_quality(engine.name(), query, items)
    }

    /// Run every engine at once, but stop waiting once the slow ones run past
    /// the grace window.
    ///
    /// A provider that never answers used to hold the whole search open to
    /// `timeout_limit`; measured on the science category that pinned 40% of
    /// requests at 3.0 s. Here the fast engines still answer together, and a
    /// straggler only keeps the request open for `early_stop_grace` seconds
    /// after the last engine that did answer. Reported outcomes keep their
    /// registry order and every started engine is accounted for: a cancelled
    /// one is reported as a timeout, so a smaller result set stays explicable.
    pub(super) async fn run_parallel_bounded<F>(
        &self,
        engines: &[EngineHandle],
        request: &SearchRequest,
        deadline: Instant,
        start_official: &F,
    ) -> Vec<EngineOutcome>
    where
        F: Fn(&EngineOutcome),
    {
        use futures::StreamExt;
        let grace = crate::settings::non_negative_timeout(self.settings.search.early_stop_grace)
            .unwrap_or(Duration::ZERO);
        let mut futures = futures::stream::FuturesUnordered::new();
        for (index, engine) in engines.iter().enumerate() {
            futures.push(async move {
                let outcome = self.run_engine_catching(engine, request, deadline).await;
                (index, outcome)
            });
        }
        let mut done: Vec<Option<EngineOutcome>> = (0..engines.len()).map(|_| None).collect();
        let mut last_answer: Option<Instant> = None;
        // Give up on the stragglers only once the search already has enough
        // results. A category with few engines (science has five) would
        // otherwise return nothing: the fast engines answer, the grace window
        // expires, and the slower ones that would have produced the results
        // are cancelled.
        let target = self.settings.search.staged_min_results.max(1);
        let mut collected = 0usize;
        loop {
            // Waiting on the future itself matters: a hung engine never
            // completes, so checking the window after a completion would block
            // until the search deadline, which is the tail this avoids.
            let next = match last_answer.filter(|_| collected >= target) {
                Some(answer) => {
                    let left = grace.saturating_sub(answer.elapsed());
                    if left.is_zero() {
                        break;
                    }
                    match tokio::time::timeout(left, futures.next()).await {
                        Ok(next) => next,
                        Err(_) => break,
                    }
                }
                None => futures.next().await,
            };
            let Some((index, outcome)) = next else {
                break;
            };
            if outcome.elapsed > Duration::ZERO {
                last_answer = Some(Instant::now());
            }
            if let Ok(items) = &outcome.items {
                collected += items.len();
            }
            start_official(&outcome);
            done[index] = Some(outcome);
        }
        done.into_iter()
            .enumerate()
            .map(|(index, outcome)| {
                outcome.unwrap_or_else(|| EngineOutcome {
                    engine: engines[index].name().to_string(),
                    weight: engines[index].weight(),
                    items: Err(FailureKind::Timeout),
                    elapsed: Duration::ZERO,
                    suspended: false,
                    reason: None,
                })
            })
            .collect()
    }

    /// Start engines tier by tier and stop once enough results were collected.
    ///
    /// SearXNG issue #6825: querying every engine at once is what makes many
    /// engines suspend together. The staged strategy starts a smaller tier,
    /// checks whether the results are already enough and only then continues.
    pub(super) async fn run_staged(
        &self,
        engines: &[EngineHandle],
        request: &SearchRequest,
        deadline: Instant,
    ) -> Vec<EngineOutcome> {
        let tier = self.settings.search.staged_tier.max(1);
        let target = self.settings.search.staged_min_results.max(1);
        // `engines` arrives already ranked best first by `search_inner`.
        let mut outcomes = Vec::new();
        let mut collected = 0usize;
        for chunk in engines.chunks(tier) {
            if Instant::now() >= deadline {
                break;
            }
            let tier_outcomes = futures::future::join_all(
                chunk
                    .iter()
                    .map(|engine| self.run_engine_catching(engine, request, deadline)),
            )
            .await;
            for outcome in &tier_outcomes {
                if let Ok(items) = &outcome.items {
                    collected += items.len();
                }
            }
            outcomes.extend(tier_outcomes);
            if collected >= target {
                break;
            }
        }
        outcomes
    }
}
