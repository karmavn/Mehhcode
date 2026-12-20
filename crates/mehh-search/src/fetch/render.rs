// SPDX-License-Identifier: AGPL-3.0-or-later

use std::collections::BTreeMap;
use std::process::Stdio;
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde::Deserialize;
use serde_json::json;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

use super::AcceptLanguage;
use super::direct::{MAX_BODY_BYTES, is_fetchable};

const RENDER_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_REQUESTS: usize = 64;
const MAX_RESOURCE_BYTES: usize = 16 * 1024 * 1024;
static RENDERERS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(4);

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
enum Message {
    Fetch {
        id: u64,
        url: String,
        method: String,
    },
    Html {
        body: String,
    },
    Error {
        message: String,
    },
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn render(
    client: &reqwest::Client,
    command: &[String],
    url: reqwest::Url,
    media_type: &'static str,
    html: String,
    language: &AcceptLanguage,
    max_bytes: usize,
    policy: Option<&crate::network::DestinationPolicySlot>,
) -> Result<String, String> {
    let job = RenderJob {
        client: client.clone(),
        command: command.to_vec(),
        url,
        media_type,
        html,
        language: language.clone(),
        max_bytes,
        policy: policy.cloned(),
    };
    let (cancel, mut cancelled) = tokio::sync::oneshot::channel::<()>();
    // Keep cleanup alive after caller cancellation.
    let result = tokio::spawn(async move {
        let _permit = tokio::select! {
            permit = RENDERERS.acquire() => permit.map_err(|error| error.to_string())?,
            _ = &mut cancelled => return Err("page rendering cancelled".into()),
        };
        run(job, &mut cancelled).await
    })
    .await
    .map_err(|error| format!("page renderer task failed: {error}"))?;
    drop(cancel);
    result
}

/// Everything one render pass needs; [`run`] stays under Clippy's 7-arg limit.
struct RenderJob {
    client: reqwest::Client,
    command: Vec<String>,
    url: reqwest::Url,
    media_type: &'static str,
    html: String,
    language: AcceptLanguage,
    max_bytes: usize,
    policy: Option<crate::network::DestinationPolicySlot>,
}

const RENDERER_ALLOWED_ENV: &[&str] = &[
    "PATH",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "HOME",
    "XDG_CONFIG_HOME",
    "XDG_CACHE_HOME",
    "XDG_RUNTIME_DIR",
    "USERPROFILE",
    "APPDATA",
    "LOCALAPPDATA",
    "SYSTEMROOT",
    "WINDIR",
    "COMSPEC",
    "PATHEXT",
    "PROGRAMDATA",
    "PROGRAMFILES",
    "PROGRAMFILES(X86)",
    "SYSTEMDRIVE",
];

fn configure_renderer_command(cmd: &mut tokio::process::Command, temp_dir: &std::path::Path) {
    // Scrub parent environment so operator-configured renderers processing
    // untrusted HTML/JS do not inherit host LLM credentials or unrelated secrets.
    cmd.env_clear();
    for key in RENDERER_ALLOWED_ENV {
        if let Some(value) = std::env::var_os(key) {
            cmd.env(key, value);
        }
    }
    cmd.env("TMPDIR", temp_dir)
        .env("TEMP", temp_dir)
        .env("TMP", temp_dir);
}

async fn run(
    job: RenderJob,
    cancelled: &mut tokio::sync::oneshot::Receiver<()>,
) -> Result<String, String> {
    let RenderJob {
        client,
        command,
        url,
        media_type,
        html,
        language,
        max_bytes,
        policy,
    } = job;
    let directory = tempfile::tempdir().map_err(|error| error.to_string())?;
    let mut command_builder = tokio::process::Command::new(&command[0]);
    command_builder.args(&command[1..]);
    configure_renderer_command(&mut command_builder, directory.path());
    let mut child = command_builder
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|error| format!("cannot start page renderer: {error}"))?;
    let mut input = child.stdin.take().ok_or("page renderer has no stdin")?;
    let output = child.stdout.take().ok_or("page renderer has no stdout")?;
    let mut lines = BufReader::new(output.take((max_bytes * 2) as u64)).lines();
    let rendering = async {
        write_message(
            &mut input,
            &json!({"url": url.as_str(), "html": html,
                "content_type": media_type, "max_bytes": max_bytes}),
        )
        .await?;
        let mut requests = 0;
        let mut remaining = MAX_RESOURCE_BYTES;
        let rendered = loop {
            let line = lines
                .next_line()
                .await
                .map_err(|error| format!("cannot read page renderer: {error}"))?
                .ok_or("page renderer exited without HTML")?;
            let message: Message = serde_json::from_str(&line)
                .map_err(|_| "invalid page renderer response".to_string())?;
            match message {
                Message::Fetch { id, url, method } => {
                    requests += 1;
                    if requests > MAX_REQUESTS {
                        return Err("page rendering exceeds 64 resource requests".into());
                    }
                    let (status, headers, body) =
                        resource(&client, &url, &method, remaining, &language, policy.as_ref())
                            .await?;
                    remaining -= body.len();
                    write_message(
                        &mut input,
                        &json!({"id": id, "status": status, "headers": headers,
                            "body": STANDARD.encode(body)}),
                    )
                    .await?;
                }
                Message::Html { body } => {
                    let bytes = STANDARD
                        .decode(body)
                        .map_err(|_| "invalid rendered HTML encoding")?;
                    if bytes.len() > max_bytes {
                        return Err(format!(
                            "rendered HTML exceeds the {} body limit",
                            super::direct::body_limit_label(max_bytes)
                        ));
                    }
                    break String::from_utf8(bytes).map_err(|_| "rendered HTML is not UTF-8")?;
                }
                Message::Error { message } => {
                    let message: String = message.chars().take(1024).collect();
                    return Err(format!("page rendering failed: {message}"));
                }
            }
        };
        drop(input);
        let status = child
            .wait()
            .await
            .map_err(|error| format!("cannot wait for page renderer: {error}"))?;
        if !status.success() {
            return Err(format!("page renderer exited with {status}"));
        }
        Ok(rendered)
    };
    let result = tokio::select! {
        _ = cancelled => Err("page rendering cancelled".into()),
        result = tokio::time::timeout(RENDER_TIMEOUT, rendering) => result
            .map_err(|_| "page rendering exceeded 15 seconds".to_string())
            .and_then(|result| result),
    };
    if result.is_err()
        && !matches!(
            tokio::time::timeout(Duration::from_secs(3), child.wait()).await,
            Ok(Ok(_))
        )
    {
        let _ = child.kill().await;
    }
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        match std::fs::remove_dir_all(directory.path()) {
            Ok(()) => break,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => break,
            Err(error) if tokio::time::Instant::now() >= deadline => {
                return Err(format!(
                    "cannot remove page renderer temporary files: {error}"
                ));
            }
            Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
        }
    }
    result
}

async fn write_message(
    input: &mut tokio::process::ChildStdin,
    message: &serde_json::Value,
) -> Result<(), String> {
    let mut bytes = serde_json::to_vec(message).map_err(|error| error.to_string())?;
    bytes.push(b'\n');
    input
        .write_all(&bytes)
        .await
        .map_err(|error| format!("cannot write to page renderer: {error}"))
}

async fn resource(
    client: &reqwest::Client,
    url: &str,
    method: &str,
    remaining: usize,
    language: &AcceptLanguage,
    policy: Option<&crate::network::DestinationPolicySlot>,
) -> Result<(u16, BTreeMap<String, String>, Vec<u8>), String> {
    let url = reqwest::Url::parse(url).map_err(|_| "invalid rendered resource URL")?;
    if !is_fetchable(&url) {
        return Err("only public http(s) rendering resources can be read".into());
    }
    if let Some(policy) = policy {
        policy.check(&url, false).await?;
    }
    let method = match method {
        "GET" => reqwest::Method::GET,
        "HEAD" => reqwest::Method::HEAD,
        _ => return Err("page rendering only supports GET and HEAD resources".into()),
    };
    let mut response = language
        .apply(client.request(method, url.clone()))
        .send()
        .await
        .map_err(|error| format!("rendering resource could not be fetched: {error}"))?;
    if response.status().is_redirection() || response.url() != &url {
        return Err("redirected rendering resources are not supported".into());
    }
    let status = response.status().as_u16();
    let headers = response
        .headers()
        .iter()
        .filter(|(name, _)| {
            matches!(
                name.as_str(),
                "content-type"
                    | "access-control-allow-origin"
                    | "access-control-allow-credentials"
                    | "access-control-expose-headers"
            )
        })
        .filter_map(|(name, value)| {
            value
                .to_str()
                .ok()
                .map(|value| (name.to_string(), value.to_string()))
        })
        .collect();
    let limit = MAX_BODY_BYTES.min(remaining);
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|error| error.to_string())? {
        if chunk.len() > limit - body.len() {
            return Err("page rendering exceeds its decoded resource byte limit".into());
        }
        body.extend_from_slice(&chunk);
    }
    Ok((status, headers, body))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    use axum::http::{HeaderMap, header};
    use axum::{Router, routing::get};

    #[tokio::test]
    async fn broker_applies_the_explicit_language_without_weakening_destination_checks() {
        let requests = Arc::new(Mutex::new(Vec::new()));
        let observed = requests.clone();
        let app = Router::new().route(
            "/resource",
            get(move |headers: HeaderMap| {
                let language = headers
                    .get(header::ACCEPT_LANGUAGE)
                    .map(|value| value.to_str().unwrap().to_string());
                observed.lock().unwrap().push(language);
                async { "resource text" }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let (client, _) = super::super::direct::public_client(
            &crate::settings::Outgoing::default(),
            &[("example.test".into(), address)],
        )
        .unwrap();
        let url = format!("http://example.test:{}/resource", address.port());
        let korean = AcceptLanguage::parse("ko-KR,ko;q=0.9").unwrap();
        for (method, language) in [
            ("GET", AcceptLanguage::default()),
            ("GET", korean.clone()),
            ("HEAD", korean.clone()),
        ] {
            assert_eq!(
                resource(&client, &url, method, 1024, &language, None)
                    .await
                    .unwrap()
                    .0,
                200
            );
        }
        for (url, method) in [(format!("http://{address}/resource"), "GET"), (url.clone(), "POST")] {
            assert!(
                resource(&client, &url, method, 1024, &korean, None)
                    .await
                    .is_err()
            );
        }
        assert_eq!(
            *requests.lock().unwrap(),
            [
                None,
                Some("ko-kr,ko;q=0.9".into()),
                Some("ko-kr,ko;q=0.9".into())
            ]
        );

        struct DenyAll;
        impl crate::network::DestinationPolicy for DenyAll {
            fn check<'a>(
                &'a self,
                _url: &'a reqwest::Url,
                _is_redirect: bool,
            ) -> futures::future::BoxFuture<'a, Result<(), String>> {
                Box::pin(async { Err("denied sub-resource".to_string()) })
            }
        }
        let policy = crate::network::DestinationPolicySlot::new(Arc::new(DenyAll));
        let err = resource(&client, &url, "GET", 1024, &korean, Some(&policy))
            .await
            .unwrap_err();
        assert!(err.contains("denied sub-resource"), "{err}");
        assert_eq!(
            requests.lock().unwrap().len(),
            3,
            "denied sub-resource must send zero requests"
        );
        server.abort();
    }

    #[tokio::test]
    async fn resource_rejects_redirect_without_contacting_target() {
        use axum::http::StatusCode;
        use axum::response::IntoResponse;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let target_hits = Arc::new(AtomicUsize::new(0));
        let counter = target_hits.clone();
        let app = Router::new()
            .route(
                "/start",
                get(|| async { (StatusCode::FOUND, [(header::LOCATION, "/denied")]).into_response() }),
            )
            .route(
                "/denied",
                get(move || {
                    counter.fetch_add(1, Ordering::SeqCst);
                    async { "should not be contacted" }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .resolve("example.test", address)
            .build()
            .unwrap();
        let err = resource(
            &client,
            &format!("http://example.test:{}/start", address.port()),
            "GET",
            1024,
            &AcceptLanguage::default(),
            None,
        )
        .await
        .unwrap_err();
        assert!(err.contains("redirected rendering resources"), "{err}");
        assert_eq!(
            target_hits.load(Ordering::SeqCst),
            0,
            "redirect target must never be contacted"
        );
        server.abort();
    }

    #[test]
    fn renderer_command_scrubs_inherited_secrets_and_sets_temp_dirs() {
        let dir = tempfile::tempdir().unwrap();
        let mut cmd = tokio::process::Command::new("renderer-bin");
        cmd.env("ANTHROPIC_API_KEY", "sk-secret-test")
            .env("OPENAI_API_KEY", "sk-openai-test");
        configure_renderer_command(&mut cmd, dir.path());

        let envs: BTreeMap<String, Option<std::ffi::OsString>> = cmd
            .as_std()
            .get_envs()
            .map(|(k, v)| (k.to_string_lossy().into_owned(), v.map(|s| s.to_os_string())))
            .collect();
        assert!(!envs.contains_key("ANTHROPIC_API_KEY"));
        assert!(!envs.contains_key("OPENAI_API_KEY"));
        for var in ["TMPDIR", "TEMP", "TMP"] {
            assert_eq!(
                envs.get(var).and_then(|v| v.as_deref()),
                Some(dir.path().as_os_str()),
                "{var} must point to renderer temp dir"
            );
        }
        for key in envs.keys() {
            assert!(
                RENDERER_ALLOWED_ENV.contains(&key.as_str())
                    || matches!(key.as_str(), "TMPDIR" | "TEMP" | "TMP"),
                "unexpected env var leaked to renderer: {key}"
            );
        }
    }
}
