//! End-to-end tests of the research pipeline: a fake engine and a few fixture
//! sites on loopback, read through the normal checked page reader.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::Body;
use axum::extract::Query;
use axum::http::{HeaderMap, Request, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};
use tokio::sync::mpsc;

use mehhsearch::aggregator::Searcher;
use mehhsearch::evidence::{VerificationStatus, verify_quote};
use mehhsearch::fetch::PageReader;
use mehhsearch::research::{
    CancelHandle, EventSink, ResearchEvent, ResearchRequest, ResearchStatus, execute,
};
use mehhsearch::settings::{EngineConfig, Profile, SearchMode, Settings};

const HOSTS: [&str; 5] = [
    "alpha.example",
    "beta.example",
    "gamma.example",
    "slow.example",
    "sitemap.example",
];
const QUESTION: &str = "rust ownership and pinning";

/// The fixture server: engine, sites and an LLM on one loopback port.
struct Fixture {
    address: SocketAddr,
    /// `host path` of every page request, robots.txt excluded.
    pages: Arc<Mutex<Vec<String>>>,
    queries: Arc<Mutex<Vec<String>>>,
    llm_requests: Arc<AtomicUsize>,
    /// Every request of any kind, robots.txt included.
    requests: Arc<AtomicUsize>,
}

fn html(head: &str, body: &str) -> Response {
    let page =
        format!("<html><head>{head}</head><body><nav>Menu</nav><main>{body}</main></body></html>");
    ([(header::CONTENT_TYPE, "text/html")], page).into_response()
}

fn hit(url: String, title: &str, snippet: &str) -> Value {
    json!({"url": url, "title": [{"value": title}], "extract": [{"value": snippet}]})
}

fn search_results(query: &str, port: u16) -> Value {
    let alpha = hit(
        format!("http://alpha.example:{port}/guide/ownership"),
        "Ownership guide",
        "Rust ownership rules.",
    );
    if query.starts_with("nofollow") {
        return json!([hit(
            format!("http://beta.example:{port}/nofollow"),
            "Pinning",
            "Pinning and nofollow.",
        )]);
    }
    if query.starts_with("textless") {
        return json!([hit(
            format!("http://beta.example:{port}/textless"),
            "Textless structured page",
            "Textless search snippet.",
        )]);
    }
    if query.starts_with("sitemap deadline") {
        return json!([hit(
            format!("http://sitemap.example:{port}/map-seed"),
            "Pinning",
            "Pinning in rust.",
        )]);
    }
    if query.contains("slow") {
        return json!([
            hit(
                format!("http://slow.example:{port}/slow"),
                "Slow page",
                "Slow snippet about rust.",
            ),
            alpha,
        ]);
    }
    if query.contains("private") {
        return json!([hit(
            format!("http://127.0.0.1:{port}/secret"),
            "Internal",
            "Private snippet about rust.",
        )]);
    }
    if query == "rust pinning" {
        return json!([hit(
            format!("http://gamma.example:{port}/pinning"),
            "Pinning",
            "Pinning in rust.",
        )]);
    }
    json!([
        // The same page as the first alpha hit of other queries.
        hit(
            format!("http://alpha.example:{port}/guide/ownership?utm_source=feed"),
            "Ownership guide",
            "Rust ownership rules.",
        ),
        hit(
            format!("http://beta.example:{port}/borrowing"),
            "Borrowing",
            "Rust ownership and borrowing.",
        ),
    ])
}

async fn page(host: &str, path: &str, port: u16) -> Response {
    match (host, path) {
        ("alpha.example", "/robots.txt") => format!(
            "User-agent: *\nDisallow: /private/\nSitemap: http://alpha.example:{port}/sitemap.xml\n"
        )
        .into_response(),
        ("sitemap.example", "/robots.txt") => format!(
            "User-agent: *\nAllow: /\nSitemap: http://sitemap.example:{port}/slow-sitemap.xml\nSitemap: http://sitemap.example:{port}/fast-sitemap.xml\n"
        )
        .into_response(),
        (_, "/robots.txt") => "User-agent: *\nAllow: /\n".into_response(),
        ("sitemap.example", "/fast-sitemap.xml") => (
            [(header::CONTENT_TYPE, "application/xml")],
            format!(
                r#"<urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9"><url><loc>http://sitemap.example:{port}/pinning-retained</loc></url></urlset>"#
            ),
        )
            .into_response(),
        ("sitemap.example", "/slow-sitemap.xml") => {
            tokio::time::sleep(Duration::from_secs(30)).await;
            StatusCode::GATEWAY_TIMEOUT.into_response()
        }
        ("beta.example", "/nofollow") => html(
            "<title>Pinning</title>",
            "<p>Pinning and nofollow.</p>\
             <a href='/pinning-hidden' rel='nofollow'>Pinning hidden</a>\
             <a href='/pinning-allowed'>Pinning allowed</a>",
        ),
        ("beta.example", "/textless") => (
            [(header::CONTENT_TYPE, "text/html")],
            r#"<html><head><script type="application/ld+json">
            {"@type":"TechArticle","name":"Structured only"}</script></head><body></body></html>"#,
        )
            .into_response(),
        ("alpha.example", "/sitemap.xml") => {
            let urls: String = [
                format!("http://alpha.example:{port}/about"),
                format!("http://alpha.example:{port}/guide/pinning-in-rust"),
                format!("http://alpha.example:{port}/private/pinning-notes"),
                format!("http://beta.example:{port}/pinning-elsewhere"),
            ]
            .iter()
            .map(|url| format!("<url><loc>{url}</loc></url>"))
            .collect();
            (
                [(header::CONTENT_TYPE, "application/xml")],
                format!(
                    "<urlset xmlns=\"http://www.sitemaps.org/schemas/sitemap/0.9\">{urls}</urlset>"
                ),
            )
                .into_response()
        }
        ("alpha.example", "/guide/ownership") => html(
            r#"<title>Ownership guide</title>
               <meta property="article:published_time" content="2024-03-14T09:26:53Z">
               <meta property="article:modified_time" content="2024-06-01">
               <script type="application/ld+json">
               {"@type":"TechArticle","name":"Ownership guide","author":{"name":"Ada"}}</script>"#,
            "<h1>Ownership</h1><p>Rust ownership gives every value exactly one owner.</p>\
             <p>The rust ownership model was stabilized in 2015.</p>",
        ),
        ("alpha.example", "/guide/pinning-in-rust") => html(
            "<title>Pinning in Rust</title>",
            "<p>Pinning guarantees that a rust value never moves again.</p>",
        ),
        ("beta.example", "/borrowing") => html(
            "<title>Borrowing</title>",
            "<p>Rust ownership lets code borrow a value without taking it.</p>\
             <table><tr><th>Form</th><th>Mutable</th></tr>\
             <tr><td>shared</td><td>no</td></tr></table>",
        ),
        ("sitemap.example", "/map-seed") => html(
            "<title>Pinning</title>",
            "<p>Sitemap deadline pinning reference.</p>",
        ),
        ("gamma.example", "/pinning") => html(
            "<title>Pinning</title>",
            "<p>Pinning interacts with ownership through the Pin wrapper.</p>",
        ),
        ("slow.example", "/slow") => {
            tokio::time::sleep(Duration::from_secs(30)).await;
            html("", "<p>Too late.</p>")
        }
        _ => (
            [(header::CONTENT_TYPE, "text/html")],
            "<p>PRIVATE_SENTINEL about rust and pinning</p>",
        )
            .into_response(),
    }
}

impl Fixture {
    async fn start() -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let port = address.port();
        let pages = Arc::new(Mutex::new(Vec::new()));
        let queries = Arc::new(Mutex::new(Vec::new()));
        let llm_requests = Arc::new(AtomicUsize::new(0));
        let seen_llm = llm_requests.clone();
        let requests = Arc::new(AtomicUsize::new(0));
        let seen_requests = requests.clone();
        let (seen_pages, seen_queries) = (pages.clone(), queries.clone());
        let app = Router::new()
            .route(
                "/api/v1/search/",
                axum::routing::get(
                    move |Query(params): Query<std::collections::HashMap<String, String>>| {
                        let query = params.get("s").cloned().unwrap_or_default();
                        seen_queries.lock().unwrap().push(query.clone());
                        async move { axum::Json(search_results(&query, port)) }
                    },
                ),
            )
            .route(
                "/chat/completions",
                axum::routing::post(move |axum::Json(body): axum::Json<Value>| async move {
                    seen_llm.fetch_add(1, Ordering::Relaxed);
                    let planning = body["messages"][0]["content"]
                        .as_str()
                        .unwrap()
                        .starts_with("You plan");
                    let content = if planning {
                        "[\"rust ownership\"]"
                    } else {
                        "Rust ownership gives every value one owner [1]. Cats purr loudly [7]."
                    };
                    axum::Json(json!({"choices": [{"message": {"content": content}}]}))
                }),
            )
            .fallback(move |headers: HeaderMap, uri: Uri| {
                let host = headers[header::HOST].to_str().unwrap();
                let host = host.split(':').next().unwrap().to_string();
                if uri.path() != "/robots.txt" {
                    let seen = format!("{host} {}", uri.path());
                    seen_pages.lock().unwrap().push(seen);
                }
                async move { page(&host, uri.path(), port).await }
            })
            .layer(axum::middleware::map_request(
                move |request: Request<Body>| {
                    seen_requests.fetch_add(1, Ordering::Relaxed);
                    async move { request }
                },
            ));
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self {
            address,
            pages,
            queries,
            llm_requests,
            requests,
        }
    }

    fn settings(&self) -> Settings {
        let mut settings = Settings::defaults();
        settings.search.wikipedia_index_path = String::new();
        settings.search.local_index_path = String::new();
        settings.search.site_scoped_retry = false;
        settings.search.autocomplete = "none".into();
        settings.server.secret_key = "test".into();
        let mut engine = EngineConfig::new("mwmbl", "mwmbl", "mwm", &["general"]);
        engine.base_url = Some(format!("http://{}/api/v1", self.address));
        settings.engines = vec![engine];
        settings
    }

    fn enable_llm(&self, settings: &mut Settings) {
        settings.research.enabled = true;
        settings.research.base_url = format!("http://{}", self.address);
        settings.research.api_key = "test-key".into();
    }

    fn searcher(&self, settings: Settings) -> Searcher {
        let overrides = HOSTS.map(|host| (host.to_string(), self.address));
        let mut searcher = Searcher::new(settings).unwrap();
        searcher.page_reader =
            PageReader::new(&searcher.settings.outgoing, &overrides).expect("page reader");
        searcher
    }

    fn pages(&self) -> Vec<String> {
        self.pages.lock().unwrap().clone()
    }
}

fn urls(report: &Value) -> Vec<String> {
    report["sources"]
        .as_array()
        .unwrap()
        .iter()
        .map(|source| {
            let url = url::Url::parse(source["url"].as_str().unwrap()).unwrap();
            format!("{}{}", url.host_str().unwrap(), url.path())
        })
        .collect()
}

/// Runs one research request directly through the executor and renders the
/// report as JSON, mirroring what the dropped HTTP layer returned.
async fn run_with(fixture: &Fixture, settings: Settings, request: ResearchRequest) -> Value {
    let searcher = fixture.searcher(settings);
    let options = request.resolve(&searcher.settings.research).unwrap();
    let (_handle, token) = CancelHandle::new();
    let (sender, _events) = mpsc::channel(64);
    let report = execute(&searcher, &options, token, EventSink::new(sender)).await;
    serde_json::to_value(&report).unwrap()
}

async fn run(fixture: &Fixture, request: ResearchRequest) -> Value {
    run_with(fixture, fixture.settings(), request).await
}


#[tokio::test]
async fn a_plain_run_keeps_the_original_contract() {
    let fixture = Fixture::start().await;
    let report = run(
        &fixture,
        ResearchRequest {
            question: "rust".into(),
            max_queries: Some(2),
            ..Default::default()
        },
    )
    .await;

    assert_eq!(report["question"], "rust");
    assert_eq!(report["queries"], json!(["rust", "rust overview"]));
    assert_eq!(report["llm_used"], false);
    assert!(report["report"].is_null());
    assert!(report["elapsed_ms"].is_u64());
    assert_eq!(
        urls(&report),
        ["alpha.example/guide/ownership", "beta.example/borrowing"],
        "one page found by two queries is one source"
    );
    let content = report["sources"][0]["content"].as_str().unwrap();
    assert!(content.contains("exactly one owner"), "{content}");

    assert_eq!(report["status"], "complete");
    assert_eq!(report["truncated"], false);
    assert_eq!(report["depth"], 1);
    assert_eq!(report["stages_completed"], 1);
    assert_eq!(report["budget_usage"]["requests_used"], 4);
    assert_eq!(report["budget_usage"]["budget_exhausted"], false);
    for absent in ["stop_reason", "evidence", "citation_checks"] {
        assert!(report.get(absent).is_none(), "{absent}");
    }
}

#[tokio::test]
async fn depth_two_follows_up_and_grounds_evidence() {
    let fixture = Fixture::start().await;
    let report = run(
        &fixture,
        ResearchRequest {
            question: QUESTION.into(),
            max_queries: Some(1),
            depth: Some(2),
            ..Default::default()
        },
    )
    .await;

    assert_eq!(report["status"], "complete", "{report:#}");
    assert_eq!(report["stages_completed"], 2);
    assert_eq!(
        report["queries"],
        json!([QUESTION, "rust pinning"]),
        "the follow-up targets the term no source covered"
    );
    assert!(urls(&report).contains(&"gamma.example/pinning".to_string()));

    let sources = report["sources"].as_array().unwrap();
    let alpha = sources
        .iter()
        .find(|s| s["url"].as_str().unwrap().contains("alpha.example"))
        .unwrap();
    assert_eq!(alpha["published"], "2024-03-14T09:26:53Z");
    assert!(alpha["fetched_at"].is_string());

    let evidence = &report["evidence"];
    assert_eq!(evidence["independence"]["independent_clusters"], 3);
    let quotes = evidence["quotes"].as_array().unwrap();
    assert!(!quotes.is_empty());
    for quote in quotes {
        assert_eq!(quote["verified"], true);
        let source = sources
            .iter()
            .find(|s| s["source_id"] == quote["source_id"])
            .expect("a quote names a reported source");
        let check = verify_quote(
            quote["quote"].as_str().unwrap(),
            source["content"].as_str().unwrap(),
        );
        assert_eq!(check.status, VerificationStatus::ExactMatch);
    }
    let grounded = evidence["sources"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["source_id"] == alpha["source_id"])
        .unwrap();
    let timestamps = &grounded["timestamps"];
    assert_eq!(timestamps["published_at"], "2024-03-14T09:26:53Z");
    assert_eq!(timestamps["modified_at"], "2024-06-01T00:00:00Z");
    assert_eq!(timestamps["fetched_at"], alpha["fetched_at"]);
}

#[tokio::test]
async fn stage_three_fallback_only_follows_crawlable_links() {
    let fixture = Fixture::start().await;
    let report = run(
        &fixture,
        ResearchRequest {
            question: "nofollow pinning".into(),
            max_queries: Some(1),
            depth: Some(3),
            ..Default::default()
        },
    )
    .await;
    assert_eq!(report["stages_completed"], 3);
    assert!(
        urls(&report)
            .iter()
            .any(|url| url.ends_with("/pinning-allowed"))
    );
    assert!(
        fixture
            .pages()
            .iter()
            .all(|page| !page.contains("/pinning-hidden"))
    );
}

#[tokio::test]
async fn generated_queries_stay_within_the_search_length_limit() {
    let fixture = Fixture::start().await;
    let question = "x".repeat(2048);
    let report = run(
        &fixture,
        ResearchRequest {
            question,
            max_queries: Some(2),
            ..Default::default()
        },
    )
    .await;
    let queries = report["queries"].as_array().unwrap();
    assert_eq!(queries.len(), 2);
    assert!(
        queries
            .iter()
            .all(|query| query.as_str().unwrap().chars().count() <= 2048)
    );
    let searched = fixture.queries.lock().unwrap();
    assert_eq!(searched.len(), queries.len());
    assert!(searched.iter().all(|query| queries.contains(&json!(query))));
}

#[tokio::test]
async fn caller_queries_replace_planning() {
    let fixture = Fixture::start().await;
    let report = run(
        &fixture,
        ResearchRequest {
            question: "rust".into(),
            queries: Some(
                ["rust pinning", "Rust Pinning", "borrow", "dropped"]
                    .map(String::from)
                    .to_vec(),
            ),
            max_queries: Some(2),
            ..Default::default()
        },
    )
    .await;
    assert_eq!(report["queries"], json!(["rust pinning", "borrow"]));
    let mut searched = fixture.queries.lock().unwrap().clone();
    searched.sort();
    assert_eq!(searched, ["borrow", "rust pinning"]);
}

#[tokio::test]
async fn private_results_are_never_fetched_at_any_depth() {
    let fixture = Fixture::start().await;
    for depth in 1..=3 {
        let report = run(
            &fixture,
            ResearchRequest {
                question: "rust private".into(),
                max_queries: Some(1),
                depth: Some(depth),
                ..Default::default()
            },
        )
        .await;
        let body = serde_json::to_string(&report).unwrap();
        assert!(body.contains("Private snippet"), "{body}");
        assert!(!body.contains("PRIVATE_SENTINEL"), "{body}");
    }
    let pages = fixture.pages();
    assert!(
        !pages.iter().any(|page| page.contains("/secret")),
        "{pages:?}"
    );
}

#[tokio::test]
async fn a_local_only_instance_sends_no_request() {
    // trimmed for Mehhcode embedded use: with the real local index gone, a
    // local-only run has no sources and must not touch the network.
    let fixture = Fixture::start().await;
    let mut settings = fixture.settings();
    settings.search.mode = Some(SearchMode::LocalOnly);
    for depth in 1..=3 {
        let report = run_with(
            &fixture,
            settings.clone(),
            ResearchRequest {
                question: QUESTION.into(),
                depth: Some(depth),
                ..Default::default()
            },
        )
        .await;
        assert_eq!(report["sources"].as_array().unwrap().len(), 0, "{report}");
    }
    assert_eq!(fixture.requests.load(Ordering::Relaxed), 0);
}

#[tokio::test]
async fn an_engine_free_instance_sends_no_request() {
    let fixture = Fixture::start().await;
    let mut settings = Settings::load_profile(None, Profile::Clean).unwrap();
    settings.search.wikipedia_index_path = String::new();
    settings.server.secret_key = "test".into();
    assert_eq!(settings.search.default_mode(), SearchMode::Hybrid);
    for depth in 1..=3 {
        let report = run_with(
            &fixture,
            settings.clone(),
            ResearchRequest {
                question: QUESTION.into(),
                depth: Some(depth),
                ..Default::default()
            },
        )
        .await;
        assert_eq!(report["sources"].as_array().unwrap().len(), 0, "{report}");
    }
    assert_eq!(fixture.requests.load(Ordering::Relaxed), 0);
}

#[tokio::test]
async fn a_request_budget_returns_what_was_gathered() {
    let fixture = Fixture::start().await;
    let report = run(
        &fixture,
        ResearchRequest {
            question: QUESTION.into(),
            max_queries: Some(1),
            depth: Some(3),
            max_requests: Some(2),
            ..Default::default()
        },
    )
    .await;

    assert_eq!(report["status"], "partial");
    assert_eq!(report["truncated"], true);
    assert_eq!(report["stop_reason"], "request_budget");
    assert_eq!(report["stages_completed"], 1);
    assert_eq!(report["budget_usage"]["requests_used"], 2);
    assert_eq!(report["budget_usage"]["max_requests"], 2);
    assert_eq!(report["budget_usage"]["budget_exhausted"], true);
    assert_eq!(fixture.queries.lock().unwrap().len(), 1);
    assert_eq!(fixture.pages().len(), 1);

    let sources = report["sources"].as_array().unwrap();
    assert_eq!(sources.len(), 2, "the unread source keeps its snippet");
    assert!(sources[0]["fetched_at"].is_string());
    assert!(sources[1].get("fetched_at").is_none());
    assert_eq!(report["evidence"]["sources"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn a_timeout_returns_what_was_gathered() {
    let fixture = Fixture::start().await;
    let started = Instant::now();
    let report = run(
        &fixture,
        ResearchRequest {
            question: "slow rust".into(),
            max_queries: Some(1),
            depth: Some(2),
            timeout_secs: Some(1),
            ..Default::default()
        },
    )
    .await;
    assert!(started.elapsed() < Duration::from_secs(4));

    assert_eq!(report["status"], "partial");
    assert_eq!(report["stop_reason"], "timeout");
    assert_eq!(report["truncated"], true);
    let sources = report["sources"].as_array().unwrap();
    assert_eq!(sources.len(), 2);
    let content = |host: &str| {
        let source = sources
            .iter()
            .find(|s| s["url"].as_str().unwrap().contains(host))
            .unwrap();
        source["content"].as_str().unwrap().to_string()
    };
    assert_eq!(content("slow.example"), "Slow snippet about rust.");
    assert!(content("alpha.example").contains("exactly one owner"));
    assert!(report["elapsed_ms"].as_u64().unwrap() >= 1000);
}

#[tokio::test]
async fn synthesised_citations_are_checked_against_the_sources() {
    let fixture = Fixture::start().await;
    let mut settings = fixture.settings();
    fixture.enable_llm(&mut settings);
    let report = run_with(
        &fixture,
        settings,
        ResearchRequest {
            question: "rust ownership".into(),
            depth: Some(2),
            ..Default::default()
        },
    )
    .await;

    assert_eq!(report["llm_used"], true);
    assert_eq!(report["queries"][0], "rust ownership");
    let checks = report["citation_checks"].as_array().unwrap();
    assert_eq!(checks.len(), 2);
    assert_eq!(checks[0]["citation"], "[1]");
    assert_eq!(checks[0]["supported"], true);
    assert_eq!(checks[1]["citation"], "[7]");
    assert_eq!(checks[1]["in_range"], false);
}

#[tokio::test]
async fn planning_and_synthesis_share_the_request_budget() {
    let fixture = Fixture::start().await;
    for (max_requests, llm_requests) in [(4, 1), (5, 2)] {
        fixture.llm_requests.store(0, Ordering::Relaxed);
        let mut settings = fixture.settings();
        fixture.enable_llm(&mut settings);
        let report = run_with(
            &fixture,
            settings,
            ResearchRequest {
                question: "rust ownership".into(),
                max_requests: Some(max_requests),
                ..Default::default()
            },
        )
        .await;
        assert_eq!(report["budget_usage"]["requests_used"], max_requests);
        assert_eq!(fixture.llm_requests.load(Ordering::Relaxed), llm_requests);
        assert_eq!(report["report"].is_string(), llm_requests == 2);
    }
}

#[tokio::test]
async fn cancellation_stops_promptly_with_partial_results() {
    let fixture = Fixture::start().await;
    let searcher = fixture.searcher(fixture.settings());
    let options = ResearchRequest {
        question: "slow rust".into(),
        max_queries: Some(1),
        depth: Some(3),
        ..Default::default()
    }
    .resolve(&searcher.settings.research)
    .unwrap();
    let (handle, token) = CancelHandle::new();
    let (sender, mut events) = mpsc::channel(64);
    let started = Instant::now();
    let run = execute(&searcher, &options, token, EventSink::new(sender));
    let cancel = async {
        while let Some(event) = events.recv().await {
            // One page is in, the slow one still hangs.
            if matches!(event, ResearchEvent::Source { fetched: true, .. }) {
                handle.cancel();
            }
        }
    };
    let (report, ()) = tokio::join!(run, cancel);

    assert!(started.elapsed() < Duration::from_secs(5));
    assert_eq!(report.status, ResearchStatus::Cancelled);
    assert_eq!(report.stop_reason.as_deref(), Some("cancelled"));
    assert!(report.truncated);
    assert!(!report.budget_usage.budget_exhausted);
    assert_eq!(report.stages_completed, 1);
    assert_eq!(report.sources.len(), 2);
    assert!(
        report
            .sources
            .iter()
            .any(|source| source.fetched_at.is_some())
    );
}

struct DenyAlphaHost;

impl mehhsearch::network::DestinationPolicy for DenyAlphaHost {
    fn check<'a>(
        &'a self,
        url: &'a reqwest::Url,
        _is_redirect: bool,
    ) -> futures::future::BoxFuture<'a, Result<(), String>> {
        Box::pin(async move {
            if url.host_str() == Some("alpha.example") {
                Err("denied by policy".to_string())
            } else {
                Ok(())
            }
        })
    }
}

#[tokio::test]
async fn denied_source_host_is_skipped_and_never_fetched() {
    let fixture = Fixture::start().await;
    let mut settings = fixture.settings();
    settings.outgoing.destination_policy =
        Some(mehhsearch::network::DestinationPolicySlot::new(
            Arc::new(DenyAlphaHost) as Arc<dyn mehhsearch::network::DestinationPolicy>
        ));
    let report = run_with(
        &fixture,
        settings,
        ResearchRequest {
            question: QUESTION.into(),
            max_queries: Some(1),
            depth: Some(2),
            ..Default::default()
        },
    )
    .await;

    let sources = report["sources"].as_array().unwrap();
    assert!(
        sources
            .iter()
            .all(|source| !source["url"]
                .as_str()
                .unwrap()
                .contains("alpha.example")),
        "denied host excluded from sources: {report:#}"
    );
    assert!(
        sources
            .iter()
            .any(|source| source["url"].as_str().unwrap().contains("beta.example")),
        "allowed source still fetched: {report:#}"
    );
    let pages = fixture.pages();
    assert!(
        pages.iter().all(|page| !page.contains("alpha.example")),
        "denied host received zero page fetches: {pages:?}"
    );
    let body = serde_json::to_string(&report).unwrap();
    assert!(
        body.contains("skipped alpha.example: destination denied by policy"),
        "sanitized host-only skip note: {body}"
    );
    assert!(
        !body.contains("alpha.example/guide"),
        "denied page path must not leak into the report: {body}"
    );
}

