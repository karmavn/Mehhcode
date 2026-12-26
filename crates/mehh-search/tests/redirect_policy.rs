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

#[tokio::test]
async fn cleanup_redirect_manual_hops() {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    let denied_contacts = Arc::new(AtomicUsize::new(0));
    let dc_robots = denied_contacts.clone();
    let dc_target = denied_contacts.clone();

    // 1. Mid-hop deny must block both /robots.txt and target on denied.test.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let port = address.port();
    let app = Router::new()
        .route(
            "/robots.txt",
            get(move |headers: axum::http::HeaderMap| {
                let dc = dc_robots.clone();
                async move {
                    if headers
                        .get(header::HOST)
                        .and_then(|v| v.to_str().ok())
                        .is_some_and(|h| h.starts_with("denied.test"))
                    {
                        dc.fetch_add(1, Ordering::SeqCst);
                    }
                    "User-agent: *\nAllow: /\n"
                }
            }),
        )
        .route(
            "/a",
            get(move || async move {
                (
                    StatusCode::FOUND,
                    [(header::LOCATION, format!("http://mid.test:{port}/b"))],
                )
            }),
        )
        .route(
            "/b",
            get(move || async move {
                (
                    StatusCode::FOUND,
                    [(header::LOCATION, format!("http://denied.test:{port}/c"))],
                )
            }),
        )
        .route(
            "/c",
            get(move || {
                let dc = dc_target.clone();
                async move {
                    dc.fetch_add(1, Ordering::SeqCst);
                    "denied content"
                }
            }),
        )
        .route(
            "/ok_a",
            get(move || async move {
                (
                    StatusCode::FOUND,
                    [(header::LOCATION, format!("http://mid.test:{port}/ok_b"))],
                )
            }),
        )
        .route(
            "/ok_b",
            get(move || async move {
                (
                    StatusCode::FOUND,
                    [(header::LOCATION, format!("http://final.test:{port}/ok_c"))],
                )
            }),
        )
        .route("/ok_c", get(|| async { "final ok" }))
        .route(
            "/loop0",
            get(move || async move {
                (
                    StatusCode::FOUND,
                    [(header::LOCATION, format!("http://start.test:{port}/loop1"))],
                )
            }),
        )
        .route(
            "/loop1",
            get(move || async move {
                (
                    StatusCode::FOUND,
                    [(header::LOCATION, format!("http://start.test:{port}/loop0"))],
                )
            }),
        );
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    struct DenyDeniedHost;
    impl mehhsearch::network::DestinationPolicy for DenyDeniedHost {
        fn check<'a>(
            &'a self,
            url: &'a reqwest::Url,
            _is_redirect: bool,
        ) -> futures::future::BoxFuture<'a, Result<(), String>> {
            let denied = url.host_str() == Some("denied.test");
            Box::pin(async move {
                if denied {
                    Err("denied.test blocked by policy".to_string())
                } else {
                    Ok(())
                }
            })
        }
    }

    let mut outgoing = Settings::defaults().outgoing;
    outgoing.destination_policy = Some(mehhsearch::network::DestinationPolicySlot::new(Arc::new(
        DenyDeniedHost,
    )));
    let r = PageReader::new(
        &outgoing,
        &[
            ("start.test".into(), address),
            ("mid.test".into(), address),
            ("denied.test".into(), address),
            ("final.test".into(), address),
        ],
    )
    .unwrap();

    let err = r
        .served_resolved_with_chain(
            &format!("http://start.test:{port}/a"),
            &mehhsearch::fetch::AcceptLanguage::default(),
            &mehhsearch::fetch::ConditionalHeaders::NONE,
        )
        .await
        .err()
        .expect("mid-hop deny must fail");
    assert!(err.contains("denied.test blocked"), "{err}");
    assert_eq!(
        denied_contacts.load(Ordering::SeqCst),
        0,
        "denied host must receive zero requests (including /robots.txt)"
    );

    // 2. Redirect loop stops at MAX_REDIRECTS.
    let loop_err = r
        .served_resolved_with_chain(
            &format!("http://start.test:{port}/loop0"),
            &mehhsearch::fetch::AcceptLanguage::default(),
            &mehhsearch::fetch::ConditionalHeaders::NONE,
        )
        .await
        .err()
        .expect("redirect loop must fail");
    assert!(loop_err.contains("too many redirects"), "{loop_err}");

    // 3. Allowed multi-hop preserves final URL and hop count.
    let (_, final_url, hops, chain) = r
        .served_resolved_with_chain(
            &format!("http://start.test:{port}/ok_a"),
            &mehhsearch::fetch::AcceptLanguage::default(),
            &mehhsearch::fetch::ConditionalHeaders::NONE,
        )
        .await
        .unwrap();
    assert_eq!(hops, 2);
    assert_eq!(final_url, format!("http://final.test:{port}/ok_c"));
    assert_eq!(chain.len(), 3);

    // 4. Loopback literal without override is refused.
    let private_err = r
        .raw(&format!("http://127.0.0.1:{port}/ok_c"))
        .await
        .unwrap_err();
    assert!(!private_err.is_empty());

    server.abort();
}
