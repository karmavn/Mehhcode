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

/// Typed error emitted by [`SafeDnsResolver`] when a host or resolved IP violates [`DnsPolicy`].
#[derive(Debug, Clone)]
pub struct DnsPolicyBlockedError(pub String);

impl std::fmt::Display for DnsPolicyBlockedError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for DnsPolicyBlockedError {}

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
                return Err(Box::new(DnsPolicyBlockedError(format!(
                    "Blocked cloud metadata hostname: '{host}'"
                ))) as Box<dyn std::error::Error + Send + Sync>);
            }
            if policy == DnsPolicy::PublicOnly && is_local_or_internal_hostname(clean) {
                return Err(Box::new(DnsPolicyBlockedError(format!(
                    "Local or internal hostname blocked: '{host}'"
                ))) as Box<dyn std::error::Error + Send + Sync>);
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
                    return Err(Box::new(DnsPolicyBlockedError(format!(
                        "DNS policy blocked connection to '{host}' resolving to {}",
                        addr.ip()
                    ))) as Box<dyn std::error::Error + Send + Sync>);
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
            // is_link_local() already handled by is_always_blocked_ip above.
            v4.is_loopback()
                || v4.is_private()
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
            is_teredo || is_benchmark || is_orchid || is_doc || is_6to4 || is_rfc9637_doc || is_isatap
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

fn starts_with_dotted_host_and_digits(pre: &str) -> bool {
    let authority = pre.split(['/', '\\']).next().unwrap_or(pre);
    let Some((host, port)) = authority.rsplit_once(':') else {
        return false;
    };
    !host.is_empty()
        && host.contains('.')
        && !port.is_empty()
        && port.bytes().all(|b| b.is_ascii_digit())
}

fn find_unparseable_userinfo_end(rest: &str) -> Option<usize> {
    let authority_limit = rest.find(['?', '#']).unwrap_or(rest.len());
    let pre = &rest[..authority_limit];
    let first_sep = pre.find(['/', '\\']);
    if pre.starts_with('[') {
        let close_bracket = pre.find(']');
        if close_bracket.is_none() || first_sep.is_some_and(|s| close_bracket.is_some_and(|b| s < b)) {
            return None;
        }
    }
    let has_dotted_host_port = starts_with_dotted_host_and_digits(pre);
    let mut single_label_match: Option<usize> = None;
    for (at_pos, _) in pre.rmatch_indices('@') {
        let after_at = &pre[at_pos + 1..];
        let host_end = after_at.find(['/', '\\']).unwrap_or(after_at.len());
        let host_candidate = &after_at[..host_end];
        let valid_chars = !host_candidate.is_empty()
            && host_candidate
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b':' | b'[' | b']'));
        if !valid_chars {
            continue;
        }
        let dotted_or_port_host = host_candidate.contains('.')
            || host_candidate.contains(':')
            || host_candidate.eq_ignore_ascii_case("localhost");
        if dotted_or_port_host {
            return Some(at_pos);
        }
        if single_label_match.is_none()
            && !has_dotted_host_port
            && pre[..at_pos].contains(':')
            && !pre[..at_pos].ends_with(['/', '\\'])
            && !host_candidate.starts_with('-')
            && !host_candidate.ends_with('-')
        {
            single_label_match = Some(at_pos);
        }
    }
    single_label_match
}

/// Splits a matrix segment on literal `;` or percent-encoded `%3B`/`%3b`, recording
/// whether each entry was preceded by an encoded `%3B` delimiter.
fn split_matrix_entries(segment: &str) -> Vec<(&str, bool, &'static str)> {
    let bytes = segment.as_bytes();
    let mut entries = Vec::new();
    let mut start = 0;
    let mut i = 0;
    let mut prev_encoded = false;
    let mut prev_sep: &'static str = "";
    while i < bytes.len() {
        if bytes[i] == b';' {
            entries.push((&segment[start..i], prev_encoded, prev_sep));
            prev_encoded = false;
            prev_sep = ";";
            i += 1;
            start = i;
            continue;
        }
        if i + 2 < bytes.len()
            && bytes[i] == b'%'
            && bytes[i + 1] == b'3'
            && matches!(bytes[i + 2], b'b' | b'B')
        {
            entries.push((&segment[start..i], prev_encoded, prev_sep));
            prev_encoded = true;
            prev_sep = "%3B";
            i += 3;
            start = i;
            continue;
        }
        i += 1;
    }
    entries.push((&segment[start..], prev_encoded, prev_sep));
    entries
}

/// Splits a matrix entry on its first literal `=` or percent-encoded `%3D`/`%3d`,
/// keeping the raw value bytes intact.
fn split_first_matrix_eq(entry: &str) -> Option<(&str, &str)> {
    let bytes = entry.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'=' {
            return Some((&entry[..i], &entry[i + 1..]));
        }
        if i + 2 < bytes.len()
            && bytes[i] == b'%'
            && bytes[i + 1] == b'3'
            && matches!(bytes[i + 2], b'd' | b'D')
        {
            return Some((&entry[..i], &entry[i + 3..]));
        }
        i += 1;
    }
    None
}

enum MatrixMode<'a> {
    Redact,
    StripSensitive,
    CollectSecrets(&'a mut Vec<String>),
}

fn process_matrix_segment<'a>(segment: &'a str, mut mode: MatrixMode<'_>) -> Cow<'a, str> {
    let has_any = segment.contains(';')
        || segment.contains('=')
        || segment
            .as_bytes()
            .windows(3)
            .any(|w| w[0] == b'%' && w[1] == b'3' && matches!(w[2], b'b' | b'B' | b'd' | b'D'));
    if !has_any {
        let dec_seg = percent_decode_ascii(segment);
        let is_token = has_sensitive_token_prefix(segment)
            || (matches!(dec_seg, Cow::Owned(_)) && has_sensitive_token_prefix(&dec_seg));
        if is_token {
            return match mode {
                MatrixMode::CollectSecrets(out_secrets) => {
                    push_secret_if_meaningful(out_secrets, segment);
                    if matches!(dec_seg, Cow::Owned(_)) {
                        push_secret_if_meaningful(out_secrets, &dec_seg);
                    }
                    Cow::Borrowed(segment)
                }
                MatrixMode::Redact => Cow::Owned("[REDACTED]".to_string()),
                MatrixMode::StripSensitive => Cow::Owned(String::new()),
            };
        }
        return Cow::Borrowed(segment);
    }

    let entries = split_matrix_entries(segment);
    let mut changed = false;
    let mut out = String::with_capacity(segment.len());
    let mut idx = 0;
    while idx < entries.len() {
        let (raw_part, _was_encoded, sep_before) = entries[idx];
        if let Some((k, v_first)) = split_first_matrix_eq(raw_part) {
            let dec_k = percent_decode_ascii(k);
            // Fold continuation chunks separated only by `%3B` that lack their own `=`/`%3D`
            // so opaque secrets containing `%3B` (e.g. `api_key=abc%3Bdef123`) stay whole.
            let mut end_idx = idx;
            let mut raw_v_end = raw_part.as_ptr() as usize + raw_part.len();
            while end_idx + 1 < entries.len() {
                let (next_part, next_encoded, _) = entries[end_idx + 1];
                if next_encoded && split_first_matrix_eq(next_part).is_none() {
                    end_idx += 1;
                    raw_v_end = next_part.as_ptr() as usize + next_part.len();
                } else {
                    break;
                }
            }
            let raw_v_start = v_first.as_ptr() as usize - segment.as_ptr() as usize;
            let raw_v = &segment[raw_v_start..(raw_v_end - segment.as_ptr() as usize)];
            let dec_v = percent_decode_ascii(raw_v);
            if query_pair_is_sensitive(&dec_k, &dec_v) {
                match &mut mode {
                    MatrixMode::CollectSecrets(out_secrets) => {
                        push_secret_if_meaningful(out_secrets, raw_v);
                        push_secret_if_meaningful(out_secrets, &dec_v);
                    }
                    MatrixMode::Redact => {
                        changed = true;
                        out.push_str(sep_before);
                        out.push_str(k);
                        out.push_str("=[REDACTED]");
                    }
                    MatrixMode::StripSensitive => {
                        changed = true;
                    }
                }
                idx = end_idx + 1;
                continue;
            }
        } else {
            let dec_part = percent_decode_ascii(raw_part);
            let is_token = has_sensitive_token_prefix(raw_part)
                || (matches!(dec_part, Cow::Owned(_)) && has_sensitive_token_prefix(&dec_part));
            if is_token {
                match &mut mode {
                    MatrixMode::CollectSecrets(out_secrets) => {
                        push_secret_if_meaningful(out_secrets, raw_part);
                        if matches!(dec_part, Cow::Owned(_)) {
                            push_secret_if_meaningful(out_secrets, &dec_part);
                        }
                    }
                    MatrixMode::Redact => {
                        changed = true;
                        out.push_str(sep_before);
                        out.push_str("[REDACTED]");
                    }
                    MatrixMode::StripSensitive => {
                        changed = true;
                    }
                }
                idx += 1;
                continue;
            }
        }
        if !matches!(mode, MatrixMode::CollectSecrets(_)) {
            if !(matches!(mode, MatrixMode::StripSensitive) && changed && out.is_empty()) {
                out.push_str(sep_before);
            }
            out.push_str(raw_part);
        }
        idx += 1;
    }

    if changed {
        Cow::Owned(out)
    } else {
        Cow::Borrowed(segment)
    }
}

fn scrub_matrix_segment(segment: &str) -> Cow<'_, str> {
    process_matrix_segment(segment, MatrixMode::Redact)
}

fn scrub_path_with_mode(path: &str, strip: bool) -> Cow<'_, str> {
    if !path.contains(';')
        && !path.contains('=')
        && !path.contains('%')
        && !path.contains("eyJ")
        && !sensitive_token_regex().is_match(path)
    {
        return Cow::Borrowed(path);
    }
    let mut changed = false;
    let mut out = String::with_capacity(path.len());
    for chunk in path.split_inclusive(['/', '\\']) {
        let (seg, sep) = match chunk.as_bytes().last().copied() {
            Some(b'/') => (&chunk[..chunk.len() - 1], "/"),
            Some(b'\\') => (&chunk[..chunk.len() - 1], "\\"),
            _ => (chunk, ""),
        };
        let mode = if strip {
            MatrixMode::StripSensitive
        } else {
            MatrixMode::Redact
        };
        let scrubbed = process_matrix_segment(seg, mode);
        if matches!(scrubbed, Cow::Owned(_)) {
            changed = true;
        }
        out.push_str(&scrubbed);
        out.push_str(sep);
    }
    if changed {
        Cow::Owned(out)
    } else {
        Cow::Borrowed(path)
    }
}

fn scrub_matrix_params_in_path(path: &str) -> Cow<'_, str> {
    scrub_path_with_mode(path, false)
}

pub(crate) fn strip_sensitive_matrix_params_in_path(path: &str) -> Cow<'_, str> {
    scrub_path_with_mode(path, true)
}

fn push_secret_if_meaningful(secrets: &mut Vec<String>, val: &str) {
    let trimmed = val.trim();
    if trimmed.len() >= 4 || has_sensitive_token_prefix(trimmed) {
        secrets.push(trimmed.to_string());
    }
}

fn collect_matrix_secrets_from_path(path: &str, secrets: &mut Vec<String>) {
    for segment in path.split(['/', '\\']) {
        let _ = process_matrix_segment(segment, MatrixMode::CollectSecrets(secrets));
    }
}

fn collect_delimited_kv_secrets(tail: &str, secrets: &mut Vec<String>) {
    for pair in tail.split(['&', ';', '#']) {
        if let Some((k, v)) = pair.split_once('=') {
            let dec_k = percent_decode(k);
            let dec_v = percent_decode(v);
            if query_pair_is_sensitive(&dec_k, &dec_v) {
                push_secret_if_meaningful(secrets, v);
                push_secret_if_meaningful(secrets, &dec_v);
            }
        }
    }
}

/// Collects credential-bearing values from a URL (parsed or unparseable) for error redaction.
pub(crate) fn collect_url_secrets(raw_url: &str, secrets: &mut Vec<String>) {
    let trimmed = raw_url.trim();
    if let Ok(parsed) = reqwest::Url::parse(trimmed) {
        if !parsed.username().is_empty() {
            let u = parsed.username();
            push_secret_if_meaningful(secrets, u);
            push_secret_if_meaningful(secrets, &percent_decode_ascii(u));
        }
        if let Some(p) = parsed.password() {
            push_secret_if_meaningful(secrets, p);
            push_secret_if_meaningful(secrets, &percent_decode_ascii(p));
        }
        for (k, v) in parsed.query_pairs() {
            let vt = v.trim();
            if query_pair_is_sensitive(&k, vt) {
                push_secret_if_meaningful(secrets, vt);
            }
        }
        if let Some(raw_q) = parsed.query() {
            collect_delimited_kv_secrets(raw_q, secrets);
        }
        if let Some(frag) = parsed.fragment() {
            collect_delimited_kv_secrets(frag, secrets);
        }
        collect_matrix_secrets_from_path(parsed.path(), secrets);
        return;
    }
    let (without_frag_query, rest_after_q) = match trimmed.split_once(['?', '#']) {
        Some((head, tail)) => (head, Some(tail)),
        None => (trimmed, None),
    };
    if let Some((_, rest)) = without_frag_query.split_once("://") {
        if let Some(at_pos) = find_unparseable_userinfo_end(rest) {
            let userinfo = &rest[..at_pos];
            if let Some((u, p)) = userinfo.split_once(':') {
                push_secret_if_meaningful(secrets, u);
                push_secret_if_meaningful(secrets, &percent_decode_ascii(u));
                push_secret_if_meaningful(secrets, p);
                push_secret_if_meaningful(secrets, &percent_decode_ascii(p));
            } else {
                push_secret_if_meaningful(secrets, userinfo);
                push_secret_if_meaningful(secrets, &percent_decode_ascii(userinfo));
            }
            let after_at = &rest[at_pos + 1..];
            if let Some(path_start) = after_at.find(['/', '\\']) {
                collect_matrix_secrets_from_path(&after_at[path_start..], secrets);
            }
        } else if let Some(path_start) = rest.find(['/', '\\']) {
            collect_matrix_secrets_from_path(&rest[path_start..], secrets);
        }
    }
    if let Some(tail) = rest_after_q {
        collect_delimited_kv_secrets(tail, secrets);
    }
}

/// Strips credentials, sensitive matrix params, query parameters, and fragments from a URL before including it in errors.
pub fn sanitize_url_for_error(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Ok(mut parsed) = reqwest::Url::parse(trimmed) {
        let _ = parsed.set_username("");
        let _ = parsed.set_password(None);
        parsed.set_query(None);
        parsed.set_fragment(None);
        if let Cow::Owned(clean_path) = scrub_matrix_params_in_path(parsed.path()) {
            parsed.set_path(&clean_path);
        }
        return parsed.into();
    }
    let without_frag_query = trimmed.split(['?', '#']).next().unwrap_or(trimmed);
    if let Some((scheme, rest)) = without_frag_query.split_once("://") {
        let host_and_path = if let Some(at_pos) = find_unparseable_userinfo_end(rest) {
            &rest[at_pos + 1..]
        } else {
            rest
        };
        let clean = match host_and_path.find(['/', '\\']) {
            Some(idx) => {
                let path = scrub_matrix_params_in_path(&host_and_path[idx..]);
                format!("{}{path}", &host_and_path[..idx])
            }
            None => host_and_path.to_string(),
        };
        format!("{scheme}://{clean}")
    } else {
        without_frag_query.to_string()
    }
}

pub(crate) fn non_empty_trimmed(val: Option<&str>) -> Option<String> {
    val.map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

pub(crate) fn is_always_blocked_transport_header(name: &str) -> bool {
    matches!(
        name.trim().to_ascii_lowercase().as_str(),
        "host"
            | "content-length"
            | "transfer-encoding"
            | "connection"
            | "upgrade"
            | "te"
            | "proxy-authorization"
            | "expect"
    )
}

pub(crate) fn is_protected_transport_header(name: &str) -> bool {
    is_always_blocked_transport_header(name)
        || matches!(
            name.trim().to_ascii_lowercase().as_str(),
            "accept" | "content-type" | "anthropic-version"
        )
}

pub(crate) fn insert_custom_headers(
    header_map: &mut reqwest::header::HeaderMap,
    headers: Option<&std::collections::HashMap<String, String>>,
) -> Result<(), String> {
    insert_custom_headers_inner(header_map, headers, false)
}

pub(crate) fn insert_custom_headers_protected(
    header_map: &mut reqwest::header::HeaderMap,
    headers: Option<&std::collections::HashMap<String, String>>,
) -> Result<(), String> {
    insert_custom_headers_inner(header_map, headers, true)
}

fn insert_custom_headers_inner(
    header_map: &mut reqwest::header::HeaderMap,
    headers: Option<&std::collections::HashMap<String, String>>,
    protect_transport: bool,
) -> Result<(), String> {
    if let Some(map) = headers {
        let mut entries: Vec<(&str, &str)> =
            map.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
        entries.sort_unstable_by(|a, b| a.0.cmp(b.0));
        for (k, v) in entries {
            if is_always_blocked_transport_header(k)
                || (protect_transport && is_protected_transport_header(k))
            {
                continue;
            }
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
    let host_ok = url.host_str().is_some_and(|h| {
        let c = clean_host(h);
        !c.is_empty() && c != "." && c != ".."
    });
    if !host_ok {
        return Err("URL is missing a valid host".to_string());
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
        parsed.set_fragment(None);
        if parsed.query().is_none() {
            return parsed.as_str().trim_end_matches('/').to_string();
        }
        return parsed.to_string();
    }

    let fallback_base = raw.split('#').next().unwrap_or(raw).trim_end_matches('/');
    let extra: Vec<&str> = extra_segments
        .iter()
        .map(|s| s.trim_matches('/'))
        .filter(|s| !s.is_empty())
        .collect();
    if extra.is_empty() {
        fallback_base.to_string()
    } else {
        format!("{fallback_base}/{}", extra.join("/"))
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

/// Percent-encodes raw bytes per RFC 3986 unreserved characters (`A-Z a-z 0-9 - _ . ~`).
pub(crate) fn percent_encode_bytes(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(bytes.len());
    for &b in bytes {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push('%');
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0f) as usize] as char);
        }
    }
    out
}

/// Percent-encodes a UTF-8 string per RFC 3986.
pub fn percent_encode(s: &str) -> String {
    percent_encode_bytes(s.as_bytes())
}

fn percent_decode_inner(s: &str, plus_as_space: bool) -> String {
    let mut out = Vec::with_capacity(s.len());
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' if plus_as_space => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                let hi = (bytes[i + 1] as char).to_digit(16);
                let lo = (bytes[i + 2] as char).to_digit(16);
                if let (Some(h), Some(l)) = (hi, lo) {
                    out.push(((h << 4) | l) as u8);
                    i += 3;
                } else {
                    out.push(b'%');
                    i += 1;
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Percent-decodes a query component (`+` decoded as space, `%XX` decoded as raw bytes).
pub fn percent_decode(s: &str) -> String {
    percent_decode_inner(s, true)
}

/// Single source of truth for token-shaped credential regex matching used by both
/// error redaction (`retry.rs`) and URL secret screening (`http_safety.rs`).
pub(crate) fn sensitive_token_regex() -> &'static regex::Regex {
    #[expect(clippy::expect_used, reason = "compile-time constant regex")]
    static TOKEN_SHAPED: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(
            r"(?:\bsk-[A-Za-z0-9_-]{8,}|\bxai-[A-Za-z0-9_-]{8,}|\bgsk_[A-Za-z0-9_-]{11,}|\bfw_[A-Za-z0-9_-]{11,}|\bcsk-[A-Za-z0-9_-]{11,}|\bpplx-[A-Za-z0-9_-]{11,}|\bhf_[A-Za-z0-9_-]{11,}|AIza[0-9A-Za-z_-]{20,}|ya29\.[A-Za-z0-9._-]{10,}|gh[pousr]_[A-Za-z0-9_]{6,}|github_pat_[A-Za-z0-9_]{20,}|glpat-[A-Za-z0-9_-]{16,}|gloas-[A-Za-z0-9_-]{16,}|glrt-[A-Za-z0-9_-]{16,}|npm_[A-Za-z0-9]{24,}|pypi-[A-Za-z0-9_-]{32,}|dop_v1_[0-9a-fA-F]{32,}|doo_v1_[0-9a-fA-F]{32,}|whsec_[A-Za-z0-9_-]{16,}|[sr]k_live_[A-Za-z0-9_-]{16,}|xox[bpsa]-[A-Za-z0-9_-]{15,}|SG\.[A-Za-z0-9_-]{16,}\.[A-Za-z0-9_-]{16,}|(?:AKIA|ASIA)[0-9A-Z]{16}|ABSK[A-Za-z0-9+/=_-]{16,}|bedrock-api-key-[A-Za-z0-9+/=_-]{10,}|eyJ[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{10,})",
        )
        .expect("valid token-shaped regex")
    });
    &TOKEN_SHAPED
}

fn has_sensitive_key_suffix(s: &str) -> bool {
    if s.len() < 5 {
        return false;
    }
    match s.as_bytes()[s.len() - 1] {
        b'n' => s.ends_with("token"),
        b't' => s.ends_with("secret"),
        b'd' => s.ends_with("password") || s.ends_with("passwd") || s.ends_with("accesskeyid"),
        b'e' => s.ends_with("signature"),
        b'l' => s.ends_with("credential"),
        b'y' => {
            s.ends_with("apikey")
                || s.ends_with("accesskey")
                || s.ends_with("secretkey")
                || s.ends_with("authkey")
                || s.ends_with("privatekey")
        }
        _ => false,
    }
}

pub(crate) fn has_sensitive_token_prefix(raw: &str) -> bool {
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
    (candidate.starts_with("eyJ") && candidate.len() >= 12)
        || sensitive_token_regex().is_match(candidate)
}

pub(crate) fn percent_decode_ascii(input: &str) -> Cow<'_, str> {
    if !input.contains('%') {
        return Cow::Borrowed(input);
    }
    Cow::Owned(percent_decode_inner(input, false))
}

pub(crate) fn query_pair_is_sensitive(key: &str, value: &str) -> bool {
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
                if query_pair_is_sensitive(key, value) || has_sensitive_token_prefix(key) {
                    return true;
                }
            }
        } else {
            for (key, value) in url.query_pairs() {
                if query_pair_is_sensitive(&key, &value) || has_sensitive_token_prefix(&key) {
                    return true;
                }
            }
        }
    }
    if let Some(raw_frag) = url.fragment() {
        for piece in raw_frag.split(['&', ';', '/', '?']) {
            if piece.is_empty() {
                continue;
            }
            let (raw_key, raw_val) = piece.split_once('=').unwrap_or((piece, ""));
            let key = percent_decode(raw_key);
            let value = percent_decode(raw_val);
            if query_pair_is_sensitive(&key, &value) {
                return true;
            }
            let decoded_piece = percent_decode(piece);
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
            let decoded_seg = percent_decode_ascii(segment);
            if matches!(decoded_seg, Cow::Owned(_)) && has_sensitive_token_prefix(&decoded_seg) {
                return true;
            }
            if matches!(scrub_matrix_segment(segment), Cow::Owned(_)) {
                return true;
            }
        }
    }
    false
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
    fn check_url_host_policy_rejects_dot_host() {
        let dot_host = reqwest::Url::parse("http://./").unwrap();
        assert_eq!(normalized_url_host(&dot_host), None);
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
            let _lock = crate::test_env::ENV_MUTEX.lock().await;
            let _g1 = crate::test_env::EnvVarGuard::set("HTTP_PROXY", &proxy_url);
            let _g2 = crate::test_env::EnvVarGuard::set("http_proxy", &proxy_url);
            let _g3 = crate::test_env::EnvVarGuard::set("ALL_PROXY", &proxy_url);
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

        // sanitize_url_for_error preserves '@' in unparseable path and legitimate @-paths,
        // while stripping '/' / '\' passwords and matrix params.
        assert_eq!(
            sanitize_url_for_error("http://[::1/foo/@bar"),
            "http://[::1/foo/@bar"
        );
        assert_eq!(
            sanitize_url_for_error("https://example.com/users/@alice"),
            "https://example.com/users/@alice"
        );
        let slash_pw = sanitize_url_for_error("http://user:my/pass@127.0.0.1/v1");
        assert!(!slash_pw.contains("my/pass"), "{slash_pw}");
        assert!(slash_pw.contains("127.0.0.1/v1"), "{slash_pw}");
        let backslash_pw = sanitize_url_for_error("http://user:my\\pass@127.0.0.1/v1");
        assert!(!backslash_pw.contains("pass"), "{backslash_pw}");
        let mat_raw = sanitize_url_for_error("https://example.com/p;api_key=opaque_secret_123");
        assert!(!mat_raw.contains("opaque_secret_123"), "{mat_raw}");
        let mat_enc = sanitize_url_for_error("https://example.com/p%3Bapi_key%3Dopaque_secret_456");
        assert!(!mat_enc.contains("opaque_secret_456"), "{mat_enc}");
        let mut url_secs = Vec::new();
        collect_url_secrets("http://user:my/pass@127.0.0.1/v1?api_key=qsecret_123&auth=1", &mut url_secs);
        assert!(url_secs.iter().any(|s| s == "my/pass"), "{url_secs:?}");
        assert!(url_secs.iter().any(|s| s == "qsecret_123"), "{url_secs:?}");
        assert!(!url_secs.iter().any(|s| s == "1"), "short value must be skipped: {url_secs:?}");
    }

    #[test]
    fn http_safety_wave2_fixes_dot_host_token_shapes_headers_and_matrix_params() {
        // 1. Rejects dot hosts.
        assert!(normalize_and_validate_http_url("http://./").is_err());
        assert!(normalize_and_validate_http_url("http://../").is_err());

        // 2. No false positive on benign doc paths like /sk-intro, /hf_guide, /npm_install.
        for benign in [
            "https://docs.example.com/sk-intro",
            "https://docs.example.com/hf_guide",
            "https://docs.example.com/npm_install",
        ] {
            let u = reqwest::Url::parse(benign).unwrap();
            assert!(!url_contains_potential_secret(&u), "false positive on {benign}");
        }

        // 3. Matrix params & access_key_id detected.
        let matrix = reqwest::Url::parse("https://example.com/p;api_key=abc").unwrap();
        assert!(url_contains_potential_secret(&matrix));
        let aws = reqwest::Url::parse("https://example.com/?aws_access_key_id=123").unwrap();
        assert!(url_contains_potential_secret(&aws));
        let path_plus =
            reqwest::Url::parse("https://example.com/bedrock-api-key-abcdef+ghijk%3D").unwrap();
        assert!(url_contains_potential_secret(&path_plus));
        let enc_matrix = reqwest::Url::parse("https://example.com/p%3Bapi_key%3Dabc").unwrap();
        assert!(url_contains_potential_secret(&enc_matrix));

        // 4. insert_custom_headers always blocks transport/hop-by-hop headers.
        let mut hm = reqwest::header::HeaderMap::new();
        let custom = std::collections::HashMap::from([
            ("Host".to_string(), "evil.example".to_string()),
            ("Content-Length".to_string(), "999".to_string()),
            ("Transfer-Encoding".to_string(), "chunked".to_string()),
            ("Connection".to_string(), "keep-alive".to_string()),
            ("Proxy-Authorization".to_string(), "Basic x".to_string()),
            ("X-Custom".to_string(), "ok".to_string()),
        ]);
        insert_custom_headers(&mut hm, Some(&custom)).unwrap();
        assert!(hm.get("host").is_none());
        assert!(hm.get("content-length").is_none());
        assert!(hm.get("transfer-encoding").is_none());
        assert!(hm.get("connection").is_none());
        assert!(hm.get("proxy-authorization").is_none());
        assert_eq!(hm.get("x-custom").and_then(|v| v.to_str().ok()), Some("ok"));

        // 5. append_endpoint_segments_preserving_query strips #fragment.
        assert_eq!(
            append_endpoint_segments_preserving_query(
                "https://proxy.example.com/v1#frag",
                "https://api.openai.com/v1",
                &["chat", "completions"],
            ),
            "https://proxy.example.com/v1/chat/completions"
        );

        // 6. Mixed literal/encoded matrix delimiters & unparseable URL with `/` password + path `@`.
        for mixed in [
            "https://example.com/p;api_key%3Dopaque_secret",
            "https://example.com/p%3Bapi_key%3Dopaque_secret;v=1",
            "https://example.com/p;a=1%3Bapi_key%3Dopaque_secret",
        ] {
            let clean = sanitize_url_for_error(mixed);
            assert!(
                !clean.contains("opaque_secret"),
                "mixed matrix param leaked in {mixed} -> {clean}"
            );
            let parsed = reqwest::Url::parse(mixed).unwrap();
            assert!(
                url_contains_potential_secret(&parsed),
                "url_contains_potential_secret missed {mixed}"
            );
            let mut secrets = Vec::new();
            collect_url_secrets(mixed, &mut secrets);
            assert!(
                secrets.iter().any(|s| s == "opaque_secret"),
                "collect_url_secrets missed {mixed}: {secrets:?}"
            );
        }
        let pass_and_at = "http://user:my/pass@127.0.0.1/users/@alice";
        let clean_pass_at = sanitize_url_for_error(pass_and_at);
        assert!(
            !clean_pass_at.contains("my/pass"),
            "password leaked: {clean_pass_at}"
        );
        assert!(
            clean_pass_at.contains("127.0.0.1/users/@alice"),
            "host/path damaged: {clean_pass_at}"
        );
        let mut raw_q_secrets = Vec::new();
        collect_url_secrets(
            "https://example.com/v1?api_key=tok%2Fsecret%2B1",
            &mut raw_q_secrets,
        );
        assert!(raw_q_secrets.iter().any(|s| s == "tok%2Fsecret%2B1"), "{raw_q_secrets:?}");
        assert!(raw_q_secrets.iter().any(|s| s == "tok/secret+1"), "{raw_q_secrets:?}");

        let bs_matrix = r"http://[::1\foo;x=1\api_key=secret123";
        let clean_bs = sanitize_url_for_error(bs_matrix);
        assert!(
            !clean_bs.contains("secret123"),
            "backslash matrix secret leaked: {clean_bs}"
        );
        assert!(
            clean_bs.contains(r"x=1\api_key=[REDACTED]"),
            "backslash delimiter or non-secret damaged: {clean_bs}"
        );
        let bs_trailing = r"http://[::1\p;api_key=secret123\next";
        let clean_bs_trailing = sanitize_url_for_error(bs_trailing);
        assert!(
            clean_bs_trailing.ends_with(r"\next") && !clean_bs_trailing.contains("secret123"),
            "backslash segment boundary wrong: {clean_bs_trailing}"
        );

        // 7. Single-label host with `/` password, invalid port + `@alice`, `%3B`/`%3D` inside secret value, and parsed fragment secrets.
        let single_label = "http://user:my/pass@my-internal-host/v1";
        let clean_single = sanitize_url_for_error(single_label);
        assert!(!clean_single.contains("my/pass"), "{clean_single}");
        assert!(clean_single.contains("my-internal-host/v1"), "{clean_single}");

        let bad_port_at = "http://example.com:99999/users/@alice";
        assert_eq!(sanitize_url_for_error(bad_port_at), bad_port_at);

        let enc_semi_val = "https://example.com/p;api_key=abc%3Bdef123";
        let clean_semi_val = sanitize_url_for_error(enc_semi_val);
        assert!(!clean_semi_val.contains("abc") && !clean_semi_val.contains("def123"), "{clean_semi_val}");
        let mut semi_secrets = Vec::new();
        collect_url_secrets(enc_semi_val, &mut semi_secrets);
        assert!(semi_secrets.iter().any(|s| s == "abc%3Bdef123"), "{semi_secrets:?}");
        assert!(semi_secrets.iter().any(|s| s == "abc;def123"), "{semi_secrets:?}");

        let enc_eq_val = "https://example.com/p;api_key=tok%3Dsecret";
        let mut eq_secrets = Vec::new();
        collect_url_secrets(enc_eq_val, &mut eq_secrets);
        assert!(eq_secrets.iter().any(|s| s == "tok%3Dsecret"), "{eq_secrets:?}");
        assert!(eq_secrets.iter().any(|s| s == "tok=secret"), "{eq_secrets:?}");

        let mut frag_secrets = Vec::new();
        collect_url_secrets("https://example.com/v1#api_key=fragsecret99", &mut frag_secrets);
        assert!(frag_secrets.iter().any(|s| s == "fragsecret99"), "{frag_secrets:?}");
    }

    #[test]
    fn bare_query_tokens_raw_path_tokens_matrix_strip_and_fqdn_host() {
        for raw in [
            "https://example.com/v1?sk-ant-1234567890",
            "https://example.com/v1?sk%2Dant-1234567890",
        ] {
            let url = reqwest::Url::parse(raw).unwrap();
            assert!(
                url_contains_potential_secret(&url),
                "expected bare query token detection for {raw}"
            );
        }
        assert!(
            !url_contains_potential_secret(&reqwest::Url::parse("https://example.com/v1?verbose").unwrap())
        );

        for raw in [
            "https://example.com/v1/sk-ant-1234567890",
            "https://example.com/v1/sk%2Dant-1234567890",
            "https://example.com/v1/eyJhbGciOiJIUzI1NiJ9",
            "https://example.com/v1;sk-ant-1234567890",
        ] {
            let scrubbed = sanitize_url_for_error(raw);
            assert!(
                !scrubbed.contains("1234567890") && !scrubbed.contains("eyJhbGciOiJIUzI1NiJ9"),
                "raw path token leaked in {scrubbed} from {raw}"
            );
        }
        assert_eq!(
            sanitize_url_for_error("https://example.com/v1/models"),
            "https://example.com/v1/models"
        );
        assert_eq!(
            strip_sensitive_matrix_params_in_path("/v1;api_key=secret123/models").as_ref(),
            "/v1/models"
        );
        assert_eq!(
            strip_sensitive_matrix_params_in_path("/v1;foo=bar;api_key=secret123").as_ref(),
            "/v1;foo=bar"
        );
        assert_eq!(
            strip_sensitive_matrix_params_in_path("/v1;api_key=secret123;foo=bar").as_ref(),
            "/v1;foo=bar"
        );

        let fqdn = reqwest::Url::parse("https://api.anthropic.com./").unwrap();
        assert_eq!(normalized_url_host(&fqdn).as_deref(), Some("api.anthropic.com"));
    }
}
