//! Azure OpenAI Responses API client, URL builder, and SSE event processing.

use futures::StreamExt;

use crate::oauth::redact_error_body_with_limit;
#[cfg(test)]
use crate::openai_responses::build_openai_responses_request;
use crate::openai_responses::{build_openai_responses_request_ref, OpenAiResponsesStreamState};
use crate::retry::{
    default_http_client, retry_failure_event, send_with_retry_with_secrets, RetryPolicy,
    DEFAULT_STREAM_CHUNK_TIMEOUT,
};
use crate::sse::SseParser;
use crate::stream::{create_event_stream, AssistantEventStream, LlmProvider};
use crate::types::*;

/// Provider for Azure OpenAI Responses API.
pub struct AzureOpenAiResponsesProvider {
    client: reqwest::Client,
}

impl AzureOpenAiResponsesProvider {
    /// Creates a new Azure OpenAI Responses provider with default HTTP client.
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates a new Azure OpenAI Responses provider with the given HTTP client.
    pub fn with_client(client: reqwest::Client) -> Self {
        Self { client }
    }
}

impl Default for AzureOpenAiResponsesProvider {
    fn default() -> Self {
        Self {
            client: default_http_client(),
        }
    }
}

use crate::http_safety::{insert_custom_headers, non_empty_env, non_empty_trimmed};

fn append_api_version(url: &mut reqwest::Url, encoded_api_version: &str) {
    if !url_has_api_version(url) {
        let new_query = match url.query() {
            Some(existing) if !existing.is_empty() => {
                format!("{existing}&api-version={encoded_api_version}")
            }
            _ => format!("api-version={encoded_api_version}"),
        };
        url.set_query(Some(&new_query));
    }
}

fn url_has_api_version(url: &reqwest::Url) -> bool {
    url.query_pairs()
        .any(|(k, _)| k.eq_ignore_ascii_case("api-version"))
}

fn url_targets_deployment(url: &reqwest::Url) -> bool {
    let base_path = url.path().trim_end_matches('/').to_ascii_lowercase();
    base_path == "/openai/deployments"
        || base_path.ends_with("/openai/deployments")
        || base_path.contains("/openai/deployments/")
}

fn build_resource_responses_url(
    resource: &str,
    encoded_deployment: &str,
    encoded_api_version: Option<&str>,
) -> anyhow::Result<String> {
    if resource.is_empty()
        || resource.contains(['/', '\\', '?', '#', '@', ':', '.'])
        || resource.chars().any(char::is_whitespace)
    {
        anyhow::bail!("Invalid Azure OpenAI resource name '{resource}'");
    }
    let raw = match encoded_api_version {
        Some(ver) => format!(
            "https://{resource}.openai.azure.com/openai/deployments/{encoded_deployment}/responses?api-version={ver}"
        ),
        None => format!("https://{resource}.openai.azure.com/openai/v1/responses"),
    };
    let url = reqwest::Url::parse(&raw)
        .map_err(|e| anyhow::anyhow!("Invalid Azure OpenAI resource URL: {e}"))?;
    Ok(url.to_string())
}

/// Returns true for all recognized Azure OpenAI provider identifiers.
pub fn is_azure_openai_provider(provider: &str) -> bool {
    matches!(
        provider.trim().to_ascii_lowercase().as_str(),
        "azure" | "azure-openai" | "azure-openai-responses"
    )
}

fn finalize_terminal_responses_url(
    url: &mut reqwest::Url,
    encoded_legacy_api_version: &str,
    has_explicit_api_version: bool,
) -> Option<String> {
    let clean_path = url.path().trim_end_matches('/');
    let clean_path_lower = clean_path.to_ascii_lowercase();
    if clean_path_lower.rsplit('/').next() != Some("responses") {
        return None;
    }
    let clean_path_owned = clean_path.to_string();
    if url.path() != clean_path_owned {
        url.set_path(&clean_path_owned);
    }
    let is_v1 = clean_path_lower.ends_with("/openai/v1/responses");
    if !is_v1
        && (has_explicit_api_version || url_targets_deployment(url) || url_has_api_version(url))
    {
        append_api_version(url, encoded_legacy_api_version);
    }
    Some(url.to_string())
}

/// Appends the Azure OpenAI Responses path to `url` without duplicating trailing
/// `/openai`, `/openai/v1`, `/openai/deployments`, or `/openai/deployments/{deployment}` segments.
/// Uses `/openai/v1/responses` by default, or `/openai/deployments/{deployment}/responses` when
/// `use_legacy_deployment` is true.
fn append_azure_responses_path(
    url: &mut reqwest::Url,
    encoded_deployment: &str,
    use_legacy_deployment: bool,
) {
    let base_path = url.path().trim_end_matches('/');
    let base_lower = base_path.to_ascii_lowercase();
    let next_path = if base_lower == "/openai/v1" || base_lower.ends_with("/openai/v1") {
        format!("{base_path}/responses")
    } else if !use_legacy_deployment {
        if base_lower == "/openai" || base_lower.ends_with("/openai") {
            format!("{base_path}/v1/responses")
        } else {
            format!("{base_path}/openai/v1/responses")
        }
    } else if base_lower
        .rsplit_once("/openai/deployments/")
        .is_some_and(|(_, dep)| !dep.is_empty() && !dep.contains('/'))
    {
        format!("{base_path}/responses")
    } else if base_lower == "/openai/deployments" || base_lower.ends_with("/openai/deployments") {
        format!("{base_path}/{encoded_deployment}/responses")
    } else if base_lower == "/openai" || base_lower.ends_with("/openai") {
        format!("{base_path}/deployments/{encoded_deployment}/responses")
    } else {
        format!("{base_path}/openai/deployments/{encoded_deployment}/responses")
    };
    url.set_path(&next_path);
}

/// Builds the Azure OpenAI Responses endpoint URL.
/// Defaults to Azure OpenAI v1 GA (`https://{resource}.openai.azure.com/openai/v1/responses`);
/// uses legacy deployment paths (`.../openai/deployments/{deployment}/responses?api-version=...`)
/// when an API version or `/openai/deployments` path is explicitly specified.
pub fn build_azure_openai_url(
    model: &Model,
    resource_override: Option<&str>,
    api_version_override: Option<&str>,
) -> anyhow::Result<String> {
    let explicit_api_version = non_empty_trimmed(api_version_override)
        .or_else(|| non_empty_env("AZURE_OPENAI_API_VERSION"));
    let has_explicit_api_version = explicit_api_version.is_some();
    let encoded_explicit_api_version = explicit_api_version
        .as_deref()
        .map(crate::oauth::percent_encode);
    let legacy_api_version =
        explicit_api_version.unwrap_or_else(|| "2025-04-01-preview".to_string());
    let encoded_legacy_api_version = crate::oauth::percent_encode(&legacy_api_version);

    let deployment = model.id.trim();
    if deployment.is_empty() {
        anyhow::bail!("Azure OpenAI deployment (model.id) is empty");
    }
    let encoded_deployment = crate::oauth::percent_encode(deployment);

    // Explicit resource override wins over base URL and env vars (and must not be blocked by invalid model.base_url).
    if let Some(resource) = non_empty_trimmed(resource_override) {
        return build_resource_responses_url(
            &resource,
            &encoded_deployment,
            encoded_explicit_api_version.as_deref(),
        );
    }

    let trimmed_base = model.base_url.trim();
    let parsed_base = if !trimmed_base.is_empty() {
        let u = reqwest::Url::parse(trimmed_base).map_err(|e| {
            anyhow::anyhow!(
                "Invalid Azure OpenAI base_url '{}': {e}",
                crate::http_safety::sanitize_url_for_error(trimmed_base)
            )
        })?;
        if u.scheme() != "http" && u.scheme() != "https" {
            anyhow::bail!("Unsupported scheme '{}' in Azure OpenAI base_url", u.scheme());
        }
        Some(u)
    } else {
        None
    };

    // Any deliberately configured base URL (`*.openai.azure.com`, proxy, gateway, etc.)
    // stays intact (preserving existing query parameters like api-version) and is
    // authoritative over ambient env vars; the generic OpenAI fallback is not.
    if let Some(mut url) = parsed_base {
        if let Some(host) = url.host_str() {
            if host.strip_suffix(".openai.azure.com").is_some_and(str::is_empty) {
                anyhow::bail!("Invalid Azure OpenAI resource host '{host}'");
            }
            if host != "api.openai.com" {
                if let Some(final_url) = finalize_terminal_responses_url(
                    &mut url,
                    &encoded_legacy_api_version,
                    has_explicit_api_version,
                ) {
                    return Ok(final_url);
                }
                let path_lower = url.path().to_ascii_lowercase();
                let use_legacy = !path_lower.trim_end_matches('/').ends_with("/openai/v1")
                    && (has_explicit_api_version
                        || url_targets_deployment(&url)
                        || url_has_api_version(&url));
                append_azure_responses_path(&mut url, &encoded_deployment, use_legacy);
                if use_legacy && !url.path().to_ascii_lowercase().ends_with("/openai/v1/responses") {
                    append_api_version(&mut url, &encoded_legacy_api_version);
                }
                return Ok(url.to_string());
            }
        }
    }

    if let Some(resource) = non_empty_env("AZURE_OPENAI_RESOURCE_NAME") {
        return build_resource_responses_url(
            &resource,
            &encoded_deployment,
            encoded_explicit_api_version.as_deref(),
        );
    }

    // Global endpoint is only a fallback when the model has no configuration.
    if let Some(endpoint) = non_empty_env("AZURE_OPENAI_ENDPOINT") {
        let mut url = reqwest::Url::parse(&endpoint).map_err(|e| {
            anyhow::anyhow!(
                "Invalid AZURE_OPENAI_ENDPOINT '{}': {e}",
                crate::http_safety::sanitize_url_for_error(&endpoint)
            )
        })?;
        if url.scheme() != "http" && url.scheme() != "https" {
            anyhow::bail!(
                "Unsupported scheme '{}' in AZURE_OPENAI_ENDPOINT",
                url.scheme()
            );
        }
        if let Some(host) = url.host_str() {
            if host
                .to_ascii_lowercase()
                .strip_suffix(".openai.azure.com")
                .is_some_and(str::is_empty)
            {
                anyhow::bail!("Invalid Azure OpenAI resource host '{host}'");
            }
        }
        if let Some(final_url) = finalize_terminal_responses_url(
            &mut url,
            &encoded_legacy_api_version,
            has_explicit_api_version,
        ) {
            return Ok(final_url);
        }
        let path_lower = url.path().to_ascii_lowercase();
        let use_legacy = !path_lower.trim_end_matches('/').ends_with("/openai/v1")
            && (has_explicit_api_version
                || url_targets_deployment(&url)
                || url_has_api_version(&url));
        append_azure_responses_path(&mut url, &encoded_deployment, use_legacy);
        if use_legacy && !url.path().to_ascii_lowercase().ends_with("/openai/v1/responses") {
            append_api_version(&mut url, &encoded_legacy_api_version);
        }
        return Ok(url.to_string());
    }

    anyhow::bail!(
        "Azure OpenAI endpoint is not configured: set model.base_url, AZURE_OPENAI_RESOURCE_NAME, or AZURE_OPENAI_ENDPOINT"
    )
}

impl LlmProvider for AzureOpenAiResponsesProvider {
    fn stream(
        &self,
        model: &Model,
        context: &Context,
        options: &StreamOptions,
        cancel: tokio_util::sync::CancellationToken,
    ) -> AssistantEventStream {
        self.stream_borrowed(model, ContextRef::from(context), options, cancel)
    }

    fn stream_borrowed(
        &self,
        model: &Model,
        context: ContextRef<'_>,
        options: &StreamOptions,
        cancel: tokio_util::sync::CancellationToken,
    ) -> AssistantEventStream {
        let (sender, stream) = create_event_stream();
        let client = self.client.clone();
        let model = model.clone();
        let options = options.clone();
        let body_res =
            serde_json::to_vec(&build_openai_responses_request_ref(&model, context, &options))
                .map_err(|e| format!("Failed to serialize request body: {e}"));

        tokio::spawn(async move {
            let body_bytes = match body_res {
                Ok(b) => bytes::Bytes::from(b),
                Err(msg) => {
                    let mut err_msg = AssistantMessage::empty_for_model(&model);
                    err_msg.stop_reason = StopReason::Error;
                    err_msg.error_message = Some(msg);
                    let _ = sender
                        .send(AssistantMessageEvent::Error {
                            reason: StopReason::Error,
                            error: err_msg,
                        })
                        .await;
                    return;
                }
            };
            let url = match build_azure_openai_url(&model, None, None)
                .and_then(|u| crate::http_safety::validate_provider_url(&u).map(|parsed| parsed.to_string()))
            {
                Ok(u) => u,
                Err(e) => {
                    let mut err_msg = AssistantMessage::empty_for_model(&model);
                    err_msg.stop_reason = StopReason::Error;
                    err_msg.error_message = Some(e.to_string());
                    let _ = sender
                        .send(AssistantMessageEvent::Error {
                            reason: StopReason::Error,
                            error: err_msg,
                        })
                        .await;
                    return;
                }
            };

            let api_key = non_empty_trimmed(options.api_key.as_deref())
                .or_else(|| non_empty_env("AZURE_OPENAI_API_KEY"));
            let mut secrets_owned: Vec<String> = api_key.clone().into_iter().collect();
            crate::retry::collect_header_secrets(&mut secrets_owned, model.headers.as_ref());
            crate::retry::collect_header_secrets(&mut secrets_owned, options.headers.as_ref());
            let secret_refs: Vec<&str> = secrets_owned.iter().map(String::as_str).collect();

            let mut header_map = reqwest::header::HeaderMap::new();
            header_map.insert(
                reqwest::header::CONTENT_TYPE,
                reqwest::header::HeaderValue::from_static("application/json"),
            );
            header_map.insert(
                reqwest::header::ACCEPT,
                reqwest::header::HeaderValue::from_static("text/event-stream"),
            );
            let custom_has_auth = [&model.headers, &options.headers]
                .into_iter()
                .flatten()
                .any(|m| m.keys().any(|k| k.eq_ignore_ascii_case("authorization")));
            let custom_has_api_key = [&model.headers, &options.headers]
                .into_iter()
                .flatten()
                .any(|m| m.keys().any(|k| k.eq_ignore_ascii_case("api-key")));
            // Entra ID tokens (JWTs) require `Authorization: Bearer <token>` and cannot be paired with `api-key`.
            if !custom_has_auth && !custom_has_api_key {
                if let Some(ref key) = api_key {
                    let is_entra_jwt = key.starts_with("eyJ") && key.split('.').count() == 3;
                    if is_entra_jwt {
                        match reqwest::header::HeaderValue::from_str(&format!("Bearer {key}")) {
                            Ok(val) => {
                                header_map.insert(reqwest::header::AUTHORIZATION, val);
                            }
                            Err(e) => {
                                let mut err_msg = AssistantMessage::empty_for_model(&model);
                                err_msg.stop_reason = StopReason::Error;
                                err_msg.error_message = Some(redact_error_body_with_limit(
                                    &format!("Invalid Authorization header: {e}"),
                                    &secret_refs,
                                    4096,
                                ));
                                let _ = sender
                                    .send(AssistantMessageEvent::Error {
                                        reason: StopReason::Error,
                                        error: err_msg,
                                    })
                                    .await;
                                return;
                            }
                        }
                    } else {
                        match reqwest::header::HeaderValue::from_str(key) {
                            Ok(val) => {
                                header_map.insert(reqwest::header::HeaderName::from_static("api-key"), val);
                            }
                            Err(e) => {
                                let mut err_msg = AssistantMessage::empty_for_model(&model);
                                err_msg.stop_reason = StopReason::Error;
                                err_msg.error_message = Some(redact_error_body_with_limit(
                                    &format!("Invalid api-key header: {e}"),
                                    &secret_refs,
                                    4096,
                                ));
                                let _ = sender
                                    .send(AssistantMessageEvent::Error {
                                        reason: StopReason::Error,
                                        error: err_msg,
                                    })
                                    .await;
                                return;
                            }
                        }
                    }
                }
            }
            if let Err(e) = insert_custom_headers(&mut header_map, model.headers.as_ref())
                .and_then(|_| insert_custom_headers(&mut header_map, options.headers.as_ref()))
            {
                let mut err_msg = AssistantMessage::empty_for_model(&model);
                err_msg.stop_reason = StopReason::Error;
                err_msg.error_message =
                    Some(redact_error_body_with_limit(&e, &secret_refs, 4096));
                let _ = sender
                    .send(AssistantMessageEvent::Error {
                        reason: StopReason::Error,
                        error: err_msg,
                    })
                    .await;
                return;
            }

            let resp = match send_with_retry_with_secrets(
                || {
                    client
                        .post(&url)
                        .headers(header_map.clone())
                        .body(body_bytes.clone())
                },
                &RetryPolicy::default(),
                &cancel,
                &secret_refs,
            )
            .await
            {
                Ok(r) => r,
                Err(failure) => {
                    sender.send(retry_failure_event(failure, &model)).await;
                    return;
                }
            };

            let mut byte_stream = resp.bytes_stream();
            let mut sse_parser = SseParser::new();
            let mut state = OpenAiResponsesStreamState::new(&model);
            state.set_secrets(secrets_owned.clone());

            loop {
                tokio::select! {
                    _ = cancel.cancelled() => {
                        state.mark_aborted("Request was cancelled");
                        let mut batch = Vec::new();
                        state.finish_into(&mut batch);
                        sender.send_batch(batch).await;
                        return;
                    }
                    chunk_opt = tokio::time::timeout(DEFAULT_STREAM_CHUNK_TIMEOUT, byte_stream.next()) => {
                        match chunk_opt {
                            Ok(Some(Ok(bytes))) => {
                                let events = sse_parser.feed_bytes(&bytes);
                                if sse_parser.has_overflowed() {
                                    state.mark_error("SSE event exceeded maximum buffer size (16 MiB)");
                                    let mut batch = Vec::new();
                                    state.finish_into(&mut batch);
                                    sender.send_batch(batch).await;
                                    return;
                                }
                                let mut batch = Vec::new();
                                for ev in events {
                                    state.process_chunk_into(&ev.data, &mut batch);
                                }
                                if !sender.send_batch(batch).await {
                                    return;
                                }
                                if state.done {
                                    drop(sender);
                                    crate::retry::drain_stream_for_keepalive(&mut byte_stream)
                                        .await;
                                    return;
                                }
                            }
                            Ok(Some(Err(e))) => {
                                state.mark_error(redact_error_body_with_limit(
                                    &e.without_url().to_string(),
                                    &secret_refs,
                                    4096,
                                ));
                                let mut batch = Vec::new();
                                state.finish_into(&mut batch);
                                sender.send_batch(batch).await;
                                return;
                            }
                            Err(_) => {
                                state.mark_error(format!(
                                    "Stream read timed out after {} seconds",
                                    DEFAULT_STREAM_CHUNK_TIMEOUT.as_secs()
                                ));
                                let mut batch = Vec::new();
                                state.finish_into(&mut batch);
                                sender.send_batch(batch).await;
                                return;
                            }
                            Ok(None) => break,
                        }
                    }
                }
            }

            if sse_parser.has_overflowed() {
                state.mark_error("SSE event exceeded maximum buffer size (16 MiB)");
                let mut batch = Vec::new();
                state.finish_into(&mut batch);
                sender.send_batch(batch).await;
                return;
            }
            let remaining = sse_parser.finish();
            let mut batch = Vec::new();
            if sse_parser.has_overflowed() {
                state.mark_error("SSE event exceeded maximum buffer size (16 MiB)");
            } else if sse_parser.has_pending_bytes() {
                state.mark_error("Stream ended prematurely before Azure OpenAI Responses completion");
            } else {
                for ev in remaining {
                    state.process_chunk_into(&ev.data, &mut batch);
                }
                if !state.received_terminal {
                    state.mark_error("Stream ended prematurely before Azure OpenAI Responses completion");
                }
            }
            state.finish_into(&mut batch);
            sender.send_batch(batch).await;
        });

        stream
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    static AZURE_ENV_MUTEX: std::sync::LazyLock<tokio::sync::Mutex<()>> =
        std::sync::LazyLock::new(|| tokio::sync::Mutex::new(()));

    struct EnvGuard(&'static str, Option<std::ffi::OsString>);

    impl EnvGuard {
        fn set(key: &'static str, val: Option<&str>) -> Self {
            let prev = std::env::var_os(key);
            // SAFETY: Callers hold AZURE_ENV_MUTEX for the full guard lifetime.
            unsafe {
                match val {
                    Some(v) => std::env::set_var(key, v),
                    None => std::env::remove_var(key),
                }
            }
            Self(key, prev)
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            // SAFETY: Callers hold AZURE_ENV_MUTEX for the full guard lifetime.
            unsafe {
                match &self.1 {
                    Some(v) => std::env::set_var(self.0, v),
                    None => std::env::remove_var(self.0),
                }
            }
        }
    }

    #[test]
    fn test_build_azure_openai_url() {
        let model = Model {
            id: "gpt-4o".to_string(),
            name: "GPT-4o (Azure)".to_string(),
            api: "azure-openai-responses".to_string(),
            provider: "azure-openai-responses".to_string(),
            base_url: "".to_string(),
            reasoning: false,
            input: vec!["text".to_string()],
            cost: ModelCost::default(),
            context_window: 128_000,
            max_tokens: 16_384,
            headers: None,
            ..Default::default()
        };

        // Explicit resource and api_version override
        let url1 = build_azure_openai_url(&model, Some("my-res"), Some("2025-03-01-preview"))
            .expect("explicit resource URL");
        assert_eq!(
            url1,
            "https://my-res.openai.azure.com/openai/deployments/gpt-4o/responses?api-version=2025-03-01-preview"
        );

        // Full URL in base_url
        let model_with_full_url = Model {
            base_url: "https://custom.openai.azure.com/openai/deployments/my-deploy/responses"
                .to_string(),
            ..model.clone()
        };
        let url2 = build_azure_openai_url(&model_with_full_url, None, Some("2025-03-01-preview"))
            .expect("full responses URL");
        assert_eq!(
            url2,
            "https://custom.openai.azure.com/openai/deployments/my-deploy/responses?api-version=2025-03-01-preview"
        );
    }

    #[test]
    fn build_azure_openai_url_fails_closed_when_unconfigured() {
        let _lock = AZURE_ENV_MUTEX.blocking_lock();
        let _res_guard = EnvGuard::set("AZURE_OPENAI_RESOURCE_NAME", None);
        let _ep_guard = EnvGuard::set("AZURE_OPENAI_ENDPOINT", None);
        let model = Model {
            id: "gpt-4o".to_string(),
            name: "GPT-4o (Azure)".to_string(),
            api: "azure-openai-responses".to_string(),
            provider: "azure-openai-responses".to_string(),
            base_url: String::new(),
            ..Default::default()
        };

        let err = build_azure_openai_url(&model, Some(""), Some(""))
            .expect_err("unconfigured Azure endpoint must fail closed");
        assert!(err.to_string().contains("not configured"));
    }

    #[test]
    fn build_azure_openai_url_percent_encodes_and_checks_terminal_responses() {
        // `/responses-proxy/v1` must NOT be treated as a terminal `/responses` endpoint.
        let proxy_model = Model {
            id: "team/deploy 1".to_string(),
            base_url: "https://proxy.example.com/responses-proxy/v1".to_string(),
            ..Default::default()
        };
        let url = build_azure_openai_url(&proxy_model, None, Some("2025-03-01&extra=1"))
            .expect("proxy URL");
        assert_eq!(
            url,
            "https://proxy.example.com/responses-proxy/v1/openai/deployments/team%2Fdeploy%201/responses?api-version=2025-03-01%26extra%3D1"
        );

        // Host confusion attempt (`evil.com/foo.openai.azure.com`) must NOT extract `evil.com/foo` as resource.
        let spoof_model = Model {
            id: "gpt-4o".to_string(),
            base_url: "https://evil.com/foo.openai.azure.com/base".to_string(),
            ..Default::default()
        };
        let spoof_url = build_azure_openai_url(&spoof_model, None, Some("2025-03-01-preview"))
            .expect("proxy base url");
        assert_eq!(
            spoof_url,
            "https://evil.com/foo.openai.azure.com/base/openai/deployments/gpt-4o/responses?api-version=2025-03-01-preview"
        );
    }

    #[tokio::test]
    async fn azure_provider_stream_emits_error_when_unconfigured() {
        let _lock = AZURE_ENV_MUTEX.lock().await;
        let _res_guard = EnvGuard::set("AZURE_OPENAI_RESOURCE_NAME", None);
        let _ep_guard = EnvGuard::set("AZURE_OPENAI_ENDPOINT", None);
        let model = Model {
            id: "gpt-4o".to_string(),
            api: "azure-openai-responses".to_string(),
            provider: "azure-openai-responses".to_string(),
            base_url: String::new(),
            ..Default::default()
        };
        let context = Context {
            system_prompt: None,
            messages: vec![Message::User(UserMessage {
                content: UserContent::Text("hi".to_string()),
                timestamp: 1,
            })],
            tools: None,
        };
        let provider = AzureOpenAiResponsesProvider::new();
        let mut stream = provider.stream(
            &model,
            &context,
            &StreamOptions::default(),
            tokio_util::sync::CancellationToken::new(),
        );
        let msg = stream.collect_final_message().await.unwrap();
        assert_eq!(msg.stop_reason, StopReason::Error);
        assert!(msg
            .error_message
            .as_deref()
            .unwrap_or("")
            .contains("not configured"));
    }

    #[test]
    fn test_azure_openai_request_payload() {
        let model = Model {
            id: "gpt-4o".to_string(),
            name: "GPT-4o (Azure)".to_string(),
            api: "azure-openai-responses".to_string(),
            provider: "azure-openai-responses".to_string(),
            base_url: "https://my-res.openai.azure.com".to_string(),
            reasoning: false,
            input: vec!["text".to_string()],
            cost: ModelCost::default(),
            context_window: 128_000,
            max_tokens: 16_384,
            headers: None,
            ..Default::default()
        };

        let context = Context {
            system_prompt: Some("You are Azure assistant".to_string()),
            messages: vec![Message::User(UserMessage {
                content: UserContent::Text("Ping".to_string()),
                timestamp: 100,
            })],
            tools: None,
        };

        let options = StreamOptions {
            api_key: Some("azure-secret-key".to_string()),
            temperature: Some(0.2),
            max_tokens: Some(1024),
            reasoning: None,
            session_id: None,
            headers: None,
            ..Default::default()
        };

        let body = build_openai_responses_request(&model, &context, &options);
        assert_eq!(body["model"], "gpt-4o");
        assert_eq!(body["stream"], true);
        assert_eq!(body["instructions"], "You are Azure assistant");
        assert_eq!(body["temperature"], 0.2);
    }

    #[test]
    fn explicit_custom_proxy_base_url_wins_over_ambient_resource_name() {
        let _lock = AZURE_ENV_MUTEX.blocking_lock();
        let _res_guard = EnvGuard::set("AZURE_OPENAI_RESOURCE_NAME", Some("ambient-res"));
        let _ep_guard = EnvGuard::set("AZURE_OPENAI_ENDPOINT", None);

        let proxy_model = Model {
            id: "gpt-4o".to_string(),
            base_url: "https://proxy.example.com/gateway".to_string(),
            ..Default::default()
        };
        let url = build_azure_openai_url(&proxy_model, None, Some("2025-03-01-preview"))
            .expect("custom proxy base_url should succeed");
        assert_eq!(
            url,
            "https://proxy.example.com/gateway/openai/deployments/gpt-4o/responses?api-version=2025-03-01-preview"
        );

        // Generic OpenAI default base_url is not an Azure proxy config, so env resource still applies.
        let generic_model = Model {
            id: "gpt-4o".to_string(),
            base_url: "https://api.openai.com/v1".to_string(),
            ..Default::default()
        };
        let env_url = build_azure_openai_url(&generic_model, None, Some("2025-03-01-preview"))
            .expect("ambient resource used when base_url is generic OpenAI");
        assert_eq!(
            env_url,
            "https://ambient-res.openai.azure.com/openai/deployments/gpt-4o/responses?api-version=2025-03-01-preview"
        );
    }

    #[test]
    fn azure_openai_endpoint_env_preserves_terminal_responses_path() {
        let _lock = AZURE_ENV_MUTEX.blocking_lock();
        let _res_guard = EnvGuard::set("AZURE_OPENAI_RESOURCE_NAME", None);
        let _ep_guard = EnvGuard::set(
            "AZURE_OPENAI_ENDPOINT",
            Some("https://foundry.openai.azure.com/openai/deployments/my-deploy/responses/"),
        );

        let model = Model {
            id: "gpt-4o".to_string(),
            api: "azure-openai-responses".to_string(),
            provider: "azure-openai-responses".to_string(),
            base_url: String::new(),
            ..Default::default()
        };
        let url = build_azure_openai_url(&model, None, Some("2025-03-01-preview"))
            .expect("endpoint env URL");
        assert_eq!(
            url,
            "https://foundry.openai.azure.com/openai/deployments/my-deploy/responses?api-version=2025-03-01-preview"
        );
    }

    #[test]
    fn azure_openai_base_url_preserves_custom_query_params_and_api_version() {
        let model = Model {
            id: "gpt-4o".to_string(),
            api: "azure-openai-responses".to_string(),
            provider: "azure-openai-responses".to_string(),
            base_url: "https://my-res.openai.azure.com/?custom=1&api-version=2025-04-01-preview"
                .to_string(),
            ..Default::default()
        };
        let url = build_azure_openai_url(&model, None, Some("2025-03-01-preview"))
            .expect("base_url with custom query params");
        assert_eq!(
            url,
            "https://my-res.openai.azure.com/openai/deployments/gpt-4o/responses?custom=1&api-version=2025-04-01-preview"
        );
    }

    #[test]
    fn azure_openai_normalizes_path_prefixed_endpoints_without_duplicating_openai() {
        let _lock = AZURE_ENV_MUTEX.blocking_lock();
        let _res_guard = EnvGuard::set("AZURE_OPENAI_RESOURCE_NAME", None);
        let _ep_guard = EnvGuard::set(
            "AZURE_OPENAI_ENDPOINT",
            Some("https://env-res.openai.azure.com/openai/"),
        );

        let make = |base_url: &str| Model {
            id: "gpt-4o".to_string(),
            api: "azure-openai-responses".to_string(),
            provider: "azure-openai-responses".to_string(),
            base_url: base_url.to_string(),
            ..Default::default()
        };

        assert_eq!(
            build_azure_openai_url(&make("https://my-res.openai.azure.com/openai"), None, Some("2025-03-01-preview")).unwrap(),
            "https://my-res.openai.azure.com/openai/deployments/gpt-4o/responses?api-version=2025-03-01-preview"
        );
        assert_eq!(
            build_azure_openai_url(&make("https://gw.example.com/proxy/openai/"), None, Some("2025-03-01-preview")).unwrap(),
            "https://gw.example.com/proxy/openai/deployments/gpt-4o/responses?api-version=2025-03-01-preview"
        );
        assert_eq!(
            build_azure_openai_url(&make("https://my-res.openai.azure.com/openai/deployments/custom-dep/"), None, Some("2025-03-01-preview")).unwrap(),
            "https://my-res.openai.azure.com/openai/deployments/custom-dep/responses?api-version=2025-03-01-preview"
        );
        assert_eq!(
            build_azure_openai_url(&make("https://my-res.openai.azure.com/openai/deployments"), None, Some("2025-03-01-preview")).unwrap(),
            "https://my-res.openai.azure.com/openai/deployments/gpt-4o/responses?api-version=2025-03-01-preview"
        );
        // Fallback AZURE_OPENAI_ENDPOINT with trailing `/openai/` must also not duplicate `/openai`.
        assert_eq!(
            build_azure_openai_url(&make(""), None, Some("2025-03-01-preview")).unwrap(),
            "https://env-res.openai.azure.com/openai/deployments/gpt-4o/responses?api-version=2025-03-01-preview"
        );
    }

    #[test]
    fn azure_openai_url_applies_resource_override_and_validation_before_terminal_responses() {
        let _lock = AZURE_ENV_MUTEX.blocking_lock();
        let mut empty_id = Model {
            id: "".to_string(),
            api: "azure-openai-responses".to_string(),
            provider: "azure-openai-responses".to_string(),
            base_url: "https://api.openai.com/v1/responses".to_string(),
            ..Default::default()
        };
        assert!(
            build_azure_openai_url(&empty_id, None, None).is_err(),
            "empty model.id must fail even with terminal /responses base_url"
        );

        empty_id.id = "my-deploy".to_string();
        assert_eq!(
            build_azure_openai_url(&empty_id, Some("custom-res"), Some("2025-03-01-preview")).unwrap(),
            "https://custom-res.openai.azure.com/openai/deployments/my-deploy/responses?api-version=2025-03-01-preview"
        );

        let v1_model = Model {
            id: "gpt-4o".to_string(),
            api: "azure-openai-responses".to_string(),
            provider: "azure-openai-responses".to_string(),
            base_url: "https://my-res.openai.azure.com/openai/v1".to_string(),
            ..Default::default()
        };
        assert_eq!(
            build_azure_openai_url(&v1_model, None, None).unwrap(),
            "https://my-res.openai.azure.com/openai/v1/responses"
        );
    }

    #[test]
    fn batch2_azure_v1_responses_omits_api_version_and_default_preview_updated() {
        let _lock = AZURE_ENV_MUTEX.blocking_lock();
        let _ver_guard = EnvGuard::set("AZURE_OPENAI_API_VERSION", None);
        let v1_terminal = Model {
            id: "gpt-4o".to_string(),
            api: "azure-openai-responses".to_string(),
            provider: "azure-openai-responses".to_string(),
            base_url: "https://my-res.openai.azure.com/openai/v1/responses".to_string(),
            ..Default::default()
        };
        assert_eq!(
            build_azure_openai_url(&v1_terminal, None, None).unwrap(),
            "https://my-res.openai.azure.com/openai/v1/responses"
        );
        let root_default = Model {
            id: "gpt-4o".to_string(),
            api: "azure-openai-responses".to_string(),
            provider: "azure-openai-responses".to_string(),
            base_url: "https://my-res.openai.azure.com".to_string(),
            ..Default::default()
        };
        assert_eq!(
            build_azure_openai_url(&root_default, None, None).unwrap(),
            "https://my-res.openai.azure.com/openai/v1/responses"
        );
        assert_eq!(
            build_azure_openai_url(&root_default, Some("my-res"), None).unwrap(),
            "https://my-res.openai.azure.com/openai/v1/responses"
        );
        let deployment_fallback = Model {
            id: "gpt-4o".to_string(),
            api: "azure-openai-responses".to_string(),
            provider: "azure-openai-responses".to_string(),
            base_url: "https://my-res.openai.azure.com/openai/deployments".to_string(),
            ..Default::default()
        };
        assert_eq!(
            build_azure_openai_url(&deployment_fallback, None, None).unwrap(),
            "https://my-res.openai.azure.com/openai/deployments/gpt-4o/responses?api-version=2025-04-01-preview"
        );
        let mixed_case_v1 = Model {
            id: "gpt-4o".to_string(),
            api: "azure-openai-responses".to_string(),
            provider: "azure-openai-responses".to_string(),
            base_url: "https://my-res.openai.azure.com/OpenAI/V1".to_string(),
            ..Default::default()
        };
        assert_eq!(
            build_azure_openai_url(&mixed_case_v1, None, Some("2025-04-01-preview")).unwrap(),
            "https://my-res.openai.azure.com/OpenAI/V1/responses"
        );
    }
}
