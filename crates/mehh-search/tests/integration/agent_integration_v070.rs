//! Direct-API tests over a fake engine and its result pages on one loopback
//! port; nothing leaves the test process.
//!
//! trimmed for Mehhcode embedded use: the HTTP- and MCP-shaped cases were
//! removed with the web/MCP layers; the fixture and the direct
//! `Searcher`/`PageReader`/research cases remain.

use std::collections::HashSet;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::http::header;
use axum::response::IntoResponse;
use axum::routing::get;
use serde_json::{Value, json};

use mehhsearch::aggregator::{SearchRequest, SearchResponse, Searcher};
use mehhsearch::fetch::PageReader;
use mehhsearch::network::{DestinationPolicy, DestinationPolicySlot};
use mehhsearch::research::{CancelHandle, EventSink, ResearchRequest, ResearchStatus, execute};
use mehhsearch::settings::{EngineConfig, Settings};
use mehhsearch::Query;

/// Serializes the ambient-proxy env test against the page-reading tests:
/// page reads fail closed while proxy env vars are set, so they must not
/// build their reader inside the mutation window.
static ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

async fn env_lock() -> tokio::sync::MutexGuard<'static, ()> {
    ENV_LOCK.lock().await
}

/// Independent sites behind the fake engine's results.
const SITES: usize = 6;
const PARAGRAPH: &str = "Rust ownership gives every value exactly one owner. \
     所有権はメモリ安全性を保証します。 The \"borrow checker\" enforces it at compile time.";

fn article(site: usize) -> String {
    let sections: String = (0..12)
        .map(|section| {
            format!(
                "<h2>Section {section}</h2><p>Site {site}, part {section}. {PARAGRAPH}</p>\
                 <p>Pinning is part {section} of the story. {PARAGRAPH}</p>"
            )
        })
        .collect();
    let links: String = (0..40)
        .map(|link| format!("<a href=\"/linked/{link}\">link {link}</a> "))
        .collect();
    format!(
        "<html lang=\"en\"><head><title>Ownership {site}</title>\
         <meta name=\"description\" content=\"About ownership.\"></head><body><main>\
         <h1>Ownership</h1>{sections}{links}</main></body></html>"
    )
}

/// Prose around a fenced block.
fn manual() -> String {
    let code: String = (0..120)
        .map(|line| format!("let value_{line} = compute({line}); // 所有権 {line}\n"))
        .collect();
    format!(
        "<html><head><title>Manual</title></head><body><main><h1>Manual</h1>\
         <p>{PARAGRAPH}</p><pre><code class=\"language-rust\">{code}</code></pre>\
         <h2>After</h2><p>{PARAGRAPH}</p></main></body></html>"
    )
}

struct Fixture {
    address: SocketAddr,
}

impl Fixture {
    async fn start() -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let port = address.port();
        let hits: Vec<Value> = (0..SITES)
            .map(|site| {
                json!({
                    "url": format!("http://site{site}.example:{port}/article"),
                    "title": [{"value": format!("Ownership {site}")}],
                    "extract": [{"value": format!("Snippet {site}. {PARAGRAPH}")}],
                })
            })
            .collect();
        let html = |body: String| ([(header::CONTENT_TYPE, "text/html")], body).into_response();
        let app = Router::new()
            .route(
                "/api/v1/search/",
                get(move |_uri: axum::http::Uri| async move { axum::Json(hits) }),
            )
            .route("/robots.txt", get(|| async { "User-agent: *\nAllow: /\n" }))
            .route(
                "/article",
                get(move |headers: axum::http::HeaderMap| {
                    let host = headers[header::HOST].to_str().unwrap_or_default();
                    let site = host.as_bytes()[4] - b'0';
                    async move { html(article(site.into())) }
                }),
            )
            .route("/manual", get(move || async move { html(manual()) }))
            .route(
                "/moved",
                get(|| async { axum::response::Redirect::temporary("/article") }),
            );
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self { address }
    }

    fn url(&self, site: usize, path: &str) -> String {
        format!("http://site{site}.example:{}{path}", self.address.port())
    }

    fn settings(&self) -> Settings {
        let mut settings = Settings::defaults();
        settings.search.wikipedia_index_path = String::new();
        settings.search.local_index_path = String::new();
        settings.search.site_scoped_retry = false;
        settings.search.autocomplete = "none".into();
        settings.search.embedding_url.clear();
        settings.server.secret_key = "test".into();
        let mut engine = EngineConfig::new("mwmbl", "mwmbl", "mwm", &["general"]);
        engine.base_url = Some(format!("http://{}/api/v1", self.address));
        settings.engines = vec![engine];
        settings
    }

    fn overrides(&self) -> Vec<(String, SocketAddr)> {
        (0..SITES)
            .map(|site| (format!("site{site}.example"), self.address))
            .collect()
    }

    fn searcher(&self, settings: Settings) -> Searcher {
        let mut searcher = Searcher::new(settings).unwrap();
        searcher.page_reader =
            PageReader::new(&searcher.settings.outgoing, &self.overrides()).unwrap();
        searcher
    }
}

#[tokio::test]
async fn searcher_returns_the_fixture_engines_hits() {
    let fixture = Fixture::start().await;
    let searcher = fixture.searcher(fixture.settings());
    let query = Query::parse("ownership", &searcher.registry, &[]);
    let response = searcher.search(SearchRequest::new(query)).await;
    assert!(response.error.is_none(), "{:?}", response.error);
    assert_eq!(response.results.len(), SITES);
    assert!(
        response
            .results
            .iter()
            .all(|result| result.url.contains(".example:")),
        "{:?}",
        response.results
    );
}

#[tokio::test]
async fn page_reader_follows_redirects_and_reads_pages() {
    let _env_lock = env_lock().await;
    let fixture = Fixture::start().await;
    let searcher = fixture.searcher(fixture.settings());
    let moved = searcher
        .page_reader
        .read(&fixture.url(0, "/moved"), 100_000)
        .await
        .unwrap();
    assert!(
        moved.text.contains("exactly one owner"),
        "{}",
        moved.text
    );
    let manual = searcher
        .page_reader
        .read(&fixture.url(0, "/manual"), 100_000)
        .await
        .unwrap();
    assert!(manual.text.contains("compute"), "{}", manual.text);
}

#[tokio::test]
async fn research_reads_the_fixture_sites() {
    let _env_lock = env_lock().await;
    let fixture = Fixture::start().await;
    let searcher = fixture.searcher(fixture.settings());
    let options = ResearchRequest {
        question: "rust ownership".into(),
        max_queries: Some(1),
        ..Default::default()
    }
    .resolve(&searcher.settings.research)
    .unwrap();
    let (_handle, token) = CancelHandle::new();
    let (sender, _events) = tokio::sync::mpsc::channel(64);
    let report = execute(&searcher, &options, token, EventSink::new(sender)).await;
    assert_eq!(report.status, ResearchStatus::Complete, "{report:?}");
    assert!(!report.sources.is_empty(), "{report:?}");
    assert!(
        report
            .sources
            .iter()
            .any(|source| source.url.contains("site0.example")),
        "{report:?}"
    );
}

// ---------------------------------------------------------------------------
// Destination-policy funnel tests (Task 2): a toggleable policy over a
// counting loopback engine server.
// ---------------------------------------------------------------------------

/// Toggleable test policy shared between the settings slot and the test.
struct SharedTogglePolicy {
    deny_initial: Arc<AtomicBool>,
    deny_paths: Arc<Mutex<HashSet<String>>>,
}

impl DestinationPolicy for SharedTogglePolicy {
    fn check<'a>(
        &'a self,
        url: &'a reqwest::Url,
        is_redirect: bool,
    ) -> futures::future::BoxFuture<'a, Result<(), String>> {
        Box::pin(async move {
            if self.deny_initial.load(Ordering::Relaxed) && !is_redirect {
                return Err("denied by policy".to_string());
            }
            if self.deny_paths.lock().unwrap().contains(url.path()) {
                return Err(format!("denied path {}", url.path()));
            }
            Ok(())
        })
    }
}

fn policy_settings(
    address: SocketAddr,
    policy: &Arc<SharedTogglePolicy>,
) -> Settings {
    let mut settings = Settings::defaults();
    settings.search.wikipedia_index_path.clear();
    settings.search.local_index_path.clear();
    settings.search.site_scoped_retry = false;
    settings.search.autocomplete = "none".into();
    settings.search.embedding_url.clear();
    settings.server.secret_key = "test".into();
    let mut engine = EngineConfig::new("mwmbl", "mwmbl", "mwm", &["general"]);
    engine.base_url = Some(format!("http://{address}/api/v1"));
    settings.engines = vec![engine];
    settings.outgoing.destination_policy =
        Some(DestinationPolicySlot::new(policy.clone() as Arc<dyn DestinationPolicy>));
    settings
}

fn hits_json() -> Value {
    json!([{
        "url": "https://example.com/ownership",
        "title": [{"value": "Ownership"}],
        "extract": [{"value": "Rust ownership reference."}],
    }])
}

async fn serve_counting(app: Router) -> SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    address
}

async fn search_once(searcher: &Searcher) -> SearchResponse {
    let query = Query::parse("ownership", &searcher.registry, &[]);
    searcher.search(SearchRequest::new(query)).await
}

fn toggle() -> Arc<SharedTogglePolicy> {
    Arc::new(SharedTogglePolicy {
        deny_initial: Arc::new(AtomicBool::new(false)),
        deny_paths: Arc::new(Mutex::new(HashSet::new())),
    })
}

#[tokio::test]
async fn policy_denies_initial_url_without_contacting_engine() {
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let seen = calls.clone();
    let app = Router::new().fallback(move || {
        seen.fetch_add(1, Ordering::Relaxed);
        async { axum::Json(hits_json()) }
    });
    let address = serve_counting(app).await;
    let policy = toggle();
    policy.deny_initial.store(true, Ordering::Relaxed);
    let searcher = Searcher::new(policy_settings(address, &policy)).unwrap();

    let response = search_once(&searcher).await;
    assert!(response.results.is_empty(), "{response:?}");
    assert!(!response.unresponsive_engines.is_empty(), "{response:?}");
    assert_eq!(calls.load(Ordering::Relaxed), 0);
}

#[tokio::test]
async fn policy_denies_redirect_hop_without_contacting_final() {
    let paths = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen = paths.clone();
    let app = Router::new().fallback(move |uri: axum::http::Uri| {
        let seen = seen.clone();
        async move {
            let path = uri.path().to_string();
            seen.lock().unwrap().push(path.clone());
            if path.contains("/api/") {
                axum::response::Redirect::temporary("/final")
                    .into_response()
            } else {
                axum::Json(hits_json()).into_response()
            }
        }
    });
    let address = serve_counting(app).await;
    let policy = toggle();
    policy
        .deny_paths
        .lock()
        .unwrap()
        .insert("/final".to_string());
    let searcher = Searcher::new(policy_settings(address, &policy)).unwrap();

    let response = search_once(&searcher).await;
    assert!(response.results.is_empty(), "{response:?}");
    assert!(!response.unresponsive_engines.is_empty(), "{response:?}");
    let seen = paths.lock().unwrap();
    assert!(
        seen.iter().all(|path| path != "/final"),
        "denied hop never contacted: {seen:?}"
    );
}

#[tokio::test]
async fn warm_cache_flip_to_deny_blocks_hit_without_new_requests() {
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let seen = calls.clone();
    let app = Router::new().fallback(move || {
        seen.fetch_add(1, Ordering::Relaxed);
        async { axum::Json(hits_json()) }
    });
    let address = serve_counting(app).await;
    let policy = toggle();
    let searcher = Searcher::new(policy_settings(address, &policy)).unwrap();

    let warm = search_once(&searcher).await;
    assert!(!warm.results.is_empty(), "{warm:?}");
    assert_eq!(calls.load(Ordering::Relaxed), 1);

    policy.deny_initial.store(true, Ordering::Relaxed);
    let flipped = search_once(&searcher).await;
    assert!(flipped.results.is_empty(), "{flipped:?}");
    assert!(!flipped.unresponsive_engines.is_empty(), "{flipped:?}");
    assert_eq!(calls.load(Ordering::Relaxed), 1, "no new engine request");
}

/// Engine -> /mid -> /final redirect chain on one origin; the final hop
/// answers with hits and an ETag.
fn chain_app(paths: Arc<Mutex<Vec<String>>>) -> Router {
    Router::new().fallback(move |uri: axum::http::Uri| {
        let paths = paths.clone();
        async move {
            let path = uri.path().to_string();
            paths.lock().unwrap().push(path.clone());
            if path.contains("/api/") {
                axum::response::Redirect::temporary("/mid").into_response()
            } else if path == "/mid" {
                axum::response::Redirect::temporary("/final").into_response()
            } else {
                (
                    [(header::ETAG, "\"v1\"")],
                    axum::Json(hits_json()),
                )
                    .into_response()
            }
        }
    })
}

#[tokio::test]
async fn warm_cache_intermediate_hop_denied_fails_hit_without_new_requests() {
    let paths = Arc::new(Mutex::new(Vec::<String>::new()));
    let address = serve_counting(chain_app(paths.clone())).await;
    let policy = toggle();
    let searcher = Searcher::new(policy_settings(address, &policy)).unwrap();

    let warm = search_once(&searcher).await;
    assert!(!warm.results.is_empty(), "{warm:?}");
    let warmed = paths.lock().unwrap().len();
    assert!(warmed >= 2, "{warmed}");

    policy
        .deny_paths
        .lock()
        .unwrap()
        .insert("/final".to_string());
    let flipped = search_once(&searcher).await;
    assert!(flipped.results.is_empty(), "{flipped:?}");
    assert!(!flipped.unresponsive_engines.is_empty(), "{flipped:?}");
    assert_eq!(
        paths.lock().unwrap().len(),
        warmed,
        "denied chain must fail the hit with zero new requests"
    );
}

#[tokio::test]
async fn stale_revalidation_chain_denied_fails_without_new_requests() {
    let paths = Arc::new(Mutex::new(Vec::<String>::new()));
    let address = serve_counting(chain_app(paths.clone())).await;
    let policy = toggle();
    let mut settings = policy_settings(address, &policy);
    settings.cache.ttl = 1;
    let searcher = Searcher::new(settings).unwrap();

    let warm = search_once(&searcher).await;
    assert!(!warm.results.is_empty(), "{warm:?}");
    let warmed = paths.lock().unwrap().len();

    tokio::time::sleep(Duration::from_millis(1_200)).await;
    policy
        .deny_paths
        .lock()
        .unwrap()
        .insert("/final".to_string());
    let flipped = search_once(&searcher).await;
    assert!(flipped.results.is_empty(), "{flipped:?}");
    assert_eq!(
        paths.lock().unwrap().len(),
        warmed,
        "stale chain denial must fail before any revalidation request"
    );
}

#[tokio::test]
async fn ambient_proxy_env_is_ignored_by_the_direct_funnel() {
    // Guarded env mutation (the guardrail finder requires a *_LOCK token
    // in the test fn): point every proxy variable at a counting server,
    // then prove the funnel never talks to it and search still works.
    let _env_lock = env_lock().await;

    let proxy_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let seen = proxy_calls.clone();
    let proxy_app = Router::new().fallback(move || {
        seen.fetch_add(1, Ordering::Relaxed);
        async { "proxy" }
    });
    let proxy_address = serve_counting(proxy_app).await;

    let engine_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let seen_engine = engine_calls.clone();
    let engine_app = Router::new().fallback(move || {
        seen_engine.fetch_add(1, Ordering::Relaxed);
        async { axum::Json(hits_json()) }
    });
    let address = serve_counting(engine_app).await;

    let keys = ["HTTP_PROXY", "http_proxy", "ALL_PROXY", "all_proxy"];
    let saved: Vec<(&str, Option<String>)> = keys
        .iter()
        .map(|key| (*key, std::env::var(key).ok()))
        .collect();
    for key in keys {
        // SAFETY: Guarded by ENV_LOCK above for the whole mutation window.
        unsafe { std::env::set_var(key, format!("http://{proxy_address}")) };
    }
    let result = async {
        let mut settings = Settings::defaults();
        settings.search.wikipedia_index_path.clear();
        settings.search.local_index_path.clear();
        settings.search.site_scoped_retry = false;
        settings.search.autocomplete = "none".into();
        settings.search.embedding_url.clear();
        settings.server.secret_key = "test".into();
        let mut engine = EngineConfig::new("mwmbl", "mwmbl", "mwm", &["general"]);
        engine.base_url = Some(format!("http://{address}/api/v1"));
        settings.engines = vec![engine];
        let searcher = Searcher::new(settings).unwrap();
        search_once(&searcher).await
    }
    .await;
    for (key, value) in saved {
        // SAFETY: Guarded by ENV_LOCK above for the whole mutation window.
        unsafe {
            match value {
                Some(value) => std::env::set_var(key, value),
                None => std::env::remove_var(key),
            }
        }
    }

    assert!(!result.results.is_empty(), "{result:?}");
    assert_eq!(proxy_calls.load(Ordering::Relaxed), 0, "ambient proxy untouched");
    assert!(engine_calls.load(Ordering::Relaxed) >= 1);
}
