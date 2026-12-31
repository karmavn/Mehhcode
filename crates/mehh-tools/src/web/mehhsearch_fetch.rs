//! Format-aware public `web_fetch` adapter backed by Mehhsearch's [`PageReader`].

use std::time::Duration;

use mehhsearch::fetch::{
    markdown_from_html, pdf, text_from_html, AcceptLanguage, ConditionalHeaders, PageReader,
    ServedBody,
};
use tokio_util::sync::CancellationToken;

use super::fetch_tool::{FetchFormat, MAX_FETCH_BYTES};

/// Result of a public page fetch through Mehhsearch's [`PageReader`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublicFetch {
    pub body: String,
    pub mime: Option<String>,
    pub final_url: String,
    pub redirect_chain: Vec<String>,
    /// True when an external renderer produced this page on this fetch;
    /// such pages may have visited sub-resources outside `redirect_chain`.
    pub rendered: bool,
}

fn is_html_media_type(mime: Option<&str>) -> bool {
    mime.is_some_and(|raw| {
        let base = raw.split(';').next().unwrap_or(raw).trim().to_ascii_lowercase();
        base == "text/html"
            || base == "application/xhtml+xml"
            || (base.ends_with("+xml") && base.contains("html"))
    })
}

/// Fetch a public URL via `reader`, bounded by `cancel` and `deadline`, and
/// convert HTML responses to the requested [`FetchFormat`]. Non-HTML bodies
/// pass through with their original media type preserved; PDFs extract to
/// plain text.
pub async fn fetch_public(
    reader: &PageReader,
    url: &str,
    format: FetchFormat,
    cancel: &CancellationToken,
    deadline: Duration,
) -> Result<PublicFetch, String> {
    if cancel.is_cancelled() {
        return Err("Web fetch aborted".to_string());
    }
    let language = AcceptLanguage::default();
    let deadline_at = tokio::time::Instant::now() + deadline;
    let (served, final_url, _hops, redirect_chain) = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err("Web fetch aborted".to_string()),
        _ = tokio::time::sleep_until(deadline_at) => return Err("Web fetch timed out".to_string()),
        res = reader.served_resolved_with_chain(url, &language, &ConditionalHeaders::NONE) => res?,
    };
    match served {
        ServedBody::Markup {
            body,
            media_type,
            rendered,
            ..
        } => {
            let is_html = if media_type
                .as_deref()
                .is_none_or(|m| m.trim().is_empty())
            {
                super::fetch_tool::looks_like_html_document(&body)
            } else {
                is_html_media_type(media_type.as_deref())
            };
            let base = reqwest::Url::parse(&final_url).ok();
            let mime_base = media_type
                .as_deref()
                .map(|m| m.split(';').next().unwrap_or(m).trim().to_ascii_lowercase())
                .unwrap_or_default();
            let (out_body, out_mime) = match (format, is_html) {
                (FetchFormat::Markdown, true) => {
                    let task = tokio::task::spawn_blocking(move || {
                        markdown_from_html(&body, base.as_ref(), MAX_FETCH_BYTES)
                    });
                    let md = tokio::select! {
                        biased;
                        _ = cancel.cancelled() => return Err("Web fetch aborted".to_string()),
                        _ = tokio::time::sleep_until(deadline_at) => return Err("Web fetch timed out".to_string()),
                        res = task => res.map_err(|e| format!("Failed joining HTML markdown task: {e}"))?,
                    };
                    (md, Some("text/markdown".to_string()))
                }
                (FetchFormat::Text, true) => {
                    let task = tokio::task::spawn_blocking(move || {
                        text_from_html(&body, MAX_FETCH_BYTES)
                    });
                    let text = tokio::select! {
                        biased;
                        _ = cancel.cancelled() => return Err("Web fetch aborted".to_string()),
                        _ = tokio::time::sleep_until(deadline_at) => return Err("Web fetch timed out".to_string()),
                        res = task => res.map_err(|e| format!("Failed joining HTML text task: {e}"))?,
                    };
                    (text, Some("text/plain".to_string()))
                }
                (FetchFormat::Text, false)
                    if matches!(mime_base.as_str(), "text/markdown" | "text/x-markdown") =>
                {
                    let task = tokio::task::spawn_blocking(move || {
                        super::html_markdown::strip_markdown_to_text(&body)
                    });
                    let text = tokio::select! {
                        biased;
                        _ = cancel.cancelled() => return Err("Web fetch aborted".to_string()),
                        _ = tokio::time::sleep_until(deadline_at) => return Err("Web fetch timed out".to_string()),
                        res = task => res.map_err(|e| format!("Failed joining markdown strip task: {e}"))?,
                    };
                    (text, Some("text/plain".to_string()))
                }
                (FetchFormat::Html, _) | (_, false) => (body, media_type),
            };
            Ok(PublicFetch {
                body: out_body,
                mime: out_mime,
                final_url,
                redirect_chain,
                rendered,
            })
        }
        ServedBody::Pdf { bytes, .. } => {
            let text = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err("Web fetch aborted".to_string()),
                _ = tokio::time::sleep_until(deadline_at) => return Err("Web fetch timed out".to_string()),
                res = pdf::extract(bytes, MAX_FETCH_BYTES) => res?,
            };
            Ok(PublicFetch {
                body: text,
                mime: Some("text/plain".to_string()),
                final_url,
                redirect_chain,
                rendered: false,
            })
        }
        ServedBody::NotModified { .. } => {
            Err("the page answered 304 Not Modified".to_string())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    use mehhsearch::network::{DestinationPolicy, DestinationPolicySlot};
    use mehhsearch::settings::{Outgoing, PageRendererFallback};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    async fn spawn_http_server(
        handler: impl Fn(String) -> String + Send + Sync + 'static,
    ) -> (std::net::SocketAddr, Arc<AtomicUsize>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let seen = hits.clone();
        let handler = Arc::new(handler);
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let seen = seen.clone();
                let handler = handler.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = socket.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let path = req
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("/")
                        .to_string();
                    if path != "/robots.txt" {
                        seen.fetch_add(1, Ordering::Relaxed);
                    }
                    let resp = handler(path);
                    let _ = socket.write_all(resp.as_bytes()).await;
                });
            }
        });
        (addr, hits)
    }

    fn http_ok(content_type: &str, body: &str) -> String {
        format!(
            "HTTP/1.1 200 OK\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        )
    }

    #[tokio::test]
    async fn fetch_public_converts_html_resolves_links_and_preserves_json_mime() {
        let (addr, _hits) = spawn_http_server(|path| match path.as_str() {
            "/robots.txt" => http_ok("text/plain", "User-agent: *\nAllow: /\n"),
            "/doc" => http_ok(
                "text/html; charset=utf-8",
                "<html><body><main><h1>Guide</h1><p>Read <a href=\"/next\">Next</a>.</p></main></body></html>",
            ),
            "/data" => http_ok("application/json", r#"{"ok":true}"#),
            "/plain" => http_ok("text/plain", "raw plain body"),
            _ => "HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                .to_string(),
        })
        .await;
        let reader = PageReader::new(&Outgoing::default(), &[("example.test".into(), addr)])
            .unwrap();
        let port = addr.port();

        let md = fetch_public(
            &reader,
            &format!("http://example.test:{port}/doc"),
            FetchFormat::Markdown,
            &CancellationToken::new(),
            Duration::from_secs(5),
        )
        .await
        .unwrap();
        assert_eq!(md.mime.as_deref(), Some("text/markdown"));
        assert!(md.body.contains("# Guide"), "{}", md.body);
        assert!(
            md.body.contains(&format!("http://example.test:{port}/next")),
            "{}",
            md.body
        );

        let text = fetch_public(
            &reader,
            &format!("http://example.test:{port}/doc"),
            FetchFormat::Text,
            &CancellationToken::new(),
            Duration::from_secs(5),
        )
        .await
        .unwrap();
        assert_eq!(text.mime.as_deref(), Some("text/plain"));
        assert!(text.body.contains("Guide"), "{}", text.body);

        let html = fetch_public(
            &reader,
            &format!("http://example.test:{port}/doc"),
            FetchFormat::Html,
            &CancellationToken::new(),
            Duration::from_secs(5),
        )
        .await
        .unwrap();
        assert_eq!(html.mime.as_deref(), Some("text/html"));
        assert!(html.body.contains("<h1>Guide</h1>"), "{}", html.body);

        let json = fetch_public(
            &reader,
            &format!("http://example.test:{port}/data"),
            FetchFormat::Markdown,
            &CancellationToken::new(),
            Duration::from_secs(5),
        )
        .await
        .unwrap();
        assert_eq!(json.mime.as_deref(), Some("application/json"));
        assert_eq!(json.body, r#"{"ok":true}"#);

        let plain = fetch_public(
            &reader,
            &format!("http://example.test:{port}/plain"),
            FetchFormat::Markdown,
            &CancellationToken::new(),
            Duration::from_secs(5),
        )
        .await
        .unwrap();
        assert_eq!(plain.mime.as_deref(), Some("text/plain"));
        assert_eq!(plain.body, "raw plain body");
    }

    #[tokio::test]
    async fn fetch_public_blocks_redirect_to_private_address_and_degrades_missing_renderer() {
        let (priv_addr, priv_hits) =
            spawn_http_server(|_| http_ok("text/plain", "secret")).await;
        let (pub_addr, _) = spawn_http_server(move |path| match path.as_str() {
            "/robots.txt" => http_ok("text/plain", "User-agent: *\nAllow: /\n"),
            "/bounce" => format!(
                "HTTP/1.1 302 Found\r\nlocation: http://127.0.0.1:{}/secret\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
                priv_addr.port()
            ),
            "/page" => http_ok(
                "text/html",
                "<html><body><main><h1>Static</h1><p>Fallback content</p></main></body></html>",
            ),
            _ => "HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                .to_string(),
        })
        .await;
        let reader = PageReader::new(&Outgoing::default(), &[("example.test".into(), pub_addr)])
            .unwrap()
            .with_renderer(
                vec!["definitely-nonexistent-mehh-renderer-xyz".to_string()],
                PageRendererFallback::Static,
            );
        let err = fetch_public(
            &reader,
            &format!("http://example.test:{}/bounce", pub_addr.port()),
            FetchFormat::Markdown,
            &CancellationToken::new(),
            Duration::from_secs(5),
        )
        .await
        .unwrap_err();
        assert!(err.contains("non-public") || err.contains("redirect"), "{err}");
        assert_eq!(priv_hits.load(Ordering::Relaxed), 0);

        let degraded = fetch_public(
            &reader,
            &format!("http://example.test:{}/page", pub_addr.port()),
            FetchFormat::Markdown,
            &CancellationToken::new(),
            Duration::from_secs(5),
        )
        .await
        .unwrap();
        assert!(degraded.body.contains("Fallback content"), "{}", degraded.body);
    }

    #[tokio::test]
    async fn fetch_public_enforces_destination_policy_on_hop0_and_redirects() {
        let (addr, hits) = spawn_http_server(|path| match path.as_str() {
            "/robots.txt" => http_ok("text/plain", "User-agent: *\nAllow: /\n"),
            "/start" => "HTTP/1.1 302 Found\r\nlocation: /denied\r\ncontent-length: 0\r\nconnection: close\r\n\r\n".to_string(),
            "/denied" => http_ok("text/plain", "should not fetch"),
            _ => "HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                .to_string(),
        })
        .await;

        struct DenyPath;
        impl DestinationPolicy for DenyPath {
            fn check<'a>(
                &'a self,
                url: &'a reqwest::Url,
                is_redirect: bool,
            ) -> futures::future::BoxFuture<'a, Result<(), String>> {
                let deny = is_redirect && url.path() == "/denied";
                Box::pin(async move {
                    if deny {
                        Err("policy blocked redirect hop".to_string())
                    } else {
                        Ok(())
                    }
                })
            }
        }
        let outgoing = Outgoing {
            destination_policy: Some(DestinationPolicySlot::new(Arc::new(DenyPath))),
            ..Default::default()
        };
        let reader = PageReader::new(&outgoing, &[("example.test".into(), addr)]).unwrap();
        let err = fetch_public(
            &reader,
            &format!("http://example.test:{}/start", addr.port()),
            FetchFormat::Markdown,
            &CancellationToken::new(),
            Duration::from_secs(5),
        )
        .await
        .unwrap_err();
        assert!(err.contains("policy blocked redirect hop"), "{err}");
        // Only /start was hit; /denied was never contacted.
        assert_eq!(hits.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn fetch_public_cross_origin_redirect_denied_never_fetches_target_robots() {
        let (denied_addr, denied_hits) =
            spawn_http_server(|_| http_ok("text/plain", "should not fetch")).await;
        let target_url = format!("http://denied.test:{}/secret", denied_addr.port());
        let (start_addr, _start_hits) = spawn_http_server(move |path| match path.as_str() {
            "/robots.txt" => http_ok("text/plain", "User-agent: *\nAllow: /\n"),
            "/start" => format!(
                "HTTP/1.1 302 Found\r\nlocation: {target_url}\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
            ),
            _ => "HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                .to_string(),
        })
        .await;

        struct DenyHost;
        impl DestinationPolicy for DenyHost {
            fn check<'a>(
                &'a self,
                url: &'a reqwest::Url,
                is_redirect: bool,
            ) -> futures::future::BoxFuture<'a, Result<(), String>> {
                let deny = is_redirect && url.host_str() == Some("denied.test");
                Box::pin(async move {
                    if deny {
                        Err("policy blocked cross-origin redirect".to_string())
                    } else {
                        Ok(())
                    }
                })
            }
        }
        let outgoing = Outgoing {
            destination_policy: Some(DestinationPolicySlot::new(Arc::new(DenyHost))),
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
        let err = fetch_public(
            &reader,
            &format!("http://start.test:{}/start", start_addr.port()),
            FetchFormat::Markdown,
            &CancellationToken::new(),
            Duration::from_secs(5),
        )
        .await
        .unwrap_err();
        assert!(err.contains("policy blocked cross-origin redirect"), "{err}");
        assert_eq!(
            denied_hits.load(Ordering::Relaxed),
            0,
            "denied host must not receive /robots.txt or page requests"
        );
    }

    #[tokio::test]
    async fn fetch_public_returns_redirect_chain_with_intermediate_hops() {
        let (addr, _hits) = spawn_http_server(|path| match path.as_str() {
            "/robots.txt" => http_ok("text/plain", "User-agent: *\nAllow: /\n"),
            "/a" => "HTTP/1.1 302 Found\r\nlocation: /b\r\ncontent-length: 0\r\nconnection: close\r\n\r\n".to_string(),
            "/b" => "HTTP/1.1 302 Found\r\nlocation: /c\r\ncontent-length: 0\r\nconnection: close\r\n\r\n".to_string(),
            "/c" => http_ok("text/plain", "final body"),
            _ => "HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                .to_string(),
        })
        .await;
        let port = addr.port();
        let reader = PageReader::new(
            &Outgoing::default(),
            &[("example.test".into(), addr)],
        )
        .unwrap();
        let fetched = fetch_public(
            &reader,
            &format!("http://example.test:{port}/a"),
            FetchFormat::Text,
            &CancellationToken::new(),
            Duration::from_secs(5),
        )
        .await
        .unwrap();
        assert_eq!(fetched.final_url, format!("http://example.test:{port}/c"));
        assert_eq!(
            fetched.redirect_chain,
            vec![
                format!("http://example.test:{port}/a"),
                format!("http://example.test:{port}/b"),
                format!("http://example.test:{port}/c"),
            ]
        );
    }
}
