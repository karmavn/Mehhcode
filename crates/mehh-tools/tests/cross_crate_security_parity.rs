use std::net::IpAddr;

#[test]
fn ipv6_and_ipv4_ssrf_classification_matches_between_ai_and_sandbox() {
    let matrix = [
        "1.1.1.1",
        "8.8.8.8",
        "127.0.0.1",
        "10.0.0.1",
        "172.16.0.1",
        "192.168.1.1",
        "100.64.0.1",
        "169.254.169.254",
        "100.100.100.200",
        "192.0.0.192",
        "0.0.0.0",
        "224.0.0.1",
        "192.0.2.1",
        "198.18.0.1",
        "240.0.0.1",
        "::ffff:1.1.1.1",
        "::ffff:127.0.0.1",
        "::1",
        "::",
        "64:ff9b::1.1.1.1",
        "64:ff9b:1::1",
        "2002:0101:0101::1",
        "2001:0000::1",
        "2001:10::1",
        "2001:20::1",
        "2001:2::1",
        "2001:db8::1",
        "3fff::1",
        "3ffe::1",
        "2001:4860::5efe:127.0.0.1",
        "2001:4860::5efe:1.1.1.1",
        "fc00::1",
        "4000::1",
        "8000::1",
        "2606:4700:4700::1111",
    ];
    assert!(matrix.len() >= 25);
    for raw in matrix {
        let ip: IpAddr = raw.parse().unwrap();
        let ai_allowed = !mehh_ai::http_safety::is_private_or_local_ip(ip);
        let sandbox_allowed = mehh_sandbox::default_public_ip_allowed(ip);
        assert_eq!(
            ai_allowed, sandbox_allowed,
            "SSRF classification mismatch for {raw}: ai_allowed={ai_allowed} sandbox_allowed={sandbox_allowed}"
        );
    }
}

#[test]
fn secret_prefix_redaction_matches_between_ai_and_sandbox() {
    let tokens = [
        "sk-ant-abcdefghijklmnop",
        "sk-proj-abcdefghijklmnop",
        "sk_live_abcdefghijklmnop",
        "rk_live_abcdefghijklmnop",
        "whsec_abcdefghijklmnop",
        "github_pat_abcdefghijklmnopqrst",
        "ghp_abcdefghijklmnopqrst",
        "gho_abcdefghijklmnopqrst",
        "ghu_abcdefghijklmnopqrst",
        "ghs_abcdefghijklmnopqrst",
        "ghr_abcdefghijklmnopqrst",
        "glpat-abcdefghijklmnop",
        "gloas-abcdefghijklmnop",
        "glrt-abcdefghijklmnop",
        "npm_abcdefghijklmnopqrstuvwx",
        "pypi-abcdefghijklmnopqrstuvwxyzABCDEF",
        "dop_v1_0123456789abcdef0123456789abcdef",
        "doo_v1_0123456789abcdef0123456789abcdef",
        "xoxb-abcdefghijklmno",
        "xoxp-abcdefghijklmno",
        "xoxs-abcdefghijklmno",
        "xoxa-abcdefghijklmno",
        "AIzaSyA1234567890abcdefghijklmnopQR",
        "hf_abcdefghijklmnopqrst",
        "gsk_abcdefghijklmnopqrst",
        "xai-abcdefgh",
        "fw_abcdefghijkl",
        "csk-abcdefghijkl",
        "pplx-abcdefghijkl",
        "AKIAIOSFODNN7EXAMPLE",
        "ASIAIOSFODNN7EXAMPLE",
        "ABSKabc+def/ghi=123456",
        "bedrock-api-key-abc+def/ghi=1234",
        "ya29.abcdefghijklmnopqrst",
        "SG.abcdefghijklmnop.abcdefghijklmnop",
        "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.signaturePart12345",
    ];
    assert!(tokens.len() >= 36);
    for token in tokens {
        let expected_placeholder = if token.starts_with("eyJ") {
            "[REDACTED:jwt]"
        } else {
            "[REDACTED:api_key]"
        };
        let (redacted, summary) = mehh_sandbox::redact_secrets(token);
        assert!(summary.count > 0, "sandbox did not redact {token}");
        assert_eq!(
            redacted, expected_placeholder,
            "sandbox redaction mismatch for {token}"
        );

        let url = if token.contains('/') {
            let encoded = token
                .replace('%', "%25")
                .replace('+', "%2B")
                .replace('/', "%2F")
                .replace('=', "%3D");
            reqwest::Url::parse(&format!("https://example.com/?k={encoded}")).unwrap()
        } else {
            reqwest::Url::parse(&format!("https://example.com/{token}")).unwrap()
        };
        assert!(
            mehh_ai::http_safety::url_contains_potential_secret(&url),
            "AI URL secret check missed {token}: {url}"
        );
    }
    let non_secret = reqwest::Url::parse("https://example.com/SG.pdf").unwrap();
    assert!(
        !mehh_ai::http_safety::url_contains_potential_secret(&non_secret),
        "SG.pdf path must not be flagged as secret"
    );
}
