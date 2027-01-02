use super::*;
use std::collections::VecDeque;

#[test]
fn a_charset_header_decodes_a_legacy_body() {
    let (body, _, _) = encoding_rs::SHIFT_JIS.encode("日本語テスト");
    assert_eq!(
        decode_text(&body, "text/html; charset=shift_jis"),
        "日本語テスト"
    );
    assert_eq!(
        decode_text(&body, "text/html; charset=\"Shift_JIS\""),
        "日本語テスト"
    );
}

#[test]
fn a_meta_charset_decodes_when_the_header_is_silent() {
    let (text, _, _) = encoding_rs::SHIFT_JIS.encode("<p>日本語</p>");
    let mut body = b"<html><head><meta charset=shift_jis></head>".to_vec();
    body.extend_from_slice(&text);
    assert_eq!(
        decode_text(&body, "text/html"),
        "<html><head><meta charset=shift_jis></head><p>日本語</p>"
    );
    // The header wins over a contradicting meta hint.
    let (euc, _, _) = encoding_rs::EUC_JP.encode("<p>日本語</p>");
    let mut euc_body = b"<meta charset=shift_jis>".to_vec();
    euc_body.extend_from_slice(&euc);
    assert_eq!(
        decode_text(&euc_body, "text/html; charset=euc-jp"),
        "<meta charset=shift_jis><p>日本語</p>"
    );
}

#[test]
fn an_unknown_or_absent_charset_stays_utf8() {
    assert_eq!(decode_text("héllo".as_bytes(), "text/plain"), "héllo");
    assert_eq!(
        decode_text("héllo".as_bytes(), "text/plain; charset=bogus-99"),
        "héllo"
    );
    // A UTF-8 BOM is honoured over a contradictory label.
    let mut bom = vec![0xEF, 0xBB, 0xBF];
    bom.extend_from_slice("héllo".as_bytes());
    assert_eq!(decode_text(&bom, "text/plain; charset=shift_jis"), "héllo");
}

#[tokio::test]
async fn http_page_cache_expires_while_session_paging_stays_stable() {
    use axum::{Router, http::Uri, routing::get};
    use std::sync::atomic::{AtomicUsize, Ordering};

    let calls = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&calls);
    let app = Router::new().fallback(get(move |uri: Uri| {
        let count = Arc::clone(&count);
        async move {
            if uri.path() == "/robots.txt" {
                return (axum::http::StatusCode::NOT_FOUND, String::new());
            }
            let request = count.fetch_add(1, Ordering::SeqCst);
            (
                axum::http::StatusCode::OK,
                format!("page version {request}"),
            )
        }
    }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let session = PageReader::new(
        &crate::settings::Outgoing::default(),
        &[("example.test".into(), address)],
    )
    .unwrap();
    let http = session.clone().with_cache_ttl(Duration::ZERO);
    let next_offset = session.clone();
    let url = format!("http://example.test:{}/page", address.port());

    let first = session.read(&url, 100).await.unwrap();
    assert_eq!(&*first.text, "page version 0");
    assert_eq!(&*http.read(&url, 100).await.unwrap().text, "page version 1");
    assert_eq!(
        &*http.clone().read(&url, 100).await.unwrap().text,
        "page version 2"
    );
    let next = next_offset.read(&url, 100).await.unwrap();
    assert!(Arc::ptr_eq(&first.text, &next.text));
    assert_eq!(calls.load(Ordering::SeqCst), 3);
    server.abort();
}

/// A redirect across two hosts whose robots.txt answers slowly once
/// `slow` is set; the pages are fresh for `max_age` seconds.
async fn slow_robots_reader(
    max_age: u32,
    slow: Arc<std::sync::atomic::AtomicBool>,
    delay: Duration,
) -> (PageReader, String, Arc<std::sync::atomic::AtomicUsize>) {
    use axum::http::{StatusCode, Uri, header};
    use axum::response::IntoResponse;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let reads = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&reads);
    let target = format!("http://final.test:{}/target", address.port());
    let app = axum::Router::new().fallback(axum::routing::get(move |uri: Uri| {
        let (slow, count, target) = (slow.clone(), count.clone(), target.clone());
        async move {
            let fresh = (header::CACHE_CONTROL, format!("max-age={max_age}"));
            match uri.path() {
                "/robots.txt" => {
                    if slow.load(Ordering::SeqCst) {
                        tokio::time::sleep(delay).await;
                    }
                    StatusCode::NOT_FOUND.into_response()
                }
                "/jump" => {
                    let location = (header::LOCATION, target);
                    (StatusCode::FOUND, [fresh, location]).into_response()
                }
                _ => {
                    let read = count.fetch_add(1, Ordering::SeqCst);
                    ([fresh], format!("version {read}")).into_response()
                }
            }
        }
    }));
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let reader = PageReader::new(
        &crate::settings::Outgoing::default(),
        &[
            ("example.test".into(), address),
            ("final.test".into(), address),
        ],
    )
    .unwrap();
    let url = format!("http://example.test:{}/jump", address.port());
    (reader, url, reads)
}

#[tokio::test]
async fn a_cached_redirect_that_expires_during_robots_checks_is_fetched_again() {
    use std::sync::atomic::{AtomicBool, Ordering};

    let slow = Arc::new(AtomicBool::new(false));
    let delay = Duration::from_millis(1_200);
    let (reader, url, reads) = slow_robots_reader(2, slow.clone(), delay).await;
    assert_eq!(&*reader.read(&url, 100).await.unwrap().text, "version 0");
    assert_eq!(&*reader.read(&url, 100).await.unwrap().text, "version 0");
    reader.robots.lock().unwrap().clear();
    slow.store(true, Ordering::SeqCst);
    assert_eq!(&*reader.read(&url, 100).await.unwrap().text, "version 1");
    assert_eq!(reads.load(Ordering::SeqCst), 2);
}

#[test]
fn an_extraction_is_stored_only_in_the_epoch_it_was_fetched_in() {
    let reader = PageReader::new(&crate::settings::Outgoing::default(), &[]).unwrap();
    let content = PageContent {
        text: Arc::from("text"),
        ..PageContent::default()
    };
    let store = |epoch| {
        let validity = Validity::Redirected {
            chain: Vec::new(),
            expires_at: Instant::now() + Duration::from_secs(60),
            epoch,
        };
        reader.store_extracted("key".into(), 10, &content, validity);
        reader.extracted_redirected_page("key", 10).is_some()
    };
    let epoch = *reader.lock_extracted().epoch("key");
    assert!(store(epoch));
    reader.remove_extracted("key");
    assert!(!store(epoch));
    assert!(store(epoch + 1));
}

#[tokio::test]
async fn revalidating_a_cached_redirect_obeys_the_fetch_timeout() {
    use std::sync::atomic::{AtomicBool, Ordering};

    let slow = Arc::new(AtomicBool::new(false));
    let delay = Duration::from_millis(4_700);
    let (reader, url, reads) = slow_robots_reader(60, slow.clone(), delay).await;
    reader.read(&url, 100).await.unwrap();
    reader.robots.lock().unwrap().clear();
    slow.store(true, Ordering::SeqCst);
    let started = Instant::now();
    let error = reader.read(&url, 100).await.unwrap_err();
    assert!(error.contains("took too long"), "{error}");
    assert!(started.elapsed() < FETCH_TIMEOUT + Duration::from_secs(1));
    assert_eq!(reads.load(Ordering::SeqCst), 1);
}

#[test]
fn only_configured_engine_names_are_exempt_from_the_global_rule() {
    let allow: BTreeSet<String> = ["engine.internal", "Example.COM."]
        .into_iter()
        .map(|name| name.trim().trim_end_matches('.').to_ascii_lowercase())
        .collect();
    assert!(is_configured_engine_name(&allow, "engine.internal"));
    assert!(is_configured_engine_name(&allow, "EXAMPLE.com"));
    assert!(is_configured_engine_name(&allow, "Example.COM."));
    assert!(!is_configured_engine_name(&allow, "evil.internal"));
    assert!(!is_configured_engine_name(&allow, "127.0.0.1.nip.io"));
    assert!(!is_configured_engine_name(
        &BTreeSet::new(),
        "engine.internal"
    ));
}

#[test]
fn only_global_addresses_are_public() {
    for private in [
        "0.0.0.0",
        "10.1.2.3",
        "100.64.0.1",
        "127.0.0.1",
        "169.254.169.254",
        "172.16.0.1",
        "192.0.0.8",
        "192.0.2.1",
        "192.88.99.1",
        "192.168.1.1",
        "198.18.0.1",
        "224.0.0.1",
        "255.255.255.255",
        "::",
        "::1",
        "::127.0.0.1",
        "::ffff:127.0.0.1",
        "::ffff:10.0.0.1",
        "64:ff9b::a9fe:a9fe",
        "64:ff9b:1::808:808",
        "2002:7f00:1::",
        "2001::1",
        "2001:db8::1",
        "fc00::1",
        "fd12:3456::1",
        "fe80::1",
        "ff02::1",
        "100::1",
    ] {
        assert!(!is_global(private.parse().unwrap()), "{private}");
    }
    for public in [
        "1.1.1.1",
        "8.8.8.8",
        "93.184.215.14",
        "::ffff:8.8.8.8",
        "64:ff9b::808:808",
        "2002:808:808::",
        "2606:4700::1111",
        "2a00:1450::1",
        "2001:4860::8888",
    ] {
        assert!(is_global(public.parse().unwrap()), "{public}");
    }
}

#[test]
fn literal_hosts_and_schemes_are_checked() {
    for refused in [
        "http://127.0.0.1/",
        "http://[::ffff:127.0.0.1]:8080/",
        "http://[fe80::1]/",
        "http://localhost/",
        "http://a.localhost/",
        "http://LOCALHOST./",
        "file:///etc/passwd",
        "ftp://example.com/",
        "http://169.254.169.254/latest",
    ] {
        assert!(
            !is_fetchable(&reqwest::Url::parse(refused).unwrap()),
            "{refused}"
        );
    }
    for allowed in [
        "https://example.com/",
        "http://8.8.8.8/",
        "https://[2606:4700::1111]/",
    ] {
        assert!(
            is_fetchable(&reqwest::Url::parse(allowed).unwrap()),
            "{allowed}"
        );
    }
}

#[tokio::test]
async fn configured_proxies_fail_closed() {
    let mut outgoing = crate::settings::Outgoing::default();
    outgoing
        .proxies
        .insert("all".into(), "http://127.0.0.1:8080".into());
    let reader = PageReader::new(&outgoing, &[]).unwrap();
    let error = reader.text("https://example.com/", 100).await.unwrap_err();
    assert!(error.contains("configured proxies"));
}

#[tokio::test]
async fn external_sources_are_used_instead_of_the_direct_fetcher() {
    use crate::fetch::{FetchedPage, PageSource};
    use futures::future::BoxFuture;

    #[derive(Default)]
    struct StaticSource(std::sync::atomic::AtomicUsize);
    impl PageSource for StaticSource {
        fn fetch<'a>(
            &'a self,
            _url: &'a reqwest::Url,
            _max_chars: usize,
        ) -> BoxFuture<'a, Result<FetchedPage, String>> {
            Box::pin(async {
                self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(FetchedPage {
                    text: Arc::from("from an external source"),
                    source_truncated: false,
                    ..Default::default()
                })
            })
        }
    }

    let source = Arc::new(StaticSource::default());
    let reader = PageReader::new(&crate::settings::Outgoing::default(), &[])
        .unwrap()
        .with_source(Some(source.clone()));
    let page = reader
        .read("https://example.com/article", 100)
        .await
        .unwrap();
    assert_eq!(&*page.text, "from an external source");
    assert!(!page.source_truncated);
    let next = reader
        .clone()
        .read("https://example.com/article", 100)
        .await
        .unwrap();
    assert!(Arc::ptr_eq(&page.text, &next.text));
    assert_eq!(source.0.load(std::sync::atomic::Ordering::SeqCst), 1);
    let error = reader
        .read_with_language(
            "https://example.com/article",
            100,
            &AcceptLanguage::parse("ko-KR").unwrap(),
        )
        .await
        .unwrap_err();
    assert!(
        error.contains("requires the direct page fetch provider"),
        "{error}"
    );
}

#[tokio::test]
async fn configured_body_limit_is_enforced_and_classified() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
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
            let body: Vec<u8> = if is_robots {
                Vec::new()
            } else {
                vec![b'a'; 200]
            };
            let status = if is_robots { "404 Not Found" } else { "200 OK" };
            stream
                .write_all(
                    format!(
                        "HTTP/1.1 {status}\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
            stream.write_all(&body).await.unwrap();
        }
    });

    let reader = PageReader::new(
        &crate::settings::Outgoing::default(),
        &[("example.org".into(), address)],
    )
    .unwrap()
    .with_max_body_bytes(100);
    let error = reader
        .read("http://example.org/page", 100)
        .await
        .unwrap_err();
    assert!(error.contains("decoded body limit"), "{error}");
    assert_eq!(crate::fetch::classify_fetch_error(&error), "too_large");
}

#[tokio::test]
async fn renderer_fallback_static_keeps_the_extracted_text() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buffer = [0u8; 1024];
            loop {
                let count = stream.read(&mut buffer).await.unwrap();
                if count == 0 || buffer[..count].windows(4).any(|w| w == b"\r\n\r\n") {
                    break;
                }
            }
            let body = "<html><body>static fixture text</body></html>";
            stream
                .write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
        }
    });

    let reader = PageReader::new(
        &crate::settings::Outgoing::default(),
        &[("example.org".into(), address)],
    )
    .unwrap()
    .with_renderer(
        vec!["/nonexistent-renderer".into()],
        crate::settings::PageRendererFallback::Static,
    );
    let page = reader
        .read("http://example.org/article", 100)
        .await
        .unwrap();
    assert!(page.text.contains("static fixture text"), "{}", page.text);
    assert_eq!(page.status.as_deref(), Some("render_failed"));
    assert!(
        page.error
            .as_deref()
            .is_some_and(|e| e.contains("renderer")),
        "{page:?}"
    );

    let strict = PageReader::new(
        &crate::settings::Outgoing::default(),
        &[("example.org".into(), address)],
    )
    .unwrap()
    .with_renderer(
        vec!["/nonexistent-renderer".into()],
        crate::settings::PageRendererFallback::None,
    );
    let error = strict
        .read("http://example.org/article", 100)
        .await
        .unwrap_err();
    assert!(error.contains("renderer"), "{error}");
    assert_eq!(crate::fetch::classify_fetch_error(&error), "render_failed");
}

#[tokio::test]
async fn names_resolving_to_private_addresses_are_refused() {
    let error = PublicResolver(Arc::new(SystemResolver))
        .resolve("localhost".parse().unwrap())
        .await
        .err()
        .expect("localhost must not resolve");
    assert!(error.to_string().contains("no public address"), "{error}");
}

struct Answers(Mutex<VecDeque<Vec<SocketAddr>>>);

impl Resolve for Answers {
    fn resolve(&self, _: Name) -> Resolving {
        let addresses = self.0.lock().unwrap().pop_front().unwrap();
        Box::pin(async move { Ok(Box::new(addresses.into_iter()) as Addrs) })
    }
}

#[tokio::test]
async fn crawler_rejects_private_dns_answers_before_connecting() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let address = listener.local_addr().unwrap();
    let resolver = Arc::new(Answers(Mutex::new(VecDeque::from([vec![address]]))));
    let client = async_client_with_resolver("mehhsearch-index", resolver.clone()).unwrap();
    assert!(
        client
            .get(format!("http://example.test:{}/", address.port()))
            .send()
            .await
            .is_err()
    );
    assert!(
        resolver.0.lock().unwrap().is_empty(),
        "the production DNS check was reached"
    );
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}

#[tokio::test]
async fn dns_answers_with_private_addresses_keep_only_the_global_ones() {
    let public: SocketAddr = "8.8.8.8:80".parse().unwrap();
    let public_v6: SocketAddr = "[2001:4860:4860::8888]:443".parse().unwrap();
    let private: SocketAddr = "100.64.0.1:80".parse().unwrap();
    let inner = Arc::new(Answers(Mutex::new(VecDeque::from([vec![
        private,
        public,
        "[fd00::1]:80".parse().unwrap(),
        "[::ffff:127.0.0.1]:80".parse().unwrap(),
        public_v6,
    ]]))));
    let resolver = PublicResolver(inner.clone());
    let checked: Vec<_> = resolver
        .resolve("example.test".parse().unwrap())
        .await
        .unwrap()
        .collect();
    assert_eq!(checked, [public, public_v6]);
    assert!(
        inner.0.lock().unwrap().is_empty(),
        "one lookup per connection"
    );
}

#[tokio::test]
async fn dns_answers_without_a_global_address_are_refused() {
    for answer in [
        Vec::<SocketAddr>::new(),
        vec!["100.64.0.1:80".parse().unwrap()],
        vec!["127.0.0.1:80".parse().unwrap()],
        vec!["[fd00::1]:80".parse().unwrap()],
        vec!["[::ffff:127.0.0.1]:80".parse().unwrap()],
        vec!["[64:ff9b::a9fe:a9fe]:80".parse().unwrap()],
    ] {
        let resolver = PublicResolver(Arc::new(Answers(Mutex::new(VecDeque::from([answer])))));
        let error = resolver
            .resolve("example.test".parse().unwrap())
            .await
            .err()
            .expect("an answer without a public address must fail");
        assert!(error.to_string().contains("no public address"), "{error}");
    }
}

#[tokio::test]
async fn cross_origin_redirect_to_denied_host_never_fetches_robots_or_target() {
    use axum::http::{StatusCode, Uri, header};
    use axum::response::IntoResponse;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let denied_hits = Arc::new(AtomicUsize::new(0));
    let denied_counter = Arc::clone(&denied_hits);
    let denied_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let denied_addr = denied_listener.local_addr().unwrap();
    let denied_app = axum::Router::new().fallback(axum::routing::get(move |uri: Uri| {
        let counter = Arc::clone(&denied_counter);
        async move {
            counter.fetch_add(1, Ordering::SeqCst);
            (StatusCode::OK, format!("denied {}", uri.path()))
        }
    }));
    let denied_server =
        tokio::spawn(async move { axum::serve(denied_listener, denied_app).await.unwrap() });

    let target_url = format!("http://denied.test:{}/secret", denied_addr.port());
    let start_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let start_addr = start_listener.local_addr().unwrap();
    let start_app = axum::Router::new().fallback(axum::routing::get(move |uri: Uri| {
        let target_url = target_url.clone();
        async move {
            if uri.path() == "/robots.txt" {
                return StatusCode::NOT_FOUND.into_response();
            }
            (StatusCode::FOUND, [(header::LOCATION, target_url)]).into_response()
        }
    }));
    let start_server =
        tokio::spawn(async move { axum::serve(start_listener, start_app).await.unwrap() });

    struct DenyDeniedHost;
    impl crate::network::DestinationPolicy for DenyDeniedHost {
        fn check<'a>(
            &'a self,
            url: &'a reqwest::Url,
            is_redirect: bool,
        ) -> futures::future::BoxFuture<'a, Result<(), String>> {
            let deny = is_redirect && url.host_str() == Some("denied.test");
            Box::pin(async move {
                if deny {
                    Err("blocked redirect host".to_string())
                } else {
                    Ok(())
                }
            })
        }
    }
    let outgoing = crate::settings::Outgoing {
        destination_policy: Some(crate::network::DestinationPolicySlot::new(Arc::new(
            DenyDeniedHost,
        ))),
        ..Default::default()
    };
    let reader = PageReader::new(
        &outgoing,
        &[
            ("start.test".into(), start_addr),
            ("denied.test".into(), denied_addr),
        ],
    )
    .unwrap();
    let err = reader
        .served_resolved_with_chain(
            &format!("http://start.test:{}/go", start_addr.port()),
            &AcceptLanguage::default(),
            &ConditionalHeaders::NONE,
        )
        .await
        .err()
        .expect("redirect to denied.test must fail");
    assert!(err.contains("blocked redirect host"), "{err}");
    assert_eq!(
        denied_hits.load(Ordering::SeqCst),
        0,
        "denied redirect host must not receive /robots.txt or page requests"
    );
    start_server.abort();
    denied_server.abort();
}

#[tokio::test]
async fn robots_redirect_to_denied_host_never_contacts_denied_host() {
    use axum::http::{StatusCode, Uri, header};
    use axum::response::IntoResponse;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let denied_hits = Arc::new(AtomicUsize::new(0));
    let denied_counter = Arc::clone(&denied_hits);
    let denied_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let denied_addr = denied_listener.local_addr().unwrap();
    let denied_app = axum::Router::new().fallback(axum::routing::get(move |_uri: Uri| {
        let counter = Arc::clone(&denied_counter);
        async move {
            counter.fetch_add(1, Ordering::SeqCst);
            (StatusCode::OK, "User-agent: *\nDisallow: /\n")
        }
    }));
    let denied_server =
        tokio::spawn(async move { axum::serve(denied_listener, denied_app).await.unwrap() });

    let robots_target = format!("http://denied.test:{}/robots.txt", denied_addr.port());
    let start_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let start_addr = start_listener.local_addr().unwrap();
    let start_app = axum::Router::new().fallback(axum::routing::get(move |uri: Uri| {
        let robots_target = robots_target.clone();
        async move {
            if uri.path() == "/robots.txt" {
                return (StatusCode::FOUND, [(header::LOCATION, robots_target)])
                    .into_response();
            }
            (StatusCode::OK, "allowed page").into_response()
        }
    }));
    let start_server =
        tokio::spawn(async move { axum::serve(start_listener, start_app).await.unwrap() });

    struct DenyDeniedHost;
    impl crate::network::DestinationPolicy for DenyDeniedHost {
        fn check<'a>(
            &'a self,
            url: &'a reqwest::Url,
            is_redirect: bool,
        ) -> futures::future::BoxFuture<'a, Result<(), String>> {
            let deny = is_redirect && url.host_str() == Some("denied.test");
            Box::pin(async move {
                if deny {
                    Err("blocked robots redirect".to_string())
                } else {
                    Ok(())
                }
            })
        }
    }
    let outgoing = crate::settings::Outgoing {
        destination_policy: Some(crate::network::DestinationPolicySlot::new(Arc::new(
            DenyDeniedHost,
        ))),
        ..Default::default()
    };
    let reader = PageReader::new(
        &outgoing,
        &[
            ("allowed.test".into(), start_addr),
            ("denied.test".into(), denied_addr),
        ],
    )
    .unwrap();
    let (served, _, _, _) = reader
        .served_resolved_with_chain(
            &format!("http://allowed.test:{}/page", start_addr.port()),
            &AcceptLanguage::default(),
            &ConditionalHeaders::NONE,
        )
        .await
        .expect("allowed page should still load when robots redirect is denied");
    match served {
        ServedBody::Markup { body, .. } => assert_eq!(body, "allowed page"),
        _ => panic!("expected markup body"),
    }
    assert_eq!(
        denied_hits.load(Ordering::SeqCst),
        0,
        "robots redirect must never contact denied host"
    );
    start_server.abort();
    denied_server.abort();
}

#[tokio::test]
async fn served_resolved_with_chain_returns_intermediate_hops() {
    use axum::http::{StatusCode, Uri, header};
    use axum::response::IntoResponse;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let port = addr.port();
    let app = axum::Router::new().fallback(axum::routing::get(move |uri: Uri| async move {
        match uri.path() {
            "/robots.txt" => StatusCode::NOT_FOUND.into_response(),
            "/a" => (
                StatusCode::FOUND,
                [(header::LOCATION, format!("http://mid.test:{port}/b"))],
            )
                .into_response(),
            "/b" => (
                StatusCode::FOUND,
                [(header::LOCATION, format!("http://final.test:{port}/c"))],
            )
                .into_response(),
            _ => (StatusCode::OK, "done").into_response(),
        }
    }));
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let reader = PageReader::new(
        &crate::settings::Outgoing::default(),
        &[
            ("start.test".into(), addr),
            ("mid.test".into(), addr),
            ("final.test".into(), addr),
        ],
    )
    .unwrap();
    let (_, final_url, hops, chain) = reader
        .served_resolved_with_chain(
            &format!("http://start.test:{port}/a"),
            &AcceptLanguage::default(),
            &ConditionalHeaders::NONE,
        )
        .await
        .unwrap();
    assert_eq!(hops, 2);
    assert_eq!(final_url, format!("http://final.test:{port}/c"));
    assert_eq!(
        chain,
        vec![
            format!("http://start.test:{port}/a"),
            format!("http://mid.test:{port}/b"),
            format!("http://final.test:{port}/c"),
        ]
    );
    server.abort();
}

#[test]
fn ambient_proxy_env_does_not_block_direct_page_reads() {
    static PROXY_ENV_LOCK: Mutex<()> = Mutex::new(());
    let _guard = PROXY_ENV_LOCK.lock().unwrap();
    let prev = std::env::var_os("HTTP_PROXY");
    unsafe { std::env::set_var("HTTP_PROXY", "http://127.0.0.1:9999") };
    let res = public_client_with_resolver(
        &crate::settings::Outgoing::default(),
        &[],
        Arc::new(SystemResolver),
    );
    match prev {
        Some(val) => unsafe { std::env::set_var("HTTP_PROXY", val) },
        None => unsafe { std::env::remove_var("HTTP_PROXY") },
    }
    let (_, proxy_blocked) = res.unwrap();
    assert!(
        !proxy_blocked,
        "ambient HTTP_PROXY must not block direct-only .no_proxy() page reads"
    );
}

#[tokio::test]
async fn fetch_robots_checks_destination_policy_on_initial_robots_url() {
    use axum::Router;
    use axum::routing::get;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let robots_hits = Arc::new(AtomicUsize::new(0));
    let counter = robots_hits.clone();
    let app = Router::new().route(
        "/robots.txt",
        get(move || {
            counter.fetch_add(1, Ordering::SeqCst);
            async { "User-agent: *\nDisallow: /private\n" }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    struct DenyRobotsPath;
    impl crate::network::DestinationPolicy for DenyRobotsPath {
        fn check<'a>(
            &'a self,
            url: &'a reqwest::Url,
            _is_redirect: bool,
        ) -> futures::future::BoxFuture<'a, Result<(), String>> {
            let denied = url.path() == "/robots.txt";
            Box::pin(async move {
                if denied {
                    Err("robots path denied".to_string())
                } else {
                    Ok(())
                }
            })
        }
    }

    let outgoing = crate::settings::Outgoing {
        destination_policy: Some(crate::network::DestinationPolicySlot::new(Arc::new(
            DenyRobotsPath,
        ))),
        ..Default::default()
    };
    let reader = PageReader::new(&outgoing, &[("robots.test".into(), addr)]).unwrap();
    let url = reqwest::Url::parse(&format!("http://robots.test:{}/private", addr.port()))
        .unwrap();
    let (robots, ttl) = reader.fetch_robots(&url).await;
    assert!(robots.allowed("/private"));
    assert_eq!(ttl, None, "policy-denied robots policy must not be cached");
    assert!(reader.robots_allow(&url).await);
    assert!(
        reader.robots.lock().unwrap().is_empty(),
        "policy-denied robots response must not populate the cache"
    );
    assert_eq!(
        robots_hits.load(Ordering::SeqCst),
        0,
        "initial /robots.txt hop must not be contacted when denied by policy"
    );
    server.abort();
}

#[tokio::test]
async fn transient_robots_503_uses_short_ttl() {
    use axum::Router;
    use axum::http::StatusCode;
    use axum::routing::get;

    let app = Router::new().route("/robots.txt", get(|| async { StatusCode::SERVICE_UNAVAILABLE }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let reader = PageReader::new(&crate::settings::Outgoing::default(), &[("flaky.test".into(), addr)]).unwrap();
    let url = reqwest::Url::parse(&format!("http://flaky.test:{}/page", addr.port())).unwrap();
    assert!(!reader.robots_allow(&url).await);
    let site = url.origin().ascii_serialization();
    let expires_at = reader.robots.lock().unwrap().get(&site).unwrap().0;
    let remaining = expires_at.saturating_duration_since(Instant::now());
    assert!(
        remaining <= ROBOTS_TRANSIENT_TTL,
        "503 robots.txt must not be cached for 1 hour (remaining: {remaining:?})"
    );
    server.abort();
}

#[tokio::test]
async fn permitted_redirected_page_rechecks_destination_policy_before_robots() {
    use axum::Router;
    use axum::http::{StatusCode, header};
    use axum::response::IntoResponse;
    use axum::routing::get;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    let deny = Arc::new(AtomicBool::new(false));
    let robots_hits = Arc::new(AtomicUsize::new(0));
    let counter = robots_hits.clone();
    let app = Router::new()
        .route(
            "/start",
            get(|| async {
                (StatusCode::FOUND, [(header::LOCATION, "/final")]).into_response()
            }),
        )
        .route(
            "/final",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/html")],
                    "<html><body><main><p>hello world</p></main></body></html>",
                )
            }),
        )
        .route(
            "/robots.txt",
            get(move || {
                counter.fetch_add(1, Ordering::SeqCst);
                async { "User-agent: *\nAllow: /\n" }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    struct TogglePolicy(Arc<AtomicBool>);
    impl crate::network::DestinationPolicy for TogglePolicy {
        fn check<'a>(
            &'a self,
            _url: &'a reqwest::Url,
            _is_redirect: bool,
        ) -> futures::future::BoxFuture<'a, Result<(), String>> {
            let denied = self.0.load(Ordering::Acquire);
            Box::pin(async move {
                if denied {
                    Err("policy tightened".to_string())
                } else {
                    Ok(())
                }
            })
        }
    }

    let outgoing = crate::settings::Outgoing {
        destination_policy: Some(crate::network::DestinationPolicySlot::new(Arc::new(
            TogglePolicy(deny.clone()),
        ))),
        ..Default::default()
    };
    let reader = PageReader::new(&outgoing, &[("redir.test".into(), addr)]).unwrap();
    let start = reqwest::Url::parse(&format!("http://redir.test:{}/start", addr.port())).unwrap();
    let final_url =
        reqwest::Url::parse(&format!("http://redir.test:{}/final", addr.port())).unwrap();
    let key = PageCache::key(&start, None);
    let page = PageContent {
        source_truncated: false,
        text: Arc::from("cached redirected page"),
        status: None,
        error: None,
        fetched_at: None,
    };
    let expires_at = Instant::now() + Duration::from_secs(60);
    let epoch = *reader.lock_extracted().epoch(&key);
    reader.store_extracted(
        key.clone(),
        1000,
        &page,
        Validity::Redirected {
            chain: vec![start.clone(), final_url],
            expires_at,
            epoch,
        },
    );
    // Tightening policy must evict the redirected extracted cache entry before hitting robots.txt.
    deny.store(true, Ordering::Release);
    assert!(reader.permitted_redirected_page(&key, 1000).await.is_none());
    assert_eq!(
        robots_hits.load(Ordering::SeqCst),
        0,
        "tightened policy must block redirected cache revalidation before /robots.txt"
    );
    server.abort();
}
