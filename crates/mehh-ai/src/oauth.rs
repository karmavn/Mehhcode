//! OAuth PKCE flow, loopback callback listener, credential storage, and advisory file locking.

use std::collections::HashMap;
use std::time::Duration;
use base64::prelude::*;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::types::now_ms;

/// Stored credential format corresponding to `~/.mehh/agent/auth.json`.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum StoredCredential {
    #[serde(rename = "api_key")]
    ApiKey {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        key: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        env: Option<HashMap<String, String>>,
    },
    #[serde(rename = "oauth", alias = "o_auth")]
    OAuth {
        access: String,
        refresh: String,
        expires: i64,
        #[serde(default, skip_serializing_if = "Option::is_none", rename = "clientId", alias = "client_id")]
        client_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        scopes: Option<Vec<String>>,
        #[serde(default, skip_serializing_if = "Option::is_none", rename = "availableModelIds", alias = "available_model_ids")]
        available_model_ids: Option<Vec<String>>,
    },
}

impl std::fmt::Debug for StoredCredential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            StoredCredential::ApiKey { key, env } => f
                .debug_struct("ApiKey")
                .field("key", &key.as_ref().map(|_| "[REDACTED]"))
                .field("env", &env.as_ref().map(|e| format!("[{} vars]", e.len())))
                .finish(),
            StoredCredential::OAuth {
                expires,
                client_id,
                scopes,
                available_model_ids,
                ..
            } => f
                .debug_struct("OAuth")
                .field("access", &"[REDACTED]")
                .field("refresh", &"[REDACTED]")
                .field("expires", expires)
                .field("client_id", client_id)
                .field("scopes", scopes)
                .field("available_model_ids", available_model_ids)
                .finish(),
        }
    }
}

impl StoredCredential {
    /// Returns "api_key" or "oauth" based on credential variant.
    pub fn credential_type(&self) -> &'static str {
        match self {
            StoredCredential::ApiKey { .. } => "api_key",
            StoredCredential::OAuth { .. } => "oauth",
        }
    }
}

/// Non-secret credential metadata for account/status enumeration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CredentialInfo {
    pub provider_id: String,
    #[serde(rename = "type")]
    pub credential_type: String,
}

impl CredentialInfo {
    pub fn new(provider_id: impl Into<String>, credential_type: impl Into<String>) -> Self {
        Self {
            provider_id: provider_id.into(),
            credential_type: credential_type.into(),
        }
    }
}

/// A PKCE code verifier and code challenge pair.
#[derive(Clone, PartialEq)]
pub struct PkcePair {
    pub verifier: String,
    pub challenge: String,
}

impl std::fmt::Debug for PkcePair {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PkcePair")
            .field("verifier", &"[REDACTED]")
            .field("challenge", &self.challenge)
            .finish()
    }
}

/// Generates a PKCE code verifier and S256 code challenge pair.
pub fn generate_pkce() -> PkcePair {
    let u1 = uuid::Uuid::new_v4();
    let u2 = uuid::Uuid::new_v4();
    let mut bytes = [0u8; 32];
    bytes[..16].copy_from_slice(u1.as_bytes());
    bytes[16..].copy_from_slice(u2.as_bytes());

    let verifier = BASE64_URL_SAFE_NO_PAD.encode(bytes);
    let hash = crate::sha256_bytes(verifier.as_bytes());
    let challenge = BASE64_URL_SAFE_NO_PAD.encode(hash);

    PkcePair { verifier, challenge }
}

// Private import only: crate root already re-exports these via
// `pub use http_safety::*`.
use crate::http_safety::{percent_decode, percent_encode};

const ANTHROPIC_OAUTH_CLIENT_ID: &str = "9d1c250a-e61b-44d9-88ed-5944d1962f5e";
const ANTHROPIC_TOKEN_URL_DEFAULT: &str = "https://platform.claude.com/v1/oauth/token";
const OPENAI_OAUTH_CLIENT_ID: &str = "dynamic_agent_client";
const OPENAI_TOKEN_URL_DEFAULT: &str = "https://auth.openai.com/api/accounts/oauth/token";

/// Supported OAuth provider targets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OAuthProviderKind {
    Anthropic,
    OpenAiChatGpt,
}

/// Builds the browser authorization URL for PKCE-based OAuth providers.
pub fn build_authorize_url(
    kind: OAuthProviderKind,
    challenge: &str,
    state: &str,
    redirect_uri: &str,
) -> anyhow::Result<String> {
    match kind {
        OAuthProviderKind::Anthropic => {
            let scopes = "org:create_api_key user:profile user:inference user:sessions:claude_code user:mcp_servers user:file_upload";
            Ok(format!(
                "https://claude.ai/oauth/authorize?response_type=code&client_id={}&redirect_uri={}&scope={}&code_challenge={}&code_challenge_method=S256&state={}",
                ANTHROPIC_OAUTH_CLIENT_ID,
                percent_encode(redirect_uri),
                percent_encode(scopes),
                percent_encode(challenge),
                percent_encode(state),
            ))
        }
        OAuthProviderKind::OpenAiChatGpt => {
            let scopes = "openid profile email offline_access resource.invoke chatgpt.tokens.use.direct";
            let audience = "https://api.openai.com/v1";
            Ok(format!(
                "https://auth.openai.com/api/accounts/authorize?response_type=code&client_id={}&redirect_uri={}&scope={}&code_challenge={}&code_challenge_method=S256&state={}&audience={}",
                OPENAI_OAUTH_CLIENT_ID,
                percent_encode(redirect_uri),
                percent_encode(scopes),
                percent_encode(challenge),
                percent_encode(state),
                percent_encode(audience),
            ))
        }
    }
}

const OAUTH_HTTP_TIMEOUT: Duration = Duration::from_secs(30);
/// A preconnect socket may stay open without sending any bytes. Never let one
/// block the real callback behind it.
const CALLBACK_READ_TIMEOUT: Duration = Duration::from_secs(2);

/// Maximum bytes read for an OAuth token JSON response body.
const MAX_OAUTH_RESPONSE_BYTES: usize = 256 * 1024;

/// Converts a provider relative TTL (seconds) into an absolute expiry (ms),
/// saturating instead of overflowing on hostile provider values.
fn expiry_from_ttl_secs(ttl_secs: i64) -> i64 {
    now_ms().saturating_add(ttl_secs.saturating_mul(1000))
}

/// Removes credentials from a provider error body and caps its length.
pub(crate) fn redact_error_body(body: &str, secrets: &[&str]) -> String {
    crate::retry::redact_error_body_compact(body, secrets)
}

/// DANGER: `MEHH_OAUTH_ALLOW_INSECURE_REFRESH=1` (or `true`) permits plain http
/// and loopback/private token URLs. This exists solely for local mock servers
/// in test/debug builds; release binaries always return `false`.
fn insecure_refresh_allowed() -> bool {
    #[cfg(any(test, debug_assertions))]
    {
        std::env::var("MEHH_OAUTH_ALLOW_INSECURE_REFRESH")
            .is_ok_and(|value| value == "1" || value.eq_ignore_ascii_case("true"))
    }
    #[cfg(not(any(test, debug_assertions)))]
    {
        false
    }
}

/// A token URL plus the exact addresses validated for it. The addresses are
/// pinned into the refresh client so `reqwest` cannot resolve the hostname a
/// second time to a different, possibly private, address (DNS rebinding/TOCTOU).
struct ValidatedTokenUrl {
    url: reqwest::Url,
    /// `Some((host, addrs))` for hostname URLs; IP literals connect directly.
    pinned: Option<(String, Vec<std::net::SocketAddr>)>,
    policy: crate::http_safety::DnsPolicy,
}

/// Validates a (possibly env-overridden) token URL before a refresh token is sent to it.
async fn validate_token_url(url: &str) -> anyhow::Result<ValidatedTokenUrl> {
    let mut parsed =
        reqwest::Url::parse(url).map_err(|e| anyhow::anyhow!("Invalid OAuth token URL: {e}"))?;
    let allow_insecure = insecure_refresh_allowed();
    if parsed.scheme() != "https" && !(allow_insecure && parsed.scheme() == "http") {
        anyhow::bail!("OAuth token URL must use https");
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        anyhow::bail!("OAuth token URL must not contain userinfo");
    }
    let policy = if allow_insecure {
        crate::http_safety::DnsPolicy::AllowPrivate
    } else {
        crate::http_safety::DnsPolicy::PublicOnly
    };
    crate::http_safety::check_url_host_policy(policy, &parsed)
        .map_err(|e| anyhow::anyhow!("OAuth token URL rejected: {e}"))?;

    let clean_host = crate::http_safety::normalized_url_host(&parsed)
        .ok_or_else(|| anyhow::anyhow!("OAuth token URL has no host"))?;
    let port = parsed.port_or_known_default().unwrap_or(443);
    let pinned = if clean_host.parse::<std::net::IpAddr>().is_ok() {
        // IP literal was already checked by `check_url_host_policy`.
        None
    } else {
        // Normalize trailing-dot FQDNs (e.g. `example.com.`) on the request URL
        // so `reqwest`'s `resolve_to_addrs` lookup key matches the request host.
        if parsed.host_str() != Some(clean_host.as_str()) {
            parsed
                .set_host(Some(&clean_host))
                .map_err(|_| anyhow::anyhow!("Invalid OAuth token URL host '{clean_host}'"))?;
        }
        let resolved: Vec<_> = tokio::time::timeout(
            OAUTH_HTTP_TIMEOUT,
            tokio::net::lookup_host((clean_host.as_str(), port)),
        )
        .await
        .map_err(|_| {
            anyhow::anyhow!("Timed out resolving OAuth token URL host '{clean_host}'")
        })?
        .map_err(|e| {
            anyhow::anyhow!("Failed to resolve OAuth token URL host '{clean_host}': {e}")
        })?
        .collect();
        if resolved.is_empty() {
            anyhow::bail!("OAuth token URL host '{clean_host}' did not resolve");
        }
        for addr in &resolved {
            if !crate::http_safety::ip_allowed_for_policy(policy, &clean_host, addr.ip()) {
                anyhow::bail!(
                    "OAuth token URL resolves to a disallowed address ({clean_host})"
                );
            }
        }
        Some((clean_host, resolved))
    };
    Ok(ValidatedTokenUrl {
        url: parsed,
        pinned,
        policy,
    })
}

/// Builds the client used for token refreshes. Redirects stay disabled, a safe
/// DNS resolver enforces `policy` at connect time, and a hostname URL is pinned
/// to the addresses that were validated: `resolve_to_addrs` keeps the Host header
/// and TLS SNI bound to the original hostname.
fn build_refresh_client(
    pinned: Option<(&str, &[std::net::SocketAddr])>,
    policy: crate::http_safety::DnsPolicy,
) -> anyhow::Result<reqwest::Client> {
    let mut builder = crate::http_safety::hardened_http_client_builder(policy)
        .connect_timeout(OAUTH_HTTP_TIMEOUT)
        .timeout(OAUTH_HTTP_TIMEOUT);
    if let Some((host, addrs)) = pinned {
        builder = builder.resolve_to_addrs(host, addrs);
    }
    builder
        .build()
        .map_err(|e| anyhow::anyhow!("Failed to build OAuth refresh client: {e}"))
}

async fn send_oauth_request(
    req: reqwest::RequestBuilder,
    secrets: &[&str],
    deadline: tokio::time::Instant,
) -> anyhow::Result<reqwest::Response> {
    let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
    if remaining.is_zero() {
        anyhow::bail!("OAuth HTTP request timed out after 30s");
    }
    let resp = tokio::time::timeout(remaining, req.send())
        .await
        .map_err(|_| anyhow::anyhow!("OAuth HTTP request timed out after 30s"))?
        .map_err(|e| {
            anyhow::anyhow!(
                "OAuth HTTP request failed: {}",
                redact_error_body(&e.without_url().to_string(), secrets)
            )
        })?;
    if resp.status().is_success() {
        return Ok(resp);
    }
    let status = resp.status();
    let read_budget = deadline
        .saturating_duration_since(tokio::time::Instant::now())
        .min(Duration::from_secs(10));
    let raw = crate::retry::read_body_bytes_bounded(
        resp,
        crate::retry::MAX_ERROR_BODY_BYTES,
        read_budget,
        crate::retry::BodyOverflowMode::Truncate,
        secrets,
    )
    .await
    .unwrap_or_default();
    let body = String::from_utf8_lossy(&raw);
    anyhow::bail!("OAuth HTTP {status}: {}", redact_error_body(&body, secrets))
}

async fn read_bounded_oauth_json<T: serde::de::DeserializeOwned>(
    resp: reqwest::Response,
    secrets: &[&str],
    deadline: tokio::time::Instant,
) -> anyhow::Result<T> {
    let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
    if remaining.is_zero() {
        anyhow::bail!("Timed out reading OAuth JSON response body");
    }
    let buf = crate::retry::read_body_bytes_bounded(
        resp,
        MAX_OAUTH_RESPONSE_BYTES,
        remaining,
        crate::retry::BodyOverflowMode::Error,
        secrets,
    )
    .await
    .map_err(|e| anyhow::anyhow!("OAuth response error: {e}"))?;
    serde_json::from_slice(&buf).map_err(|e| {
        let snippet = redact_error_body(&String::from_utf8_lossy(&buf), secrets);
        anyhow::anyhow!("Failed to parse OAuth JSON response: {e} ({snippet})")
    })
}

fn parse_oauth_scopes(json: &serde_json::Value) -> Option<Vec<String>> {
    json.get("scope")
        .and_then(|v| v.as_str())
        .map(|raw| {
            raw.split_whitespace()
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect::<Vec<_>>()
        })
        .filter(|v| !v.is_empty())
}

fn env_token_url(var_name: &str, default_url: &str) -> String {
    std::env::var(var_name)
        .ok()
        .and_then(|v| crate::http_safety::non_empty_trimmed(Some(&v)))
        .unwrap_or_else(|| default_url.to_string())
}

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

fn require_non_empty_json_str(
    json: &serde_json::Value,
    key: &str,
    context: &str,
) -> anyhow::Result<String> {
    json.get(key)
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .ok_or_else(|| anyhow::anyhow!("Missing or empty {key} in {context}"))
}

fn parse_expires_in_secs(val: &serde_json::Value) -> i64 {
    if let Some(secs) = val.as_i64() {
        return if secs > 0 { secs } else { 3600 };
    }
    if let Some(secs) = val.as_f64() {
        if secs.is_finite() && secs >= 1.0 && secs <= (i64::MAX as f64) {
            return secs.floor() as i64;
        }
        return 3600;
    }
    if let Some(raw) = val.as_str() {
        let trimmed = raw.trim();
        if let Ok(secs) = trimmed.parse::<i64>() {
            return if secs > 0 { secs } else { 3600 };
        }
        if let Ok(secs) = trimmed.parse::<f64>() {
            if secs.is_finite() && secs >= 1.0 && secs <= (i64::MAX as f64) {
                return secs.floor() as i64;
            }
        }
    }
    3600
}

fn sanitize_callback_error_text(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    redact_error_body(cleaned.trim(), &[])
}

/// Exchanges an authorization code, PKCE verifier, and optional CSRF `state` for OAuth tokens.
///
/// # Security
/// Validates the resolved token URL with [`validate_token_url`] and constructs an internal
/// DNS-pinned client with redirects disabled (matching [`refresh_oauth_credential`]).
pub async fn exchange_code_for_tokens_with_state(
    kind: OAuthProviderKind,
    code: &str,
    verifier: &str,
    redirect_uri: &str,
    state: Option<&str>,
) -> anyhow::Result<StoredCredential> {
    let code = code.trim();
    let (token_url, default_client_id, is_json) = match kind {
        OAuthProviderKind::Anthropic => (
            env_token_url("ANTHROPIC_TOKEN_URL", ANTHROPIC_TOKEN_URL_DEFAULT),
            ANTHROPIC_OAUTH_CLIENT_ID,
            true,
        ),
        OAuthProviderKind::OpenAiChatGpt => (
            env_token_url("OPENAI_TOKEN_URL", OPENAI_TOKEN_URL_DEFAULT),
            OPENAI_OAUTH_CLIENT_ID,
            false,
        ),
    };
    let ValidatedTokenUrl { url, pinned, policy } = validate_token_url(&token_url).await?;
    let client = build_refresh_client(
        pinned
            .as_ref()
            .map(|(host, addrs)| (host.as_str(), addrs.as_slice())),
        policy,
    )?;
    let deadline = tokio::time::Instant::now() + OAUTH_HTTP_TIMEOUT;
    let trimmed_state = crate::http_safety::non_empty_trimmed(state);
    let mut oauth_secrets: Vec<&str> = vec![verifier, code];
    if let Some(ref st) = trimmed_state {
        oauth_secrets.push(st.as_str());
    }
    let req = if is_json {
        let mut payload = serde_json::json!({
            "grant_type": "authorization_code",
            "client_id": default_client_id,
            "code": code,
            "code_verifier": verifier,
            "redirect_uri": redirect_uri,
        });
        if let Some(ref st) = trimmed_state {
            if let Some(map) = payload.as_object_mut() {
                map.insert("state".to_string(), serde_json::json!(st));
            }
        }
        client.post(url).json(&payload)
    } else {
        let mut params = HashMap::new();
        params.insert("grant_type", "authorization_code");
        params.insert("client_id", default_client_id);
        params.insert("code", code);
        params.insert("code_verifier", verifier);
        params.insert("redirect_uri", redirect_uri);
        client.post(url).form(&params)
    };
    let res = send_oauth_request(req, &oauth_secrets, deadline).await?;

    let json: serde_json::Value = read_bounded_oauth_json(res, &oauth_secrets, deadline).await?;
    let access = require_non_empty_json_str(&json, "access_token", "token response")?;
    let refresh = require_non_empty_json_str(&json, "refresh_token", "token response")?;
    let expires_in = parse_expires_in_secs(&json["expires_in"]);
    let scopes = parse_oauth_scopes(&json);
    let client_id = if kind == OAuthProviderKind::OpenAiChatGpt {
        crate::http_safety::non_empty_trimmed(json["client_id"].as_str())
            .or_else(|| Some(default_client_id.to_string()))
    } else {
        Some(default_client_id.to_string())
    };

    Ok(StoredCredential::OAuth {
        access,
        refresh,
        expires: expiry_from_ttl_secs(expires_in),
        client_id,
        scopes,
        available_model_ids: None,
    })
}

/// Refreshes an expired OAuth credential using its refresh token.
pub async fn refresh_oauth_credential(
    kind: OAuthProviderKind,
    cred: &StoredCredential,
) -> anyhow::Result<StoredCredential> {
    let (refresh_token, client_id_opt, scopes, models) = match cred {
        StoredCredential::OAuth {
            refresh,
            client_id,
            scopes,
            available_model_ids,
            ..
        } => (refresh.clone(), client_id.clone(), scopes.clone(), available_model_ids.clone()),
        _ => anyhow::bail!("Provided credential is not OAuth"),
    };

    let (token_url, default_client_id, is_json) = match kind {
        OAuthProviderKind::Anthropic => (
            env_token_url("ANTHROPIC_TOKEN_URL", ANTHROPIC_TOKEN_URL_DEFAULT),
            ANTHROPIC_OAUTH_CLIENT_ID,
            true,
        ),
        OAuthProviderKind::OpenAiChatGpt => (
            env_token_url("OPENAI_TOKEN_URL", OPENAI_TOKEN_URL_DEFAULT),
            OPENAI_OAUTH_CLIENT_ID,
            false,
        ),
    };
    let ValidatedTokenUrl { url, pinned, policy } = validate_token_url(&token_url).await?;
    let client = build_refresh_client(
        pinned
            .as_ref()
            .map(|(host, addrs)| (host.as_str(), addrs.as_slice())),
        policy,
    )?;
    let client_id = crate::http_safety::non_empty_trimmed(client_id_opt.as_deref())
        .unwrap_or_else(|| default_client_id.to_string());
    let deadline = tokio::time::Instant::now() + OAUTH_HTTP_TIMEOUT;
    let req = if is_json {
        let payload = serde_json::json!({
            "grant_type": "refresh_token",
            "client_id": client_id.as_str(),
            "refresh_token": &refresh_token,
        });
        client.post(url).json(&payload)
    } else {
        let mut params = HashMap::new();
        params.insert("grant_type", "refresh_token");
        params.insert("client_id", client_id.as_str());
        params.insert("refresh_token", &refresh_token);
        client.post(url).form(&params)
    };

    let res = send_oauth_request(req, &[refresh_token.as_str()], deadline).await?;
    let json: serde_json::Value =
        read_bounded_oauth_json(res, &[refresh_token.as_str()], deadline).await?;
    let access = require_non_empty_json_str(&json, "access_token", "refresh response")?;
    let new_refresh = crate::http_safety::non_empty_trimmed(json["refresh_token"].as_str())
        .unwrap_or(refresh_token);
    let expires_in = parse_expires_in_secs(&json["expires_in"]);
    let resolved_scopes = parse_oauth_scopes(&json).or(scopes);

    Ok(StoredCredential::OAuth {
        access,
        refresh: new_refresh,
        expires: expiry_from_ttl_secs(expires_in),
        client_id: Some(client_id),
        scopes: resolved_scopes,
        available_model_ids: models,
    })
}

/// Listens on the provided loopback listener for an OAuth redirect callback with code and state.
///
async fn send_loopback_response(
    socket: &mut tokio::net::TcpStream,
    status_line: &str,
    html_body: Option<&str>,
) {
    let response = if let Some(html) = html_body {
        format!(
            "HTTP/1.1 {status_line}\r\nContent-Type: text/html; charset=utf-8\r\nCache-Control: no-store\r\nReferrer-Policy: no-referrer\r\nX-Content-Type-Options: nosniff\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{html}",
            html.len()
        )
    } else {
        format!(
            "HTTP/1.1 {status_line}\r\nCache-Control: no-store\r\nReferrer-Policy: no-referrer\r\nX-Content-Type-Options: nosniff\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        )
    };
    let _ = socket.write_all(response.as_bytes()).await;
    let _ = socket.flush().await;
    let _ = socket.shutdown().await;
}

/// The caller owns the listener so it can be bound (and its port known) before
/// the browser is launched; ownership is transferred here for the wait.
pub async fn wait_for_loopback_callback(
    listener: tokio::net::TcpListener,
    expected_state: &str,
    timeout: Duration,
) -> anyhow::Result<String> {
    if expected_state.trim().is_empty() {
        anyhow::bail!("OAuth expected_state must not be empty");
    }
    let port = listener.local_addr().ok().map(|a| a.port());
    tokio::time::timeout(timeout, async {
        // Browsers open preconnect sockets and request /favicon.ico. Process sockets
        // concurrently (bounded) and ignore transient accept/preconnect errors so a
        // stalled preconnect cannot block the real OAuth callback.
        const MAX_INFLIGHT_CALLBACK_SOCKETS: usize = 16;
        let expected_state = expected_state.to_string();
        let mut in_flight: tokio::task::JoinSet<Option<anyhow::Result<String>>> =
            tokio::task::JoinSet::new();

        loop {
            while in_flight.len() >= MAX_INFLIGHT_CALLBACK_SOCKETS {
                match in_flight.join_next().await {
                    Some(Ok(Some(res))) => return res,
                    Some(_) => {}
                    None => break,
                }
            }

            tokio::select! {
                done = in_flight.join_next(), if !in_flight.is_empty() => {
                    if let Some(Ok(Some(res))) = done {
                        return res;
                    }
                }
                accept_res = listener.accept() => {
                    let (mut socket, _) = match accept_res {
                        Ok(pair) => pair,
                        Err(_) => {
                            tokio::time::sleep(Duration::from_millis(10)).await;
                            continue;
                        }
                    };
                    let expected_state = expected_state.clone();
                    in_flight.spawn(async move {
                        const MAX_CALLBACK_REQUEST_BYTES: usize = 16 * 1024;
                        let deadline = tokio::time::Instant::now() + CALLBACK_READ_TIMEOUT;
                        let mut request_buf: Vec<u8> = Vec::new();
                        let mut chunk = [0u8; 4096];
                        let mut complete_request: Option<String> = None;
                        loop {
                            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                            if remaining.is_zero() {
                                break;
                            }
                            let n = match tokio::time::timeout(remaining, socket.read(&mut chunk)).await {
                                Ok(Ok(n)) => n,
                                Ok(Err(_)) | Err(_) => break,
                            };
                            if n == 0 {
                                break;
                            }
                            if request_buf.len().saturating_add(n) > MAX_CALLBACK_REQUEST_BYTES {
                                send_loopback_response(&mut socket, "400 Bad Request", None).await;
                                break;
                            }
                            request_buf.extend_from_slice(&chunk[..n]);
                            if let Some(end) = request_buf.windows(4).position(|w| w == b"\r\n\r\n") {
                                complete_request =
                                    Some(String::from_utf8_lossy(&request_buf[..end]).into_owned());
                                break;
                            }
                        }
                        let request_str = complete_request?;
                        let mut req_parts = request_str
                            .lines()
                            .next()
                            .unwrap_or("")
                            .split_whitespace();
                        let method = req_parts.next().unwrap_or("");
                        let path = req_parts.next().unwrap_or("");
                        if method != "GET" {
                            send_loopback_response(&mut socket, "405 Method Not Allowed", None).await;
                            return None;
                        }
                        let (path_only, query) = path.split_once('?').unwrap_or((path, ""));
                        // Providers differ: ChatGPT redirect URIs use
                        // /auth/callback, others /callback. Accept any
                        // callback-terminated path (state check below still
                        // authenticates the request).
                        if path_only != "/" && !path_only.ends_with("/callback") {
                            send_loopback_response(&mut socket, "404 Not Found", None).await;
                            return None;
                        }

                        let mut code_opt = None;
                        let mut state_opt = None;
                        let mut duplicate_state = false;
                        let mut error_opt = None;
                        let mut error_desc = None;
                        for pair in query.split('&') {
                            if let Some((k, v)) = pair.split_once('=') {
                                let decoded = percent_decode(v);
                                match k {
                                    "code" => code_opt = Some(decoded),
                                    "state" => {
                                        if state_opt.is_some() {
                                            duplicate_state = true;
                                        } else {
                                            state_opt = Some(decoded);
                                        }
                                    }
                                    "error" => {
                                        if !decoded.trim().is_empty() {
                                            error_opt = Some(decoded);
                                        }
                                    }
                                    "error_description" => error_desc = Some(decoded),
                                    _ => {}
                                }
                            }
                        }

                        if code_opt.is_none() && state_opt.is_none() && error_opt.is_none() {
                            send_loopback_response(&mut socket, "404 Not Found", None).await;
                            return None;
                        }

                        if duplicate_state || state_opt.as_deref() != Some(expected_state.as_str()) {
                            send_loopback_response(&mut socket, "400 Bad Request", None).await;
                            return None;
                        }

                        if let Some(error) = error_opt {
                            let safe_error = sanitize_callback_error_text(&error);
                            let safe_desc = error_desc
                                .as_deref()
                                .map(sanitize_callback_error_text)
                                .filter(|s| !s.is_empty());
                            let html = format!(
                                "<!DOCTYPE html><html><body><h1>Authentication Failed</h1><p>{}</p></body></html>",
                                html_escape(&safe_error)
                            );
                            send_loopback_response(&mut socket, "200 OK", Some(&html)).await;
                            return Some(Err(match safe_desc {
                                Some(desc) => anyhow::anyhow!("OAuth provider error: {safe_error} - {desc}"),
                                None => anyhow::anyhow!("OAuth provider error: {safe_error}"),
                            }));
                        }

                        let Some(code) = crate::http_safety::non_empty_trimmed(code_opt.as_deref()) else {
                            send_loopback_response(&mut socket, "400 Bad Request", None).await;
                            return Some(Err(anyhow::anyhow!("Missing code in callback URL")));
                        };

                        let html = "<!DOCTYPE html><html><body><h1>Authentication Successful</h1><p>You can close this tab and return to the application.</p></body></html>";
                        send_loopback_response(&mut socket, "200 OK", Some(html)).await;

                        Some(Ok(code))
                    });
                }
            }
        }
    })
    .await
    .map_err(|_| {
        anyhow::anyhow!(
            "Timed out waiting for loopback callback on port {}",
            port.unwrap_or(0)
        )
    })?
}

pub type CredentialModifyFuture<'a> =
    futures::future::BoxFuture<'a, anyhow::Result<Option<StoredCredential>>>;

pub type CredentialModifyFn =
    Box<dyn FnOnce(Option<StoredCredential>) -> CredentialModifyFuture<'static> + Send>;

/// App-owned credential storage, keyed by provider id, one credential per provider.
#[async_trait::async_trait]
pub trait CredentialStore: Send + Sync {
    /// Read the stored credential, returning None if missing.
    async fn read(&self, provider_id: &str) -> anyhow::Result<Option<StoredCredential>>;

    /// List stored credential metadata without resolving or exposing secrets.
    async fn list(&self) -> anyhow::Result<Vec<CredentialInfo>>;

    /// Serialized write — the only write path. `modify_fn` receives the current
    /// credential and returns the new credential (or None to leave unchanged).
    async fn modify(
        &self,
        provider_id: &str,
        modify_fn: CredentialModifyFn,
    ) -> anyhow::Result<Option<StoredCredential>>;

    /// Removes a credential (logout).
    async fn delete(&self, provider_id: &str) -> anyhow::Result<()>;
}

/// In-process lock registry keyed by canonical normalized lock path to prevent
/// blocking Tokio runtime worker threads on OS file locks.
static FILE_LOCK_REGISTRY: std::sync::LazyLock<
    std::sync::Mutex<HashMap<std::path::PathBuf, std::sync::Weak<tokio::sync::Mutex<()>>>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(HashMap::new()));

/// Returns or creates an in-process mutex for the given lock file path.
pub fn get_path_lock_mutex(path: &std::path::Path) -> std::sync::Arc<tokio::sync::Mutex<()>> {
    let normalized = normalize_lock_path(path);
    let mut reg = crate::lock_recover(&FILE_LOCK_REGISTRY);
    reg.retain(|_, weak| weak.strong_count() > 0);
    if let Some(existing) = reg.get(&normalized).and_then(|w| w.upgrade()) {
        return existing;
    }
    let arc = std::sync::Arc::new(tokio::sync::Mutex::new(()));
    reg.insert(normalized, std::sync::Arc::downgrade(&arc));
    arc
}

/// Normalizes a path for lock registry keying, canonicalizing the nearest
/// existing ancestor so pre-creation and post-creation calls derive the same key.
pub fn normalize_lock_path(path: &std::path::Path) -> std::path::PathBuf {
    let anchored = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    };
    let mut cur = anchored.as_path();
    let mut tail = Vec::new();
    let base = loop {
        if let Ok(c) = std::fs::canonicalize(cur) {
            break c;
        }
        match cur.components().next_back() {
            Some(std::path::Component::Normal(name)) => tail.push(name.to_os_string()),
            Some(std::path::Component::ParentDir) => {
                tail.push(std::ffi::OsString::from(".."));
            }
            Some(std::path::Component::CurDir) => {}
            _ => break cur.to_path_buf(),
        }
        match cur.parent() {
            Some(parent) => cur = parent,
            None => break cur.to_path_buf(),
        }
    };
    let mut resolved = std::path::PathBuf::new();
    let mut joined = base;
    for part in tail.into_iter().rev() {
        joined.push(part);
    }
    for comp in joined.components() {
        match comp {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                resolved.pop();
            }
            other => resolved.push(other.as_os_str()),
        }
    }
    #[cfg(windows)]
    {
        let stripped = crate::unicode::strip_win_verbatim_path(&resolved);
        std::path::PathBuf::from(stripped.to_string_lossy().to_ascii_lowercase())
    }
    #[cfg(target_os = "macos")]
    {
        std::path::PathBuf::from(resolved.to_string_lossy().to_ascii_lowercase())
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        resolved
    }
}

/// RAII file lock guard holding an open file OS lock and an in-process Tokio mutex guard.
#[derive(Debug)]
pub struct FileLockGuard {
    file: Option<std::fs::File>,
    _in_process: tokio::sync::OwnedMutexGuard<()>,
}

impl Drop for FileLockGuard {
    fn drop(&mut self) {
        // `unlock` is a non-blocking syscall. Doing it here guarantees the OS
        // lock is released before the in-process mutex guard field is dropped;
        // a detached blocking task would let another caller acquire first.
        if let Some(file) = self.file.take() {
            let _ = file.unlock();
        }
    }
}

/// Acquires an advisory file lock on `<path>.lock`, first serializing in-process tasks
/// via `tokio::sync::Mutex` without blocking Tokio runtime worker threads, then locking
/// the file inside `tokio::task::spawn_blocking`.
/// Ensures `parent` exists, using `0o700` mode on Unix so lock pre-creation
/// never widens directory permissions ahead of restricted credential/config writes.
pub fn create_private_dir_all(parent: &std::path::Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir_all(parent)
    }
}

pub async fn acquire_file_lock(
    lock_path: &std::path::Path,
    in_process_mutex: std::sync::Arc<tokio::sync::Mutex<()>>,
) -> anyhow::Result<FileLockGuard> {
    acquire_file_lock_with_timeout(lock_path, in_process_mutex, Duration::from_secs(30)).await
}

pub async fn acquire_file_lock_with_timeout(
    lock_path: &std::path::Path,
    in_process_mutex: std::sync::Arc<tokio::sync::Mutex<()>>,
    timeout: Duration,
) -> anyhow::Result<FileLockGuard> {
    use anyhow::Context;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    struct CancelGuard {
        flag: Arc<AtomicBool>,
        armed: bool,
    }

    impl Drop for CancelGuard {
        fn drop(&mut self) {
            if self.armed {
                self.flag.store(true, Ordering::Relaxed);
            }
        }
    }

    let deadline = tokio::time::Instant::now() + timeout;
    let in_process_guard = tokio::time::timeout_at(deadline, in_process_mutex.lock_owned())
        .await
        .map_err(|_| {
            anyhow::anyhow!(
                "Timed out waiting for in-process file lock on '{}'",
                lock_path.display()
            )
        })?;
    let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
    let os_deadline = std::time::Instant::now() + remaining;
    let cancelled = Arc::new(AtomicBool::new(false));
    let mut cancel_guard = CancelGuard {
        flag: cancelled.clone(),
        armed: true,
    };

    let path_clone = lock_path.to_path_buf();
    let guard = tokio::task::spawn_blocking(move || -> anyhow::Result<FileLockGuard> {
        let timed_out = || {
            cancelled.load(Ordering::Relaxed) || std::time::Instant::now() >= os_deadline
        };
        let timeout_error = || {
            anyhow::anyhow!(
                "Timed out waiting for OS file lock on '{}'",
                path_clone.display()
            )
        };
        if timed_out() {
            return Err(timeout_error());
        }
        if let Some(parent) = path_clone
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
        {
            create_private_dir_all(parent).with_context(|| {
                format!("Failed to create parent directory for lock file '{}'", parent.display())
            })?;
        }
        let mut opts = std::fs::OpenOptions::new();
        opts.create(true).read(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let file = opts
            .open(&path_clone)
            .with_context(|| format!("Failed to open lock file '{}'", path_clone.display()))?;
        loop {
            if timed_out() {
                return Err(timeout_error());
            }
            match file.try_lock() {
                Ok(()) => break,
                Err(std::fs::TryLockError::WouldBlock) => {
                    let rem = os_deadline.saturating_duration_since(std::time::Instant::now());
                    if rem.is_zero() {
                        return Err(timeout_error());
                    }
                    std::thread::sleep(rem.min(Duration::from_millis(15)));
                }
                Err(std::fs::TryLockError::Error(e)) => {
                    return Err(e).with_context(|| {
                        format!("Failed to acquire OS file lock on '{}'", path_clone.display())
                    });
                }
            }
        }
        Ok(FileLockGuard {
            file: Some(file),
            _in_process: in_process_guard,
        })
    })
    .await
    .map_err(|e| anyhow::anyhow!("File lock blocking task failed to join: {e}"))??;
    cancel_guard.armed = false;

    Ok(guard)
}

/// In-memory credential store. Writes are serialized per provider id.
#[derive(Debug, Default, Clone)]
pub struct InMemoryCredentialStore {
    credentials: std::sync::Arc<tokio::sync::RwLock<HashMap<String, StoredCredential>>>,
    provider_locks: std::sync::Arc<
        tokio::sync::Mutex<HashMap<String, std::sync::Weak<tokio::sync::Mutex<()>>>>,
    >,
}

impl InMemoryCredentialStore {
    pub fn new() -> Self {
        Self::default()
    }

    async fn lock_for_provider(&self, provider_id: &str) -> std::sync::Arc<tokio::sync::Mutex<()>> {
        let lock_key = provider_id.trim().to_ascii_lowercase();
        let mut locks = self.provider_locks.lock().await;
        locks.retain(|_, weak| weak.strong_count() > 0);
        if let Some(existing) = locks.get(&lock_key).and_then(|w| w.upgrade()) {
            return existing;
        }
        let arc = std::sync::Arc::new(tokio::sync::Mutex::new(()));
        locks.insert(lock_key, std::sync::Arc::downgrade(&arc));
        arc
    }

    pub fn with_credentials(initial: HashMap<String, StoredCredential>) -> Self {
        let mut deduped: HashMap<String, StoredCredential> = HashMap::new();
        let mut keys_ci: HashMap<String, String> = HashMap::new();
        let mut sorted: Vec<(String, StoredCredential)> = initial.into_iter().collect();
        sorted.sort_by(|a, b| a.0.cmp(&b.0));
        for (k, v) in sorted {
            let lower = k.to_ascii_lowercase();
            if let Some(prev) = keys_ci.insert(lower, k.clone()) {
                deduped.remove(&prev);
            }
            deduped.insert(k, v);
        }
        Self {
            credentials: std::sync::Arc::new(tokio::sync::RwLock::new(deduped)),
            provider_locks: std::sync::Arc::new(tokio::sync::Mutex::new(HashMap::new())),
        }
    }
}

#[async_trait::async_trait]
impl CredentialStore for InMemoryCredentialStore {
    async fn read(&self, provider_id: &str) -> anyhow::Result<Option<StoredCredential>> {
        let pid = provider_id.trim();
        let map = self.credentials.read().await;
        let cred = map.get(pid).or_else(|| {
            map.iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(pid))
                .map(|(_, v)| v)
        });
        Ok(cred.cloned())
    }

    async fn list(&self) -> anyhow::Result<Vec<CredentialInfo>> {
        let map = self.credentials.read().await;
        let mut list: Vec<CredentialInfo> = map
            .iter()
            .map(|(k, v)| CredentialInfo::new(k, v.credential_type()))
            .collect();
        list.sort_by(|a, b| a.provider_id.cmp(&b.provider_id));
        Ok(list)
    }

    async fn modify(
        &self,
        provider_id: &str,
        modify_fn: CredentialModifyFn,
    ) -> anyhow::Result<Option<StoredCredential>> {
        let pid = provider_id.trim();
        let provider_lock = self.lock_for_provider(pid).await;
        let _guard = provider_lock.lock().await;

        let current = self.read(pid).await?;
        let next = modify_fn(current.clone()).await?;

        if let Some(ref new_cred) = next {
            let mut map = self.credentials.write().await;
            let existing_key = map
                .keys()
                .find(|k| k.eq_ignore_ascii_case(pid))
                .cloned();
            let key = existing_key.unwrap_or_else(|| pid.to_string());
            map.insert(key, new_cred.clone());
            Ok(Some(new_cred.clone()))
        } else {
            Ok(current)
        }
    }

    async fn delete(&self, provider_id: &str) -> anyhow::Result<()> {
        let pid = provider_id.trim();
        let provider_lock = self.lock_for_provider(pid).await;
        let _guard = provider_lock.lock().await;
        let mut map = self.credentials.write().await;
        if let Some(key) = map.keys().find(|k| k.eq_ignore_ascii_case(pid)).cloned() {
            map.remove(&key);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_pkce_generation() {
        let pkce = generate_pkce();
        assert!(pkce.verifier.len() >= 43);
        assert!(!pkce.challenge.is_empty());

        let hash = crate::sha256_bytes(pkce.verifier.as_bytes());
        let expected_challenge = BASE64_URL_SAFE_NO_PAD.encode(hash);
        assert_eq!(pkce.challenge, expected_challenge);
    }

    #[test]
    fn test_percent_encode() {
        assert_eq!(percent_encode("hello world"), "hello%20world");
        assert_eq!(percent_encode("a/b?c=d&e"), "a%2Fb%3Fc%3Dd%26e");
        assert_eq!(percent_encode("abc-123._~"), "abc-123._~");
    }

    #[test]
    fn test_build_authorize_url() {
        let pkce = generate_pkce();

        let anthropic_url = build_authorize_url(
            OAuthProviderKind::Anthropic,
            &pkce.challenge,
            "test_state",
            "http://localhost:53692/callback",
        )
        .unwrap();
        assert!(anthropic_url.starts_with("https://claude.ai/oauth/authorize"));
        assert!(anthropic_url.contains("client_id=9d1c250a-e61b-44d9-88ed-5944d1962f5e"));
        assert!(anthropic_url.contains("code_challenge="));
        assert!(anthropic_url.contains("code_challenge_method=S256"));
        assert!(anthropic_url.contains("state=test_state"));

        let openai_url = build_authorize_url(
            OAuthProviderKind::OpenAiChatGpt,
            &pkce.challenge,
            "state_openai",
            "http://127.0.0.1:1455/auth/callback",
        )
        .unwrap();
        assert!(openai_url.starts_with("https://auth.openai.com/api/accounts/authorize"));
        assert!(openai_url.contains("client_id=dynamic_agent_client"));
        assert!(openai_url.contains("audience="));
        assert!(openai_url.contains("state=state_openai"));
    }

    #[test]
    fn test_stored_credential_serde_roundtrip() {
        // ApiKey
        let mut env_map = HashMap::new();
        env_map.insert("AWS_PROFILE".to_string(), "default".to_string());
        let cred_api = StoredCredential::ApiKey {
            key: Some("secret-key-123".to_string()),
            env: Some(env_map),
        };
        let serialized_api = serde_json::to_string(&cred_api).unwrap();
        assert!(serialized_api.contains("\"type\":\"api_key\""));
        assert!(serialized_api.contains("\"key\":\"secret-key-123\""));

        let deserialized_api: StoredCredential = serde_json::from_str(&serialized_api).unwrap();
        assert_eq!(cred_api, deserialized_api);

        // OAuth
        let cred_oauth = StoredCredential::OAuth {
            access: "ey-access-token".to_string(),
            refresh: "rt-refresh-token".to_string(),
            expires: 1731512345678,
            client_id: Some("dynamic_agent_client".to_string()),
            scopes: Some(vec!["openid".to_string(), "profile".to_string()]),
            available_model_ids: Some(vec!["gpt-4o".to_string()]),
        };
        let serialized_oauth = serde_json::to_string(&cred_oauth).unwrap();
        assert!(serialized_oauth.contains("\"type\":\"oauth\""));
        assert!(serialized_oauth.contains("\"access\":\"ey-access-token\""));
        assert!(serialized_oauth.contains("\"clientId\":\"dynamic_agent_client\""));
        assert!(serialized_oauth.contains("\"availableModelIds\":[\"gpt-4o\"]"));

        let deserialized_oauth: StoredCredential = serde_json::from_str(&serialized_oauth).unwrap();
        assert_eq!(cred_oauth, deserialized_oauth);

        // Deserializing with snake_case aliases
        let raw_snake = r#"{
            "type": "oauth",
            "access": "acc",
            "refresh": "ref",
            "expires": 12345,
            "client_id": "test_client",
            "available_model_ids": ["m1"]
        }"#;
        let parsed: StoredCredential = serde_json::from_str(raw_snake).unwrap();
        match parsed {
            StoredCredential::OAuth { client_id, available_model_ids, .. } => {
                assert_eq!(client_id.as_deref(), Some("test_client"));
                assert_eq!(available_model_ids, Some(vec!["m1".to_string()]));
            }
            _ => panic!("Expected OAuth variant"),
        }
    }

    #[tokio::test]
    async fn in_memory_credential_store_serializes_modify_per_provider() {
        use std::sync::Arc;
        let store = Arc::new(InMemoryCredentialStore::new());
        let mut handles = Vec::new();

        for _ in 0..10 {
            let s = store.clone();
            handles.push(tokio::spawn(async move {
                s.modify(
                    "openai",
                    Box::new(|current| {
                        Box::pin(async move {
                            let cur_num = match current {
                                Some(StoredCredential::ApiKey { key: Some(k), .. }) => {
                                    k.parse::<u32>().unwrap()
                                }
                                _ => 0,
                            };
                            tokio::time::sleep(Duration::from_millis(5)).await;
                            Ok(Some(StoredCredential::ApiKey {
                                key: Some((cur_num + 1).to_string()),
                                env: None,
                            }))
                        })
                    }),
                )
                .await
                .unwrap();
            }));
        }

        for h in handles {
            h.await.unwrap();
        }

        let final_cred = store.read("openai").await.unwrap();
        match final_cred {
            Some(StoredCredential::ApiKey { key: Some(k), .. }) => {
                assert_eq!(k, "10");
            }
            other => panic!("Unexpected final credential: {other:?}"),
        }
    }

    use crate::test_env::{EnvVarGuard, ENV_MUTEX};

    #[tokio::test]
    async fn refresh_rejects_private_token_url() {
        let _env_lock = ENV_MUTEX.lock().await;
        let _guard = EnvVarGuard::set("ANTHROPIC_TOKEN_URL", "https://127.0.0.1:1/token");
        let cred = StoredCredential::OAuth {
            access: "access".to_string(),
            refresh: "refresh".to_string(),
            expires: 0,
            client_id: None,
            scopes: None,
            available_model_ids: None,
        };

        let err = refresh_oauth_credential(
            OAuthProviderKind::Anthropic,
            &cred,
        )
        .await
        .unwrap_err();
        assert!(
            err.to_string().contains("token URL"),
            "expected token URL rejection, got: {err}"
        );
    }

    #[tokio::test]
    async fn insecure_refresh_url_requires_explicit_opt_in() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let _env_lock = ENV_MUTEX.lock().await;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let mut buf = [0u8; 2048];
                let _ = socket.read(&mut buf).await;
                let body = r#"{"access_token":"mock_access","refresh_token":"mock_refresh","expires_in":3600}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = socket.write_all(resp.as_bytes()).await;
            }
        });

        let _url_guard = EnvVarGuard::set("ANTHROPIC_TOKEN_URL", &format!("http://{addr}/token"));
        let _flag_guard = EnvVarGuard::set("MEHH_OAUTH_ALLOW_INSECURE_REFRESH", "");
        let cred = StoredCredential::OAuth {
            access: "access".to_string(),
            refresh: "refresh".to_string(),
            expires: 0,
            client_id: None,
            scopes: None,
            available_model_ids: None,
        };

        let err = refresh_oauth_credential(
            OAuthProviderKind::Anthropic,
            &cred,
        )
        .await
        .unwrap_err();
        assert!(
            err.to_string().contains("must use https"),
            "loopback http must be rejected by default, got: {err}"
        );

        let _enabled = EnvVarGuard::set("MEHH_OAUTH_ALLOW_INSECURE_REFRESH", "1");
        let refreshed =
            refresh_oauth_credential(OAuthProviderKind::Anthropic, &cred)
                .await
                .unwrap();
        match refreshed {
            StoredCredential::OAuth { access, .. } => assert_eq!(access, "mock_access"),
            other => panic!("Unexpected credential variant: {other:?}"),
        }
    }

    #[tokio::test]
    async fn anthropic_refresh_sends_json_and_refresh_client_bypasses_ambient_proxy() {
        let _env_lock = ENV_MUTEX.lock().await;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (req_tx, req_rx) = tokio::sync::oneshot::channel::<String>();
        let req_tx_cell = std::sync::Mutex::new(Some(req_tx));
        tokio::spawn(async move {
            if let Ok((mut socket, _)) = listener.accept().await {
                let mut buf = [0u8; 4096];
                let n = socket.read(&mut buf).await.unwrap_or(0);
                if let Some(tx) = req_tx_cell.lock().unwrap().take() {
                    let _ = tx.send(String::from_utf8_lossy(&buf[..n]).into_owned());
                }
                let body = r#"{"access_token":"mock_json_access","refresh_token":"mock_refresh","expires_in":3600}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = socket.write_all(resp.as_bytes()).await;
            }
        });

        let _url_guard = EnvVarGuard::set("ANTHROPIC_TOKEN_URL", &format!("http://{addr}/token"));
        let _flag_guard = EnvVarGuard::set("MEHH_OAUTH_ALLOW_INSECURE_REFRESH", "1");
        let cred = StoredCredential::OAuth {
            access: "a".to_string(),
            refresh: "r-tok".to_string(),
            expires: 0,
            client_id: None,
            scopes: None,
            available_model_ids: None,
        };
        let refreshed = refresh_oauth_credential(OAuthProviderKind::Anthropic, &cred)
            .await
            .unwrap();
        match refreshed {
            StoredCredential::OAuth { access, .. } => assert_eq!(access, "mock_json_access"),
            other => panic!("Unexpected: {other:?}"),
        }
        let raw_req = req_rx.await.unwrap();
        assert!(
            raw_req.to_ascii_lowercase().contains("content-type: application/json"),
            "Anthropic OAuth must send application/json: {raw_req}"
        );
        assert!(
            raw_req.contains("\"grant_type\":\"refresh_token\"") && raw_req.contains("\"refresh_token\":\"r-tok\""),
            "expected JSON refresh body: {raw_req}"
        );

        let proxy_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_addr = proxy_listener.local_addr().unwrap();
        let proxy_hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hits_bg = proxy_hits.clone();
        let proxy_task = tokio::spawn(async move {
            while let Ok((_sock, _)) = proxy_listener.accept().await {
                hits_bg.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
        });
        let _proxy_guard = EnvVarGuard::set("HTTPS_PROXY", &format!("http://{proxy_addr}"));
        let refresh_client =
            build_refresh_client(None, crate::http_safety::DnsPolicy::PublicOnly).unwrap();
        let _ = refresh_client.get("https://127.0.0.1:1/").send().await;
        assert_eq!(
            proxy_hits.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "build_refresh_client must ignore ambient proxy env vars"
        );
        proxy_task.abort();
    }

    #[tokio::test]
    async fn loopback_callback_accepts_request_split_inside_state_parameter() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let expected_state = "state-abc-123";

        let waiter = tokio::spawn(async move {
            wait_for_loopback_callback(listener, expected_state, Duration::from_secs(5)).await
        });

        let mut client = tokio::net::TcpStream::connect(addr).await.unwrap();
        // Split mid-state so a single read() cannot see a complete state value.
        client
            .write_all(b"GET /callback?code=code-xyz&state=state-")
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        // The server may have already closed on the old implementation; ignore
        // the write error so the assertion below is the failure signal.
        let _ = client
            .write_all(b"abc-123 HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await;

        let code = waiter.await.unwrap().unwrap();
        assert_eq!(code, "code-xyz");
    }

    #[tokio::test]
    async fn loopback_callback_accepts_auth_callback_path() {
        use tokio::io::AsyncWriteExt;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let waiter = tokio::spawn(async move {
            wait_for_loopback_callback(listener, "expected-state", Duration::from_secs(5)).await
        });
        let mut client = tokio::net::TcpStream::connect(addr).await.unwrap();
        client
            .write_all(
                b"GET /auth/callback?code=ok123&state=expected-state HTTP/1.1\r\nHost: localhost\r\n\r\n",
            )
            .await
            .unwrap();
        let code = waiter
            .await
            .unwrap()
            .expect("/auth/callback must be accepted like /callback");
        assert_eq!(code, "ok123");
    }

    #[tokio::test]
    async fn wait_for_loopback_callback_ignores_empty_error_param() {
        use tokio::io::AsyncWriteExt;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let waiter = tokio::spawn(async move {
            wait_for_loopback_callback(listener, "expected-state", Duration::from_secs(5)).await
        });
        let mut client = tokio::net::TcpStream::connect(addr).await.unwrap();
        client
            .write_all(
                b"GET /callback?code=ok123&state=expected-state&error= HTTP/1.1\r\nHost: localhost\r\n\r\n",
            )
            .await
            .unwrap();
        let code = waiter.await.unwrap().expect("empty error= must not fail callback");
        assert_eq!(code, "ok123");

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let waiter = tokio::spawn(async move {
            wait_for_loopback_callback(listener, "expected-state", Duration::from_secs(5)).await
        });
        let mut client = tokio::net::TcpStream::connect(addr).await.unwrap();
        client
            .write_all(
                b"GET /callback?state=expected-state&error=access_denied&error= HTTP/1.1\r\nHost: localhost\r\n\r\n",
            )
            .await
            .unwrap();
        let result = waiter.await.unwrap();
        let err = result.expect_err("non-empty error must fail callback");
        assert!(
            err.to_string().contains("access_denied"),
            "empty trailing error= must not erase earlier error: {err}"
        );
    }

    #[tokio::test]
    async fn loopback_callback_rejects_duplicate_state_params() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let waiter = tokio::spawn(async move {
            wait_for_loopback_callback(listener, "expected-state", Duration::from_secs(5)).await
        });

        for query in [
            "code=bad1&state=wrong&state=expected-state",
            "code=bad2&state=expected-state&state=wrong",
            "code=bad3&state=expected-state&state=expected-state",
        ] {
            let mut client = tokio::net::TcpStream::connect(addr).await.unwrap();
            let req = format!("GET /callback?{query} HTTP/1.1\r\nHost: localhost\r\n\r\n");
            client.write_all(req.as_bytes()).await.unwrap();
            let mut buf = [0u8; 512];
            let n = client.read(&mut buf).await.unwrap();
            let resp = String::from_utf8_lossy(&buf[..n]);
            assert!(resp.starts_with("HTTP/1.1 400 Bad Request"), "query={query} resp={resp}");
        }

        let mut valid_client = tokio::net::TcpStream::connect(addr).await.unwrap();
        valid_client
            .write_all(
                b"GET /callback?code=good-code&state=expected-state HTTP/1.1\r\nHost: localhost\r\n\r\n",
            )
            .await
            .unwrap();
        let code = waiter.await.unwrap().expect("valid single state should succeed");
        assert_eq!(code, "good-code");
    }

    #[tokio::test]
    async fn refresh_expiry_saturates_on_overflow() {
        let _env_lock = ENV_MUTEX.lock().await;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let mut buf = [0u8; 1024];
                let _ = socket.read(&mut buf).await;
                let body = r#"{"access_token":"a","refresh_token":"r","expires_in":9223372036854775807}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = socket.write_all(resp.as_bytes()).await;
            }
        });

        let _url_guard = EnvVarGuard::set("ANTHROPIC_TOKEN_URL", &format!("http://{addr}/token"));
        let _flag_guard = EnvVarGuard::set("MEHH_OAUTH_ALLOW_INSECURE_REFRESH", "1");
        let cred = StoredCredential::OAuth {
            access: "access".to_string(),
            refresh: "refresh".to_string(),
            expires: 0,
            client_id: None,
            scopes: None,
            available_model_ids: None,
        };

        let refreshed = refresh_oauth_credential(OAuthProviderKind::Anthropic, &cred)
            .await
            .unwrap();
        match refreshed {
            StoredCredential::OAuth { expires, .. } => assert_eq!(expires, i64::MAX),
            other => panic!("Unexpected credential variant: {other:?}"),
        }
    }

    #[test]
    fn expiry_helpers_saturate_on_extreme_values() {
        assert_eq!(expiry_from_ttl_secs(i64::MAX), i64::MAX);
        // Saturating multiplication clamps to i64::MIN; adding the current
        // timestamp stays a valid, far-past value without wrapping.
        let min_expiry = expiry_from_ttl_secs(i64::MIN);
        assert!(min_expiry < 0, "{min_expiry}");
    }

    #[test]
    fn file_lock_guard_releases_os_lock_before_dropping_in_process_guard() {
        let dir = std::env::temp_dir().join(format!(
            "mehh-ai-file-lock-test-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("cred.lock");
        let mutex = get_path_lock_mutex(&path);

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .max_blocking_threads(1)
            .enable_all()
            .build()
            .unwrap();

        runtime.block_on(async {
            let guard = acquire_file_lock(&path, mutex).await.unwrap();

            // Occupy the only blocking thread: a detached unlock task cannot run.
            let (started_tx, started_rx) = std::sync::mpsc::channel();
            let (release_tx, release_rx) = std::sync::mpsc::channel();
            let blocker = tokio::task::spawn_blocking(move || {
                let _ = started_tx.send(());
                let _ = release_rx.recv();
            });
            started_rx.recv().unwrap();

            drop(guard);

            // A plain thread must be able to take the OS lock right after Drop,
            // without waiting for the runtime's blocking pool to free up.
            let lock_path = path.clone();
            let (locked_tx, locked_rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let mut opts = std::fs::OpenOptions::new();
                opts.create(true).read(true).write(true);
                if let Ok(file) = opts.open(&lock_path) {
                    if file.lock().is_ok() {
                        let _ = locked_tx.send(());
                        let _ = file.unlock();
                    }
                }
            });
            let locked = locked_rx.recv_timeout(Duration::from_millis(500)).is_ok();

            let _ = release_tx.send(());
            blocker.await.unwrap();
            assert!(locked, "OS lock still held after FileLockGuard was dropped");
        });

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn acquire_file_lock_times_out_when_os_lock_held() {
        let dir = std::env::temp_dir().join(format!(
            "mehh-ai-file-lock-os-held-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("cred.lock");
        let mutex = get_path_lock_mutex(&path);
        let holder = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        holder.lock().unwrap();

        let err = acquire_file_lock_with_timeout(&path, mutex.clone(), Duration::from_millis(80))
            .await
            .expect_err("held OS lock must time out");
        assert!(
            err.to_string().contains("Timed out"),
            "unexpected timeout error: {err}"
        );
        assert!(
            mutex.try_lock().is_ok(),
            "in-process mutex must be released after OS lock timeout"
        );

        let _ = holder.unlock();
        drop(holder);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn acquire_file_lock_timeout_includes_blocking_pool_queue_time() {
        let dir = std::env::temp_dir().join(format!(
            "mehh-ai-file-lock-queue-delay-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("cred.lock");
        let mutex = get_path_lock_mutex(&path);
        let holder = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        holder.lock().unwrap();

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .max_blocking_threads(1)
            .enable_all()
            .build()
            .unwrap();

        runtime.block_on(async {
            let (started_tx, started_rx) = std::sync::mpsc::channel();
            let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
            let blocker = tokio::task::spawn_blocking(move || {
                let _ = started_tx.send(());
                let _ = release_rx.recv_timeout(Duration::from_millis(600));
            });
            started_rx.recv().unwrap();

            let started = std::time::Instant::now();
            let err = acquire_file_lock_with_timeout(
                &path,
                mutex.clone(),
                Duration::from_millis(300),
            )
            .await
            .expect_err("held OS lock must time out");
            let elapsed = started.elapsed();
            let _ = release_tx.send(());
            blocker.await.unwrap();

            assert!(
                err.to_string().contains("Timed out"),
                "unexpected timeout error: {err}"
            );
            assert!(
                elapsed < Duration::from_millis(750),
                "OS lock wait must share the caller deadline across blocking-pool queue delay, took {elapsed:?}"
            );
        });

        let _ = holder.unlock();
        drop(holder);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn acquire_file_lock_times_out_when_in_process_mutex_held() {
        let dir = std::env::temp_dir().join(format!(
            "mehh-ai-file-lock-mutex-held-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("cred.lock");
        let mutex = get_path_lock_mutex(&path);
        let _held = mutex.lock().await;

        let started = std::time::Instant::now();
        let err = acquire_file_lock_with_timeout(&path, mutex.clone(), Duration::from_millis(80))
            .await
            .expect_err("held in-process mutex must time out");
        let elapsed = started.elapsed();
        assert!(
            err.to_string().contains("Timed out"),
            "unexpected timeout error: {err}"
        );
        assert!(
            elapsed < Duration::from_secs(2),
            "timeout should return promptly, took {elapsed:?}"
        );

        drop(_held);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn oauth_error_body_redacts_secrets() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            if let Ok((mut socket, _)) = listener.accept().await {
                let mut buf = [0u8; 2048];
                let _ = socket.read(&mut buf).await;
                let body = r#"{"error":"invalid_client","client_secret":"sk-ant-fake-DO-NOT-LEAK-12345","detail":"Bearer sk-ant-fake-DO-NOT-LEAK-12345"}"#;
                let resp = format!(
                    "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = socket.write_all(resp.as_bytes()).await;
            }
        });

        let err = send_oauth_request(
            reqwest::Client::new().post(format!("http://{addr}/token")),
            &[],
            tokio::time::Instant::now() + OAUTH_HTTP_TIMEOUT,
        )
            .await
            .unwrap_err();
        let msg = err.to_string();
        assert!(
            !msg.contains("sk-ant-fake-DO-NOT-LEAK-12345"),
            "secret leaked into error: {msg}"
        );
    }

    #[test]
    fn redact_error_body_covers_camel_case_and_dashed_secret_fields() {
        let body = r#"{"error":"bad","accessToken":"opaque-DO-NOT-LEAK-1","refresh-token":"opaque-DO-NOT-LEAK-2","clientSecret":"opaque-DO-NOT-LEAK-3"}"#;
        let redacted = redact_error_body(body, &[]);
        assert!(
            !redacted.contains("opaque-DO-NOT-LEAK-1"),
            "camelCase secret leaked: {redacted}"
        );
        assert!(
            !redacted.contains("opaque-DO-NOT-LEAK-2"),
            "dashed secret leaked: {redacted}"
        );
        assert!(
            !redacted.contains("opaque-DO-NOT-LEAK-3"),
            "camelCase secret leaked: {redacted}"
        );
        assert!(redacted.contains("[REDACTED]"));
    }

    #[tokio::test]
    async fn oauth_error_body_redacts_echoed_request_secret() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let secret = "rt.abc.def.ghi-DO-NOT-LEAK";
        tokio::spawn(async move {
            if let Ok((mut socket, _)) = listener.accept().await {
                let mut buf = [0u8; 2048];
                let _ = socket.read(&mut buf).await;
                let body = format!(
                    r#"{{"error":"invalid_grant","error_description":"Invalid refresh_token: {secret}"}}"#
                );
                let resp = format!(
                    "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = socket.write_all(resp.as_bytes()).await;
            }
        });

        let err = send_oauth_request(
            reqwest::Client::new().post(format!("http://{addr}/token")),
            &[secret],
            tokio::time::Instant::now() + OAUTH_HTTP_TIMEOUT,
        )
        .await
        .unwrap_err();
        let msg = err.to_string();
        assert!(
            !msg.contains(secret),
            "secret leaked into error: {msg}"
        );
        assert!(msg.contains("[REDACTED]"), "expected redaction marker: {msg}");
    }

    #[test]
    fn redact_error_body_redacts_before_truncation() {
        let secret = "S".repeat(600);
        let body = format!(r#"{{"error":"bad","client_secret":"{secret}"}}"#);
        let redacted = redact_error_body(&body, &[]);
        assert!(
            !redacted.contains(&secret[..64]),
            "secret prefix survived truncation: {redacted}"
        );
        assert!(redacted.contains("[REDACTED]"));
    }

    #[tokio::test]
    async fn oauth_error_body_redacts_secret_split_by_upstream_char_cap() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        // The value starts early (so it survives the final 512-char message),
        // but its closing quote sits past the upstream 4096-char cap. Reading a
        // pre-truncated body hides that quote from the key-based regex.
        let secret = "LEAKTHIS".repeat(700);
        tokio::spawn(async move {
            if let Ok((mut socket, _)) = listener.accept().await {
                let mut buf = [0u8; 2048];
                let _ = socket.read(&mut buf).await;
                let body = format!(r#"{{"error":"bad","access_token":"{secret}"}}"#);
                let resp = format!(
                    "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = socket.write_all(resp.as_bytes()).await;
            }
        });

        let err = send_oauth_request(
            reqwest::Client::new().post(format!("http://{addr}/token")),
            &[],
            tokio::time::Instant::now() + OAUTH_HTTP_TIMEOUT,
        )
            .await
            .unwrap_err();
        let msg = err.to_string();
        assert!(
            !msg.contains("LEAKTHIS"),
            "credential leaked into error: {msg}"
        );
    }

    #[tokio::test]
    async fn validate_token_url_blocks_ssrf_and_transition_metadata() {
        let _env_lock = ENV_MUTEX.lock().await;
        let _flag_guard = EnvVarGuard::set("MEHH_OAUTH_ALLOW_INSECURE_REFRESH", "");
        for url in [
            "https://100.64.0.1/token",
            "https://0.1.2.3/token",
            "https://[64:ff9b::169.254.169.254]/token",
            "https://192.0.0.192/token",
            "https://[::1]/token",
            "https://metadata.google.internal/token",
        ] {
            assert!(
                validate_token_url(url).await.is_err(),
                "{url} must be rejected"
            );
        }
        assert!(validate_token_url("https://93.184.216.34/token").await.is_ok());

        let _enabled = EnvVarGuard::set("MEHH_OAUTH_ALLOW_INSECURE_REFRESH", "1");
        assert!(validate_token_url("http://[::1]/token").await.is_ok());
        assert!(
            validate_token_url("http://169.254.169.254/token").await.is_err(),
            "metadata floor must hold even when MEHH_OAUTH_ALLOW_INSECURE_REFRESH=1"
        );
    }

    #[tokio::test]
    async fn loopback_callback_ignores_unauthenticated_error_before_real_code() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            wait_for_loopback_callback(listener, "expected-state", Duration::from_secs(5)).await
        });

        // Rogue request with wrong state & error=access_denied must NOT abort login.
        let mut s1 = tokio::net::TcpStream::connect(addr).await.unwrap();
        s1.write_all(b"GET /callback?error=access_denied&state=wrong HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await
            .unwrap();
        let mut resp1 = [0u8; 256];
        let n = s1.read(&mut resp1).await.unwrap();
        assert!(String::from_utf8_lossy(&resp1[..n]).contains("400 Bad Request"));

        // Legitimate callback succeeds.
        let mut s2 = tokio::net::TcpStream::connect(addr).await.unwrap();
        s2.write_all(b"GET /callback?code=real-code&state=expected-state HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await
            .unwrap();
        let code = handle.await.unwrap().unwrap();
        assert_eq!(code, "real-code");
    }

    #[test]
    fn normalize_lock_path_matches_before_and_after_dir_creation() {
        let base = std::env::temp_dir().join(format!("oauth_lock_norm_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let lock_file = base.join("nested").join("auth.json.lock");
        let before = normalize_lock_path(&lock_file);
        std::fs::create_dir_all(lock_file.parent().unwrap()).unwrap();
        std::fs::write(&lock_file, b"").unwrap();
        let after = normalize_lock_path(&lock_file);
        assert_eq!(before, after);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn pinned_refresh_client_reaches_unresolvable_host_via_validated_address() {
        use std::net::{IpAddr, Ipv4Addr, SocketAddr};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let mut buf = [0u8; 1024];
                let _ = socket.read(&mut buf).await;
                let body = "ok";
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = socket.write_all(resp.as_bytes()).await;
            }
        });

        let url = format!("http://token.invalid:{port}/token");
        let validated = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port);

        // Sanity: an unpinned client cannot resolve the hostname at all.
        let unpinned =
            build_refresh_client(None, crate::http_safety::DnsPolicy::AllowPrivate).unwrap();
        assert!(unpinned.post(&url).send().await.is_err());

        let pinned = build_refresh_client(
            Some(("token.invalid", &[validated])),
            crate::http_safety::DnsPolicy::AllowPrivate,
        )
        .unwrap();
        let resp = pinned.post(&url).send().await.unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::OK);
        assert_eq!(resp.text().await.unwrap(), "ok");
    }

    #[tokio::test]
    async fn validate_token_url_normalizes_trailing_dot_and_refresh_client_enforces_dns_policy() {
        let _env_lock = ENV_MUTEX.lock().await;
        let _enabled = EnvVarGuard::set("MEHH_OAUTH_ALLOW_INSECURE_REFRESH", "1");

        let validated = validate_token_url("http://localhost.:8080/token")
            .await
            .expect("trailing-dot localhost should validate when insecure refresh is enabled");
        assert_eq!(validated.url.host_str(), Some("localhost"));
        assert_eq!(
            validated.pinned.as_ref().map(|(h, _)| h.as_str()),
            Some("localhost")
        );

        let public_only =
            build_refresh_client(None, crate::http_safety::DnsPolicy::PublicOnly).unwrap();
        assert!(
            public_only
                .get("http://localhost:1/token")
                .send()
                .await
                .is_err(),
            "PublicOnly refresh client must reject loopback at connect time"
        );
        assert!(
            public_only
                .get("http://metadata.google.internal/token")
                .send()
                .await
                .is_err(),
            "PublicOnly refresh client must reject metadata hostnames at connect time"
        );
    }

    #[tokio::test]
    async fn in_memory_credential_store_deduplicates_case_conflicting_initial_keys() {
        let mut init = HashMap::new();
        init.insert(
            "OpenAI".to_string(),
            StoredCredential::ApiKey {
                key: Some("k1".to_string()),
                env: None,
            },
        );
        init.insert(
            "openai".to_string(),
            StoredCredential::ApiKey {
                key: Some("k2".to_string()),
                env: None,
            },
        );
        let store = InMemoryCredentialStore::with_credentials(init);
        assert_eq!(store.list().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn oauth_validation_expiry_refresh_and_lock_path_fixes() {
        assert_eq!(parse_expires_in_secs(&serde_json::json!(0)), 3600);
        assert_eq!(parse_expires_in_secs(&serde_json::json!(-5)), 3600);
        assert_eq!(parse_expires_in_secs(&serde_json::json!("7200")), 7200);
        assert_eq!(parse_expires_in_secs(&serde_json::json!(1200.9)), 1200);

        let root = std::env::temp_dir().join("mehh_oauth_lock_norm_test");
        let a = normalize_lock_path(&root.join("dir").join("..").join("auth.lock"));
        let b = normalize_lock_path(&root.join("auth.lock"));
        assert_eq!(a, b);

        // Blank access_token rejected + blank refresh_token preserved on refresh
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            for idx in 0..2 {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = [0u8; 2048];
                let _ = sock.read(&mut buf).await;
                let body = if idx == 0 {
                    r#"{"access_token":"   ","refresh_token":"rt"}"#
                } else {
                    r#"{"access_token":"new-at","refresh_token":"  ","expires_in":"1800"}"#
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });

        let client = reqwest::Client::new();
        let err = send_oauth_request(
            client.get(format!("http://{addr}/first")),
            &[],
            tokio::time::Instant::now() + OAUTH_HTTP_TIMEOUT,
        )
            .await
            .unwrap();
        let j1: serde_json::Value = read_bounded_oauth_json(
            err,
            &[],
            tokio::time::Instant::now() + OAUTH_HTTP_TIMEOUT,
        )
        .await
        .unwrap();
        assert!(require_non_empty_json_str(&j1, "access_token", "test").is_err());

        let _env_lock = ENV_MUTEX.lock().await;
        let _allow = EnvVarGuard::set("MEHH_OAUTH_ALLOW_INSECURE_REFRESH", "1");
        let url_str = format!("http://127.0.0.1:{}/token", addr.port());
        let _tok_env = EnvVarGuard::set("OPENAI_TOKEN_URL", &url_str);
        let refreshed = refresh_oauth_credential(
            OAuthProviderKind::OpenAiChatGpt,
            &StoredCredential::OAuth {
                access: "old-at".to_string(),
                refresh: "keep-rt".to_string(),
                expires: 0,
                client_id: Some("   ".to_string()),
                scopes: None,
                available_model_ids: None,
            },
        )
        .await
        .unwrap();
        match refreshed {
            StoredCredential::OAuth {
                access,
                refresh,
                client_id,
                ..
            } => {
                assert_eq!(access, "new-at");
                assert_eq!(refresh, "keep-rt");
                assert_eq!(client_id.as_deref(), Some("dynamic_agent_client"));
            }
            other => panic!("expected OAuth cred, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn oauth_wave2_fixes_decode_escape_state_headers_store_and_blank_env() {
        // 1. percent_decode & html_escape edge cases.
        assert_eq!(percent_decode("a+b%20c%2F%ZZ%2"), "a b c/%ZZ%2");
        assert_eq!(html_escape("<script>\"'&"), "&lt;script&gt;&quot;&#39;&amp;");

        // 2. wait_for_loopback_callback rejects empty expected_state.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        assert!(wait_for_loopback_callback(listener, "   ", Duration::from_millis(50))
            .await
            .is_err());

        // 3. wait_for_loopback_callback rejects POST (405), unknown path (404), and trims code with security headers.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(wait_for_loopback_callback(
            listener,
            "csrf-state-1",
            Duration::from_secs(2),
        ));
        let send_raw = |raw: &'static str| async move {
            let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
            s.write_all(raw.as_bytes()).await.unwrap();
            let mut buf = Vec::new();
            let _ = s.read_to_end(&mut buf).await;
            String::from_utf8_lossy(&buf).to_string()
        };
        let r405 = send_raw("POST /callback?code=x&state=csrf-state-1 HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n").await;
        assert!(r405.starts_with("HTTP/1.1 405"));
        let r404 = send_raw("GET /favicon.ico HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n").await;
        assert!(r404.starts_with("HTTP/1.1 404"));
        let r200 = send_raw("GET /callback?code=%20trimmed_code%20&state=csrf-state-1 HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n").await;
        assert!(r200.starts_with("HTTP/1.1 200"));
        assert!(r200.contains("Cache-Control: no-store"));
        assert!(r200.contains("Referrer-Policy: no-referrer"));
        assert!(r200.contains("X-Content-Type-Options: nosniff"));
        assert_eq!(handle.await.unwrap().unwrap(), "trimmed_code");

        // 4. InMemoryCredentialStore trims provider_id and deletes case-insensitively.
        let store = InMemoryCredentialStore::new();
        let cred = StoredCredential::ApiKey {
            key: Some("sk-secret-123".to_string()),
            env: None,
        };
        assert!(format!("{cred:?}").contains("[REDACTED]"));
        store
            .modify("  OpenAI ", Box::new(move |_| Box::pin(async move { Ok(Some(cred)) })))
            .await
            .unwrap();
        assert!(store.read("openai").await.unwrap().is_some());
        store.delete("OPENAI").await.unwrap();
        assert!(store.read("openai").await.unwrap().is_none());

        // 5. Blank ANTHROPIC_TOKEN_URL falls back to default URL rather than failing with parse error.
        let _lock = ENV_MUTEX.lock().await;
        let _g = EnvVarGuard::set("ANTHROPIC_TOKEN_URL", "   ");
        assert_eq!(
            env_token_url("ANTHROPIC_TOKEN_URL", ANTHROPIC_TOKEN_URL_DEFAULT),
            ANTHROPIC_TOKEN_URL_DEFAULT
        );

        // 6. exchange_code_for_tokens_with_state rejects invalid scheme and metadata URLs via validate_token_url.
        for bad_url in [
            "ftp://example.com/token",
            "http://169.254.169.254/latest/meta-data",
        ] {
            let _bad = EnvVarGuard::set("ANTHROPIC_TOKEN_URL", bad_url);
            assert!(
                exchange_code_for_tokens_with_state(
                    OAuthProviderKind::Anthropic,
                    "code-1",
                    "verifier-1",
                    "http://127.0.0.1:8080/callback",
                    None,
                )
                .await
                .is_err(),
                "must reject {bad_url}"
            );
        }
    }

    #[test]
    fn normalize_lock_path_collapses_nonexistent_parent_dir_past_existing_base() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "mehh-oauth-lock-test-{}-{nanos}",
            std::process::id()
        ));
        let real_dir = dir.join("real");
        std::fs::create_dir_all(&real_dir).unwrap();
        let direct = real_dir.join("other.lock");
        let via_parent = real_dir.join("nonexistent_sub").join("..").join("other.lock");
        assert_eq!(normalize_lock_path(&via_parent), normalize_lock_path(&direct));

        let link_dir = dir.join("link");
        #[cfg(unix)]
        let linked = std::os::unix::fs::symlink(&real_dir, &link_dir).is_ok();
        #[cfg(windows)]
        let linked = std::os::windows::fs::symlink_dir(&real_dir, &link_dir).is_ok();
        if linked {
            let via_link = link_dir.join("nonexistent_sub").join("..").join("other.lock");
            assert_eq!(normalize_lock_path(&via_link), normalize_lock_path(&direct));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
