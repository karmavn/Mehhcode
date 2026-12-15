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
