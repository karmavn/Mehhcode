//! Shared SSRF protection, safe HTTP client construction, and URL validation helpers.

use std::borrow::Cow;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;

/// Controls which IP ranges [`SafeDnsResolver`] and [`check_url_host_policy`] permit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DnsPolicy {
    /// Rejects all loopback, private, link-local, CGNAT, special-use, and cloud metadata addresses.
    PublicOnly,
    /// Allows loopback targets (`localhost`, `127.0.0.0/8`, `::1`) while blocking all other private/local IPs and metadata.
    PublicAndLoopback,
    /// Allows loopback and private network targets (for opt-in local dev servers) while still enforcing the cloud metadata floor.
    AllowPrivate,
}

/// DNS resolver that validates resolved addresses against a [`DnsPolicy`] at TCP connect time
/// to prevent DNS-rebinding (TOCTOU) attacks.
#[derive(Debug, Clone, Copy)]
pub struct SafeDnsResolver {
    policy: DnsPolicy,
}

impl SafeDnsResolver {
    pub fn new(policy: DnsPolicy) -> Self {
        Self { policy }
    }
}

impl reqwest::dns::Resolve for SafeDnsResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let policy = self.policy;
        Box::pin(async move {
            let host = name.as_str();
            let clean = clean_host(host);
            if is_always_blocked_hostname(clean) {
                return Err(format!("Blocked cloud metadata hostname: '{host}'").into());
            }
            if policy == DnsPolicy::PublicOnly && is_local_or_internal_hostname(clean) {
                return Err(format!("Local or internal hostname blocked: '{host}'").into());
            }
            let addresses: Vec<SocketAddr> = tokio::net::lookup_host((clean, 0))
                .await
                .map_err(|e| -> Box<dyn std::error::Error + Send + Sync> { Box::new(e) })?
                .collect();
            if addresses.is_empty() {
                return Err("DNS resolution returned no addresses".into());
            }
            for addr in &addresses {
                if !ip_allowed_for_policy(policy, clean, addr.ip()) {
                    return Err(format!(
                        "DNS policy blocked connection to '{host}' resolving to {}",
                        addr.ip()
                    )
                    .into());
                }
            }
            let addrs: reqwest::dns::Addrs = Box::new(addresses.into_iter());
            Ok(addrs)
        })
    }
}

fn clean_host(host: &str) -> &str {
    host.trim_start_matches('[')
        .trim_end_matches(']')
        .trim_end_matches('.')
}

/// Returns the normalized lowercased host for `url`, stripping IPv6 brackets and FQDN trailing dots.
pub fn normalized_url_host(url: &reqwest::Url) -> Option<String> {
    url.host_str()
        .map(clean_host)
        .filter(|h| !h.is_empty())
        .map(str::to_ascii_lowercase)
}

/// Returns true for cloud metadata hostnames that must always be blocked regardless of policy.
pub fn is_always_blocked_hostname(host: &str) -> bool {
    let clean = clean_host(host);
    clean.eq_ignore_ascii_case("metadata.google.internal")
        || clean.eq_ignore_ascii_case("metadata.goog")
}

/// Returns true for hostnames identifying the local machine.
pub fn is_loopback_host(host: &str) -> bool {
    let clean = clean_host(host);
    if clean.eq_ignore_ascii_case("localhost") {
        return true;
    }
    if let Ok(ip) = clean.parse::<IpAddr>() {
        return ip.is_loopback();
    }
    false
}

/// Returns true for localhost and reserved local domain suffixes.
pub fn is_local_or_internal_hostname(host: &str) -> bool {
    let lower = clean_host(host).to_ascii_lowercase();
    lower == "localhost"
        || lower.ends_with(".localhost")
        || lower == "localhost.localdomain"
        || lower.ends_with(".localhost.localdomain")
        || is_always_blocked_hostname(&lower)
}

fn is_always_blocked_v4(v4: Ipv4Addr) -> bool {
    v4.is_link_local()
        || v4 == Ipv4Addr::new(100, 100, 100, 200)
        || v4 == Ipv4Addr::new(192, 0, 0, 192)
}

fn embedded_v4_from_v6(v6: Ipv6Addr) -> Option<Ipv4Addr> {
    let segs = v6.segments();
    // ::ffff:0:0/96 (IPv4-mapped), ::/96 (IPv4-compatible),
    // ::ffff:0:0:0/96 (RFC 2765 IPv4-translated), 64:ff9b::/96 (NAT64),
    // ISATAP (*:0000:5efe::/96 with u/g bits cleared: segs[4] & 0xfcff == 0 && segs[5] == 0x5efe)
    let embeds_v4 = (segs[0..5] == [0, 0, 0, 0, 0] && (segs[5] == 0xffff || segs[5] == 0))
        || (segs[0..4] == [0, 0, 0, 0] && segs[4] == 0xffff && segs[5] == 0)
        || (segs[0] == 0x0064 && segs[1] == 0xff9b && segs[2..6] == [0, 0, 0, 0])
        || ((segs[4] & 0xfcff) == 0 && segs[5] == 0x5efe);
    if embeds_v4 {
        Some(Ipv4Addr::new(
            (segs[6] >> 8) as u8,
            segs[6] as u8,
            (segs[7] >> 8) as u8,
            segs[7] as u8,
        ))
    } else {
        None
    }
}

fn transition_embedded_v4_hits_metadata(v6: Ipv6Addr) -> bool {
    if embedded_v4_from_v6(v6).is_some_and(is_always_blocked_v4) {
        return true;
    }
    let segs = v6.segments();
    // RFC 8215 / RFC 6052 local NAT64 (64:ff9b:1::/48) supports /48, /56, /64, and /96 embeddings.
    if segs[0] == 0x0064 && segs[1] == 0xff9b && segs[2] == 0x0001 {
        let b = v6.octets();
        let candidates = [
            Ipv4Addr::new(b[6], b[7], b[9], b[10]),
            Ipv4Addr::new(b[7], b[9], b[10], b[11]),
            Ipv4Addr::new(b[9], b[10], b[11], b[12]),
            Ipv4Addr::new(b[12], b[13], b[14], b[15]),
        ];
        if candidates.into_iter().any(is_always_blocked_v4) {
            return true;
        }
    }
    // RFC 3056 6to4 (2002::/16)
    if segs[0] == 0x2002 {
        let v4 = Ipv4Addr::new(
            (segs[1] >> 8) as u8,
            segs[1] as u8,
            (segs[2] >> 8) as u8,
            segs[2] as u8,
        );
        if is_always_blocked_v4(v4) {
            return true;
        }
    }
    // RFC 4380 Teredo (2001:0000::/32): Teredo server IPv4 in segments 2-3, obscured IPv4 in segments 6-7
    if segs[0] == 0x2001 && segs[1] == 0x0000 {
        let server_v4 = Ipv4Addr::new(
            (segs[2] >> 8) as u8,
            segs[2] as u8,
            (segs[3] >> 8) as u8,
            segs[3] as u8,
        );
        if is_always_blocked_v4(server_v4) {
            return true;
        }
        let hi = !segs[6];
        let lo = !segs[7];
        let v4 = Ipv4Addr::new((hi >> 8) as u8, hi as u8, (lo >> 8) as u8, lo as u8);
        if is_always_blocked_v4(v4) {
            return true;
        }
    }
    false
}

/// Returns true for link-local and cloud metadata IP ranges blocked under every policy.
pub fn is_always_blocked_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_always_blocked_v4(v4),
        IpAddr::V6(v6) => {
            // AWS IPv6 metadata endpoint (fd00:ec2::254)
            if v6 == Ipv6Addr::new(0xfd00, 0x0ec2, 0, 0, 0, 0, 0, 0x0254) {
                return true;
            }
            // IPv6 link-local (fe80::/10)
            if (v6.segments()[0] & 0xffc0) == 0xfe80 {
                return true;
            }
            transition_embedded_v4_hits_metadata(v6)
        }
    }
}

/// Returns true for private, loopback, link-local, CGNAT, special-use, or reserved IP addresses.
pub fn is_private_or_local_ip(ip: IpAddr) -> bool {
    if is_always_blocked_ip(ip) {
        return true;
    }
    match ip {
        IpAddr::V4(v4) => {
            let octets = v4.octets();
            let is_cgnat = octets[0] == 100 && (octets[1] & 0xc0) == 64; // 100.64.0.0/10
            let is_this_net = octets[0] == 0; // 0.0.0.0/8
            let is_ietf_proto = octets[0] == 192 && octets[1] == 0 && octets[2] == 0; // 192.0.0.0/24
            let is_benchmark = octets[0] == 198 && (octets[1] & 0xfe) == 18; // 198.18.0.0/15
            let is_reserved = octets[0] >= 240; // 240.0.0.0/4
            v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || v4.is_multicast()
                || v4.is_documentation()
                || is_cgnat
                || is_this_net
                || is_ietf_proto
                || is_benchmark
                || is_reserved
        }
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_private_or_local_ip(IpAddr::V4(v4));
            }
            let segs = v6.segments();
            // Fail-closed: only Global Unicast 2000::/3 may be public.
            if (segs[0] & 0xe000) != 0x2000 {
                return true;
            }
            let is_teredo = segs[0] == 0x2001 && segs[1] == 0x0000;
            let is_benchmark =
                segs[0] == 0x2001 && segs[1] == 0x0002 && segs[2] == 0x0000;
            let is_orchid = segs[0] == 0x2001
                && ((segs[1] & 0xfff0) == 0x0010 || (segs[1] & 0xfff0) == 0x0020);
            let is_doc = segs[0] == 0x2001 && segs[1] == 0x0db8;
            let is_6to4 = segs[0] == 0x2002;
            let is_rfc9637_doc = segs[0] == 0x3fff && (segs[1] & 0xf000) == 0x0000;
            let is_isatap = (segs[4] & 0xfcff) == 0 && segs[5] == 0x5efe;
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || is_teredo
                || is_benchmark
                || is_orchid
                || is_doc
                || is_6to4
                || is_rfc9637_doc
                || is_isatap
        }
    }
}

/// Checks whether connecting to `ip` under `host` is allowed by `policy`.
pub fn ip_allowed_for_policy(policy: DnsPolicy, host: &str, ip: IpAddr) -> bool {
    if is_always_blocked_ip(ip) {
        return false;
    }
    match policy {
        DnsPolicy::PublicOnly => !is_private_or_local_ip(ip),
        DnsPolicy::PublicAndLoopback => {
            (is_loopback_host(host) && ip.is_loopback()) || !is_private_or_local_ip(ip)
        }
        DnsPolicy::AllowPrivate => true,
    }
}

/// Validates a URL's host or IP literal against `policy` before dispatching an HTTP request
/// (closing IP-literal bypasses where `reqwest` does not invoke DNS resolution).
pub fn check_url_host_policy(policy: DnsPolicy, url: &reqwest::Url) -> Result<(), String> {
    let host = url
        .host_str()
        .filter(|h| !h.is_empty())
        .ok_or_else(|| "URL is missing a host".to_string())?;
    let clean = clean_host(host);
    if clean.is_empty() {
        return Err("URL is missing a host".to_string());
    }
    if is_always_blocked_hostname(clean) {
        return Err(format!("Blocked cloud metadata hostname: '{host}'"));
    }
    if policy == DnsPolicy::PublicOnly && is_local_or_internal_hostname(clean) {
        return Err(format!("Blocked local or internal hostname: '{host}'"));
    }
    if let Ok(ip) = clean.parse::<IpAddr>() {
        if !ip_allowed_for_policy(policy, clean, ip) {
            return Err(format!("Blocked private or restricted IP target: {ip}"));
        }
    }
    Ok(())
}

/// Creates a hardened `reqwest::ClientBuilder` with automatic redirects disabled,
/// connect-time [`SafeDnsResolver`], and system/ambient proxy usage disabled (`.no_proxy()`).
pub(crate) fn hardened_http_client_builder(policy: DnsPolicy) -> reqwest::ClientBuilder {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .dns_resolver(Arc::new(SafeDnsResolver::new(policy)))
        .no_proxy()
}

/// Builds a `reqwest::Client` with no automatic redirects and connect-time [`SafeDnsResolver`].
/// Fails closed if client construction fails.
pub fn build_safe_http_client(
    policy: DnsPolicy,
    connect_timeout: Duration,
    request_timeout: Option<Duration>,
) -> anyhow::Result<reqwest::Client> {
    let mut builder = hardened_http_client_builder(policy).connect_timeout(connect_timeout);
    if let Some(timeout) = request_timeout {
        builder = builder.timeout(timeout);
    }
    builder
        .build()
        .context("failed to build SSRF-hardened HTTP client")
}

/// Strips credentials, query parameters, and fragments from a URL before including it in errors.
pub fn sanitize_url_for_error(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Ok(mut parsed) = reqwest::Url::parse(trimmed) {
        let _ = parsed.set_username("");
        let _ = parsed.set_password(None);
        parsed.set_query(None);
        parsed.set_fragment(None);
        return parsed.into();
    }
    let without_frag_query = trimmed.split(['?', '#']).next().unwrap_or(trimmed);
    if let Some((scheme, rest)) = without_frag_query.split_once("://") {
        let auth_end = rest.find('/').unwrap_or(rest.len());
        let authority = &rest[..auth_end];
        let suffix = &rest[auth_end..];
        let host_part = authority.rsplit_once('@').map(|(_, h)| h).unwrap_or(authority);
        format!("{scheme}://{host_part}{suffix}")
    } else {
        without_frag_query.to_string()
    }
}

pub(crate) fn non_empty_trimmed(val: Option<&str>) -> Option<String> {
    val.map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

pub(crate) fn insert_custom_headers(
    header_map: &mut reqwest::header::HeaderMap,
    headers: Option<&std::collections::HashMap<String, String>>,
) -> Result<(), String> {
    if let Some(map) = headers {
        let mut entries: Vec<(&str, &str)> =
            map.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
        entries.sort_unstable_by(|a, b| a.0.cmp(b.0));
        for (k, v) in entries {
            let name = reqwest::header::HeaderName::from_bytes(k.as_bytes())
                .map_err(|e| format!("Invalid header name '{k}': {e}"))?;
            let value = reqwest::header::HeaderValue::from_str(v)
                .map_err(|e| format!("Invalid header value for '{k}': {e}"))?;
            header_map.insert(name, value);
        }
    }
    Ok(())
}

/// Normalizes and validates an LLM provider endpoint URL (`http`/`https`, no embedded
/// credentials, and not targeting cloud metadata hosts/IPs while allowing local/LAN providers).
pub fn validate_provider_url(raw: &str) -> anyhow::Result<reqwest::Url> {
    let url = normalize_and_validate_http_url(raw).map_err(|e| {
        anyhow::anyhow!("Invalid provider URL '{}': {e}", sanitize_url_for_error(raw))
    })?;
    check_url_host_policy(DnsPolicy::AllowPrivate, &url).map_err(|e| {
        anyhow::anyhow!(
            "Invalid provider URL '{}': {e}",
            sanitize_url_for_error(url.as_str())
        )
    })?;
    Ok(url)
}

/// Normalizes a caller-supplied URL (`http`/`https` only, repairs whitespace after `://`,
/// rejects embedded credentials, and strips `#fragment`).
pub fn normalize_and_validate_http_url(raw: &str) -> Result<reqwest::Url, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("URL must not be empty".to_string());
    }
    let repaired = if let Some(idx) = trimmed.find("://") {
        let scheme = &trimmed[..idx];
        let valid_scheme_chars = !scheme.is_empty()
            && scheme
                .bytes()
                .enumerate()
                .all(|(i, b)| {
                    if i == 0 {
                        b.is_ascii_alphabetic()
                    } else {
                        b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.')
                    }
                });
        if valid_scheme_chars {
            let after = &trimmed[idx + 3..];
            let stripped = after.trim_start();
            if stripped.len() != after.len() {
                format!("{scheme}://{stripped}")
            } else {
                trimmed.to_string()
            }
        } else {
            trimmed.to_string()
        }
    } else {
        trimmed.to_string()
    };

    let mut url = reqwest::Url::parse(&repaired).map_err(|e| format!("Invalid URL: {e}"))?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err("URL must use http:// or https://".to_string());
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err("URL must not include embedded credentials".to_string());
    }
    if url.host_str().is_none_or(str::is_empty) {
        return Err("URL is missing a host".to_string());
    }
    url.set_fragment(None);
    Ok(url)
}

/// Returns the URL path with trailing slashes removed when `base_url` (or `default_base`
/// if empty) parses as a URL, or falls back to the trimmed raw string without trailing slashes.
pub(crate) fn normalized_endpoint_path(base_url: &str, default_base: &str) -> String {
    let trimmed = base_url.trim();
    let raw = if trimmed.is_empty() {
        default_base
    } else {
        trimmed
    };
    if let Ok(parsed) = reqwest::Url::parse(raw) {
        parsed.path().trim_end_matches('/').to_string()
    } else {
        raw.trim_end_matches('/').to_string()
    }
}

/// Appends `extra_segments` to `base_url` (falling back to `default_base` when empty)
/// while preserving any existing query parameters on `base_url`.
pub(crate) fn append_endpoint_segments_preserving_query(
    base_url: &str,
    default_base: &str,
    extra_segments: &[&str],
) -> String {
    let trimmed = base_url.trim();
    let raw = if trimmed.is_empty() {
        default_base
    } else {
        trimmed
    };

    if let Ok(mut parsed) = reqwest::Url::parse(raw) {
        let mut new_path = parsed.path().trim_end_matches('/').to_string();
        for seg in extra_segments {
            let seg = seg.trim_matches('/');
            if !seg.is_empty() {
                new_path.push('/');
                new_path.push_str(seg);
            }
        }
        if parsed.path() != new_path {
            parsed.set_path(&new_path);
        }
        if parsed.query().is_none() && parsed.fragment().is_none() {
            return parsed.as_str().trim_end_matches('/').to_string();
        }
        return parsed.to_string();
    }

    let fallback_base = raw.trim_end_matches('/');
    if extra_segments.is_empty() {
        fallback_base.to_string()
    } else {
        format!("{fallback_base}/{}", extra_segments.join("/"))
    }
}

fn is_sensitive_query_key(s: &str) -> bool {
    matches!(
        s,
        "token"
            | "key"
            | "api_key"
            | "apikey"
            | "secret"
            | "password"
            | "passwd"
            | "auth"
            | "authorization"
            | "access_token"
            | "refresh_token"
            | "sig"
            | "signature"
            | "x-amz-signature"
            | "x-amz-credential"
            | "session"
            | "session_id"
            | "sessionid"
            | "jwt"
            | "bearer"
    )
}

fn has_sensitive_key_suffix(s: &str) -> bool {
    if s.len() < 5 {
        return false;
    }
    match s.as_bytes()[s.len() - 1] {
        b'n' => s.ends_with("token"),
        b't' => s.ends_with("secret"),
        b'd' => s.ends_with("password") || s.ends_with("passwd"),
        b'e' => s.ends_with("signature"),
        b'l' => s.ends_with("credential"),
        b'y' => {
            s.ends_with("key")
                && (s.ends_with("apikey")
                    || s.ends_with("accesskey")
                    || s.ends_with("secretkey")
                    || s.ends_with("authkey")
                    || s.ends_with("privatekey"))
        }
        _ => false,
    }
}

fn has_sensitive_token_prefix(raw: &str) -> bool {
    let trimmed = raw.trim();
    let candidate = match trimmed.as_bytes().first() {
        Some(b'b' | b'B')
            if trimmed
                .get(..7)
                .is_some_and(|p| p.eq_ignore_ascii_case("bearer ")) =>
        {
            trimmed[7..].trim_start()
        }
        _ => trimmed,
    };
    match candidate.as_bytes().first() {
        Some(b's') => candidate.starts_with("sk-") || candidate.starts_with("sk_live_"),
        Some(b'g') => {
            candidate.starts_with("ghp_")
                || candidate.starts_with("gho_")
                || candidate.starts_with("ghu_")
                || candidate.starts_with("ghs_")
                || candidate.starts_with("ghr_")
                || candidate.starts_with("github_pat_")
                || candidate.starts_with("gsk_")
                || candidate.starts_with("glpat-")
                || candidate.starts_with("gloas-")
                || candidate.starts_with("glrt-")
        }
        Some(b'A') => {
            candidate.starts_with("AKIA")
                || candidate.starts_with("ASIA")
                || candidate.starts_with("AIza")
                || candidate.starts_with("ABSK")
        }
        Some(b'b') => candidate.starts_with("bedrock-api-key-"),
        Some(b'e') => candidate.starts_with("eyJ"),
        Some(b'x') => {
            candidate.starts_with("xoxb-")
                || candidate.starts_with("xoxp-")
                || candidate.starts_with("xoxs-")
                || candidate.starts_with("xoxa-")
                || candidate.starts_with("xai-")
        }
        Some(b'f') => candidate.starts_with("fw_"),
        Some(b'c') => candidate.starts_with("csk-"),
        Some(b'p') => candidate.starts_with("pplx-") || candidate.starts_with("pypi-"),
        Some(b'h') => candidate.starts_with("hf_"),
        Some(b'y') => candidate.starts_with("ya29."),
        Some(b'r') => candidate.starts_with("rk_live_"),
        Some(b'w') => candidate.starts_with("whsec_"),
        Some(b'n') => candidate.starts_with("npm_"),
        Some(b'd') => candidate.starts_with("dop_v1_") || candidate.starts_with("doo_v1_"),
        Some(b'S') => {
            candidate.starts_with("SG.") && candidate.len() >= 36 && candidate[3..].contains('.')
        }
        _ => false,
    }
}

fn percent_decode_ascii(input: &str) -> Cow<'_, str> {
    if !input.contains('%') {
        return Cow::Borrowed(input);
    }
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hi = (bytes[i + 1] as char).to_digit(16);
            let lo = (bytes[i + 2] as char).to_digit(16);
            if let (Some(h), Some(l)) = (hi, lo) {
                out.push(((h << 4) | l) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    Cow::Owned(String::from_utf8_lossy(&out).into_owned())
}

fn query_pair_is_sensitive(key: &str, value: &str) -> bool {
    let kb = key.as_bytes();
    let mut has_upper = false;
    let mut has_sep = false;
    let mut idx = 0;
    while idx < kb.len() {
        let b = kb[idx];
        if b.is_ascii_uppercase() {
            has_upper = true;
        } else if b == b'-' || b == b'_' {
            has_sep = true;
        }
        idx += 1;
    }
    let lower_key: Cow<'_, str> = if has_upper {
        Cow::Owned(key.to_ascii_lowercase())
    } else {
        Cow::Borrowed(key)
    };
    let compact_key: Cow<'_, str> = if has_sep {
        let mut stripped = String::with_capacity(lower_key.len());
        for ch in lower_key.chars() {
            if ch != '-' && ch != '_' {
                stripped.push(ch);
            }
        }
        Cow::Owned(stripped)
    } else {
        Cow::Borrowed(lower_key.as_ref())
    };
    if is_sensitive_query_key(lower_key.as_ref())
        || is_sensitive_query_key(compact_key.as_ref())
        || has_sensitive_key_suffix(compact_key.as_ref())
    {
        return true;
    }
    if has_sensitive_token_prefix(value) {
        return true;
    }
    if let Cow::Owned(decoded_val) = percent_decode_ascii(value) {
        if has_sensitive_token_prefix(&decoded_val) {
            return true;
        }
    }
    false
}

/// Returns true when the URL carries credentials, query parameters, fragments, or path tokens that could leak secrets.
pub fn url_contains_potential_secret(url: &reqwest::Url) -> bool {
    if !url.username().is_empty() || url.password().is_some() {
        return true;
    }
    if let Some(raw_query) = url.query() {
        if !raw_query.contains('%') && !raw_query.contains('+') {
            for piece in raw_query.split('&') {
                if piece.is_empty() {
                    continue;
                }
                let (key, value) = piece.split_once('=').unwrap_or((piece, ""));
                if query_pair_is_sensitive(key, value) {
                    return true;
                }
            }
        } else {
            for (key, value) in url.query_pairs() {
                if query_pair_is_sensitive(&key, &value) {
                    return true;
                }
            }
        }
    }
    if let Some(raw_frag) = url.fragment() {
        let decode_component = |s: &str| -> String {
            let plus_fixed = if s.contains('+') {
                Cow::Owned(s.replace('+', " "))
            } else {
                Cow::Borrowed(s)
            };
            percent_decode_ascii(&plus_fixed).into_owned()
        };
        for piece in raw_frag.split(['&', ';', '/', '?']) {
            if piece.is_empty() {
                continue;
            }
            let (raw_key, raw_val) = piece.split_once('=').unwrap_or((piece, ""));
            let key = decode_component(raw_key);
            let value = decode_component(raw_val);
            if query_pair_is_sensitive(&key, &value) {
                return true;
            }
            let decoded_piece = decode_component(piece);
            if has_sensitive_token_prefix(piece) || has_sensitive_token_prefix(&decoded_piece) {
                return true;
            }
        }
    }
    if let Some(segments) = url.path_segments() {
        for segment in segments {
            if has_sensitive_token_prefix(segment) {
                return true;
            }
            if let Cow::Owned(decoded_seg) = percent_decode_ascii(segment) {
                if has_sensitive_token_prefix(&decoded_seg) {
                    return true;
                }
            }
        }
    }
    false
}

/// Checks whether a URL is safe to relay to third-party remote extractors:
/// requires http/https without embedded credentials, and rejects private/local/single-label destinations and secret-bearing URLs.
pub fn is_eligible_for_remote_extract(url: &reqwest::Url) -> Result<(), &'static str> {
    if !matches!(url.scheme(), "http" | "https") {
        return Err("Only http and https URLs are eligible for remote extraction");
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err("URLs with embedded credentials cannot be sent to external extractors");
    }
    let Some(host) = url.host_str().filter(|h| !h.is_empty()) else {
        return Err("URL is missing a host");
    };
    let clean = clean_host(host);
    let lower = clean.to_ascii_lowercase();
    if is_local_or_internal_hostname(&lower)
        || lower.ends_with(".local")
        || lower.ends_with(".internal")
    {
        return Err("Local or internal hostnames cannot be sent to external extractors");
    }
    if let Ok(ip) = clean.parse::<IpAddr>() {
        if is_private_or_local_ip(ip) {
            return Err("Private or restricted IP targets cannot be sent to external extractors");
        }
    } else if !clean.contains('.') {
        return Err("Single-label internal hostnames cannot be sent to external extractors");
    }
    if url_contains_potential_secret(url) {
        return Err("URL containing sensitive query or token segments cannot be sent to external extractors");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_always_blocked_metadata_floor() {
        let ips = [
            "169.254.169.254",
            "169.254.170.2",
            "169.254.169.253",
            "100.100.100.200",
            "192.0.0.192",
            "fe80::1",
            "fd00:ec2::254",
            "::ffff:169.254.169.254",
            "::ffff:0:169.254.169.254",
            "64:ff9b::169.254.169.254",
            "64:ff9b:1::169.254.169.254",
            // RFC 8215 / RFC 6052 /48, /56, /64 embeddings of 169.254.169.254
            "64:ff9b:1:a9fe:00a9:fe00::",
            "64:ff9b:1:00a9:00fe:a9fe::",
            "64:ff9b:1::00a9:fea9:fe00:0",
            "2002:a9fe:a9fe::1",
            "2001:0:4136:e378:8000:63bf:5601:5601",
        ];
        for raw in ips {
            let ip: IpAddr = raw.parse().unwrap();
            assert!(is_always_blocked_ip(ip), "expected metadata IP {raw} blocked");
            assert!(
                !ip_allowed_for_policy(DnsPolicy::AllowPrivate, "example.com", ip),
                "AllowPrivate must still block metadata IP {raw}"
            );
        }

        // Public IPv4 embedded in 6to4 must remain blocked as private/special-use,
        // while not falsely matching the cloud metadata floor.
        let public_6to4: IpAddr = "2002:0101:0101::1".parse().unwrap();
        assert!(is_private_or_local_ip(public_6to4));
        assert!(!is_always_blocked_ip(public_6to4));

        for host in ["metadata.google.internal.", "METADATA.GOOG"] {
            assert!(is_always_blocked_hostname(host));
            let dummy = reqwest::Url::parse(&format!("http://{host}/")).unwrap();
            assert!(check_url_host_policy(DnsPolicy::AllowPrivate, &dummy).is_err());
        }
    }

    #[test]
    fn is_private_or_local_ip_blocks_non_global_unicast_reserved_ipv6() {
        for raw in ["4000::1", "8000::1", "c000::1", "0200::1", "2001:10::1"] {
            let ip: IpAddr = raw.parse().unwrap();
            assert!(is_private_or_local_ip(ip), "expected {raw} blocked");
        }
        for raw in ["::ffff:1.1.1.1", "3ffe::1", "2606:4700:4700::1111"] {
            let ip: IpAddr = raw.parse().unwrap();
            assert!(!is_private_or_local_ip(ip), "expected {raw} allowed");
        }
    }

    #[test]
    fn test_private_and_special_use_ips() {
        let blocked_public = [
            "10.0.0.1",
            "172.16.0.1",
            "192.168.1.1",
            "127.0.0.1",
            "::1",
            "100.64.0.1",
            "fc00::1",
            "64:ff9b::10.0.0.1",
            "100::1",
            "2001:2::1",
            "2001:20::1",
        ];
        for raw in blocked_public {
            let ip: IpAddr = raw.parse().unwrap();
            assert!(is_private_or_local_ip(ip), "expected {raw} private/local");
            assert!(!ip_allowed_for_policy(DnsPolicy::PublicOnly, "example.com", ip));
        }

        let loopback: IpAddr = "127.0.0.1".parse().unwrap();
        assert!(ip_allowed_for_policy(DnsPolicy::PublicAndLoopback, "localhost", loopback));
        assert!(ip_allowed_for_policy(DnsPolicy::AllowPrivate, "localhost", loopback));

        let lan: IpAddr = "10.0.0.1".parse().unwrap();
        assert!(!ip_allowed_for_policy(DnsPolicy::PublicAndLoopback, "localhost", lan));
        assert!(!ip_allowed_for_policy(DnsPolicy::PublicAndLoopback, "example.com", lan));
        assert!(ip_allowed_for_policy(DnsPolicy::AllowPrivate, "intranet", lan));
    }

    #[test]
    fn test_normalize_and_validate_http_url() {
        let normalized = normalize_and_validate_http_url("  https:// docs.rs/path#frag  ").unwrap();
        assert_eq!(normalized.as_str(), "https://docs.rs/path");

        assert!(normalize_and_validate_http_url("file:///etc/passwd").is_err());
        assert!(normalize_and_validate_http_url("https://user:pass@example.com").is_err());
        assert!(normalize_and_validate_http_url("https://user@example.com").is_err());
    }

    #[test]
    fn test_is_eligible_for_remote_extract() {
        let ok_url = normalize_and_validate_http_url("https://docs.rs/reqwest/latest").unwrap();
        assert!(is_eligible_for_remote_extract(&ok_url).is_ok());

        let rejected = [
            "http://localhost:8080/api",
            "http://127.0.0.1/api",
            "http://10.0.0.5/api",
            "http://sub.localhost/api",
            "http://service.internal/metrics",
            "http://intranet/docs",
            "https://example.com/hook?api_key=abc",
            "https://example.com/hook?token=xyz",
            "https://example.com/hook?authorization=xyz",
            "https://example.com/hook?aws_access_key=abc",
            "https://example.com/hook?secret_key=abc",
            "https://example.com/hook?auth_key=abc",
            "https://example.com/hook?q=Bearer%20eyJhbGciOiJIUzI1NiJ9",
            "https://example.com/hook?X-Amz-Signature=deadbeef",
            "https://example.com/hook?client_secret=abc",
            "https://example.com/hook?id_token=abc",
            "https://example.com/hook?x-amz-security-token=abc",
            "https://example.com/hook?x-goog-signature=abc",
            "https://example.com/hook?session-id=abc",
            "https://example.com/hook?sessionId=abc",
            "https://example.com/hook?cl%C3%A9_token=abc",
            "https://example.com/path/sk-ant-123456",
            "https://example.com/path/sk%2Dant-123456",
            "https://example.com/path/ghp_123456",
            "https://example.com/path/eyJhbGciOiJIUzI1NiJ9",
        ];
        for raw in rejected {
            let parsed = reqwest::Url::parse(raw).unwrap();
            assert!(
                is_eligible_for_remote_extract(&parsed).is_err(),
                "expected remote extract rejection for {raw}"
            );
        }

        let dot_host = reqwest::Url::parse("http://./").unwrap();
        assert_eq!(normalized_url_host(&dot_host), None);
    }

    #[test]
    fn check_url_host_policy_rejects_dot_host() {
        let dot_host = reqwest::Url::parse("http://./").unwrap();
        assert!(check_url_host_policy(DnsPolicy::PublicOnly, &dot_host).is_err());
        assert!(check_url_host_policy(DnsPolicy::AllowPrivate, &dot_host).is_err());
    }

    #[test]
    fn append_endpoint_segments_preserves_query_params() {
        assert_eq!(
            append_endpoint_segments_preserving_query(
                "https://proxy.example.com/v1?api-version=2024",
                "https://api.openai.com/v1",
                &["chat", "completions"],
            ),
            "https://proxy.example.com/v1/chat/completions?api-version=2024"
        );
        assert_eq!(
            append_endpoint_segments_preserving_query(
                "https://proxy.example.com/v1/messages/?api-version=2024",
                "https://api.anthropic.com/v1",
                &[],
            ),
            "https://proxy.example.com/v1/messages?api-version=2024"
        );
        assert_eq!(
            append_endpoint_segments_preserving_query(
                "",
                "https://api.openai.com/v1",
                &["chat", "completions"],
            ),
            "https://api.openai.com/v1/chat/completions"
        );
    }

    #[test]
    fn remote_extract_and_secret_checks_reject_credentials_schemes_and_tokens() {
        for raw in [
            "ftp://example.com/file",
            "file://example.com/etc/passwd",
            "https://user:pass@example.com/docs",
            "https://token-only@example.com/docs",
        ] {
            let url = reqwest::Url::parse(raw).unwrap();
            assert!(
                is_eligible_for_remote_extract(&url).is_err(),
                "expected remote extract rejection for {raw}"
            );
        }

        for secret_url in [
            "https://user:pass@example.com/docs",
            "https://token@example.com/docs",
            "https://example.com/cb#access_token=abc",
            "https://example.com/q?key=AIzaSyDummyGoogleApiKey1234567890",
            "https://example.com/q?tok=ASIAIOSFODNN7EXAMPLE",
            "https://example.com/q?pat=github_pat_11ABCDEFG_0123456789abcdef",
            "https://example.com/q?slack=xoxb-1234567890-abcdef",
            "https://example.com/q?hf=hf_abcdefghijklmnopqrstuvwxyz",
            "https://example.com/q?groq=gsk_abcdefghijklmnopqrstuvwxyz",
        ] {
            let url = reqwest::Url::parse(secret_url).unwrap();
            assert!(
                url_contains_potential_secret(&url),
                "expected secret detection for {secret_url}"
            );
        }
    }

    #[tokio::test]
    async fn safe_http_client_ignores_ambient_proxy_for_ssrf_policies() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        static PROXY_ENV_MUTEX: std::sync::LazyLock<tokio::sync::Mutex<()>> =
            std::sync::LazyLock::new(|| tokio::sync::Mutex::new(()));

        struct EnvGuard(&'static str, Option<std::ffi::OsString>);
        impl EnvGuard {
            fn set(key: &'static str, val: &str) -> Self {
                let prev = std::env::var_os(key);
                unsafe {
                    std::env::set_var(key, val);
                }
                Self(key, prev)
            }
        }
        impl Drop for EnvGuard {
            fn drop(&mut self) {
                unsafe {
                    match &self.1 {
                        Some(v) => std::env::set_var(self.0, v),
                        None => std::env::remove_var(self.0),
                    }
                }
            }
        }

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hits_clone = hits.clone();
        let server = tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                hits_clone.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let mut buf = [0u8; 1024];
                let _ = sock.read(&mut buf).await;
                let _ = sock
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
                    .await;
            }
        });

        let proxy_url = format!("http://127.0.0.1:{port}");
        let (public_only, public_and_loopback) = {
            let _lock = PROXY_ENV_MUTEX.lock().await;
            let _g1 = EnvGuard::set("HTTP_PROXY", &proxy_url);
            let _g2 = EnvGuard::set("http_proxy", &proxy_url);
            let _g3 = EnvGuard::set("ALL_PROXY", &proxy_url);
            (
                build_safe_http_client(
                    DnsPolicy::PublicOnly,
                    Duration::from_secs(2),
                    Some(Duration::from_secs(2)),
                )
                .unwrap(),
                build_safe_http_client(
                    DnsPolicy::PublicAndLoopback,
                    Duration::from_secs(2),
                    Some(Duration::from_secs(2)),
                )
                .unwrap(),
            )
        };

        assert!(public_only.get("http://nonexistent.invalid/").send().await.is_err());
        assert!(public_and_loopback.get("http://nonexistent.invalid/").send().await.is_err());
        assert_eq!(
            hits.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "ambient proxy must not intercept PublicOnly or PublicAndLoopback requests"
        );
        server.abort();
    }

    #[test]
    fn url_contains_potential_secret_handles_fragment_queries_encoded_keys_and_vendor_prefixes() {
        for raw in [
            "https://example.com/#?api_key=abc",
            "https://example.com/#access%5Ftoken=secret",
            "https://example.com/v1/models?key=AIzaSyDummyGoogleKeyValue12345",
            "https://example.com/bedrock/ABSKDummyBedrockTokenValue12345",
            "https://example.com/bedrock/bedrock-api-key-dummy12345",
            "https://example.com/?k=xai-secret12345",
            "https://example.com/?k=fw_secret12345",
            "https://example.com/?k=csk-secret12345",
            "https://example.com/?k=pplx-secret12345",
        ] {
            let url = reqwest::Url::parse(raw).unwrap();
            assert!(
                url_contains_potential_secret(&url),
                "expected secret detection for {raw}"
            );
        }
        assert!(is_private_or_local_ip("3fff::1".parse().unwrap()));
        assert!(!is_private_or_local_ip("3ffe::1".parse().unwrap()));
    }

    #[test]
    fn http_safety_isatap_teredo_fragment_and_validate_provider_url() {
        // ISATAP and Teredo server IPv4 metadata checks under AllowPrivate
        assert!(is_always_blocked_ip(
            "fe80::5efe:169.254.169.254".parse().unwrap()
        ));
        assert!(is_always_blocked_ip(
            "fc00::5efe:169.254.169.254".parse().unwrap()
        ));
        assert!(is_private_or_local_ip(
            "2001:4860::5efe:127.0.0.1".parse().unwrap()
        ));
        // Private/reserved IPv6 prefix with public ISATAP IPv4 must still be treated as private.
        for addr in [
            "fd00::5efe:1.1.1.1",
            "fc00::5efe:8.8.8.8",
            "2002:0a00:0001::5efe:1.1.1.1",
        ] {
            assert!(
                is_private_or_local_ip(addr.parse().unwrap()),
                "{addr} must not bypass IPv6 prefix checks"
            );
        }
        assert!(!is_private_or_local_ip("::ffff:1.1.1.1".parse().unwrap()));
        // Teredo with metadata server IPv4 169.254.169.254 (0xa9fe:a9fe) in segs[2..4]
        assert!(is_always_blocked_ip(
            "2001:0000:a9fe:a9fe::1".parse().unwrap()
        ));

        // Fragment secret bypass cases
        for raw in [
            "https://example.com/#access_token=secret?foo=bar",
            "https://example.com/#/auth/sk-ant-123456",
            "https://example.com/#q=Bearer+eyJhbGciOiJIUzI1NiJ9",
            "https://example.com/#sk%2Dant-123456",
            "https://example.com/#ya29.googleOAuthToken123",
        ] {
            let url = reqwest::Url::parse(raw).unwrap();
            assert!(
                url_contains_potential_secret(&url),
                "expected fragment secret detection for {raw}"
            );
        }

        // validate_provider_url blocks metadata IP literals and embedded creds while allowing localhost/LAN
        assert!(validate_provider_url("http://169.254.169.254/v1").is_err());
        assert!(validate_provider_url("http://[fd00:ec2::254]/v1").is_err());
        assert!(validate_provider_url("https://user:pass@example.com/v1").is_err());
        assert!(validate_provider_url("http://127.0.0.1:11434/v1").is_ok());

        // sanitize_url_for_error preserves '@' in unparseable path
        assert_eq!(
            sanitize_url_for_error("http://[::1/foo/@bar"),
            "http://[::1/foo/@bar"
        );
    }
}
