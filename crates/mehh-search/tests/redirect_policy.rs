//! Redirects must not bypass robots.txt on the destination hop.
// trimmed for Mehhcode embedded use: the web endpoints are gone; the same
//! redirect/robots behaviour is exercised through `PageReader` directly.

use axum::{
    Router,
    http::{StatusCode, header},
    routing::get,
};

use mehhsearch::{fetch::PageReader, settings::Settings};

async fn serve(app: Router) -> std::net::SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    address
}

fn reader(overrides: &[(String, std::net::SocketAddr)]) -> PageReader {
    PageReader::new(&Settings::defaults().outgoing, overrides).unwrap()
}

#[tokio::test]
async fn redirected_page_obeys_destination_robots() {
    let site = Router::new()
        .route(
            "/robots.txt",
            get(|| async { "User-agent: *\nDisallow: /blocked\n" }),
        )
        .route(
            "/start",
            get(|| async { (StatusCode::FOUND, [(header::LOCATION, "/blocked")]) }),
        )
        .route("/blocked", get(|| async { "blocked content" }));
    let address = serve(site).await;
    let base = format!("http://example.com:{}", address.port());
    let reader = reader(&[("example.com".into(), address)]);

    let error = reader
        .read(&format!("{base}/start"), 10_000)
        .await
        .unwrap_err();
    assert!(error.contains("robots.txt"), "{error}");
}

#[tokio::test]
async fn allowed_same_origin_redirect_keeps_final_page_url() {
    let site = Router::new()
        .route("/robots.txt", get(|| async { "User-agent: *\nAllow: /\n" }))
        .route(
            "/start",
            get(|| async { (StatusCode::FOUND, [(header::LOCATION, "/final")]) }),
        )
        .route("/final", get(|| async { "final content" }));
    let address = serve(site).await;
    let base = format!("http://example.com:{}", address.port());
    let reader = reader(&[("example.com".into(), address)]);

    let (body, final_url) = reader
        .raw_resolved(
            &format!("{base}/start"),
            &mehhsearch::fetch::AcceptLanguage::default(),
        )
        .await
        .unwrap();
    assert_eq!(final_url, format!("{base}/final"));
    assert_eq!(body, "final content");
}
