    use super::*;

    #[test]
    fn signing_keys_are_random_for_empty_or_legacy_defaults_and_custom_keys_survive() {
        let mut first = Settings::defaults();
        first.ensure_secret_key().unwrap();
        let mut second = Settings::defaults();
        second.server.secret_key = "ultrasecretkey".into();
        second.ensure_secret_key().unwrap();
        assert_eq!(first.server.secret_key.len(), 64);
        assert!(
            first
                .server
                .secret_key
                .bytes()
                .all(|b| b.is_ascii_hexdigit())
        );
        assert_eq!(second.server.secret_key.len(), 64);
        assert_ne!(first.server.secret_key, second.server.secret_key);
        let original = first.server.secret_key.clone();
        first.ensure_secret_key().unwrap();
        assert_eq!(first.server.secret_key, original);
        second.server.secret_key = "operator-managed-key".into();
        second.ensure_secret_key().unwrap();
        assert_eq!(second.server.secret_key, "operator-managed-key");
    }

    /// Merge `text` the way `Settings::load` does, but without the `SEARXNG_*`
    /// overrides, so an ambient environment variable cannot flip an assertion.
    fn merged(text: &str, is_yaml: bool) -> Settings {
        let user = Settings::user_value(text, is_yaml).expect("user settings parse");
        Settings::merge_values(Settings::defaults_value(), user).expect("settings merge")
    }

    fn merged_toml(text: &str) -> Settings {
        merged(text, false)
    }

    fn merged_yaml(text: &str) -> Settings {
        merged(text, true)
    }

    /// Load `text` through the real file path and `Settings::load`, the entry
    /// point the server uses.
    fn load_file(file_name: &str, text: &str) -> Settings {
        let directory = tempfile::tempdir().expect("temporary directory");
        let path = directory.path().join(file_name);
        std::fs::write(&path, text).expect("write the settings file");
        Settings::load(Some(&path)).expect("settings load")
    }

    #[test]
    fn a_partial_file_loads_through_the_cli_entry_point() {
        let settings = load_file("settings.toml", "[server]\nport = 9999\n");

        assert_eq!(settings.cache.max_bytes, 33_554_432);
        assert_eq!(settings.ui.default_locale, "en");
        assert!(settings.engine("wikipedia").is_some());
    }

    #[test]
    fn a_yaml_file_loads_through_the_cli_entry_point() {
        let settings = load_file("settings.yml", "server:\n  port: 9999\n");

        assert_eq!(settings.cache.max_bytes, 33_554_432);
        assert_eq!(settings.ui.default_locale, "en");
    }

    #[test]
    fn a_partial_user_file_keeps_the_shipped_defaults() {
        let defaults = Settings::defaults();
        let settings = merged_toml("[server]\nport = 9999\n");

        assert_eq!(settings.server.port, 9999);
        assert_eq!(settings.cache.max_bytes, 33_554_432);
        assert_eq!(settings.search.default_lang, "auto");
        assert_eq!(settings.ui.default_locale, "en");
        assert_eq!(
            settings.general.instance_name,
            defaults.general.instance_name
        );
        assert_eq!(settings.search.languages, defaults.search.languages);
        assert_eq!(
            settings.outgoing.request_timeout,
            defaults.outgoing.request_timeout
        );
    }

    #[test]
    fn an_empty_user_file_keeps_every_default() {
        let defaults = Settings::defaults();
        let settings = merged_toml("");

        assert_eq!(settings.server.port, defaults.server.port);
        assert_eq!(settings.cache.max_bytes, defaults.cache.max_bytes);
        assert_eq!(settings.ui.default_locale, defaults.ui.default_locale);
        assert_eq!(settings.engines.len(), defaults.engines.len());
    }

    #[test]
    fn a_partial_yaml_file_keeps_the_shipped_defaults() {
        let settings = merged_yaml("server:\n  port: 9999\n");

        assert_eq!(settings.server.port, 9999);
        assert_eq!(settings.ui.default_locale, "en");
        assert_eq!(settings.search.default_lang, "auto");
    }

    #[test]
    fn a_partial_suspension_map_extends_the_shipped_entries() {
        let settings = merged_toml(
            r#"
[search.suspended_times]
SearxEngineTooManyRequests = 60
"#,
        );

        let suspended = &settings.search.suspended_times;
        assert_eq!(suspended.get("SearxEngineTooManyRequests"), Some(&60));
        assert_eq!(suspended.get("SearxEngineCaptcha"), Some(&3_600));
        assert_eq!(suspended.get("cf_SearxEngineCaptcha"), Some(&3_600));
    }

    #[test]
    fn a_nested_limiter_table_keeps_the_botdetection_defaults() {
        let settings = merged_toml(
            r#"
[server.limiter]
enabled = true

[server.limiter.botdetection.ip_limit]
filter_link_local = true
"#,
        );

        assert!(settings.server.limiter_enabled());
        let limiter = settings.server.limiter_config().expect("table form");
        assert_eq!(limiter.botdetection.ipv4_prefix, 32);
        assert_eq!(
            limiter.botdetection.trusted_proxies,
            vec!["127.0.0.0/8".to_string(), "::1".to_string()]
        );
        assert!(limiter.botdetection.ip_limit.filter_link_local);
        assert!(!limiter.botdetection.ip_limit.link_token);
        assert!(limiter.botdetection.ip_lists.pass_searxng_org);
    }

    #[test]
    fn engine_specific_options_survive_the_merge() {
        let settings = merged_toml(
            r#"
[[engines]]
name = "my xpath"
engine = "xpath"
shortcut = "mx"
categories = ["general"]
content_xpath = "//p"
"#,
        );

        // shipped engine options (the flattened `extra` table) stay
        let shipped = settings.engine("stack overflow").expect("stack overflow");
        assert_eq!(shipped.opt_str("api_site"), Some("stackoverflow"));
        // and a user engine keeps its own options
        let added = settings.engine("my xpath").expect("my xpath");
        assert_eq!(added.opt_str("content_xpath"), Some("//p"));
    }

    #[test]
    fn a_user_tab_list_is_kept() {
        let settings = merged_toml("categories_as_tabs = [\"general\"]\n");

        assert_eq!(settings.categories_as_tabs, vec!["general".to_string()]);
    }

    #[test]
    fn a_scalar_category_is_a_single_category() {
        // TOML
        let toml_settings = merged_toml(
            r#"
categories_as_tabs = "general"

[[engines]]
name = "scalar categories"
engine = "wikipedia"
categories = "general"
"#,
        );
        assert_eq!(toml_settings.categories_as_tabs, ["general"]);
        assert_eq!(
            toml_settings
                .engine("scalar categories")
                .expect("engine kept")
                .categories,
            ["general"]
        );

        // YAML, the upstream format
        let yaml_settings = merged_yaml(
            r#"
categories_as_tabs: general
engines:
  - name: scalar categories
    engine: wikipedia
    categories: general
"#,
        );
        assert_eq!(yaml_settings.categories_as_tabs, ["general"]);
        assert_eq!(
            yaml_settings
                .engine("scalar categories")
                .expect("engine kept")
                .categories,
            ["general"]
        );
    }

    #[test]
    fn a_comma_separated_category_scalar_is_split() {
        let settings = merged_toml(
            r#"
[[engines]]
name = "comma categories"
engine = "wikipedia"
categories = "general, images"
"#,
        );
        assert_eq!(
            settings
                .engine("comma categories")
                .expect("engine kept")
                .categories,
            ["general", "images"]
        );
    }

    #[test]
    fn a_one_character_category_list_names_the_engine() {
        let mut settings = Settings::defaults();
        let name = settings.engines[0].name.clone();
        settings.engines[0].categories = "general"
            .chars()
            .map(|character| character.to_string())
            .collect();

        let error = settings.validate().expect_err("a split string is rejected");
        assert!(error.to_string().contains(&name), "{error}");
        assert!(
            error.to_string().contains("split into characters"),
            "{error}"
        );

        // A real list, including a one-word category, stays valid.
        settings.engines[0].categories = vec!["general".into()];
        settings
            .validate()
            .expect("a normal category list is valid");
    }

    #[test]
    fn from_yaml_str_merges_onto_the_defaults() {
        let settings = Settings::from_yaml_str(
            r#"
server:
  port: 9999
engines:
  - name: "google"
    engine: google
    disabled: true
"#,
        )
        .expect("valid yaml");

        assert_eq!(settings.server.port, 9999);
        assert_eq!(settings.cache.max_bytes, 33_554_432);
        assert_eq!(settings.ui.default_locale, "en");
        assert_eq!(
            settings.engine("google").expect("google").disabled,
            Some(true)
        );
        assert!(settings.engine("wikipedia").is_some());
    }

    #[test]
    fn a_wrong_value_type_is_a_parse_error_that_names_the_line() {
        let user = Settings::user_value("[server]\nport = \"8888\"\n", false).expect("valid toml");
        let error = Settings::merge_values(Settings::defaults_value(), user)
            .expect_err("a string port is rejected");
        assert!(matches!(error, SettingsError::Parse(_)), "{error}");

        let directory = tempfile::tempdir().expect("temporary directory");
        let path = directory.path().join("settings.toml");
        std::fs::write(&path, "[server]\nport = \"8888\"\n").expect("write the settings file");
        let error = Settings::load(Some(&path)).expect_err("a string port is rejected");
        assert!(error.to_string().contains("line 2"), "{error}");
    }

    #[test]
    fn an_empty_yaml_file_is_rejected_as_validation() {
        let error = Settings::user_value("", true).expect_err("an empty document");
        assert!(matches!(error, SettingsError::Validation(_)), "{error}");
    }

    #[test]
    fn an_explicit_empty_format_list_is_kept() {
        assert!(!Settings::defaults().search.formats.is_empty());

        let settings = merged_toml("[search]\nformats = []\n");
        assert!(
            settings.search.formats.is_empty(),
            "explicit [] disables the extra formats"
        );
        assert_eq!(settings.search.default_lang, "auto");
        assert_eq!(settings.ui.default_locale, "en");
    }

    #[test]
    fn an_explicit_false_is_kept() {
        assert!(Settings::defaults().general.enable_metrics);

        let settings = merged_toml("[general]\nenable_metrics = false\n");
        assert!(!settings.general.enable_metrics);
        assert_eq!(settings.ui.default_locale, "en");
    }

    #[test]
    fn an_explicit_zero_is_kept() {
        assert_eq!(Settings::defaults().outgoing.retries, 1);

        let settings = merged_toml("[outgoing]\nretries = 0\n");
        assert_eq!(settings.outgoing.retries, 0);
        assert_eq!(settings.cache.max_bytes, 33_554_432);
    }

    #[test]
    fn a_partial_file_still_merges_engines_by_name() {
        let settings = merged_toml(
            r#"
[server]
port = 9999

[[engines]]
name = "google"
engine = "google"
disabled = true
"#,
        );

        assert_eq!(
            settings.engine("google").expect("google").disabled,
            Some(true)
        );
        assert!(
            settings.engine("wikipedia").is_some(),
            "shipped engines stay"
        );
        assert_eq!(settings.ui.default_locale, "en");
    }

    #[test]
    fn use_default_settings_false_replaces_the_engine_list() {
        let settings = merged_toml(
            r#"
use_default_settings = false

[[engines]]
name = "only"
engine = "wikipedia"
shortcut = "only"
"#,
        );

        assert_eq!(settings.engines.len(), 1);
        assert_eq!(settings.engines[0].name, "only");
        assert_eq!(settings.server.port, 29483);
    }

    #[test]
    fn disabling_default_engines_never_restores_them_for_empty_lists() {
        for text in [
            "use_default_settings = false\nengines = []\n",
            "use_default_settings = false\n",
        ] {
            assert!(merged_toml(text).engines.is_empty());
        }
        for text in [
            "use_default_settings: false\nengines: []\n",
            "use_default_settings: false\n",
        ] {
            assert!(merged_yaml(text).engines.is_empty());
        }
        assert!(!merged_toml("engines = []\n").engines.is_empty());
    }

    #[test]
    fn restricted_html_providers_are_not_enabled_by_default() {
        // trimmed for Mehhcode embedded use: these providers are pruned from
        // the embedded defaults entirely, so they cannot be enabled.
        let settings = Settings::defaults();
        for name in ["yahoo japan", "mojeek"] {
            assert!(settings.engine(name).is_none(), "{name} pruned");
            assert!(!settings.enabled_engines().any(|engine| engine.name == name));
        }
        let partial = merged_toml("[server]\nport = 9999\n");
        assert!(partial.engine("yahoo japan").is_none());
        assert!(partial.engine("mojeek").is_none());
    }

    #[test]
    fn an_allowlist_enables_exactly_the_named_engines() {
        let settings = merged_toml(
            r#"
[search]
engine_allowlist = ["Wikipedia", "crates", "photon"]
"#,
        );
        let names: Vec<&str> = settings
            .enabled_engines()
            .map(|engine| engine.name.as_str())
            .collect();
        assert!(names.contains(&"wikipedia"), "{names:?}");
        // Matched by engine id too.
        assert!(names.contains(&"crates.io"), "{names:?}");
        assert!(names.contains(&"photon"), "{names:?}");
        assert!(!names.contains(&"duckduckgo"), "{names:?}");
        assert_eq!(names.len(), 3, "{names:?}");
        // No allowlist keeps the shipped behaviour.
        assert!(Settings::defaults().enabled_engines().count() > names.len());
    }

    #[test]
    fn a_user_engine_entry_can_set_its_own_proxy() {
        let settings = merged_toml(
            r#"
[[engines]]
name = "mwmbl"
engine = "mwmbl"
proxy = "http://127.0.0.1:18888"
"#,
        );
        let engine = settings.engine("mwmbl").expect("mwmbl kept");
        assert_eq!(engine.proxy.as_deref(), Some("http://127.0.0.1:18888"));
        // engines without the key stay direct
        let other = settings.engine("github").expect("github kept");
        assert!(other.proxy.is_none());
    }

    #[test]
    fn a_user_engine_entry_can_enable_and_configure_a_kept_engine() {
        // trimmed for Mehhcode embedded use: the embedded defaults ship no
        // disabled engines, so the enable path is exercised on a kept one.
        let settings = merged_toml(
            r#"
[[engines]]
name = "mwmbl"
engine = "mwmbl"
shortcut = "mm"
categories = ["general", "web"]
disabled = false
api_key = "test-key"
"#,
        );
        let enabled = settings.engine("mwmbl").expect("mwmbl kept");
        assert_eq!(enabled.disabled, Some(false), "explicit false must win");
        assert_eq!(enabled.api_key.as_deref(), Some("test-key"));
    }

    #[test]
    fn builtin_defaults_are_valid() {
        let settings = Settings::defaults();
        settings.validate().expect("defaults must validate");
        assert!(!settings.engines.is_empty());
        assert_eq!(settings.server.port, 29483);
    }

    #[test]
    fn builtin_default_port_is_29483() {
        assert_eq!(Server::default().port, 29483);
    }

    #[test]
    fn an_explicit_legacy_port_8888_in_user_config_still_wins() {
        let merged = merged_toml(
            r#"
use_default_settings = true
[server]
port = 8888
"#,
        );
        assert_eq!(merged.server.port, 8888);
        merged.validate().expect("legacy port must validate");
    }

    #[test]
    fn upstream_yaml_settings_are_accepted() {
        let yaml = r#"
use_default_settings: true
search:
  safe_search: 2
  default_lang: "ja"
server:
  port: 8880
engines:
  - name: "wikipedia (ja)"
    engine: wikipedia
    shortcut: wja
    categories: ["general"]
    base_url: "https://ja.wikipedia.org"
"#;
        let settings = merged_yaml(yaml);

        assert_eq!(settings.server.port, 8880);
        assert_eq!(settings.search.safe_search, 2);
        assert_eq!(settings.search.default_lang, "ja");
        assert!(settings.engine("wikipedia (ja)").is_some());
        assert_eq!(settings.ui.default_locale, "en");
    }

    #[test]
    fn yaml_settings_preserve_scalar_types_tags_and_aliases() {
        let settings = merged_yaml(
            r#"
general:
  instance_name: !label "Mehhsearch 日本語"
server:
  port: !!int "29484"
  secret_key: 000123
outgoing:
  request_timeout: !!float "1.25"
engines:
  - name: yaml fixture one
    engine: wikipedia
    base_url: &endpoint https://example.test/wiki
    categories: &categories [general, null, images]
    disabled: TRUE
    weight: &weight 0.75
    timeout: null
    negative_hex: -0x2a
    binary: 0b101
    description: |
      first line
      日本語の本文
  - name: yaml fixture two
    engine: wikipedia
    base_url: *endpoint
    categories: *categories
    weight: *weight
"#,
        );

        assert_eq!(settings.general.instance_name, "Mehhsearch 日本語");
        assert_eq!(settings.server.port, 29484);
        assert_eq!(settings.server.secret_key, "000123");
        assert_eq!(settings.outgoing.request_timeout, 1.25);
        let first = settings.engine("yaml fixture one").unwrap();
        let second = settings.engine("yaml fixture two").unwrap();
        assert_eq!(first.base_url.as_deref(), Some("https://example.test/wiki"));
        assert_eq!(second.base_url, first.base_url);
        assert_eq!(first.categories, ["general", "images"]);
        assert_eq!(second.categories, first.categories);
        assert_eq!(first.disabled, Some(true));
        assert_eq!(first.weight, Some(0.75));
        assert_eq!(second.weight, first.weight);
        assert_eq!(first.timeout, None);
        assert_eq!(first.opt_i64("negative_hex"), Some(-42));
        assert_eq!(first.opt_i64("binary"), Some(5));
        assert_eq!(
            first.opt_str("description"),
            Some("first line\n日本語の本文\n")
        );
    }

    #[test]
    fn yaml_mapping_keys_and_nulls_keep_their_conversion_rules() {
        let value = Settings::user_value(
            "options:\n  true: enabled\n  0x10: sixteen\n  1.5: decimal\n  omitted: null\n",
            true,
        )
        .unwrap();
        let options = value["options"].as_table().unwrap();
        assert_eq!(options["true"].as_str(), Some("enabled"));
        assert_eq!(options["16"].as_str(), Some("sixteen"));
        assert_eq!(options["1.5"].as_str(), Some("decimal"));
        assert!(!options.contains_key("omitted"));
    }

    #[test]
    fn malformed_yaml_and_unsafe_expansion_are_rejected() {
        for text in [
            "server: {port: 29483, port: 29484}",
            "server: {port: !!int invalid}",
            "server: *missing",
            "value: &recursive [*recursive]",
            "server: {port: 29483}\n---\nserver: {port: 29484}",
        ] {
            assert!(Settings::user_value(text, true).is_err(), "{text}");
        }
        let nested = format!("{}0{}", "[".repeat(129), "]".repeat(129));
        assert!(Settings::user_value(&nested, true).is_err());

        let mut aliases = String::from("a0: &a0 [payload]\n");
        for level in 1..8 {
            let repeated = vec![format!("*a{}", level - 1); 10].join(", ");
            aliases.push_str(&format!("a{level}: &a{level} [{repeated}]\n"));
        }
        assert!(Settings::user_value(&aliases, true).is_err());
    }

    #[test]
    fn the_cache_backend_must_be_usable_as_configured() {
        let mut settings = Settings::defaults();
        settings.cache.backend = "redis".into();
        assert!(settings.validate().is_err(), "unknown backend");
        settings.cache.backend = "valkey".into();
        settings.cache.url = "http://127.0.0.1:6379".into();
        assert!(settings.validate().is_err(), "valkey needs a redis URL");
        settings.cache.url = "redis://127.0.0.1:6379/0".into();
        settings.validate().expect("a redis URL is accepted");
        settings.cache.ttl = 0;
        assert!(settings.validate().is_err(), "ttl must be positive");
        settings.cache.ttl = 300;
        settings.cache.backend = "memory".into();
        settings.cache.max_bytes = 0;
        assert!(settings.validate().is_err(), "memory needs a size budget");
    }

    #[test]
    fn suspension_windows_stay_within_a_year() {
        let mut settings = Settings::defaults();
        settings
            .search
            .suspended_times
            .insert("SearxEngineAccessDenied".into(), 365 * 24 * 60 * 60);
        settings.validate().expect("a year is allowed");
        settings
            .search
            .suspended_times
            .insert("SearxEngineAccessDenied".into(), 365 * 24 * 60 * 60 + 1);
        assert!(
            settings.validate().is_err(),
            "a window larger than a year is rejected"
        );

        let mut settings = Settings::defaults();
        settings.search.empty_result_cooldown = 366 * 24 * 60 * 60;
        assert!(settings.validate().is_err(), "the cooldown is bounded too");
    }

    #[test]
    fn ranking_weights_are_finite_and_bounded() {
        let mut settings = Settings::defaults();
        settings.validate().expect("the shipped weights are valid");
        type WeightField = fn(&mut Search) -> &mut f64;
        let fields: [(&str, WeightField, f64); 9] = [
            ("relevance_weight", |s| &mut s.relevance_weight, 1000.0),
            ("consensus_weight", |s| &mut s.consensus_weight, 100.0),
            ("text_match_weight", |s| &mut s.text_match_weight, 100.0),
            (
                "official_sites_weight",
                |s| &mut s.official_sites_weight,
                1000.0,
            ),
            ("authority_weight", |s| &mut s.authority_weight, 1000.0),
            ("embedding_weight", |s| &mut s.embedding_weight, 1000.0),
            ("local_index_weight", |s| &mut s.local_index_weight, 100.0),
            (
                "wikipedia_index_weight",
                |s| &mut s.wikipedia_index_weight,
                100.0,
            ),
            (
                "local_first_min_score",
                |s| &mut s.local_first_min_score,
                1000.0,
            ),
        ];
        for (name, field, max) in fields {
            let original = *field(&mut settings.search);
            for value in [
                -1.0,
                max + 0.5,
                f64::NAN,
                f64::INFINITY,
                f64::NEG_INFINITY,
                1e18,
            ] {
                *field(&mut settings.search) = value;
                let error = settings.validate().unwrap_err();
                assert!(
                    error.to_string().contains(name),
                    "{name} = {value}: {error}"
                );
            }
            *field(&mut settings.search) = max;
            settings.validate().expect("the upper bound is allowed");
            *field(&mut settings.search) = original;
        }
        for value in [-1.0, f64::NAN, f64::INFINITY, 1e18] {
            let mut invalid = settings.clone();
            invalid.engines[0].weight = Some(value);
            assert!(
                invalid
                    .validate()
                    .unwrap_err()
                    .to_string()
                    .contains("weight")
            );
        }
        settings.search.consensus_weight = 20.0;
        settings.search.text_match_weight = 100.0;
        settings.validate().expect("the upper bound is allowed");
        assert!(
            !settings
                .warnings()
                .iter()
                .any(|warning| warning.contains("consensus_weight")),
            "the default order of magnitude is not surprising"
        );
        settings.search.consensus_weight = 25.0;
        assert!(
            settings
                .warnings()
                .iter()
                .any(|warning| warning.contains("consensus_weight")),
            "a weight that can override fusion is explained"
        );
    }

    #[test]
    fn the_per_domain_allowance_is_bounded_and_can_be_disabled() {
        let mut settings = Settings::defaults();
        assert_eq!(settings.search.max_results_per_domain, 3);
        for value in [0, 1, MAX_RESULTS_PER_DOMAIN] {
            settings.search.max_results_per_domain = value;
            settings.validate().expect("an allowed value");
        }
        settings.search.max_results_per_domain = MAX_RESULTS_PER_DOMAIN + 1;
        assert!(settings.validate().is_err());
    }

    #[test]
    fn the_default_search_mode_follows_the_merge_switch() {
        let mut settings = Settings::defaults();
        assert_eq!(settings.search.mode, None);
        assert_eq!(settings.search.default_mode(), SearchMode::Hybrid);
        settings.search.local_index_merge = false;
        assert_eq!(settings.search.default_mode(), SearchMode::ExternalOnly);
        settings.search.mode = Some(SearchMode::LocalFirst);
        assert_eq!(settings.search.default_mode(), SearchMode::LocalFirst);
    }

    #[test]
    fn search_modes_parse_print_and_deserialize_alike() {
        for mode in SearchMode::ALL {
            assert_eq!(mode.to_string().parse(), Ok(mode));
            let search: Search = toml::from_str(&format!("mode = \"{mode}\"")).unwrap();
            assert_eq!(search.mode, Some(mode));
        }
        for invalid in ["", "Hybrid", "local-first", "bogus"] {
            assert!(invalid.parse::<SearchMode>().is_err(), "{invalid}");
        }
        assert!(toml::from_str::<Search>("mode = \"bogus\"").is_err());
    }

    #[test]
    fn the_local_first_result_threshold_is_bounded() {
        let mut settings = Settings::defaults();
        assert_eq!(settings.search.local_first_min_results, 5);
        for (value, valid) in [(0, false), (1, true), (40, true), (41, false)] {
            settings.search.local_first_min_results = value;
            assert_eq!(settings.validate().is_ok(), valid, "{value}");
        }
    }

    #[test]
    fn the_circuit_breaker_is_validated_and_clamped() {
        let mut settings = Settings::defaults();
        assert_eq!(settings.search.circuit, CircuitSettings::default());
        assert_eq!(settings.search.circuit, Search::default().circuit);
        settings
            .validate()
            .expect("the shipped circuit settings are valid");

        settings.search.circuit.window = 0;
        assert!(settings.validate().is_err(), "a zero window has no samples");
        settings.search.circuit = CircuitSettings::default();

        settings.search.circuit.failure_ratio = 0.0;
        assert!(
            settings.validate().is_err(),
            "a zero ratio would open on a clean window"
        );
        settings.search.circuit.failure_ratio = 1.5;
        assert!(settings.validate().is_err(), "a ratio is a share of one");
        settings.search.circuit.failure_ratio = f64::NAN;
        assert!(
            settings.validate().is_err(),
            "a non-finite ratio is rejected"
        );
        settings.search.circuit = CircuitSettings::default();

        settings.search.circuit.minimum_samples = 0;
        assert!(settings.validate().is_err());
        settings.search.circuit.minimum_samples = 21;
        assert!(
            settings.validate().is_err(),
            "a threshold the window cannot reach is dead config"
        );
        settings.search.circuit = CircuitSettings::default();

        settings.search.circuit.open_seconds = 0;
        assert!(settings.validate().is_err());
        settings.search.circuit.open_seconds = 30;
        settings.search.circuit.max_open_seconds = 29;
        assert!(
            settings.validate().is_err(),
            "the ceiling cannot be below the first step"
        );
        settings.search.circuit.max_open_seconds = CircuitSettings::MAX_OPEN_SECONDS + 1;
        assert!(settings.validate().is_err(), "the ladder is bounded");

        // Hand-built values are clamped instead of panicking, so a library
        // caller that skipped validation cannot divide by zero.
        let clamped = CircuitSettings {
            window: 0,
            minimum_samples: 0,
            failure_ratio: 2.0,
            open_seconds: 0,
            max_open_seconds: 0,
            ..CircuitSettings::default()
        };
        assert_eq!(clamped.effective_window(), 1);
        assert_eq!(clamped.effective_minimum_samples(), 1);
        assert_eq!(clamped.effective_failure_ratio(), 1.0);
        assert_eq!(clamped.effective_open_seconds(), 1);
        assert_eq!(clamped.effective_max_open_seconds(), 1);
    }

    #[test]
    fn warnings_explain_valid_but_surprising_settings() {
        let mut settings = Settings::defaults();
        settings.search.max_page = 20;
        settings.server.bind_address = "127.0.0.1".into();
        settings.server.limiter = LimiterSettings::Enabled(false);
        settings.general.enable_metrics = true;
        settings.research.enabled = false;
        assert!(settings.warnings().is_empty(), "{:?}", settings.warnings());

        settings.search.max_page = 0;
        assert!(
            settings
                .warnings()
                .iter()
                .any(|warning| warning.contains("max_page")),
            "the page cap is explained"
        );

        settings.search.max_page = 20;
        settings.server.bind_address = "0.0.0.0".into();
        assert!(
            settings
                .warnings()
                .iter()
                .any(|warning| warning.contains("limiter")),
            "a public bind without the limiter is called out"
        );

        settings.server.bind_address = "127.0.0.1".into();
        settings.research.enabled = true;
        assert!(
            settings
                .warnings()
                .iter()
                .any(|warning| warning.contains("api_key")),
            "research without a key is called out"
        );
    }

    #[test]
    fn public_http_mcp_without_a_token_is_warned_about() {
        const WARNING: &str =
            "server.bind_address is not loopback while mcp.http = true without mcp.auth_token";
        let mut settings = Settings::defaults();
        settings.server.bind_address = "0.0.0.0".into();
        settings.mcp.http = true;
        settings.mcp.auth_token.clear();
        assert!(
            settings.warnings().iter().any(|warning| warning == WARNING),
            "{:?}",
            settings.warnings()
        );

        settings.mcp.auth_token = "s3cret".into();
        assert!(
            !settings.warnings().iter().any(|warning| warning == WARNING),
            "{:?}",
            settings.warnings()
        );

        settings.mcp.auth_token.clear();
        settings.server.bind_address = "127.0.0.1".into();
        assert!(
            !settings.warnings().iter().any(|warning| warning == WARNING),
            "{:?}",
            settings.warnings()
        );
    }

    #[test]
    fn unimplemented_settings_are_reported_once_each() {
        let mut settings = Settings::defaults();
        settings.general.debug = true;
        settings.server.http_protocol_version = Some("1.1".into());
        settings.outgoing.pool_connections = 7;
        settings.outgoing.keepalive_expiry = 1.0;
        settings.ui.search_on_category_select = false;
        settings.ui.hotkeys = "vim".into();
        settings.doi_resolvers = Some(toml::Table::new());

        let warnings = settings.warnings();
        for key in [
            "general.debug",
            "server.http_protocol_version",
            "outgoing.pool_connections",
            "outgoing.keepalive_expiry",
            "ui.search_on_category_select",
            "ui.hotkeys",
            "doi_resolvers",
        ] {
            let matching: Vec<&String> = warnings
                .iter()
                .filter(|warning| warning.contains(key))
                .collect();
            assert_eq!(matching.len(), 1, "{key}: {warnings:?}");
            assert!(
                matching[0].contains("accepted for compatibility but not implemented"),
                "{key}: {warnings:?}"
            );
        }

        // The built-in defaults do not trigger these warnings.
        assert!(
            Settings::defaults()
                .warnings()
                .iter()
                .all(|warning| !warning.contains("accepted for compatibility")),
            "{:?}",
            Settings::defaults().warnings()
        );
    }

    #[test]
    fn research_deadline_is_bounded() {
        let mut settings = Settings::defaults();
        settings.research.deadline = MAX_RESEARCH_DEADLINE;
        assert!(settings.validate().is_ok());
        settings.research.deadline = u64::MAX;
        assert!(settings.validate().is_err());
    }

    #[test]
    fn research_limits_must_be_positive() {
        let mut settings = Settings::defaults();
        settings.research.deadline = 0;
        assert!(settings.validate().is_err());
        settings.research.deadline = 120;
        settings.research.max_concurrency = 0;
        assert!(settings.validate().is_err());
        settings.research.max_concurrency = 2;
        settings.research.max_queries = 0;
        assert!(settings.validate().is_err());
        settings.research.max_queries = 5;
        settings.validate().expect("the defaults are valid");
    }

    #[test]
    fn a_relative_or_non_http_base_url_is_rejected() {
        let mut settings = Settings::defaults();
        settings.server.base_url = Some("/search".into());
        assert!(settings.validate().is_err(), "relative URL");
        settings.server.base_url = Some("ftp://example.com/".into());
        assert!(settings.validate().is_err(), "non-http scheme");
        settings.server.base_url = Some("https://search.example/".into());
        settings.validate().expect("absolute https URL");
        settings.server.base_url = Some(String::new());
        settings
            .validate()
            .expect("an empty value falls back to the listener");
    }

    #[test]
    fn user_engines_merge_by_name() {
        let settings = merged_toml(
            r#"
            use_default_settings = true
            [[engines]]
            name = "duckduckgo"
            engine = "duckduckgo"
            disabled = true
            [[engines]]
            name = "my instance"
            engine = "wikipedia"
            shortcut = "mywiki"
            categories = ["general"]
            "#,
        );
        let duckduckgo = settings.engine("duckduckgo").expect("duckduckgo kept");
        assert_eq!(duckduckgo.disabled, Some(true));
        assert!(settings.engine("my instance").is_some());
    }

    #[test]
    fn profiles_switch_the_provider_set() {
        let standard = Settings::load_profile(None, Profile::Standard).unwrap();
        let full = Settings::load_profile(None, Profile::Full).unwrap();
        let clean = Settings::load_profile(None, Profile::Clean).unwrap();

        let enabled = |settings: &Settings, name: &str| {
            settings.enabled_engines().any(|engine| engine.name == name)
        };
        // trimmed for Mehhcode embedded use: the full profile's extra
        // providers were pruned with their engine files, so full enables
        // exactly the standard set.
        assert!(!enabled(&standard, "exaapi"));
        assert!(!enabled(&standard, "yahoo japan"));
        assert!(!enabled(&full, "yahoo japan"));
        assert!(!enabled(&full, "exaapi"));
        assert!(enabled(&full, "wikipedia"));
        assert!(enabled(&standard, "wikipedia"));
        assert_eq!(
            full.enabled_engines().count(),
            standard.enabled_engines().count()
        );
        assert_eq!(clean.enabled_engines().count(), 0, "clean runs no engine");
        assert_eq!(clean.search.local_index_path, "index-docs");
        assert_eq!(clean.search.wikipedia_index_path, "index-wikipedia");
        assert!(!clean.search.official_sites);
        assert_eq!(Profile::parse("normal"), Ok(Profile::Standard));
        assert!(Profile::parse("everything").is_err());
    }

    #[test]
    fn a_settings_file_is_laid_over_the_profile() {
        let dir = std::env::temp_dir().join(format!("mehhsearch-profile-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("settings.toml");
        std::fs::write(
            &path,
            "[server]\nport = 19999\n[[engines]]\nname = \"wikipedia\"\ndisabled = true\n",
        )
        .unwrap();
        let settings = Settings::load_profile(Some(&path), Profile::Full).unwrap();
        std::fs::remove_dir_all(&dir).ok();
        assert_eq!(settings.server.port, 19999);
        assert_eq!(settings.general.instance_name, "Mehhsearch (full)");
        assert!(
            !settings
                .enabled_engines()
                .any(|engine| engine.name == "wikipedia")
        );
        assert!(
            settings
                .enabled_engines()
                .any(|engine| engine.name == "github")
        );
    }

    #[test]
    fn an_override_by_name_needs_no_engine_id() {
        let settings = merged_toml(
            r#"
            [[engines]]
            name = "photon"
            disabled = false
            "#,
        );
        let photon = settings.engine("photon").expect("photon kept");
        assert_eq!(photon.disabled, Some(false));
        assert_eq!(photon.engine, "photon");
        assert!(settings.validate().is_ok());

        let unknown = merged_toml(
            r#"
            [[engines]]
            name = "no such engine"
            "#,
        );
        assert!(unknown.validate().is_err());
    }

    #[test]
    fn invalid_format_is_rejected() {
        let mut settings = Settings::defaults();
        settings.search.formats.push("yaml".into());
        assert!(settings.validate().is_err());
    }

    #[test]
    fn deepseek_fetch_settings_are_parsed() {
        let settings = merged_toml(
            r#"
            [fetch]
            provider = "deepseek"
            timeout = 12.0
            [fetch.deepseek]
            base_url = "https://api.deepseek.com"
            api_key = "KEY"
            "#,
        );
        assert_eq!(settings.fetch.provider, FetchProvider::DeepSeek);
        assert_eq!(settings.fetch.timeout, 12.0);
        assert_eq!(settings.fetch.deepseek.api_key, "KEY");
    }

    #[test]
    fn fetch_timeout_must_be_finite_and_representable() {
        for (name, value) in [
            ("zero", "0.0"),
            ("negative", "-1.0"),
            ("infinity", "inf"),
            ("negative infinity", "-inf"),
            ("not a number", "nan"),
            ("out of range", "1e300"),
        ] {
            let settings = merged_toml(&format!("[fetch]\ntimeout = {value}\n"));
            assert!(
                settings.validate().is_err(),
                "fetch.timeout = {value} ({name}) must be rejected"
            );
        }
    }

    #[test]
    fn search_timeout_limit_must_be_finite_and_representable() {
        for (name, value) in [
            ("zero", "0.0"),
            ("negative", "-1.0"),
            ("infinity", "inf"),
            ("negative infinity", "-inf"),
            ("not a number", "nan"),
            ("out of range", "1e300"),
        ] {
            let settings = merged_toml(&format!("[search]\ntimeout_limit = {value}\n"));
            assert!(
                settings.validate().is_err(),
                "search.timeout_limit = {value} ({name}) must be rejected"
            );
        }
    }

    #[test]
    fn early_stop_grace_must_be_finite_nonnegative_and_representable() {
        let mut valid = Settings::defaults();
        valid.search.early_stop_grace = 0.0;
        valid.validate().expect("zero is a valid grace period");

        for value in ["-1.0", "inf", "-inf", "nan", "1e300"] {
            let settings = merged_toml(&format!("[search]\nearly_stop_grace = {value}\n"));
            let error = settings
                .validate()
                .expect_err("invalid early_stop_grace must be rejected");
            assert_eq!(
                error.to_string(),
                "invalid settings: search.early_stop_grace must be a finite non-negative duration"
            );
        }
    }

    #[test]
    fn pruned_engines_are_absent_from_the_embedded_defaults() {
        // trimmed for Mehhcode embedded use: engines whose implementations
        // were pruned have no settings entry at all.
        let settings = Settings::defaults();
        for name in ["deepseek", "exaapi", "yahoo", "duckduckgo", "mojeek"] {
            assert!(settings.engine(name).is_none(), "{name} pruned");
        }
    }

    #[test]
    fn duplicate_shortcuts_are_rejected() {
        let mut settings = Settings::defaults();
        let mut clone = settings.engines[0].clone();
        clone.name = "clone of the first engine".into();
        clone.shortcut = settings.engines[0].shortcut.clone();
        settings.engines.push(clone);
        assert!(settings.validate().is_err());
    }

    #[test]
    fn cleanup_extra_parity() {
        let mut cfg = EngineConfig::new("t", "fake", "t", &["general"]);
        cfg.extra
            .insert("s".to_string(), toml::Value::String("hello".to_string()));
        cfg.extra.insert("b".to_string(), toml::Value::Boolean(true));
        cfg.extra.insert("n".to_string(), toml::Value::Integer(7));
        cfg.extra.insert("f".to_string(), toml::Value::Float(2.5));
        cfg.extra.insert(
            "list".to_string(),
            toml::Value::Array(vec![
                toml::Value::String("first".to_string()),
                toml::Value::Integer(42),
                toml::Value::Boolean(false),
                toml::Value::String("second".to_string()),
            ]),
        );

        let meta = crate::engine::EngineMeta::from_config(
            &cfg,
            crate::engine::EngineDefaults {
                categories: &["general"],
                ..Default::default()
            },
        );

        assert_eq!(cfg.opt_str("missing"), None);
        assert_eq!(meta.opt_str("missing"), None);
        assert_eq!(cfg.opt_str("s"), Some("hello"));
        assert_eq!(meta.opt_str("s"), Some("hello"));
        assert_eq!(cfg.opt_str("n"), None);
        assert_eq!(meta.opt_str("n"), None);

        assert_eq!(cfg.opt_bool("b"), Some(true));
        assert_eq!(meta.opt_bool("b"), Some(true));
        assert_eq!(cfg.opt_bool("s"), None);
        assert_eq!(meta.opt_bool("s"), None);

        assert_eq!(cfg.opt_i64("n"), Some(7));
        assert_eq!(meta.opt_i64("n"), Some(7));
        assert_eq!(cfg.opt_i64("f"), None);
        assert_eq!(meta.opt_i64("f"), None);

        assert_eq!(cfg.opt_f64("n"), Some(7.0));
        assert_eq!(meta.opt_f64("n"), Some(7.0));
        assert_eq!(cfg.opt_f64("f"), Some(2.5));
        assert_eq!(meta.opt_f64("f"), Some(2.5));
        assert_eq!(cfg.opt_f64("s"), None);
        assert_eq!(meta.opt_f64("s"), None);

        let expected = vec!["first".to_string(), "second".to_string()];
        assert_eq!(cfg.opt_str_list("list"), expected);
        assert_eq!(meta.opt_str_list("list"), expected);
        assert_eq!(cfg.opt_str_list("n"), Vec::<String>::new());
        assert_eq!(meta.opt_str_list("n"), Vec::<String>::new());
        assert_eq!(cfg.opt_str_list("missing"), Vec::<String>::new());
        assert_eq!(meta.opt_str_list("missing"), Vec::<String>::new());
    }
