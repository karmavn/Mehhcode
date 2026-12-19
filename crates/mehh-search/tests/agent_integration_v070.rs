//! Direct-API tests over a fake engine and its result pages on one loopback
//! port; nothing leaves the test process.
//!
//! trimmed for Mehhcode embedded use: the HTTP- and MCP-shaped cases were
//! removed with the web/MCP layers; the fixture and the direct
//! `Searcher`/`PageReader`/research cases remain.

use std::net::SocketAddr;

use axum::Router;
use axum::http::header;
use axum::response::IntoResponse;
use axum::routing::get;
use serde_json::{Value, json};

use mehhsearch::aggregator::{SearchRequest, Searcher};
use mehhsearch::fetch::PageReader;
use mehhsearch::research::{CancelHandle, EventSink, ResearchRequest, ResearchStatus, execute};
use mehhsearch::settings::{EngineConfig, Settings};
use mehhsearch::Query;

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
