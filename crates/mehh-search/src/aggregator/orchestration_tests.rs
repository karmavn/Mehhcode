use super::*;
use crate::query::SearchIntent;
use execution::{adaptive_engine_budget, engine_budget, MIN_ADAPTIVE_TIMEOUT};
use crate::engine::{Engine, EngineError, EngineMeta, EngineRequest, EngineResponse};

type ApplicabilityPredicate = Box<dyn Fn(&Query) -> bool + Send + Sync>;

/// An engine that never touches the network: it either fails while
/// building the request or returns synthetic results.
struct FakeEngine {
    meta: EngineMeta,
    result_origin: &'static str,
    results: usize,
    build_error: bool,
    /// Panic inside `build_request`, to exercise the isolation an engine
    /// on the inline path gets from `run_engine_catching`.
    panic_on_build: bool,
    /// `false` puts the engine on the network path, which is the path
    /// that runs without `spawn_blocking`'s JoinError isolation.
    offline: bool,
    queries: std::sync::Mutex<Vec<Query>>,
    applicable: Option<ApplicabilityPredicate>,
    /// How long the fake engine takes, to exercise the bounded wait.
    delay: Option<Duration>,
    /// When true, results are page-scoped (`<name>/page<pageno>/<i>`)
    /// and the engine advertises paging, for deep-pages coverage.
    page_scoped: bool,
}

impl FakeEngine {
    fn build(name: &str, categories: &[&str], results: usize, build_error: bool) -> Arc<Self> {
        Self::build_with_predicate(name, categories, results, build_error, None)
    }

    fn build_with_predicate(
        name: &str,
        categories: &[&str],
        results: usize,
        build_error: bool,
        applicable: Option<ApplicabilityPredicate>,
    ) -> Arc<Self> {
        let config = crate::settings::EngineConfig::new(name, "fake", name, categories);
        let mut meta = EngineMeta::from_config(
            &config,
            crate::engine::EngineDefaults {
                categories: &["general"],
                shortcut: "fake",
                ..Default::default()
            },
        );
        meta.categories = categories.iter().map(|c| (*c).to_string()).collect();
        std::sync::Arc::new(Self {
            meta,
            result_origin: "https://example.com",
            results,
            build_error,
            panic_on_build: false,
            offline: true,
            queries: std::sync::Mutex::new(Vec::new()),
            applicable,
            delay: None,
            page_scoped: false,
        })
    }

    /// An engine on the network path whose `build_request` panics.
    fn panicking(name: &str, categories: &[&str]) -> Arc<Self> {
        let mut engine = Self::build(name, categories, 0, false);
        {
            let inner = std::sync::Arc::get_mut(&mut engine).unwrap();
            inner.panic_on_build = true;
            inner.offline = false;
        }
        engine
    }
}

impl Engine for FakeEngine {
    fn meta(&self) -> &EngineMeta {
        &self.meta
    }
    fn is_applicable(&self, query: &Query) -> bool {
        self.applicable
            .as_ref()
            .map(|predicate| predicate(query))
            .unwrap_or(true)
    }
    fn is_offline(&self) -> bool {
        self.offline
    }
    fn search_offline(
        &self,
        query: &Query,
        pageno: u32,
    ) -> Result<Vec<EngineItem>, EngineError> {
        self.build_request(query, pageno)?;
        if let Some(delay) = self.delay {
            std::thread::sleep(delay);
        }
        let mut paged = query.clone();
        paged.pageno = pageno;
        self.parse(
            &EngineResponse::new(200, "https://fake.invalid/", Vec::new()),
            &paged,
        )
    }
    fn build_request(&self, query: &Query, pageno: u32) -> Result<EngineRequest, EngineError> {
        let mut recorded = query.clone();
        recorded.pageno = pageno;
        self.queries.lock().unwrap().push(recorded);
        if self.panic_on_build {
            panic!("{} exploded while building a request", self.meta.name);
        }
        if self.build_error {
            return Err(EngineError::Message("boom".into()));
        }
        Ok(EngineRequest::get(format!(
            "https://fake.invalid/?q={}",
            crate::engine::util::encode(&query.query_text())
        )))
    }
    fn parse(
        &self,
        _response: &EngineResponse,
        query: &Query,
    ) -> Result<Vec<EngineItem>, EngineError> {
        Ok((0..self.results)
            .map(|index| {
                let url = if self.page_scoped {
                    format!(
                        "{}/{}/page{}/{index}",
                        self.result_origin, self.meta.name, query.pageno
                    )
                } else {
                    format!("{}/{}/{index}", self.result_origin, self.meta.name)
                };
                EngineItem::Result(SearchResult::new(
                    url,
                    format!("{} result {index}", self.meta.name),
                ))
            })
            .collect())
    }
}

fn searcher(engines: Vec<EngineHandle>) -> Searcher {
    let settings = Settings::defaults();
    let mut registry = EngineRegistry::default();
    for handle in engines {
        registry.push(handle);
    }
    let network = Network::from_settings(&settings).unwrap();
    let (local_index, wiki_index) = IndexSnapshot::default().handles();
    Searcher {
        embed_client: reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(15))
            .build()
            .unwrap(),
        page_reader: crate::fetch::PageReader::new(&settings.outgoing, &[]).unwrap(),
        local_index,
        wiki_index,
        index_reload: std::sync::Mutex::new(()),
        research_slots: research_slots(&settings),
        plugins: Arc::new(PluginManager::new()),
        settings: Arc::new(settings),
        registry: Arc::new(registry),
        network: Arc::new(network),
        cache: Arc::new(Cache::default()),
        states: Arc::new(EngineStates::new()),
        metrics: Arc::new(Metrics::new()),
    }
}

// trimmed for Mehhcode embedded use: tests that exercise a real local index
// were removed; the embedded fork ships without one (handles are always None).
fn query(text: &str, registry: &EngineRegistry) -> Query {
    Query::parse(text, registry, &[])
}

fn searcher_for_routes(engine: EngineHandle) -> Searcher {
    searcher(vec![engine])
}

#[tokio::test]
async fn deep_pages_merge_distinct_page_two_and_three_hits_then_truncate() {
    let mut paging = FakeEngine::build("paging", &["general"], 3, false);
    {
        let inner = Arc::get_mut(&mut paging).unwrap();
        inner.meta.paging = true;
        inner.page_scoped = true;
    }
    let mut searcher = searcher(vec![paging.clone()]);
    Arc::get_mut(&mut searcher.settings)
        .unwrap()
        .search
        .deep_pages = 2;
    let mut request = SearchRequest::new(query("rust deep pages", &searcher.registry));
    request.max_results = Some(9);
    let response = searcher.search(request).await;
    assert!(response.error.is_none(), "{:?}", response.error);
    let urls: Vec<&str> = response.results.iter().map(|r| r.url.as_str()).collect();
    assert_eq!(response.results.len(), 9, "{urls:?}");
    assert!(
        urls.iter().any(|url| url.contains("/page2/")),
        "page-2 hits merged: {urls:?}"
    );
    assert!(
        urls.iter().any(|url| url.contains("/page3/")),
        "page-3 hits merged: {urls:?}"
    );
    let pagenos: Vec<u32> = paging
        .queries
        .lock()
        .unwrap()
        .iter()
        .map(|q| q.pageno)
        .collect();
    assert_eq!(pagenos, [1, 2, 3], "deep_pages=2 fetches two extra pages");
    // Truncation to max_results still applies after the merge.
    let mut capped = SearchRequest::new(query("rust deep pages", &searcher.registry));
    capped.max_results = Some(4);
    let capped = searcher.search(capped).await;
    assert_eq!(capped.results.len(), 4, "{capped:?}");
}







#[tokio::test]
async fn recent_search_dispatches_only_explicit_ranges_with_request_precedence() {
    let mut capable = FakeEngine::build("capable", &["general"], 1, false);
    Arc::get_mut(&mut capable).unwrap().meta.time_range_support = true;
    let plain = FakeEngine::build("plain", &["general"], 1, false);
    let searcher = searcher(vec![plain.clone(), capable.clone()]);
    for (query_range, request_range) in [
        (None, None),
        (Some(TimeRange::Month), None),
        (None, Some(TimeRange::Day)),
        (Some(TimeRange::Month), Some(TimeRange::Day)),
    ] {
        let mut request = SearchRequest::new(query("latest rust release", &searcher.registry));
        request.query.time_range = query_range;
        request.time_range = request_range;
        let response = searcher.search(request).await;
        assert!(response.error.is_none());
        assert_eq!(
            capable.queries.lock().unwrap().pop().unwrap().time_range,
            request_range.or(query_range)
        );
        assert_eq!(
            plain.queries.lock().unwrap().pop().unwrap().time_range,
            query_range
        );
    }
}

#[tokio::test]
async fn staged_language_preference_respects_scope_and_neutral_fallback() {
    for (text, locale, expected) in [
        ("ocean tides", "", "plain"),
        ("海の潮汐", "", "localized"),
        ("바다 조수", "", "localized"),
        ("ocean tides", "fr_CA", "localized"),
        ("海の潮汐", "unknown", "plain"),
        ("海の潮汐", "all", "plain"),
    ] {
        let mut localized = FakeEngine::build("localized", &["general"], 1, false);
        Arc::get_mut(&mut localized).unwrap().meta.language_support = true;
        let mut searcher = searcher(vec![
            FakeEngine::build("plain", &["general"], 1, false),
            localized,
            FakeEngine::build("excluded", &["general"], 1, false),
        ]);
        let settings = &mut Arc::make_mut(&mut searcher.settings).search;
        settings.staged_tier = 1;
        settings.staged_min_results = 1;
        let mut query = query(text, &searcher.registry);
        query.locale = locale.into();
        let mut request = SearchRequest::new(query);
        request.engines = vec!["plain".into(), "localized".into()];
        request.strict_engines = true;
        request.strategy = crate::settings::SearchStrategy::Staged;
        assert_eq!(
            searcher.search(request).await.engines,
            [expected],
            "{text} {locale}"
        );
    }
}

#[tokio::test]
async fn comparable_hits_adjust_fusion_even_when_intent_is_misleading() {
    let mut waves = FakeEngine::build("waves", &["general", "science"], 1, false);
    Arc::get_mut(&mut waves).unwrap().meta.weight = 2.0;
    let mut headlines = FakeEngine::build("headlines", &["general", "news"], 1, false);
    Arc::get_mut(&mut headlines).unwrap().meta.weight = 2.0;
    let mut searcher = searcher(vec![waves, headlines]);
    let settings = &mut Arc::make_mut(&mut searcher.settings).search;
    settings.relevance_weight = 0.0;
    settings.authority_weight = 0.0;
    settings.consensus_weight = 0.0;
    settings.text_match_weight = 0.0;
    let mut request = SearchRequest::new(query("breaking waves", &searcher.registry));
    request.engines = vec!["waves".into(), "headlines".into()];
    request.strict_engines = true;
    let cold = searcher.search(request.clone()).await;
    assert_eq!(cold.engines[0], "headlines");
    assert_eq!(cold.results.len(), 2);
    assert!(cold.results.iter().all(|hit| hit.score == 2.0));

    let warm = searcher.search(request.clone()).await;
    assert_eq!(warm.results[0].engine, "waves");
    assert!(warm.results[0].score > 2.0 && warm.results[0].score <= 2.04);
    assert!(warm.results[1].score < 2.0 && warm.results[1].score >= 1.96);
    request.engines = vec!["waves".into()];
    let pinned = searcher.search(request).await;
    assert_eq!(pinned.engines, ["waves"]);
    assert_eq!(pinned.results[0].score, 2.0);
}

#[tokio::test]
async fn only_a_strong_intent_breaks_health_ties_within_strict_selection() {
    for (text, expected) in [
        ("breaking rust release", ["headlines", "plain", "developer"]),
        (
            "tokio::runtime panics on drop",
            ["developer", "plain", "headlines"],
        ),
        ("latest rust release", ["plain", "developer", "headlines"]),
    ] {
        let searcher = searcher(vec![
            FakeEngine::build("plain", &["general"], 1, false),
            FakeEngine::build("developer", &["general", "code"], 1, false),
            FakeEngine::build("headlines", &["general", "news"], 1, false),
            FakeEngine::build("excluded", &["general", "code", "news"], 1, false),
        ]);
        let mut request = SearchRequest::new(query(text, &searcher.registry));
        request.engines = vec!["plain".into(), "developer".into(), "headlines".into()];
        request.strict_engines = true;
        let response = searcher.search(request).await;
        assert_eq!(response.engines, expected, "{text}");
    }
}

#[tokio::test]
async fn explanations_are_opt_in_and_add_up_to_the_score() {
    let searcher = searcher(vec![
        FakeEngine::build("a", &["general"], 3, false),
        FakeEngine::build("b", &["general"], 2, false),
    ]);
    let mut request = SearchRequest::new(query("latest result", &searcher.registry));
    let plain = searcher.search(request.clone()).await;
    assert!(plain.query_understanding.is_none());
    assert!(plain.results.iter().all(|r| r.score_breakdown.is_none()));
    assert!(
        serde_json::to_value(&plain)
            .unwrap()
            .get("query_understanding")
            .is_none()
    );

    request.explain = true;
    let explained = searcher.search(request).await;
    assert_eq!(
        explained.query_understanding.as_ref().unwrap().intent,
        SearchIntent::News
    );
    assert_eq!(explained.results.len(), 5);
    for result in &explained.results {
        assert_eq!(result.score_breakdown.unwrap().total(), result.score);
    }
}

#[tokio::test]
async fn embedding_and_site_lifts_are_part_of_the_explanation() {
    let (address, _calls, server) = marker_embeddings("result 1").await;
    let mut searcher = searcher(vec![FakeEngine::build("a", &["general"], 3, false)]);
    let settings = &mut Arc::make_mut(&mut searcher.settings).search;
    settings.embedding_url = format!("http://{address}");
    settings.embedding_weight = 100.0;
    let mut request = SearchRequest::new(query("needle", &searcher.registry));
    let order = |response: &SearchResponse| -> Vec<String> {
        response.results.iter().map(|r| r.url.clone()).collect()
    };
    let plain = searcher.search(request.clone()).await;
    request.explain = true;
    let explained = searcher.search(request).await;
    server.abort();
    assert_eq!(order(&plain), order(&explained));
    let top = &explained.results[0];
    let mut breakdown = top.score_breakdown.unwrap();
    assert_eq!(breakdown.embedding, 100.0);
    assert_eq!(breakdown.total(), top.score);
    assert_eq!(explained.results[1].score_breakdown.unwrap().embedding, 0.0);

    let mut promoted = top.clone();
    assert!(promote(&mut promoted, 7.5));
    breakdown = promoted.score_breakdown.unwrap();
    assert_eq!(promoted.score, 7.5);
    assert!((breakdown.total() - 7.5).abs() < 1e-9);
    assert_eq!(breakdown.embedding, 100.0);

    breakdown.position = 1e18;
    breakdown.site_promotion = 0.0;
    promoted.score = breakdown.total();
    promoted.score_breakdown = Some(breakdown);
    assert!(!promote(&mut promoted, -0.05));
    assert_eq!(promoted.score, breakdown.total());
    assert_eq!(promoted.score_breakdown, Some(breakdown));
}

#[tokio::test]
async fn overflowing_embedding_vectors_keep_numeric_scores() {
    let app = axum::Router::new().route(
        "/v1/embeddings",
        axum::routing::post(|| async {
            axum::Json(serde_json::json!({
                "data": [
                    {"index": 0, "embedding": [1.0, 0.0]},
                    {"index": 1, "embedding": [1e100, 0.0]},
                    {"index": 2, "embedding": [1.0, 0.0]}
                ]
            }))
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let mut searcher = searcher(vec![FakeEngine::build("fixture", &["general"], 2, false)]);
    Arc::make_mut(&mut searcher.settings).search.embedding_url = format!("http://{address}");
    let mut request = SearchRequest::new(query("result", &searcher.registry));
    request.explain = true;
    let response = searcher.search(request).await;
    server.abort();

    assert_eq!(response.results.len(), 2);
    assert_eq!(response.results[0].score_breakdown.unwrap().embedding, 2.5);
    assert_eq!(response.results[1].score_breakdown.unwrap().embedding, 0.0);
    for result in serde_json::to_value(response).unwrap()["results"]
        .as_array()
        .unwrap()
    {
        let score = result["score"].as_f64().unwrap();
        let breakdown: crate::results::ScoreBreakdown =
            serde_json::from_value(result["score_breakdown"].clone()).unwrap();
        assert!((breakdown.total() - score).abs() < 1e-9);
    }
}




/// An embeddings endpoint that gives the query and pages containing
/// `marker` the same vector and every other page an orthogonal one.
async fn marker_embeddings(
    marker: &'static str,
) -> (
    std::net::SocketAddr,
    Arc<std::sync::atomic::AtomicUsize>,
    tokio::task::JoinHandle<()>,
) {
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let observed = Arc::clone(&calls);
    let app = axum::Router::new().route(
        "/v1/embeddings",
        axum::routing::post(move |axum::Json(body): axum::Json<serde_json::Value>| {
            let observed = Arc::clone(&observed);
            async move {
                observed.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let inputs = body
                    .get("input")
                    .and_then(|value| value.as_array())
                    .cloned()
                    .unwrap_or_default();
                let data: Vec<serde_json::Value> = inputs
                    .iter()
                    .enumerate()
                    .map(|(index, input)| {
                        let text = input.as_str().unwrap_or_default();
                        let vector = if index == 0 || text.contains(marker) {
                            vec![1.0, 0.0]
                        } else {
                            vec![0.0, 1.0]
                        };
                        serde_json::json!({ "index": index, "embedding": vector })
                    })
                    .collect();
                axum::Json(serde_json::json!({ "data": data }))
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (address, calls, server)
}





#[test]
fn semantic_weights_lift_the_number_without_reordering_the_source() {
    let hit = |score: f32, semantic: Option<f32>| Hit {
        url: String::new(),
        title: String::new(),
        snippet: String::new(),
        score,
        semantic,
    };
    // Without an embeddings endpoint the weights are the old uniform 1.0,
    // so BM25 order and the merged numbers do not move.
    let plain = [hit(7.0, None), hit(5.0, None)];
    assert_eq!(semantic_weights(&plain), vec![1.0, 1.0]);

    // A positive cosine lifts the merged number.
    let lifted = semantic_weights(&[hit(7.0, Some(1.0)), hit(5.0, Some(-1.0))]);
    assert_eq!(lifted[0], 1.5);
    assert_eq!(lifted[1], 1.0);

    // A later hit with a higher cosine still never outweighs an earlier
    // one: the blended order survives the position fusion.
    let inverted = semantic_weights(&[hit(7.0, Some(-1.0)), hit(5.0, Some(1.0))]);
    assert!(inverted[0] >= inverted[1]);
    assert!(inverted[0] / 1.0 > inverted[1] / 2.0);
}





#[tokio::test]
async fn a_routed_source_gets_its_requested_weight() {
    let web = FakeEngine::build("web", &["general"], 1, false);
    let arxiv = FakeEngine::build("arxiv", &["science"], 1, false);
    let mut searcher = searcher(vec![web, arxiv]);
    let settings = Arc::make_mut(&mut searcher.settings);
    settings.search.relevance_weight = 0.0;
    settings.search.authority_weight = 0.0;
    // This test isolates the routed weight, so every other ranking term
    // stays off.
    settings.search.consensus_weight = 0.0;
    settings.search.text_match_weight = 0.0;
    let request = SearchRequest::new(query("arxiv needle", &searcher.registry));
    let response = searcher.search(request).await;
    assert_eq!(response.results[0].engine, "arxiv");
    assert_eq!(response.results[0].score, ROUTED_WEIGHT);
    assert_eq!(response.results[1].score, 1.0);
}

#[tokio::test]
async fn official_lookups_are_started_once_and_respect_source_selection() {
    let searcher = searcher(vec![]);
    let outcome = EngineOutcome {
        engine: "wikipedia".to_string(),
        weight: 1.0,
        items: Ok(vec![EngineItem::Result(SearchResult::new(
            "https://en.wikipedia.org/wiki/Rust_(programming_language)",
            "Rust",
        ))]),
        elapsed: Duration::ZERO,
        suspended: false,
        reason: None,
    };
    let request = SearchRequest::new(query("rust", &searcher.registry));
    let mut tasks = tokio::task::JoinSet::new();
    searcher.start_official_lookup(&request, &outcome, &mut tasks);
    searcher.start_official_lookup(&request, &outcome, &mut tasks);
    assert_eq!(tasks.len(), 1);
    drop(tasks);

    let mut request = request;
    request.engines = vec!["wikipedia".to_string(), "wikidata".to_string()];
    let mut tasks = tokio::task::JoinSet::new();
    searcher.start_official_lookup(&request, &outcome, &mut tasks);
    assert!(tasks.is_empty());
}

#[test]
fn a_named_specialised_source_is_asked_without_its_name() {
    let general = FakeEngine::build("web", &["general"], 1, false);
    let arxiv = FakeEngine::build("arxiv", &["science"], 1, false);
    let steam = FakeEngine::build("steam", &["games"], 1, false);
    let searcher = searcher(vec![general.clone(), arxiv, steam]);
    let selected = vec![general as EngineHandle];

    let request =
        SearchRequest::new(query("attention is all you need arxiv", &searcher.registry));
    let (routed, routed_request) = searcher.site_routes(&request, &selected).unwrap();
    assert_eq!(routed.len(), 1);
    assert_eq!(routed[0].name(), "arxiv");
    assert_eq!(
        routed_request.query.query_text(),
        "attention is all you need"
    );
    // Every other engine still gets the query as typed.
    assert_eq!(
        request.query.query_text(),
        "attention is all you need arxiv"
    );

    // Only developer/science sources are routed, and a lone name is not.
    let crates = FakeEngine::build("crates.io", &["it", "packages"], 1, false);
    let searcher_with_crates = searcher_for_routes(crates);
    let request = SearchRequest::new(query(
        "crates.io serde crate",
        &searcher_with_crates.registry,
    ));
    let (_, routed_request) = searcher_with_crates.site_routes(&request, &[]).unwrap();
    assert_eq!(routed_request.query.query_text(), "serde");

    let github = FakeEngine::build("github", &[crate::categories::REPOSITORIES], 1, false);
    let searcher_with_github = searcher_for_routes(github);
    let request = SearchRequest::new(query(
        "tokio-rs tokio github",
        &searcher_with_github.registry,
    ));
    let (routed, routed_request) = searcher_with_github.site_routes(&request, &[]).unwrap();
    assert_eq!(routed.len(), 1);
    assert_eq!(routed[0].name(), "github");
    assert_eq!(routed_request.query.query_text(), "tokio-rs tokio");

    let request = SearchRequest::new(query("steam engine history", &searcher.registry));
    assert!(searcher.site_routes(&request, &selected).is_none());
    let request = SearchRequest::new(query("arxiv", &searcher.registry));
    assert!(searcher.site_routes(&request, &selected).is_none());
}

#[test]
fn local_index_diversity_keeps_order_and_exempts_single_host_indexes() {
    let hit = |host: &str, number| Hit {
        url: format!("https://{host}/{number}"),
        title: String::new(),
        snippet: String::new(),
        score: 1.0,
        semantic: None,
    };
    let same = (0..5).map(|i| hit("docs.example", i)).collect();
    assert_eq!(cap_per_host(same, 3).len(), 5);
    let mut mixed: Vec<_> = (0..5).map(|i| hit("docs.example", i)).collect();
    mixed.push(hit("reference.example", 0));
    let kept = cap_per_host(mixed, 3);
    assert_eq!(kept.len(), 4);
    assert_eq!(kept[0].url, "https://docs.example/0");
    assert_eq!(kept[2].url, "https://docs.example/2");
    assert_eq!(kept[3].url, "https://reference.example/0");
}

#[tokio::test]
async fn raw_content_uses_and_isolates_request_languages() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    let server = tokio::spawn(async move {
        for _ in 0..3 {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            let mut buffer = [0u8; 1024];
            loop {
                let count = stream.read(&mut buffer).await.unwrap();
                if count == 0 {
                    break;
                }
                request.extend_from_slice(&buffer[..count]);
                if request.windows(4).any(|window| window == b"\r\n\r\n") {
                    break;
                }
            }
            let request = String::from_utf8_lossy(&request).into_owned();
            let is_robots = request.starts_with("GET /robots.txt ");
            tx.send(request).unwrap();
            let body = if is_robots {
                ""
            } else {
                "<html><body>localized fixture text</body></html>"
            };
            let status = if is_robots { "404 Not Found" } else { "200 OK" };
            let response = format!(
                "HTTP/1.1 {status}\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(response.as_bytes()).await.unwrap();
        }
    });

    let mut searcher = searcher(vec![]);
    searcher.page_reader = crate::fetch::PageReader::new(
        &searcher.settings.outgoing,
        &[("example.org".into(), address)],
    )
    .unwrap();
    let url = "http://example.org/article";
    let mut english = vec![SearchResult::new(url, "fixture")];
    searcher
        .attach_raw_content(
            &mut english,
            &crate::fetch::AcceptLanguage::parse("en-US").unwrap(),
        )
        .await;
    assert!(english[0].raw_content.is_some());
    let mut japanese = vec![SearchResult::new(url, "fixture")];
    searcher
        .attach_raw_content(
            &mut japanese,
            &crate::fetch::AcceptLanguage::parse("ja-JP").unwrap(),
        )
        .await;
    assert!(japanese[0].raw_content.is_some());

    let _robots = rx.recv().await.unwrap();
    let english_request = rx.recv().await.unwrap();
    let japanese_request = rx.recv().await.unwrap();
    assert!(
        english_request
            .to_ascii_lowercase()
            .contains("accept-language: en-us")
    );
    assert!(
        japanese_request
            .to_ascii_lowercase()
            .contains("accept-language: ja-jp")
    );
    server.await.unwrap();
}

#[tokio::test]
async fn raw_content_refuses_private_result_urls() {
    let searcher = searcher(vec![]);
    let mut results = vec![SearchResult::new(
        "http://127.0.0.1:9/private",
        "poisoned result",
    )];
    searcher
        .attach_raw_content(&mut results, &crate::fetch::AcceptLanguage::default())
        .await;
    assert!(results[0].raw_content.is_none());
    assert!(results[0].raw_content_truncated.is_none());
    assert_eq!(
        results[0].raw_content_status.as_deref(),
        Some("fetch_failed")
    );
}

#[tokio::test]
async fn raw_content_statuses_report_success_and_limit() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        loop {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buffer = [0u8; 1024];
            loop {
                let count = stream.read(&mut buffer).await.unwrap();
                if count == 0 || buffer[..count].windows(4).any(|w| w == b"\r\n\r\n") {
                    break;
                }
            }
            let request = String::from_utf8_lossy(&buffer).into_owned();
            let is_robots = request.starts_with("GET /robots.txt ");
            let body = if is_robots {
                ""
            } else {
                "<html><body>fixture body text</body></html>"
            };
            let status = if is_robots { "404 Not Found" } else { "200 OK" };
            stream
                .write_all(
                    format!(
                        "HTTP/1.1 {status}\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
        }
    });

    let mut searcher = searcher(vec![]);
    searcher.page_reader = crate::fetch::PageReader::new(
        &searcher.settings.outgoing,
        &[("example.org".into(), address)],
    )
    .unwrap();
    let mut results = vec![
        SearchResult::new("http://example.org/first", "fixture"),
        SearchResult::new("http://example.org/second", "fixture"),
    ];
    Arc::make_mut(&mut searcher.settings)
        .search
        .raw_content_limit = 1;
    searcher
        .attach_raw_content(&mut results, &crate::fetch::AcceptLanguage::default())
        .await;
    assert_eq!(results[0].raw_content_status.as_deref(), Some("ok"));
    assert!(results[0].raw_content.is_some());
    assert!(results[0].raw_content_error.is_none());
    assert_eq!(
        results[1].raw_content_status.as_deref(),
        Some("not_requested")
    );
    assert!(results[1].raw_content.is_none());
    assert!(results[1].raw_content_truncated.is_none());
    server.abort();
}

#[tokio::test]
async fn site_retry_preserves_query_options() {
    let selected = FakeEngine::build("selected", &["general"], 0, true);
    let mut searcher = searcher(vec![selected.clone()]);
    Arc::make_mut(&mut searcher.settings)
        .search
        .site_scoped_retry = true;
    let mut original = query(":ja rust traits", &searcher.registry);
    original.safesearch = 2;
    original.time_range = Some(TimeRange::Week);
    original.locale = "ja-JP".into();
    let request = SearchRequest::new(original.clone());

    searcher.site_scoped_retry(&request, Vec::new()).await;

    let queries = selected.queries.lock().unwrap();
    assert_eq!(queries.len(), 1);
    let retried = &queries[0];
    assert_eq!(retried.query_text(), "site:doc.rust-lang.org rust traits");
    assert_eq!(retried.safesearch, original.safesearch);
    assert_eq!(retried.time_range, original.time_range);
    assert_eq!(retried.locale, original.locale);
    assert_eq!(retried.languages, original.languages);
    assert_eq!(retried.engine_refs, original.engine_refs);
}

#[tokio::test]
async fn site_retry_does_not_expand_explicit_source_queries() {
    let selected = FakeEngine::build("selected", &["general"], 0, true);
    let mut searcher = searcher(vec![selected.clone()]);
    Arc::make_mut(&mut searcher.settings)
        .search
        .site_scoped_retry = true;
    let request = SearchRequest::new(query("!selected rust traits", &searcher.registry));
    searcher.site_scoped_retry(&request, Vec::new()).await;
    assert!(selected.queries.lock().unwrap().is_empty());
}

#[tokio::test]
async fn site_retry_resorts_results_after_a_duplicate_only_boost() {
    let mut engine = FakeEngine::build("rust", &["general"], 1, false);
    Arc::get_mut(&mut engine).unwrap().result_origin = "https://doc.rust-lang.org";
    let mut searcher = searcher(vec![engine]);
    Arc::make_mut(&mut searcher.settings)
        .search
        .site_scoped_retry = true;
    let request = SearchRequest::new(query("rust traits", &searcher.registry));
    let result = |url, score| SearchResult {
        score,
        ..SearchResult::new(url, "Rust traits")
    };
    let first = result("https://example.org/reference", 10.0);
    let second = result("https://example.net/reference", 9.0);
    let duplicate = result("https://doc.rust-lang.org/rust/0", 2.0);
    let results = searcher
        .site_scoped_retry(&request, vec![first, second, duplicate])
        .await;

    assert_eq!(results.len(), 3);
    assert_eq!(results[1].url, "https://doc.rust-lang.org/rust/0");
    assert_eq!(results[1].score, 9.5);
    assert_eq!(results[2].score, 9.0);
}

#[tokio::test]
async fn site_retry_discounts_new_results_below_a_nonpositive_reference() {
    let mut engine = FakeEngine::build("rust", &["general"], 3, false);
    Arc::get_mut(&mut engine).unwrap().result_origin = "https://doc.rust-lang.org";
    let mut searcher = searcher(vec![engine]);
    Arc::make_mut(&mut searcher.settings)
        .search
        .site_scoped_retry = true;
    let mut request = SearchRequest::new(query("rust traits", &searcher.registry));
    request.explain = true;
    for score in [0.0, -10.0] {
        let reference = SearchResult {
            score,
            ..SearchResult::new("https://example.org/reference", "Rust traits")
        };
        let results = searcher.site_scoped_retry(&request, vec![reference]).await;
        assert_eq!(results.len(), 4);
        assert_eq!(results[0].url, "https://example.org/reference");
        assert!(results.windows(2).all(|pair| pair[0].score > pair[1].score));
        for item in &results[1..] {
            assert!((item.score_breakdown.unwrap().total() - item.score).abs() < 1e-9);
        }
    }
}

#[tokio::test]
async fn non_general_categories_keep_score_order() {
    let mut preferred = FakeEngine::build("preferred", &["general", "news"], 2, false);
    Arc::get_mut(&mut preferred).unwrap().meta.weight = 10.0;
    let mut other = FakeEngine::build("other", &["general", "news"], 1, false);
    Arc::get_mut(&mut other).unwrap().result_origin = "https://example.org";
    let mut searcher = searcher(vec![preferred, other]);
    Arc::make_mut(&mut searcher.settings)
        .search
        .max_results_per_domain = 1;
    let mut request = SearchRequest::new(query("result", &searcher.registry));
    for (category, other_index) in [("general", 1), ("news", 2)] {
        request.categories = vec![category.into()];
        let results = searcher.search(request.clone()).await.results;
        assert_eq!(results.len(), 3);
        assert!(results[other_index].url.starts_with("https://example.org/"));
    }
}

#[test]
fn engines_of_the_selected_category_are_used() {
    let searcher = searcher(vec![
        FakeEngine::build("web engine", &["general"], 1, true),
        FakeEngine::build("image engine", &["images"], 1, true),
    ]);
    let request = SearchRequest::new(query("cats", &searcher.registry));
    let selected: Vec<String> = searcher
        .select_engines(&request)
        .iter()
        .map(|engine| engine.name().to_string())
        .collect();
    assert_eq!(selected, vec!["web engine".to_string()]);
}

#[test]
fn a_bang_selects_a_single_engine() {
    let searcher = searcher(vec![
        FakeEngine::build("web engine", &["general"], 1, true),
        FakeEngine::build("image engine", &["images"], 1, true),
    ]);
    let registry = searcher.registry.clone();
    let request = SearchRequest::new(query("!image_engine cats", &registry));
    let selected: Vec<String> = searcher
        .select_engines(&request)
        .iter()
        .map(|engine| engine.name().to_string())
        .collect();
    assert_eq!(selected, vec!["image engine".to_string()]);
}

/// The engine's own timeout is the ceiling when the deadline is far away.
#[test]
fn engine_budget_uses_the_engine_timeout_when_the_deadline_is_far() {
    let now = Instant::now();
    let budget = engine_budget(Duration::from_secs(4), now + Duration::from_secs(30), now);
    assert_eq!(budget, Some(Duration::from_secs(4)));
}

/// The search deadline cuts a slow engine short, so one slow engine cannot
/// hold the whole request open.
#[test]
fn engine_budget_is_cut_by_the_search_deadline() {
    let now = Instant::now();
    let budget = engine_budget(
        Duration::from_secs(20),
        now + Duration::from_millis(300),
        now,
    );
    assert_eq!(budget, Some(Duration::from_millis(300)));
}

/// A request whose deadline has already passed must not start engines at all.
/// Before this, a short `timeout_limit` was applied to every engine, so engines
/// that had already answered in time were also reported as timeouts and their
/// results were dropped (measured: a 45 ms engine failed under a 100 ms limit).
#[test]
fn engine_budget_is_none_after_the_deadline() {
    let now = Instant::now();
    assert_eq!(
        engine_budget(Duration::from_secs(4), now, now + Duration::from_millis(1)),
        None
    );
}

/// No observation yet: the engine's own timeout stays the ceiling.
#[test]
fn adaptive_budget_without_observations_uses_the_engine_timeout() {
    let now = Instant::now();
    assert_eq!(
        adaptive_engine_budget(
            0.0,
            Duration::from_secs(4),
            now + Duration::from_secs(30),
            now
        ),
        Some(Duration::from_secs(4))
    );
}

/// The observed latency scaled by the safety factor decides the budget.
#[test]
fn adaptive_budget_scales_with_the_observed_latency() {
    let now = Instant::now();
    assert_eq!(
        adaptive_engine_budget(
            1.0,
            Duration::from_secs(4),
            now + Duration::from_secs(30),
            now
        ),
        Some(Duration::from_secs(2)),
        "ewma 1.0s * factor 2.0"
    );
}

/// A fast engine is not cut below the safe floor.
#[test]
fn adaptive_budget_clamps_to_the_floor() {
    let now = Instant::now();
    assert_eq!(
        adaptive_engine_budget(
            0.05,
            Duration::from_secs(4),
            now + Duration::from_secs(30),
            now
        ),
        Some(MIN_ADAPTIVE_TIMEOUT),
        "ewma 0.05s * 2.0 = 0.1s is below the floor"
    );
}

/// A slow engine never gets more than its own configured timeout.
#[test]
fn adaptive_budget_is_capped_by_the_engine_timeout() {
    let now = Instant::now();
    assert_eq!(
        adaptive_engine_budget(
            30.0,
            Duration::from_secs(4),
            now + Duration::from_secs(60),
            now
        ),
        Some(Duration::from_secs(4))
    );
}

/// An engine timeout below the floor is its own floor.
#[test]
fn adaptive_budget_below_the_floor_uses_the_engine_timeout() {
    let now = Instant::now();
    assert_eq!(
        adaptive_engine_budget(
            0.01,
            Duration::from_millis(200),
            now + Duration::from_secs(30),
            now
        ),
        Some(Duration::from_millis(200))
    );
}

/// The whole-search deadline still cuts the adaptive budget short, and a
/// passed deadline means the engine does not run at all.
#[test]
fn adaptive_budget_respects_the_search_deadline() {
    let now = Instant::now();
    assert_eq!(
        adaptive_engine_budget(
            1.0,
            Duration::from_secs(4),
            now + Duration::from_millis(300),
            now
        ),
        Some(Duration::from_millis(300))
    );
    assert_eq!(
        adaptive_engine_budget(
            1.0,
            Duration::from_secs(4),
            now,
            now + Duration::from_millis(1)
        ),
        None
    );
}

#[tokio::test]
async fn timeout_restores_configured_budget_until_a_new_success() {
    let mut engine = FakeEngine::build("slow", &["general"], 1, false);
    let fake = Arc::get_mut(&mut engine).unwrap();
    fake.delay = Some(Duration::from_millis(600));
    fake.meta.timeout = Duration::from_secs(2);
    let searcher = searcher(vec![engine]);
    searcher.states.record_success(
        "slow",
        1,
        Duration::from_millis(100),
        &searcher.settings.search,
    );
    let request = SearchRequest::new(query("cats", &searcher.registry));

    let now = Instant::now();
    let budget = |remaining| {
        adaptive_engine_budget(
            searcher.states.latency_ewma("slow"),
            Duration::from_secs(2),
            now + remaining,
            now,
        )
    };
    assert_eq!(
        budget(Duration::from_secs(3)),
        Some(Duration::from_millis(500))
    );
    let first = searcher.search(request.clone()).await;
    assert_eq!(first.unresponsive_engines[0].error_type, "timeout");
    assert_eq!(budget(Duration::from_secs(3)), Some(Duration::from_secs(2)));
    assert_eq!(
        budget(Duration::from_millis(200)),
        Some(Duration::from_millis(200))
    );
    let recovered = searcher.search(request).await;
    assert_eq!(recovered.results.len(), 1);
    assert!(recovered.unresponsive_engines.is_empty());
    assert!(searcher.states.latency_ewma("slow") >= 0.6);
}

/// Below the result target the search keeps waiting: a category with few
/// engines must not answer with nothing just because one engine is slow.
#[tokio::test]
async fn a_slow_engine_is_still_awaited_below_the_result_target() {
    let mut slow_engine = FakeEngine::build("slow", &["general"], 3, false);
    // Inside the search deadline but well past the grace window.
    Arc::get_mut(&mut slow_engine).unwrap().delay = Some(Duration::from_millis(600));
    let fast = FakeEngine::build("fast", &["general"], 1, false);
    let mut searcher = searcher(vec![slow_engine, fast]);
    searcher.settings = Arc::new({
        let mut settings = (*searcher.settings).clone();
        settings.search.early_stop_grace = 0.05;
        settings.search.staged_min_results = 5;
        settings
    });

    let request = SearchRequest::new(query("cats", &searcher.registry));
    let response = searcher.search(request).await;

    assert_eq!(
        response.results.len(),
        4,
        "the slow engine's results are kept: the target was not reached"
    );
}
/// A straggler must not hold the request open to the deadline: once an
/// engine has answered, the bounded wait gives the rest only the grace
/// window and reports the cancelled ones as timeouts.
#[tokio::test]
async fn a_straggler_does_not_hold_the_search_open() {
    let mut slow_engine = FakeEngine::build("slow", &["general"], 1, false);
    // Long enough that waiting for it would fail the assertion below.
    Arc::get_mut(&mut slow_engine).unwrap().delay = Some(Duration::from_secs(2));
    // Enough results to satisfy the early-stop target on its own.
    let fast = FakeEngine::build("fast", &["general"], 12, false);
    let mut searcher = searcher(vec![slow_engine, fast]);
    searcher.settings = Arc::new({
        let mut settings = (*searcher.settings).clone();
        settings.search.early_stop_grace = 0.2;
        settings.search.staged_min_results = 10;
        settings
    });

    let request = SearchRequest::new(query("cats", &searcher.registry));
    let started = Instant::now();
    let response = searcher.search(request).await;
    let elapsed = started.elapsed();

    assert!(
        elapsed < Duration::from_millis(1_200),
        "the slow engine held the search for {elapsed:?}"
    );
    assert_eq!(response.results.len(), 12, "the fast engine still answers");
    assert!(
        response
            .unresponsive_engines
            .iter()
            .any(|engine| engine.engine == "slow"),
        "the cancelled engine is reported, not silently dropped"
    );
}
#[tokio::test]
async fn failing_engines_are_reported_as_unresponsive() {
    let searcher = searcher(vec![FakeEngine::build("broken", &["general"], 0, true)]);
    let request = SearchRequest::new(query("cats", &searcher.registry));
    let response = searcher.search(request).await;
    assert!(response.results.is_empty());
    assert_eq!(response.unresponsive_engines.len(), 1);
    assert_eq!(response.unresponsive_engines[0].engine, "broken");
}

/// Health-aware ranking: a degraded engine moves behind a healthy one in
/// the run order instead of ahead of it.
#[tokio::test]
async fn degraded_engines_run_behind_healthy_ones() {
    let searcher = searcher(vec![
        FakeEngine::build("bad", &["general"], 2, false),
        FakeEngine::build("good", &["general"], 2, false),
    ]);
    // Degrade "bad" (two soft failures suspend it briefly) and make
    // "good" look fast and healthy.
    searcher
        .states
        .record_failure("bad", FailureKind::Other, &searcher.settings.search);
    searcher
        .states
        .record_failure("bad", FailureKind::Other, &searcher.settings.search);
    searcher.states.record_success(
        "good",
        2,
        Duration::from_millis(40),
        &searcher.settings.search,
    );

    let request = SearchRequest::new(query("cats", &searcher.registry));
    let response = searcher.search(request).await;
    assert_eq!(
        response.engines.first().map(String::as_str),
        Some("good"),
        "the healthy engine is ranked first, got {response:?}"
    );
    assert!(
        response.engines.contains(&"bad".to_string()),
        "the degraded engine still ran as fallback"
    );
}

#[tokio::test]
async fn pinned_offline_failure_or_empty_answer_stays_scoped() {
    for fails in [true, false] {
        let primary = FakeEngine::build("primary", &["general"], 0, fails);
        let backup = FakeEngine::build("backup", &["general"], 3, false);
        let searcher = searcher(vec![primary.clone(), backup.clone()]);
        let mut request = SearchRequest::new(query("cats", &searcher.registry));
        request.engines = vec!["primary".into(), "unknown".into()];
        let response = searcher.search(request).await;
        assert!(response.error.is_none());
        assert!(response.results.is_empty());
        assert_eq!(response.engines, ["primary"]);
        assert_eq!(response.unresponsive_engines.len(), usize::from(fails));
        assert_eq!(primary.queries.lock().unwrap().len(), 1);
        assert!(backup.queries.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn disabled_known_engine_does_not_select_defaults() {
    let backup = FakeEngine::build("backup", &["general"], 3, false);
    let searcher = searcher(vec![
        FakeEngine::build("primary", &["general"], 1, false),
        backup.clone(),
    ]);
    let mut request = SearchRequest::new(query("cats", &searcher.registry));
    request.engines = vec!["PRIMARY".into()];
    request.disabled_engines = vec!["primary".into()];
    let response = searcher.search(request).await;
    assert!(response.error.is_some());
    assert!(response.engines.is_empty());
    assert!(backup.queries.lock().unwrap().is_empty());
}

#[tokio::test]
async fn staged_failure_advances_only_to_selected_engines() {
    let other = FakeEngine::build("other", &["general"], 3, false);
    let mut searcher = searcher(vec![
        FakeEngine::build("primary", &["general"], 0, true),
        FakeEngine::build("backup", &["general"], 2, false),
        other.clone(),
    ]);
    Arc::make_mut(&mut searcher.settings).search.staged_tier = 1;
    let mut request = SearchRequest::new(query("cats", &searcher.registry));
    request.engines = vec!["primary".into(), "backup".into()];
    request.strategy = crate::settings::SearchStrategy::Staged;
    let response = searcher.search(request).await;
    assert_eq!(response.engines, ["primary", "backup"]);
    assert_eq!(response.unresponsive_engines[0].engine, "primary");
    assert_eq!(response.results.len(), 2);
    assert!(other.queries.lock().unwrap().is_empty());
}

#[tokio::test]
async fn staged_deadline_does_not_report_an_unstarted_tier() {
    let mut slow = FakeEngine::build("slow", &["general"], 1, false);
    Arc::get_mut(&mut slow).unwrap().delay = Some(Duration::from_millis(300));
    let backup = FakeEngine::build("backup", &["general"], 1, false);
    let mut searcher = searcher(vec![slow, backup.clone()]);
    Arc::make_mut(&mut searcher.settings).search.staged_tier = 1;
    let mut request = SearchRequest::new(query("cats", &searcher.registry));
    request.strategy = crate::settings::SearchStrategy::Staged;
    request.timeout_limit = Some(0.1);
    let response = searcher.search(request).await;
    assert_eq!(response.engines, ["slow"]);
    assert_eq!(response.unresponsive_engines.len(), 1);
    assert_eq!(response.unresponsive_engines[0].error_type, "timeout");
    assert!(backup.queries.lock().unwrap().is_empty());
}

#[tokio::test]
async fn circuit_broken_bang_does_not_contact_other_engines() {
    let primary = FakeEngine::build("primary", &["general"], 0, false);
    let backup = FakeEngine::build("backup", &["general"], 2, false);
    let mut searcher = searcher(vec![primary.clone(), backup.clone()]);
    searcher.settings = Arc::new({
        let mut settings = (*searcher.settings).clone();
        settings.search.circuit = crate::settings::CircuitSettings {
            window: 2,
            minimum_samples: 2,
            failure_ratio: 1.0,
            ..Default::default()
        };
        settings
    });
    // Open the primary's circuit.
    searcher
        .states
        .record_failure("primary", FailureKind::Timeout, &searcher.settings.search);
    searcher
        .states
        .record_failure("primary", FailureKind::Timeout, &searcher.settings.search);

    let request = SearchRequest::new(query("!primary cats", &searcher.registry));
    assert_eq!(request.explicit_engines(), ["primary"]);
    let response = searcher.search(request).await;
    assert!(response.results.is_empty());
    assert_eq!(response.engines, ["primary"]);
    assert!(primary.queries.lock().unwrap().is_empty());
    assert!(backup.queries.lock().unwrap().is_empty());
    let primary = response
        .unresponsive_engines
        .iter()
        .find(|engine| engine.engine == "primary")
        .expect("the skipped primary is reported");
    assert!(
        primary.error_type.contains("circuit"),
        "the circuit skip is the reported reason, got {}",
        primary.error_type
    );
}

/// No fallback when the primary answered: the backup is not queried.
#[tokio::test]
async fn a_successful_primary_does_not_trigger_fallback() {
    let searcher = searcher(vec![
        FakeEngine::build("primary", &["general"], 2, false),
        FakeEngine::build("backup", &["general"], 3, false),
    ]);
    let mut request = SearchRequest::new(query("cats", &searcher.registry));
    request.engines = vec!["primary".to_string()];

    let response = searcher.search(request).await;
    assert_eq!(response.results.len(), 2);
    assert!(
        !response.engines.contains(&"backup".to_string()),
        "the backup must not run when the primary answered"
    );
}

/// Strict requests keep SearXNG semantics: no silent fallback.
#[tokio::test]
async fn strict_requests_do_not_fall_back() {
    let searcher = searcher(vec![
        FakeEngine::build("primary", &["general"], 0, true),
        FakeEngine::build("backup", &["general"], 3, false),
    ]);
    let mut request = SearchRequest::new(query("cats", &searcher.registry));
    request.engines = vec!["primary".to_string()];
    request.strict_engines = true;

    let response = searcher.search(request).await;
    assert!(response.results.is_empty());
    assert!(!response.engines.contains(&"backup".to_string()));
}

/// A request pinned to the local index never falls back to the network.

#[tokio::test]
async fn inapplicable_engines_are_skipped_without_failure() {
    let searcher = searcher(vec![
        FakeEngine::build_with_predicate(
            "syntax engine",
            &["general"],
            1,
            true,
            Some(Box::new(|query| query.query_text().starts_with("run:"))),
        ),
        FakeEngine::build("web engine", &["general"], 0, true),
    ]);
    let request = SearchRequest::new(query("ordinary query", &searcher.registry));
    let response = searcher.search(request).await;
    assert!(!response.engines.contains(&"syntax engine".to_string()));
    assert!(
        response
            .unresponsive_engines
            .iter()
            .all(|engine| engine.engine != "syntax engine")
    );
}

#[tokio::test]
async fn matching_syntax_keeps_the_engine_in_the_run_set() {
    let searcher = searcher(vec![FakeEngine::build_with_predicate(
        "syntax engine",
        &["general"],
        0,
        true,
        Some(Box::new(|query| query.query_text().starts_with("run:"))),
    )]);
    let request = SearchRequest::new(query("run: value", &searcher.registry));
    let response = searcher.search(request).await;
    assert_eq!(response.engines, vec!["syntax engine".to_string()]);
    assert_eq!(response.unresponsive_engines.len(), 1);
}

#[tokio::test]
async fn strict_engines_fails_on_unknown_names() {
    let searcher = searcher(vec![FakeEngine::build("web engine", &["general"], 1, true)]);
    let mut request = SearchRequest::new(query("cats", &searcher.registry));
    request.engines = vec!["web engine".to_string(), "nope".to_string()];
    request.strict_engines = true;
    let response = searcher.search(request).await;
    assert_eq!(response.error.as_deref(), Some("unknown engines: nope"),);
}

#[tokio::test]
async fn a_panicking_engine_is_a_recorded_failure_not_a_dead_search() {
    let panic = FakeEngine::panicking("kaput", &["general"]);
    let good = FakeEngine::build("good", &["general"], 2, false);
    let searcher = searcher(vec![panic, good]);
    for round in 1..=2 {
        let response = searcher
            .search(SearchRequest::new(query("needle", &searcher.registry)))
            .await;
        assert!(response.error.is_none(), "round {round}: search answers");
        assert_eq!(
            response.results.len(),
            2,
            "round {round}: the healthy engine's results survive"
        );
        let dead = response
            .unresponsive_engines
            .iter()
            .find(|entry| entry.engine == "kaput")
            .expect("the panicking engine is listed as unresponsive");
        assert_eq!(dead.error_type, "engine panicked");
    }
    // The failure was recorded twice, so the breaker can see the engine:
    // without the isolation the panic unwound past `record_failure`.
    let snapshot = searcher
        .states
        .snapshot()
        .into_iter()
        .find(|s| s.engine == "kaput")
        .expect("the panicking engine has state");
    assert_eq!(snapshot.stats.errors, 2);
    assert_eq!(snapshot.consecutive_failures, 2);
}

#[tokio::test]
async fn strict_engines_passes_when_all_names_exist() {
    let searcher = searcher(vec![FakeEngine::build("web engine", &["general"], 1, true)]);
    let mut request = SearchRequest::new(query("cats", &searcher.registry));
    request.engines = vec!["web engine".to_string()];
    request.strict_engines = true;
    let response = searcher.search(request).await;
    assert!(response.error.is_none());
}

#[tokio::test]
async fn unknown_engine_names_fall_back_without_strict() {
    let searcher = searcher(vec![FakeEngine::build("web engine", &["general"], 1, true)]);
    let mut request = SearchRequest::new(query("cats", &searcher.registry));
    request.engines = vec!["nope".to_string()];
    let response = searcher.search(request).await;
    assert!(response.error.is_none());
}

#[tokio::test]
async fn no_engine_selected_is_an_error() {
    let searcher = searcher(vec![FakeEngine::build(
        "image engine",
        &["images"],
        1,
        true,
    )]);
    let mut request = SearchRequest::new(query("cats", &searcher.registry));
    request.categories = vec!["videos".to_string()];
    let response = searcher.search(request).await;
    assert!(response.error.is_some());
}

#[tokio::test]
async fn external_bangs_redirect() {
    let searcher = searcher(vec![FakeEngine::build("web engine", &["general"], 1, true)]);
    let request = SearchRequest::new(query("!!w cats", &searcher.registry));
    let response = searcher.search(request).await;
    assert_eq!(
        response.redirect_url.as_deref(),
        Some("https://en.wikipedia.org/wiki/Special:Search?search=cats")
    );
}

#[tokio::test]
async fn suspended_engines_are_skipped() {
    let searcher = searcher(vec![FakeEngine::build("broken", &["general"], 0, true)]);
    searcher.states.record_failure(
        "broken",
        FailureKind::TooManyRequests,
        &searcher.settings.search,
    );
    let request = SearchRequest::new(query("cats", &searcher.registry));
    let response = searcher.search(request).await;
    assert_eq!(response.unresponsive_engines.len(), 1);
    assert!(response.unresponsive_engines[0].suspended);
    assert_eq!(
        response.unresponsive_engines[0].error_type,
        "too many requests"
    );
}

#[tokio::test]
async fn an_open_circuit_skips_the_engine_with_a_reason() {
    let engine = FakeEngine::build("flaky", &["general"], 1, false);
    let mut searcher = searcher(vec![engine.clone()]);
    Arc::make_mut(&mut searcher.settings).search.circuit = crate::settings::CircuitSettings {
        window: 2,
        minimum_samples: 2,
        failure_ratio: 1.0,
        ..crate::settings::CircuitSettings::default()
    };
    // Two soft failures in a window of two open the circuit.
    searcher
        .states
        .record_failure("flaky", FailureKind::Timeout, &searcher.settings.search);
    searcher
        .states
        .record_failure("flaky", FailureKind::Timeout, &searcher.settings.search);

    let request = SearchRequest::new(query("cats", &searcher.registry));
    let response = searcher.search(request).await;

    assert!(response.results.is_empty(), "the engine never ran");
    assert!(
        engine.queries.lock().unwrap().is_empty(),
        "the circuit kept the request from being built"
    );
    let entry = response
        .unresponsive_engines
        .iter()
        .find(|entry| entry.engine == "flaky")
        .expect("the skipped engine is still reported");
    assert_eq!(entry.error_type, "circuit open");
    assert!(entry.suspended, "a skipped engine is reported as suspended");
}

#[tokio::test]
async fn cleanup_index_modes() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct CountingSource(Arc<AtomicUsize>);
    impl crate::fetch::PageSource for CountingSource {
        fn fetch<'a>(
            &'a self,
            _url: &'a reqwest::Url,
            _max_chars: usize,
        ) -> futures::future::BoxFuture<'a, Result<crate::fetch::FetchedPage, String>> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Err("unexpected fetch".to_string()) })
        }
    }

    let make_searcher = || {
        let fake = FakeEngine::build("fake", &["general"], 2, false);
        let page_calls = Arc::new(AtomicUsize::new(0));
        let mut s = searcher(vec![fake.clone()]);
        s.page_reader = s
            .page_reader
            .with_source(Some(Arc::new(CountingSource(page_calls.clone()))));
        (s, fake, page_calls)
    };

    // 1. Implicit Hybrid keeps search_mode=None, fallback_used=None and calls fake once.
    let (s, fake, _) = make_searcher();
    let resp = s.search(SearchRequest::new(query("rust", &s.registry))).await;
    assert!(resp.error.is_none());
    assert_eq!(resp.search_mode, None);
    assert_eq!(resp.fallback_used, None);
    assert_eq!(fake.queries.lock().unwrap().len(), 1);
    let urls: Vec<&str> = resp.results.iter().map(|r| r.url.as_str()).collect();
    assert_eq!(urls.len(), 2);
    assert_eq!(urls[0], "https://example.com/fake/0");
    assert_eq!(urls[1], "https://example.com/fake/1");

    // 2. Explicit Hybrid reports Hybrid/Some(false).
    let (s, fake, _) = make_searcher();
    let mut req = SearchRequest::new(query("rust", &s.registry));
    req.mode = Some(SearchMode::Hybrid);
    let resp = s.search(req).await;
    assert_eq!(resp.search_mode, Some(SearchMode::Hybrid));
    assert_eq!(resp.fallback_used, Some(false));
    assert_eq!(fake.queries.lock().unwrap().len(), 1);

    // 3. Explain reports Hybrid/Some(false) even when mode is implicit.
    let (s, _, _) = make_searcher();
    let mut req = SearchRequest::new(query("rust", &s.registry));
    req.explain = true;
    let resp = s.search(req).await;
    assert_eq!(resp.search_mode, Some(SearchMode::Hybrid));
    assert_eq!(resp.fallback_used, Some(false));

    // 4. LocalFirst falls back to real external engine -> fallback_used=Some(true).
    let (s, fake, _) = make_searcher();
    let mut req = SearchRequest::new(query("rust", &s.registry));
    req.mode = Some(SearchMode::LocalFirst);
    let resp = s.search(req).await;
    assert_eq!(resp.search_mode, Some(SearchMode::LocalFirst));
    assert_eq!(resp.fallback_used, Some(true));
    assert_eq!(fake.queries.lock().unwrap().len(), 1);

    // 5. ExternalOnly reports ExternalOnly/Some(false).
    let (s, fake, _) = make_searcher();
    let mut req = SearchRequest::new(query("rust", &s.registry));
    req.mode = Some(SearchMode::ExternalOnly);
    let resp = s.search(req).await;
    assert_eq!(resp.search_mode, Some(SearchMode::ExternalOnly));
    assert_eq!(resp.fallback_used, Some(false));
    assert_eq!(fake.queries.lock().unwrap().len(), 1);

    // 6. Explicit LocalOnly refuses external fake engine (including with raw content).
    let (s, fake, page_calls) = make_searcher();
    let mut req = SearchRequest::new(query("rust", &s.registry));
    req.mode = Some(SearchMode::LocalOnly);
    req.include_raw_content = true;
    let resp = s.search(req).await;
    assert_eq!(resp.search_mode, Some(SearchMode::LocalOnly));
    assert_eq!(resp.fallback_used, Some(false));
    assert_eq!(
        resp.error.as_deref(),
        Some("no engine selected for this request")
    );
    assert!(fake.queries.lock().unwrap().is_empty());
    assert_eq!(page_calls.load(Ordering::SeqCst), 0);

    // 7. Strict and non-strict external bangs in LocalOnly never hit external engines.
    let (s, fake, _) = make_searcher();
    let mut req = SearchRequest::new(query("!fake rust", &s.registry));
    req.mode = Some(SearchMode::LocalOnly);
    req.strict_engines = true;
    let resp = s.search(req).await;
    assert!(
        resp.error
            .as_deref()
            .is_some_and(|e| e.contains("unknown engines:")),
        "unexpected strict error: {:?}",
        resp.error
    );
    assert!(fake.queries.lock().unwrap().is_empty());

    let mut req_non_strict = SearchRequest::new(query("!fake rust", &s.registry));
    req_non_strict.mode = Some(SearchMode::LocalOnly);
    req_non_strict.strict_engines = false;
    let resp_non_strict = s.search(req_non_strict).await;
    assert_eq!(resp_non_strict.search_mode, Some(SearchMode::LocalOnly));
    assert_eq!(resp_non_strict.fallback_used, Some(false));
    assert_eq!(
        resp_non_strict.error.as_deref(),
        Some("no engine selected for this request")
    );
    assert!(fake.queries.lock().unwrap().is_empty());

    // 8. Local/wiki bang sources with no open index never hit fake engine.
    for bang in ["!local_index rust", "!wikipedia_index rust"] {
        let (s, fake, _) = make_searcher();
        let resp = s.search(SearchRequest::new(query(bang, &s.registry))).await;
        assert_eq!(
            resp.error.as_deref(),
            Some("no engine selected for this request")
        );
        assert!(fake.queries.lock().unwrap().is_empty());
    }

    // 9. Offline engine is NOT a local index: runs in Hybrid, blocked in LocalOnly.
    let (s, fake, _) = make_searcher();
    let r_hyb = s.search(SearchRequest::new(query("rust", &s.registry))).await;
    assert_eq!(r_hyb.results.len(), 2);
    let mut req_loc = SearchRequest::new(query("rust", &s.registry));
    req_loc.mode = Some(SearchMode::LocalOnly);
    let r_loc = s.search(req_loc).await;
    assert_eq!(
        r_loc.error.as_deref(),
        Some("no engine selected for this request")
    );
    assert_eq!(fake.queries.lock().unwrap().len(), 1);

    // 10. reload_local_indexes leaves both handles closed in embedded build.
    s.reload_local_indexes();
    assert!(!s.has_open_index());
}
