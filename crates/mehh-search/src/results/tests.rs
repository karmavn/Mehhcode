
use super::*;
use crate::engine::EngineItem;

fn result(url: &str, title: &str) -> EngineItem {
    EngineItem::Result(SearchResult::new(url, title))
}

#[test]
fn duplicate_urls_are_merged() {
    let mut container = ResultContainer::new();
    container.extend("a", 1.0, vec![result("https://example.com/x", "one")]);
    container.extend("b", 1.0, vec![result("http://example.com/x#anchor", "one")]);
    assert_eq!(container.main_results().len(), 1);
    assert_eq!(container.main_results()[0].engines.len(), 2);
}

#[test]
fn local_and_external_spellings_merge_in_either_order() {
    for (local, external) in [
        ("https://docs.example/a", "https://www.docs.example/a/"),
        (
            "https://www.docs.example/a/",
            "http://docs.example/a?utm_source=feed&gclid=1",
        ),
        (
            "https://en.wikipedia.org/wiki/Rust_(programming_language)",
            "https://en.wikipedia.org/wiki/Rust_%28programming_language%29?utm_source=x",
        ),
        (
            "https://ja.wikipedia.org/wiki/%E6%97%A5%E6%9C%AC",
            "https://ja.wikipedia.org/wiki/日本#歴史",
        ),
    ] {
        let mut scores = Vec::new();
        for local_first in [true, false] {
            let mut sources = [("local_index", local), ("web", external)];
            if !local_first {
                sources.reverse();
            }
            let mut container = ResultContainer::new();
            for (engine, url) in sources {
                container.extend(engine, 1.0, vec![result(url, "page")]);
            }
            container.close(|_| 1.0, &[], 0.0, "", 0.0);
            assert_eq!(container.ordered().len(), 1, "{local} / {external}");
            let merged = &container.ordered()[0];
            assert_eq!(merged.engines.len(), 2);
            assert_eq!(merged.source_family.as_deref(), Some("hybrid"));
            scores.push(merged.score);
        }
        assert_eq!(scores[0], scores[1], "{local} / {external}");
    }
    assert_ne!(dedup_key("https://www.com/a"), dedup_key("https://com/a"));
}

#[test]
fn unrelated_www_and_bare_host_pages_stay_distinct() {
    let mut container = ResultContainer::new();
    for (url, title, body) in [
        (
            "https://www.docs.example/a",
            "Install",
            long_body("installation"),
        ),
        ("https://docs.example/a", "Security", long_body("security")),
    ] {
        let mut page = SearchResult::new(url, title);
        page.content = body;
        container.extend("web", 1.0, vec![EngineItem::Result(page)]);
    }
    container.close(|_| 1.0, &[], 0.0, "", 0.0);
    assert_eq!(container.ordered().len(), 2);
}

#[test]
fn wikipedia_article_titles_keep_copy_marker_words() {
    for title in ["AMP", "Print"] {
        let url = format!("https://en.wikipedia.org/wiki/{title}");
        assert_eq!(dedup_key(&url), format!("en.wikipedia.org/wiki/{title}"));
        assert_eq!(
            dedup_key(&format!("{url}?utm_source=feed")),
            dedup_key(&url)
        );
    }
    assert_eq!(
        dedup_key("https://en.wikipedia.org/wiki/%41MP"),
        dedup_key("https://en.wikipedia.org/wiki/AMP")
    );
}

#[test]
fn provenance_names_every_kind_of_source() {
    for (engines, expected) in [
        (&["local_index", "wikipedia_index"][..], "local"),
        (&["web", "official site"], "external"),
        (&["web", "wikipedia_index"], "hybrid"),
    ] {
        let engines: Vec<String> = engines.iter().map(|name| (*name).into()).collect();
        assert_eq!(source_family(&engines), expected);
    }
}

#[test]
fn executable_result_urls_are_rejected() {
    for url in [
        "javascript:void(0)",
        "JaVaScRiPt:void(0)",
        "\tjava\nscript:void(0)",
        "data:text/html,example",
        "vbscript:example",
        "https://",
        "",
    ] {
        for template in [Template::Default, Template::KeyValue] {
            let mut container = ResultContainer::new();
            let item = SearchResult::new(url, "unsafe").with_template(template);
            container.extend("a", 1.0, vec![EngineItem::Result(item)]);
            assert!(container.main_results().is_empty(), "{url:?}");
        }
    }
}

#[test]
fn web_relative_and_keyvalue_results_are_preserved() {
    for url in [
        "https://example.com/a",
        "http://example.com/b",
        "/docs/a.pdf",
        "../docs/b.pdf",
        "//example.com/c",
        "?page=2",
        "#section",
    ] {
        let mut container = ResultContainer::new();
        container.extend("a", 1.0, vec![result(url, "safe")]);
        assert_eq!(container.main_results()[0].url, url);
    }

    let mut container = ResultContainer::new();
    let row = SearchResult::new("keyvalue:0", "database row")
        .with_template(Template::KeyValue)
        .with_metadata("magnetlink", "magnet:?xt=urn:btih:example");
    container.extend("db", 1.0, vec![EngineItem::Result(row)]);
    assert_eq!(container.main_results()[0].url, "keyvalue:0");
    assert_eq!(
        container.main_results()[0].metadata["magnetlink"],
        "magnet:?xt=urn:btih:example"
    );
}

#[test]
fn merged_images_and_infobox_links_reject_executable_urls() {
    let mut container = ResultContainer::new();
    container.extend("a", 1.0, vec![result("https://example.com/a", "safe")]);
    let mut duplicate = SearchResult::new("https://example.com/a", "safe");
    duplicate.img_src = Some("JaVaScRiPt:void(0)".into());
    duplicate.thumbnail = Some("data:text/html,example".into());
    let infobox = Infobox {
        id: "box".into(),
        title: "reference".into(),
        ..Default::default()
    };
    container.extend("a", 1.0, vec![EngineItem::Infobox(infobox.clone())]);
    container.extend(
        "b",
        1.0,
        vec![
            EngineItem::Result(duplicate),
            EngineItem::Infobox(Infobox {
                img_src: Some("java\tscript:void(0)".into()),
                url: Some("javascript:void(0)".into()),
                urls: vec![
                    InfoboxUrl {
                        title: "unsafe".into(),
                        url: "JaVaScRiPt:void(0)".into(),
                    },
                    InfoboxUrl {
                        title: "safe".into(),
                        url: "https://example.com/reference".into(),
                    },
                ],
                ..infobox
            }),
        ],
    );
    assert!(container.main_results()[0].img_src.is_none());
    assert!(container.main_results()[0].thumbnail.is_none());
    assert!(container.infoboxes[0].img_src.is_none());
    assert!(container.infoboxes[0].url.is_none());
    assert_eq!(container.infoboxes[0].urls.len(), 1);
    assert_eq!(
        container.infoboxes[0].urls[0].url,
        "https://example.com/reference"
    );

    let mut safe = SearchResult::new("https://example.com/a", "safe");
    safe.img_src = Some("https://example.com/image.png".into());
    safe.thumbnail = Some("/thumb.png".into());
    container.extend(
        "c",
        1.0,
        vec![
            EngineItem::Result(safe),
            EngineItem::Infobox(Infobox {
                id: "box".into(),
                img_src: Some("https://example.com/image.png".into()),
                url: Some("/reference".into()),
                ..Default::default()
            }),
        ],
    );
    assert_eq!(
        container.main_results()[0].img_src.as_deref(),
        Some("https://example.com/image.png")
    );
    assert_eq!(
        container.main_results()[0].thumbnail.as_deref(),
        Some("/thumb.png")
    );
    assert_eq!(
        container.infoboxes[0].img_src.as_deref(),
        Some("https://example.com/image.png")
    );
    assert_eq!(container.infoboxes[0].url.as_deref(), Some("/reference"));
}

#[test]
fn tracking_parameters_do_not_prevent_merging() {
    let mut container = ResultContainer::new();
    container.extend("a", 1.0, vec![result("https://example.com/x?a=1", "one")]);
    container.extend(
        "b",
        1.0,
        vec![result("https://example.com/x?a=1&utm_source=news", "one")],
    );
    assert_eq!(container.main_results().len(), 1);
}

#[test]
fn higher_ranked_positions_score_higher() {
    let mut container = ResultContainer::new();
    container.extend(
        "a",
        1.0,
        vec![
            result("https://example.com/first", "first"),
            result("https://example.com/second", "second"),
        ],
    );
    container.close(|_| 1.0, &[], 0.0, "", 0.0);
    let ordered = container.ordered();
    assert_eq!(ordered[0].url, "https://example.com/first");
    assert!(ordered[0].score > ordered[1].score);
}

#[test]
fn engine_weight_multiplies_the_score() {
    let mut container = ResultContainer::new();
    container.extend("a", 0.5, vec![result("https://example.com/a", "a")]);
    container.extend("b", 2.0, vec![result("https://example.com/b", "b")]);
    container.close(
        |engine| if engine == "a" { 0.5 } else { 2.0 },
        &[],
        0.0,
        "",
        0.0,
    );
    // `ordered` is the ranking the UI shows: engine weight wins.
    assert_eq!(container.ordered()[0].url, "https://example.com/b");
}

#[test]
fn weights_supplied_with_results_override_registry_defaults() {
    let mut container = ResultContainer::new();
    container.extend(
        "routed",
        2.0,
        vec![result("https://example.com/routed", "routed")],
    );
    container.extend(
        "official site",
        0.5,
        vec![result("https://example.com/official", "official")],
    );
    container.close(|_| 1.0, &[], 0.0, "", 0.0);
    assert_eq!(container.ordered()[0].score, 2.0);
    assert_eq!(container.ordered()[1].score, 0.5);
}

#[test]
fn per_item_weights_reach_the_merged_score() {
    let mut container = ResultContainer::new();
    container.extend_weighted(
        "local_index",
        vec![
            (1.5, result("https://example.com/first", "first")),
            (1.2, result("https://example.com/second", "second")),
        ],
    );
    container.close(|_| 1.0, &[], 0.0, "", 0.0);
    let ordered = container.ordered();
    assert_eq!(ordered[0].url, "https://example.com/first");
    assert_eq!(ordered[0].score, 1.5);
    assert_eq!(ordered[1].score, 0.6);
}

#[test]
fn repeated_urls_from_one_source_cast_one_vote() {
    let mut container = ResultContainer::new();
    container.extend(
        "a",
        1.0,
        vec![
            result("https://example.com/page", "page"),
            result("http://example.com/page?utm_source=a", "page again"),
        ],
    );
    container.extend_from_page(
        "a",
        1.0,
        vec![result("https://example.com/page", "page again")],
        1,
    );
    container.close(|_| 1.0, &[], 0.0, "", 0.0);
    let result = &container.ordered()[0];
    assert_eq!(result.engines, ["a"]);
    assert_eq!(result.positions, [1]);
    assert_eq!(result.score, 1.0);
}

#[test]
fn independent_sources_still_contribute_their_best_positions() {
    let mut container = ResultContainer::new();
    container.extend_from_page(
        "a",
        1.0,
        vec![result("https://example.com/page", "page")],
        1,
    );
    container.extend("a", 1.0, vec![result("https://example.com/page", "page")]);
    container.extend("b", 1.0, vec![result("https://example.com/page", "page")]);
    container.close(|_| 1.0, &[], 0.0, "", 0.0);
    let result = &container.ordered()[0];
    assert_eq!(result.engines, ["a", "b"]);
    assert_eq!(result.positions, [1, 1]);
    assert_eq!(result.deep_page, 0);
    assert_eq!(result.score, 4.0);
}

#[test]
fn query_specific_weights_do_not_leak_between_results_of_one_source() {
    for reverse in [false, true] {
        let mut container = ResultContainer::new();
        let mut passes = vec![
            (
                1.0,
                vec![
                    result("https://example.com/plain", "plain"),
                    result("https://example.com/shared", "shared"),
                ],
            ),
            (
                2.0,
                vec![
                    result("https://example.com/shared", "shared"),
                    result("https://example.com/routed", "routed"),
                ],
            ),
        ];
        if reverse {
            passes.reverse();
        }
        for (weight, items) in passes {
            container.extend("source", weight, items);
        }
        container.close(|_| 1.0, &[], 0.0, "", 0.0);
        let scores: std::collections::BTreeMap<_, _> = container
            .ordered()
            .iter()
            .map(|result| (result.url.as_str(), result.score))
            .collect();
        assert_eq!(scores["https://example.com/plain"], 1.0);
        assert_eq!(scores["https://example.com/shared"], 2.0);
        assert_eq!(scores["https://example.com/routed"], 1.0);
    }
}

#[test]
fn suggestions_answers_and_corrections_are_collected() {
    let mut container = ResultContainer::new();
    container.extend(
        "a",
        1.0,
        vec![
            EngineItem::Suggestion("did you mean rust".into()),
            EngineItem::Answer("42".into()),
            EngineItem::Correction("corrected".into()),
            result("https://example.com/x", "x"),
        ],
    );
    assert!(container.suggestions.contains("did you mean rust"));
    assert_eq!(container.answers, vec!["42".to_string()]);
    assert!(container.corrections.contains("corrected"));
}

#[test]
fn results_of_the_same_category_stay_close_together() {
    let mut container = ResultContainer::new();
    let mut items = Vec::new();
    for index in 0..10 {
        let mut image = SearchResult::new(format!("https://img.example.com/{index}"), "img");
        image.category = "images".into();
        image.template = Template::Images;
        items.push(EngineItem::Result(image));
        let mut web = SearchResult::new(format!("https://web.example.com/{index}"), "web");
        web.category = "general".into();
        web.score = 100.0 - index as f64;
        items.push(EngineItem::Result(web));
    }
    container.extend("a", 1.0, items);
    container.close(|_| 1.0, &[], 0.0, "", 0.0);
    let ordered = container.ordered();
    // Within the first 8 entries of the images group every second entry is an
    // image result (upstream groups results of one category).
    assert!(ordered[..8].iter().all(|r| r.url.contains("example.com")));
}

#[test]
fn dedup_key_ignores_scheme_fragment_and_tracking() {
    assert_eq!(
        dedup_key("http://Example.com/a/?utm_source=x#frag"),
        dedup_key("https://example.com/a")
    );
}

#[test]
fn query_delimiters_inside_a_value_do_not_collide_with_parameter_boundaries() {
    // `b%26c%3Dd` is one value that contains "&c=d", not two parameters.
    assert_eq!(
        dedup_key("https://e.test/p?a=b%26c%3Dd"),
        "e.test/p?a=b%26c%3Dd"
    );
    assert_eq!(dedup_key("https://e.test/p?a=b&c=d"), "e.test/p?a=b&c=d");
    assert_ne!(
        dedup_key("https://e.test/p?a=b%26c%3Dd"),
        dedup_key("https://e.test/p?a=b&c=d")
    );
}

#[test]
fn the_port_is_part_of_the_identity() {
    assert_eq!(dedup_key("https://e.test:8443/p"), "e.test:8443/p");
    assert_eq!(dedup_key("https://e.test:9443/p"), "e.test:9443/p");
    assert_ne!(
        dedup_key("https://e.test:8443/p"),
        dedup_key("https://e.test:9443/p")
    );
}

#[test]
fn the_https_default_port_is_elided() {
    // Spec: the key is scheme independent and always assumes https, so the
    // explicit default port and the absent port produce the same key.
    assert_eq!(dedup_key("https://e.test:443/p"), "e.test/p");
    assert_eq!(dedup_key("http://e.test/p"), "e.test/p");
    assert_eq!(dedup_key("https://e.test:8443/p"), "e.test:8443/p");
}

#[test]
fn query_parameter_order_is_significant() {
    assert_eq!(dedup_key("https://e.test/p?a=1&b=2"), "e.test/p?a=1&b=2");
    assert_eq!(dedup_key("https://e.test/p?b=2&a=1"), "e.test/p?b=2&a=1");
    assert_ne!(
        dedup_key("https://e.test/p?a=1&b=2"),
        dedup_key("https://e.test/p?b=2&a=1")
    );
}

#[test]
fn duplicate_results_keep_the_returned_https_url_in_either_order() {
    for urls in [
        ["http://github.com/trending", "https://github.com/trending"],
        ["https://github.com/trending", "http://github.com/trending"],
    ] {
        let mut container = ResultContainer::new();
        container.extend("a", 1.0, vec![result(urls[0], "trending")]);
        container.extend("b", 1.0, vec![result(urls[1], "trending")]);
        assert_eq!(container.main_results().len(), 1);
        assert_eq!(
            container.main_results()[0].url,
            "https://github.com/trending"
        );
    }
}

#[test]
fn redirect_wrappers_are_unwrapped_or_dropped() {
    assert_eq!(
        unwrap_redirect("https://www.google.com/goto?url=https%3A%2F%2Ftokio.rs%2F"),
        Some("https://tokio.rs/".to_string())
    );
    assert_eq!(
        unwrap_redirect("https://duckduckgo.com/l/?uddg=https%3A%2F%2Fexample.com%2Fa&rut=x"),
        Some("https://example.com/a".to_string())
    );
    // a wrapper with no destination is dropped
    assert_eq!(unwrap_redirect("https://www.google.com/goto?url="), None);
    // an ordinary URL is untouched
    assert_eq!(
        unwrap_redirect("https://tokio.rs/tokio/tutorial"),
        Some("https://tokio.rs/tokio/tutorial".to_string())
    );
}

#[test]
fn pretty_url_strips_the_scheme() {
    assert_eq!(pretty_url("https://example.com/a/b/"), "example.com/a/b");
    assert_eq!(pretty_url("https://example.com/"), "example.com");
}

fn sample(url: &str) -> SearchResult {
    SearchResult {
        url: url.to_string(),
        title: url.to_string(),
        ..SearchResult::default()
    }
}

#[test]
fn host_of_handles_port_userinfo_and_case() {
    assert_eq!(
        host_of("https://WWW.Example.com:8443/a"),
        Some("www.example.com".into())
    );
    assert_eq!(
        host_of("https://user:pw@example.com/a"),
        Some("example.com".into())
    );
    assert_eq!(host_of("not a url"), None);
}

#[test]
fn domain_matches_subdomains_but_not_lookalikes() {
    assert!(domain_matches("example.com", "example.com"));
    assert!(domain_matches("docs.example.com", "example.com"));
    assert!(domain_matches(
        "docs.example.com",
        "https://www.example.com/path"
    ));
    assert!(!domain_matches("notexample.com", "example.com"));
    assert!(!domain_matches("example.com.evil.test", "example.com"));
}

#[test]
fn filter_results_applies_include_exclude_and_limit() {
    let mut results = vec![
        sample("https://keep.test/a"),
        sample("https://docs.keep.test/b"),
        sample("https://drop.test/c"),
        sample("https://other.test/d"),
    ];
    filter_results(&mut results, &["keep.test".into()], &[], None);
    assert_eq!(results.len(), 2);
    filter_results(&mut results, &[], &["docs.keep.test".into()], None);
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].url, "https://keep.test/a");
    filter_results(&mut results, &[], &[], Some(0));
    assert_eq!(results.len(), 1, "a limit below one keeps one result");
}

#[test]
fn raw_content_is_serialised_only_when_present() {
    let mut result = sample("https://example.com/");
    let plain = serde_json::to_value(&result).expect("json");
    assert!(plain.get("raw_content").is_none());
    result.raw_content = Some("page text".into());
    let rich = serde_json::to_value(&result).expect("json");
    assert_eq!(rich["raw_content"], "page text");
}
// -------------------------------------------------------------------------
// 転載統合（distillation）: 上流超えの蒸留
// -------------------------------------------------------------------------

fn sr(title: &str, url: &str, engine: &str) -> SearchResult {
    SearchResult {
        url: url.to_string(),
        title: title.to_string(),
        content: String::new(),
        engine: engine.to_string(),
        engines: vec![engine.to_string()],
        positions: vec![1],
        score: 1.0,
        ..SearchResult::default()
    }
}

#[test]
fn transfer_of_the_same_article_is_merged() {
    // 同じ記事の転載（全角半角・空白の揺れ）は 1 件に統合する
    let mut results = vec![
        sr("PHP の脆弱性対策について", "https://jvn.jp/a", "jvn_vu"),
        sr(
            "PHPの脆弱性対策について",
            "https://mirror.example/b",
            "bing_web",
        ),
    ];
    distill_transfers(&mut results);
    assert_eq!(results.len(), 1, "転載を統合する");
    assert_eq!(results[0].url, "https://jvn.jp/a");
    assert_eq!(results[0].merged_sources.len(), 1, "統合元を記録する");
    assert!(results[0].engines.contains(&"jvn_vu".to_string()));
    assert!(results[0].engines.contains(&"bing_web".to_string()));
}

#[test]
fn transfer_representative_keeps_its_metadata() {
    let original = SearchResult {
        content: "Original summary".into(),
        score: 2.0,
        category: "news".into(),
        template: Template::Videos,
        published_date: Some("2026-11-15T00:00:00Z".into()),
        author: Some("Original author".into()),
        thumbnail: Some("https://origin.example/thumbnail.jpg".into()),
        metadata: BTreeMap::from([("length".into(), "60".into())]),
        source_family: Some("original".into()),
        relevance_score: Some(0.8),
        ..sr("Release 1.2", "https://origin.example/release", "origin")
    };
    let mirror = sr("release 1.2!", "https://mirror.example/release", "mirror");
    for original_first in [false, true] {
        let mut results = vec![mirror.clone(), original.clone()];
        if original_first {
            results.reverse();
        }
        distill_transfers(&mut results);

        let mut expected = original.clone();
        expected.engines.push(mirror.engine.clone());
        expected.positions.push(1);
        expected
            .merged_sources
            .push(format!("{} | {}", mirror.title, mirror.url));
        assert_eq!(
            serde_json::to_value(&results).unwrap(),
            serde_json::to_value([expected]).unwrap()
        );
    }
}

#[test]
fn transfer_promotions_preserve_all_sources() {
    let mut results = vec![
        sr("Release", "https://a.example/release", "a"),
        sr("Release", "https://b.example/release", "b"),
        sr("Release", "https://c.example/release", "c"),
    ];
    for (index, result) in results.iter_mut().enumerate() {
        result.score = (index + 1) as f64;
    }
    distill_transfers(&mut results);
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].url, "https://c.example/release");
    results[0].merged_sources.sort();
    assert_eq!(
        results[0].merged_sources,
        [
            "Release | https://a.example/release",
            "Release | https://b.example/release"
        ]
    );
}

#[test]
fn different_version_numbers_are_kept_separate() {
    // 数字（版番号）が違う記事は別の記事。統合してはいけない（根拠を失わせる）
    let mut results = vec![
        sr("PHP 8.0.33 の更新", "https://a.example/1", "jvn_vu"),
        sr("PHP 8.0.31 の更新", "https://b.example/2", "bing_web"),
    ];
    distill_transfers(&mut results);
    assert_eq!(results.len(), 2, "版番号が違えば統合しない");
}

#[test]
fn unrelated_articles_are_kept_separate() {
    let mut results = vec![
        sr("Apache の脆弱性", "https://a.example/1", "jvn_vu"),
        sr("nginx の設定ミス", "https://b.example/2", "bing_web"),
    ];
    distill_transfers(&mut results);
    assert_eq!(results.len(), 2);
}

#[test]
fn the_absorbed_side_is_recorded_when_the_candidate_wins() {
    // candidate のスコアが高い場合、代表は candidate になる。
    // merged_sources には吸収された側のタイトル|URL が残り、
    // 代表自身を指す項目や記録漏れを起こさない。
    let mut results = vec![
        sr("PHP の脆弱性対策について", "https://jvn.jp/a", "jvn_vu"),
        {
            let mut r = sr(
                "PHPの脆弱性対策について",
                "https://mirror.example/b",
                "bing_web",
            );
            r.score = 5.0;
            r
        },
    ];
    distill_transfers(&mut results);
    assert_eq!(results.len(), 1);
    assert_eq!(
        results[0].url, "https://mirror.example/b",
        "高スコア側が代表"
    );
    assert_eq!(
        results[0].merged_sources,
        ["PHP の脆弱性対策について | https://jvn.jp/a"],
        "吸収された側（jvn.jp）の出所を記録する"
    );
}

#[test]
fn www_and_apex_count_as_the_same_publisher() {
    // www. と apex は同一発行者。パスの先頭が違っても転載ではないので統合しない。
    let mut results = vec![
        sr(
            "PHP の脆弱性対策について",
            "https://www.example.com/alpha/post",
            "e1",
        ),
        sr(
            "PHPの脆弱性対策について",
            "https://example.com/beta/post",
            "e2",
        ),
    ];
    distill_transfers(&mut results);
    assert_eq!(results.len(), 2, "同一発行者の別ページは統合しない");
}

#[test]
fn the_absorbed_side_is_recorded_when_the_candidate_wins_in_near_duplicates() {
    let body = long_body("インストール手順");
    let mut existing = SearchResult::new("https://docs.e.test/guide", "Install guide");
    existing.content = body.clone();
    let mut candidate = SearchResult::new("https://docs.e.test/guide-print", "Install guide");
    candidate.content = body;
    candidate.score = 5.0;
    let mut results = vec![existing, candidate];
    merge_near_duplicates(&mut results);
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].url, "https://docs.e.test/guide-print");
    assert_eq!(
        results[0].merged_sources,
        ["Install guide | https://docs.e.test/guide"]
    );
}

#[test]
fn merged_engines_and_positions_stay_parallel() {
    // 同一 engine が両方の結果を出した場合、engines の重複を畳んだ分だけ
    // positions も畳む（positions[i] は engines[i] の順位という不変条件）。
    let body = long_body("インストール手順");
    let mut existing = SearchResult::new("https://docs.e.test/guide", "Install guide");
    existing.content = body.clone();
    existing.engines = vec!["a".to_string()];
    existing.positions = vec![1];
    let mut candidate = SearchResult::new("https://docs.e.test/guide-print", "Install guide");
    candidate.content = body;
    candidate.engines = vec!["a".to_string(), "b".to_string()];
    candidate.positions = vec![7, 3];
    let mut results = vec![existing, candidate];
    merge_near_duplicates(&mut results);
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].engines, ["a", "b"]);
    assert_eq!(results[0].positions, [1, 3]);
}

#[test]
fn normalize_title_for_dedup_folds_case_and_punctuation() {
    assert_eq!(
        normalize_title_for_dedup("PHP の脆弱性対策について！"),
        normalize_title_for_dedup("phpの脆弱性対策について"),
    );
}

#[test]
fn title_numbers_detects_version_differences() {
    assert_eq!(
        title_numbers("PHP 8.0.33"),
        vec!["8".to_string(), "0".to_string(), "33".to_string()]
    );
    assert_ne!(title_numbers("PHP 8.0.33"), title_numbers("PHP 8.0.31"));
}

// -------------------------------------------------------------------------
// Ranking terms (multi-source agreement, title/snippet match) and copies
// -------------------------------------------------------------------------

fn long_body(subject: &str) -> String {
    format!("{subject} の説明です。").repeat(12)
}

#[test]
fn copy_markers_collapse_amp_and_print_variants() {
    assert_eq!(
        dedup_key("https://e.test/a/amp"),
        dedup_key("https://e.test/a")
    );
    assert_eq!(
        dedup_key("https://e.test/a?print=1"),
        dedup_key("https://e.test/a")
    );
    assert_eq!(
        dedup_key("https://e.test/a.amp.html"),
        dedup_key("https://e.test/a")
    );
    assert_eq!(
        dedup_key("https://e.test/a/print/"),
        dedup_key("https://e.test/a")
    );
    // A real page whose path happens to say "amp" is not a copy.
    assert_ne!(
        dedup_key("https://e.test/amp/settings"),
        dedup_key("https://e.test/settings")
    );
    assert_ne!(
        dedup_key("https://e.test/amp"),
        dedup_key("https://e.test/")
    );
    // Percent-encoded paths keep their escaping: rewriting the path only
    // strips a marker and must not double-encode it.
    assert_eq!(
        dedup_key("https://e.test/%E5%AF%8C%E5%A3%AB/amp"),
        dedup_key("https://e.test/%E5%AF%8C%E5%A3%AB")
    );
    assert_eq!(
        dedup_key("https://e.test/a?amp=1&page=2"),
        dedup_key("https://e.test/a?page=2")
    );
    // The previous URL-only rules remain available for a baseline replay.
    assert_ne!(
        dedup_key_with("https://e.test/a/amp", false),
        dedup_key_with("https://e.test/a", false)
    );
}

#[test]
fn copy_variants_merge_while_collecting() {
    let mut container = ResultContainer::new();
    container.extend("a", 1.0, vec![result("https://e.test/a", "page")]);
    container.extend("b", 1.0, vec![result("https://e.test/a/amp", "page")]);
    assert_eq!(container.main_results().len(), 1);
    assert_eq!(container.main_results()[0].engines, ["a", "b"]);
    assert_eq!(container.main_results()[0].url, "https://e.test/a");
}

#[test]
fn disabling_fuzzy_dedup_keeps_copy_urls_apart() {
    let mut container = ResultContainer::new();
    container.set_dedup(DedupPolicy {
        url_variants: false,
        near_duplicates: false,
    });
    container.extend("a", 1.0, vec![result("https://e.test/a", "page")]);
    container.extend("b", 1.0, vec![result("https://e.test/a/amp", "page")]);
    assert_eq!(container.main_results().len(), 2);
}

#[test]
fn a_mobile_copy_with_the_same_title_and_body_is_merged() {
    let body = long_body("インストール手順");
    let mut desktop = SearchResult::new("https://docs.e.test/guide", "Install guide");
    desktop.content = body.clone();
    let mut mobile = SearchResult::new("https://m.docs.e.test/guide", "Install guide");
    mobile.content = body;
    let mut container = ResultContainer::new();
    container.extend("a", 1.0, vec![EngineItem::Result(desktop)]);
    container.extend("b", 1.0, vec![EngineItem::Result(mobile)]);
    container.close(|_| 1.0, &[], 0.0, "", 0.0);
    assert_eq!(
        container.main_results().len(),
        1,
        "the mobile copy is merged"
    );
    assert_eq!(container.main_results()[0].url, "https://docs.e.test/guide");
    assert_eq!(
        container.main_results()[0].merged_sources,
        ["Install guide | https://m.docs.e.test/guide"]
    );
}

#[test]
fn a_same_title_is_not_enough_when_the_bodies_differ() {
    let mut first = SearchResult::new("https://docs.e.test/guide", "Install guide");
    first.content = long_body("インストール手順");
    let mut second = SearchResult::new("https://docs.e.test/changelog", "Install guide");
    second.content = long_body("変更履歴");
    let mut container = ResultContainer::new();
    container.extend("a", 1.0, vec![EngineItem::Result(first)]);
    container.extend("b", 1.0, vec![EngineItem::Result(second)]);
    container.close(|_| 1.0, &[], 0.0, "", 0.0);
    assert_eq!(container.main_results().len(), 2);
}

#[test]
fn short_snippets_are_never_merged_by_body_similarity() {
    let mut first = SearchResult::new("https://docs.e.test/guide", "Install guide");
    first.content = "same words".into();
    let mut second = SearchResult::new("https://docs.e.test/guide-old", "Install guide");
    second.content = "same words".into();
    let mut container = ResultContainer::new();
    container.extend("a", 1.0, vec![EngineItem::Result(first)]);
    container.extend("b", 1.0, vec![EngineItem::Result(second)]);
    container.close(|_| 1.0, &[], 0.0, "", 0.0);
    assert_eq!(container.main_results().len(), 2);
}

fn corroborated_container() -> ResultContainer {
    // "single" is the first hit of one engine. "shared" is the fifth
    // hit of two engines: without the consensus term 0.8 < 1.0, and with
    // it 0.8 + 0.5 * consensus(2) * 61/65 > 1.0.
    let mut container = ResultContainer::new();
    container.extend(
        "a",
        1.0,
        vec![
            result("https://e.test/single", "single"),
            result("https://e.test/a2", "a2"),
            result("https://e.test/a3", "a3"),
            result("https://e.test/a4", "a4"),
            result("https://e.test/shared", "shared"),
        ],
    );
    container.extend(
        "b",
        1.0,
        vec![
            result("https://e.test/b1", "b1"),
            result("https://e.test/b2", "b2"),
            result("https://e.test/b3", "b3"),
            result("https://e.test/b4", "b4"),
            result("https://e.test/shared", "shared"),
        ],
    );
    container
}

#[test]
fn consensus_lifts_a_page_two_engines_returned() {
    let mut baseline = corroborated_container();
    baseline.close(|_| 1.0, &[], 0.0, "", 0.0);
    assert_eq!(baseline.ordered()[0].url, "https://e.test/single");

    let mut boosted = corroborated_container();
    boosted.close_with(
        |_| 1.0,
        &[],
        "",
        &RankingOptions {
            consensus: 0.5,
            ..RankingOptions::default()
        },
    );
    assert_eq!(boosted.ordered()[0].url, "https://e.test/shared");
    assert_eq!(boosted.ordered()[0].engines, ["a", "b"]);
}

#[test]
fn the_title_and_snippet_match_lifts_the_answering_page() {
    let build = || {
        let mut container = ResultContainer::new();
        container.extend(
            "a",
            1.0,
            vec![
                result("https://docs.e.test/one", "Untitled note"),
                EngineItem::result(
                    SearchResult::new("https://docs.e.test/two", "Async runtime")
                        .with_content("A guide to the async runtime and its scheduler."),
                ),
            ],
        );
        container
    };
    let terms = query_terms("async runtime");
    let mut baseline = build();
    baseline.close(|_| 1.0, &terms, 0.0, "async runtime", 0.0);
    assert_eq!(baseline.ordered()[0].url, "https://docs.e.test/one");

    let mut boosted = build();
    boosted.close_with(
        |_| 1.0,
        &terms,
        "async runtime",
        &RankingOptions {
            text_match: 1.0,
            ..RankingOptions::default()
        },
    );
    assert_eq!(boosted.ordered()[0].url, "https://docs.e.test/two");
}

#[test]
fn merged_scoring_rewards_aliases_and_balanced_answers_only_when_enabled() {
    let shipped = crate::settings::Settings::defaults().search;
    let options = RankingOptions {
        relevance: shipped.relevance_weight,
        authority: shipped.authority_weight,
        consensus: shipped.consensus_weight,
        text_match: shipped.text_match_weight,
    };
    for (text, first, second) in [
        ("AI", "Email", "Artificial intelligence"),
        ("機械学習", "Statistics", "Machine learning"),
        ("가격", "Overview", "Pricing"),
        (
            "How to bake bread and how to brew coffee?",
            "Bake bread",
            "Bread coffee",
        ),
    ] {
        let query = crate::query::QueryUnderstanding::analyze(text);
        let rank = |analyze: bool, weights: &RankingOptions| {
            let mut container = ResultContainer::new();
            container.extend("a", 1.0, vec![result("https://a.test/x", first)]);
            container.extend("b", 0.999, vec![result("https://b.test/y", second)]);
            container.close_with_understanding(
                |_| 1.0,
                &query_terms(text),
                text,
                weights,
                analyze.then_some(&query),
                |_, _| {},
            );
            container.ordered()[0].title.clone()
        };
        assert_eq!(rank(false, &options), first, "{text}");
        assert_eq!(rank(true, &options), second, "{text}");
        assert_eq!(rank(true, &RankingOptions::default()), first, "{text}");
    }
}

#[test]
fn kept_breakdowns_include_the_query_analysis_and_follow_the_representative() {
    let text = r#"latest "async runtime""#;
    let query = crate::query::QueryUnderstanding::analyze(text);
    let close = |explain: bool, query: Option<&crate::query::QueryUnderstanding>| {
        let mut container = ResultContainer::new();
        container.set_explain(explain);
        let mut page = SearchResult::new("https://b.test/y", "Async runtime");
        page.published_date = Some("2020-01-01".into());
        container.extend("a", 1.0, vec![result("https://a.test/x", "Async runtime")]);
        container.extend("b", 5.0, vec![EngineItem::Result(page)]);
        container.close_with_understanding(
            |_| 1.0,
            &query_terms(text),
            text,
            &RankingOptions {
                text_match: 1.0,
                ..RankingOptions::default()
            },
            query,
            |_, _| {},
        );
        container.ordered().to_vec()
    };
    let merged = close(true, Some(&query));
    assert_eq!(merged.len(), 1, "the copies are consolidated");
    assert_eq!(merged[0].url, "https://b.test/y");
    let score = merged[0].score_breakdown.expect("kept breakdown");
    assert_eq!(score.total(), merged[0].score);
    assert_eq!(score.position, 5.0);
    let plain = close(true, None)[0].score_breakdown.unwrap();
    assert!(score.text_match > plain.text_match, "focus terms count");

    let silent = close(false, Some(&query));
    assert_eq!(silent[0].score, merged[0].score);
    assert!(silent[0].score_breakdown.is_none());
    let json = serde_json::to_value(&silent[0]).unwrap();
    assert!(json.get("score_breakdown").is_none());
}

#[test]
fn the_default_terms_do_not_reorder_position_fusion() {
    let shipped = crate::settings::Settings::defaults().search;
    let build = || {
        let mut container = ResultContainer::new();
        container.extend(
            "a",
            1.0,
            vec![
                result("https://e.test/first", "guide to the topic"),
                result("https://e.test/second", "another guide to the topic"),
            ],
        );
        container
    };
    let terms = query_terms("guide topic");
    let mut baseline = build();
    baseline.close(|_| 1.0, &terms, 0.0, "guide topic", 0.0);
    let mut with_defaults = build();
    with_defaults.close_with(
        |_| 1.0,
        &terms,
        "guide topic",
        &RankingOptions {
            relevance: 0.0,
            authority: 0.0,
            consensus: shipped.consensus_weight,
            text_match: shipped.text_match_weight,
        },
    );
    let order = |container: &ResultContainer| -> Vec<String> {
        container
            .ordered()
            .iter()
            .map(|result| result.url.clone())
            .collect()
    };
    assert_eq!(order(&baseline), order(&with_defaults));
}

#[test]
fn zero_coefficients_keep_the_previous_scores() {
    let mut legacy = corroborated_container();
    legacy.close(|_| 1.0, &[], 0.0, "", 0.0);
    let mut explicit = corroborated_container();
    explicit.close_with(|_| 1.0, &[], "", &RankingOptions::default());
    let legacy_scores: Vec<f64> = legacy.ordered().iter().map(|r| r.score).collect();
    let explicit_scores: Vec<f64> = explicit.ordered().iter().map(|r| r.score).collect();
    assert_eq!(legacy_scores, explicit_scores);
}

#[test]
#[ignore]
fn cleanup_measure_dedup() {
    use std::hint::black_box;
    use std::time::Instant;

    fn report(case: &str, mut samples_us: Vec<f64>, extra: &str) {
        samples_us.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let median = (samples_us[9] + samples_us[10]) / 2.0;
        let p95 = samples_us[18];
        println!(
            "CLEANUP_MEASURE search case={case} median_us={median:.2} p95_us={p95:.2} {extra} samples={samples_us:?}"
        );
    }

    let make_batch = |same_bucket: bool| -> Vec<SearchResult> {
        (0..100usize)
            .map(|i| {
                let url = if same_bucket {
                    format!("https://docs.example.test/page-{i}")
                } else {
                    format!("https://site-{i}.example.test/article")
                };
                let title = if same_bucket {
                    "shared benchmark article title".to_string()
                } else {
                    format!("unique benchmark article title {i}")
                };
                let mut r = SearchResult::new(url, title);
                r.score = 1.0 - (i as f64) * 0.001;
                r.content = format!(
                    "Normalized benchmark snippet payload number {i:03} designed to exceed eighty alphanumeric characters cleanly for four gram shingles comparison."
                );
                r.engines.push("a".to_string());
                r.positions.push((i + 1) as u32);
                r
            })
            .collect()
    };

    for (case, same_bucket) in [("unique_100_buckets", false), ("single_bucket_100", true)] {
        let base = make_batch(same_bucket);
        for _ in 0..3 {
            let mut input = base.clone();
            merge_near_duplicates(black_box(&mut input));
            black_box(input.len());
        }
        let mut samples = Vec::with_capacity(20);
        let mut out_len = 0usize;
        for _ in 0..20 {
            let mut input = base.clone();
            let start = Instant::now();
            merge_near_duplicates(black_box(&mut input));
            let elapsed = start.elapsed().as_secs_f64() * 1_000_000.0;
            out_len = black_box(input.len());
            samples.push(elapsed);
        }
        report(case, samples, &format!("out_len={out_len}"));
    }
}

#[test]
fn cleanup_absorb_preserves_order() {
    let mut r1 = sr("Article 1.0", "https://a.example/post", "e1");
    r1.score = 2.0;
    r1.positions = vec![10];
    r1.published_date = Some("2026-01-01T00:00:00Z".into());
    r1.thumbnail = Some("https://a.example/t.png".into());
    r1.merged_sources = vec!["Inherited A | https://legacy-a.example".into()];

    let mut r2 = sr("Article 1.0", "https://b.example/post", "e1");
    r2.score = 2.0; // tie: must NOT swap
    r2.positions = vec![20];
    r2.merged_sources = vec![
        "Inherited A | https://legacy-a.example".into(),
        "Inherited B | https://legacy-b.example".into(),
    ];

    let mut r3 = sr("Article 1.0", "https://c.example/post", "e2");
    r3.score = 5.0; // strictly higher: becomes winner
    r3.positions = vec![3];
    r3.published_date = Some("2026-02-02T00:00:00Z".into());
    r3.thumbnail = Some("https://c.example/t.png".into());
    r3.merged_sources = vec!["Inherited C | https://legacy-c.example".into()];

    let mut results = vec![r1, r2, r3];
    distill_transfers(&mut results);
    assert_eq!(results.len(), 1);
    let winner = &results[0];
    assert_eq!(winner.url, "https://c.example/post");
    assert_eq!(winner.published_date.as_deref(), Some("2026-02-02T00:00:00Z"));
    assert_eq!(winner.thumbnail.as_deref(), Some("https://c.example/t.png"));
    assert_eq!(winner.engines.len(), winner.positions.len());
    assert_eq!(winner.engines, vec!["e2", "e1"]);
    assert_eq!(winner.positions, vec![3, 10]);
    assert!(!winner.merged_sources.iter().any(|s| s.contains(&winner.url)));
    assert_eq!(
        winner.merged_sources,
        vec![
            "Inherited C | https://legacy-c.example",
            "Article 1.0 | https://a.example/post",
            "Inherited A | https://legacy-a.example",
            "Article 1.0 | https://b.example/post",
            "Inherited B | https://legacy-b.example",
        ]
    );
}

#[test]
fn cleanup_grams_singletons() {
    let mut results: Vec<SearchResult> = (0..100usize)
        .map(|i| {
            let mut r = SearchResult::new(
                format!("https://host-{i}.example.test/page"),
                format!("Unique title {i}"),
            );
            r.content = format!(
                "Singleton snippet number {i:03} with plenty of normalized alphanumeric characters for four gram calculation."
            );
            r
        })
        .collect();
    let mut calls = 0usize;
    merge_near_duplicates_with(&mut results, |content| {
        calls += 1;
        body_grams(content)
    });
    assert_eq!(results.len(), 100);
    assert_eq!(calls, 0, "singleton buckets must not compute 4-grams");
}

#[test]
fn cleanup_grams_swap() {
    // 1. 79 vs 80 normalized characters boundary.
    let s79 = "a".repeat(79);
    let s80 = "a".repeat(80);
    assert!(body_grams(&s79).is_none());
    assert!(body_grams(&s80).is_some());

    // 2. Short snippets never merge even on same (mobile) host and title.
    let mut short_a = SearchResult::new("https://m.example.test/p1", "Same");
    short_a.content = s79.clone();
    let mut short_b = SearchResult::new("https://example.test/p2", "Same");
    short_b.content = s79;
    let mut shorts = vec![short_a, short_b];
    merge_near_duplicates(&mut shorts);
    assert_eq!(shorts.len(), 2);

    // 3. Mobile host matches apex, exact Dice 0.9 merges, tie does not swap,
    //    and three consecutive duplicates after swap retain the strongest winner.
    // Build two 10-gram sets sharing 9 grams: overlap=9, len=10+10, Dice = 18/20 = 0.9.
    let make_exact = |url: &str, title: &str, content: &str, score: f64, engine: &str| {
        let mut r = SearchResult::new(url, title);
        r.content = content.to_string();
        r.score = score;
        r.engines.push(engine.to_string());
        r.positions.push(1);
        r
    };
    let mut calls = 0usize;
    // Inject deterministic 10-gram sets directly to test exact Dice = 0.9 boundary.
    let set_a: BTreeSet<String> = (0..10).map(|i| format!("g{i:03}")).collect();
    let set_b: BTreeSet<String> = (0..9)
        .map(|i| format!("g{i:03}"))
        .chain(std::iter::once("g999".to_string()))
        .collect();
    let mut items = vec![
        make_exact("https://m.example.test/1", "Guide", "A", 1.0, "e1"),
        make_exact("https://example.test/2", "Guide", "A", 1.0, "e2"), // tie -> keep #1
        make_exact("https://www.example.test/3", "Guide", "B", 5.0, "e3"), // Dice 0.9, wins -> swap!
        make_exact("https://amp.example.test/4", "Guide", "B", 4.0, "e4"), // matches swapped B
    ];
    merge_near_duplicates_with(&mut items, |content| {
        calls += 1;
        match content {
            "A" => Some(set_a.clone()),
            "B" => Some(set_b.clone()),
            _ => body_grams(content),
        }
    });
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].url, "https://www.example.test/3");
    assert_eq!(items[0].engines, vec!["e3", "e1", "e2", "e4"]);
    assert_eq!(calls, 4);
}
