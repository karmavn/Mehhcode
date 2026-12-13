#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
use std::ffi::OsString;
use std::sync::OnceLock;
use std::time::Duration;

use mehh_ai::{
    default_http_client, AnthropicProvider, AzureOpenAiResponsesProvider, BedrockProvider, Context,
    GoogleProvider, LlmProvider, MistralProvider, Model, ModelCost, OpenAiCompletionsProvider,
    OpenAiResponsesProvider, StopReason, StreamOptions,
};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

static ENV_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

fn env_lock() -> &'static Mutex<()> {
    ENV_LOCK.get_or_init(|| Mutex::new(()))
}

const ISOLATED_ENV_KEYS: &[&str] = &[
    "AWS_REGION",
    "AWS_DEFAULT_REGION",
    "AWS_ACCESS_KEY_ID",
    "AWS_SECRET_ACCESS_KEY",
    "AWS_SESSION_TOKEN",
    "AWS_BEARER_TOKEN_BEDROCK",
    "BEDROCK_API_KEY",
    "AZURE_OPENAI_API_KEY",
    "AZURE_OPENAI_BASE_URL",
    "AZURE_OPENAI_RESOURCE_NAME",
    "AZURE_OPENAI_API_VERSION",
    "GOOGLE_CLOUD_PROJECT",
    "GOOGLE_CLOUD_LOCATION",
    "GOOGLE_CLOUD_API_KEY",
];

struct ProviderEnvGuard {
    saved: Vec<(&'static str, Option<OsString>)>,
}

impl ProviderEnvGuard {
    fn isolate() -> Self {
        let mut saved = Vec::with_capacity(ISOLATED_ENV_KEYS.len());
        for &key in ISOLATED_ENV_KEYS {
            saved.push((key, std::env::var_os(key)));
            std::env::remove_var(key);
        }
        std::env::set_var("AWS_REGION", "us-east-1");
        Self { saved }
    }
}

impl Drop for ProviderEnvGuard {
    fn drop(&mut self) {
        for (key, val) in self.saved.drain(..) {
            match val {
                Some(v) => std::env::set_var(key, v),
                None => std::env::remove_var(key),
            }
        }
    }
}

struct ProviderCase {
    label: &'static str,
    api: &'static str,
    provider_name: &'static str,
    model_id: &'static str,
    instance: Box<dyn LlmProvider>,
}

fn provider_matrix() -> Vec<ProviderCase> {
    let client = default_http_client();
    vec![
        ProviderCase {
            label: "anthropic",
            api: "anthropic-messages",
            provider_name: "anthropic",
            model_id: "claude-sonnet-4-5",
            instance: Box::new(AnthropicProvider::new(client.clone())),
        },
        ProviderCase {
            label: "azure-openai-responses",
            api: "azure-openai-responses",
            provider_name: "azure-openai-responses",
            model_id: "gpt-4.1",
            instance: Box::new(AzureOpenAiResponsesProvider::new()),
        },
        ProviderCase {
            label: "bedrock",
            api: "bedrock-converse-stream",
            provider_name: "amazon-bedrock",
            model_id: "anthropic.claude-sonnet-4-5-v1:0",
            instance: Box::new(BedrockProvider::new()),
        },
        ProviderCase {
            label: "google-generative-ai",
            api: "google-generative-ai",
            provider_name: "google",
            model_id: "gemini-2.5-flash",
            instance: Box::new(GoogleProvider::new()),
        },
        ProviderCase {
            label: "google-vertex",
            api: "google-vertex",
            provider_name: "google-vertex",
            model_id: "gemini-2.5-flash",
            instance: Box::new(GoogleProvider::new()),
        },
        ProviderCase {
            label: "mistral",
            api: "mistral-conversations",
            provider_name: "mistral",
            model_id: "mistral-large-latest",
            instance: Box::new(MistralProvider::new()),
        },
        ProviderCase {
            label: "openai-completions",
            api: "openai-completions",
            provider_name: "openai",
            model_id: "gpt-4.1",
            instance: Box::new(OpenAiCompletionsProvider::new(client)),
        },
        ProviderCase {
            label: "openai-responses",
            api: "openai-responses",
            provider_name: "openai",
            model_id: "gpt-4.1",
            instance: Box::new(OpenAiResponsesProvider::new()),
        },
    ]
}

fn model_for_case(case: &ProviderCase, base_url: &str) -> Model {
    Model {
        id: case.model_id.to_string(),
        name: case.model_id.to_string(),
        api: case.api.to_string(),
        provider: case.provider_name.to_string(),
        base_url: base_url.to_string(),
        reasoning: false,
        input: vec!["text".to_string()],
        cost: ModelCost {
            input: 0.0,
            output: 0.0,
            cache_read: 0.0,
            cache_write: 0.0,
        },
        context_window: 128_000,
        max_tokens: 4096,
        headers: None,
        compat: None,
        thinking_level_map: None,
    }
}

fn assert_url_rejection_error(label: &str, err: &str, expected_keywords: &[&str]) {
    assert!(
        !err.trim().is_empty(),
        "provider `{label}` returned empty error_message"
    );
    let lower = err.to_ascii_lowercase();
    assert!(
        expected_keywords.iter().any(|kw| lower.contains(kw)),
        "provider `{label}` error `{err}` does not match expected rejection keywords {expected_keywords:?}"
    );
    assert!(
        !lower.contains("region")
            && !lower.contains("api key")
            && !lower.contains("missing credentials"),
        "provider `{label}` failed on auth/region instead of URL validation: {err}"
    );
}

#[tokio::test]
async fn all_real_providers_reject_invalid_scheme_urls_fail_closed() {
    let _lock = env_lock().lock().await;
    let _env = ProviderEnvGuard::isolate();

    let cases = provider_matrix();
    let options = StreamOptions {
        api_key: Some("dummy-test-key".to_string()),
        ..Default::default()
    };

    for bad_url in ["file:///etc/passwd", "ftp://evil.example/v1"] {
        for case in &cases {
            let model = model_for_case(case, bad_url);
            let mut stream = case.instance.stream(
                &model,
                &Context::default(),
                &options,
                CancellationToken::new(),
            );
            let msg = tokio::time::timeout(Duration::from_secs(5), stream.collect_final_message())
                .await
                .unwrap_or_else(|_| {
                    panic!(
                        "provider `{}` timed out on invalid scheme URL `{bad_url}`",
                        case.label
                    )
                })
                .unwrap_or_else(|e| {
                    panic!(
                        "provider `{}` closed stream without terminal Error on `{bad_url}`: {e}",
                        case.label
                    )
                });
            assert_eq!(
                msg.stop_reason, StopReason::Error,
                "provider `{}` must reject invalid scheme URL `{bad_url}`",
                case.label
            );
            assert_url_rejection_error(
                case.label,
                msg.error_message.as_deref().unwrap_or(""),
                &["scheme", "http", "https"],
            );
        }
    }
}

#[tokio::test]
async fn all_real_providers_reject_embedded_credentials_without_leaking_secret() {
    let _lock = env_lock().lock().await;
    let _env = ProviderEnvGuard::isolate();

    let cases = provider_matrix();
    let options = StreamOptions {
        api_key: Some("dummy-test-key".to_string()),
        ..Default::default()
    };
    let secret = "s3cr3t_tok3n_xyz";
    let bad_url = format!("https://user:{secret}@api.example.com/v1");

    for case in &cases {
        let model = model_for_case(case, &bad_url);
        let mut stream = case.instance.stream(
            &model,
            &Context::default(),
            &options,
            CancellationToken::new(),
        );
        let msg = tokio::time::timeout(Duration::from_secs(5), stream.collect_final_message())
            .await
            .unwrap_or_else(|_| {
                panic!(
                    "provider `{}` timed out on URL with embedded credentials",
                    case.label
                )
            })
            .unwrap_or_else(|e| {
                panic!(
                    "provider `{}` closed stream without terminal Error on embedded credentials: {e}",
                    case.label
                )
            });
        assert_eq!(
            msg.stop_reason, StopReason::Error,
            "provider `{}` must reject URL with embedded credentials",
            case.label
        );
        let err = msg.error_message.as_deref().unwrap_or("");
        assert_url_rejection_error(
            case.label,
            err,
            &["credential", "userinfo", "username", "password", "embedded"],
        );
        assert!(
            !err.contains(secret),
            "provider `{}` leaked embedded URL secret in error_message: {err}",
            case.label
        );
    }
}

#[tokio::test]
async fn all_real_providers_reject_cloud_metadata_ssrf_urls() {
    let _lock = env_lock().lock().await;
    let _env = ProviderEnvGuard::isolate();

    let cases = provider_matrix();
    let options = StreamOptions {
        api_key: Some("dummy-test-key".to_string()),
        ..Default::default()
    };

    for metadata_url in ["http://169.254.169.254/v1", "http://[fd00:ec2::254]/v1"] {
        for case in &cases {
            let model = model_for_case(case, metadata_url);
            let mut stream = case.instance.stream(
                &model,
                &Context::default(),
                &options,
                CancellationToken::new(),
            );
            let msg = tokio::time::timeout(Duration::from_secs(5), stream.collect_final_message())
                .await
                .unwrap_or_else(|_| {
                    panic!(
                        "provider `{}` timed out on cloud metadata URL `{metadata_url}`",
                        case.label
                    )
                })
                .unwrap_or_else(|e| {
                    panic!(
                        "provider `{}` closed stream without terminal Error on `{metadata_url}`: {e}",
                        case.label
                    )
                });
            assert_eq!(
                msg.stop_reason, StopReason::Error,
                "provider `{}` must reject cloud metadata SSRF URL `{metadata_url}`",
                case.label
            );
            assert_url_rejection_error(
                case.label,
                msg.error_message.as_deref().unwrap_or(""),
                &["metadata", "blocked", "link-local", "private", "host", "ip"],
            );
        }
    }
}
