use std::collections::HashMap;

use crate::types::{Model, ModelCompat, ModelCost};

static BUILTIN_MODELS: std::sync::LazyLock<Vec<Model>> =
    std::sync::LazyLock::new(build_builtin_models);

/// Shared static slice of the builtin model catalog.
pub fn builtin_models_slice() -> &'static [Model] {
    &BUILTIN_MODELS
}

/// Builtin catalog of popular LLM models across 16 providers.
pub fn builtin_models() -> Vec<Model> {
    BUILTIN_MODELS.clone()
}

fn build_builtin_models() -> Vec<Model> {
    vec![
        // 1. Anthropic models (anthropic-messages)
        Model {
            id: "claude-sonnet-5-5".to_string(),
            name: "Claude Sonnet 5.5".to_string(),
            api: "anthropic-messages".to_string(),
            provider: "anthropic".to_string(),
            base_url: "https://api.anthropic.com/v1".to_string(),
            reasoning: true,
            input: vec!["text".to_string(), "image".to_string()],
            cost: ModelCost {
                input: 2.0,
                output: 10.0,
                cache_read: 0.10,
                cache_write: 2.50,
            },
            context_window: 1_000_000,
            max_tokens: 128_000,
            headers: None,
            compat: Some(ModelCompat {
                force_adaptive_thinking: Some(true),
                ..Default::default()
            }),
            ..Default::default()
        },
        Model {
            id: "claude-opus-5-5".to_string(),
            name: "Claude Opus 5.5".to_string(),
            api: "anthropic-messages".to_string(),
            provider: "anthropic".to_string(),
            base_url: "https://api.anthropic.com/v1".to_string(),
            reasoning: true,
            input: vec!["text".to_string(), "image".to_string()],
            cost: ModelCost {
                input: 4.0,
                output: 20.0,
                cache_read: 0.20,
                cache_write: 5.0,
            },
            context_window: 1_000_000,
            max_tokens: 128_000,
            headers: None,
            compat: Some(ModelCompat {
                force_adaptive_thinking: Some(true),
                ..Default::default()
            }),
            ..Default::default()
        },
        Model {
            id: "claude-fable-5-2".to_string(),
            name: "Claude Fable 5.2".to_string(),
            api: "anthropic-messages".to_string(),
            provider: "anthropic".to_string(),
            base_url: "https://api.anthropic.com/v1".to_string(),
            reasoning: true,
            input: vec!["text".to_string(), "image".to_string()],
            cost: ModelCost {
                input: 8.0,
                output: 40.0,
                cache_read: 0.20,
                cache_write: 10.0,
            },
            context_window: 1_000_000,
            max_tokens: 128_000,
            headers: None,
            compat: Some(ModelCompat {
                force_adaptive_thinking: Some(true),
                ..Default::default()
            }),
            ..Default::default()
        },
        Model {
            id: "claude-haiku-5-5".to_string(),
            name: "Claude Haiku 5.5".to_string(),
            api: "anthropic-messages".to_string(),
            provider: "anthropic".to_string(),
            base_url: "https://api.anthropic.com/v1".to_string(),
            reasoning: true,
            input: vec!["text".to_string(), "image".to_string()],
            cost: ModelCost {
                input: 0.10,
                output: 0.50,
                cache_read: 0.01,
                cache_write: 0.125,
            },
            context_window: 1_000_000,
            max_tokens: 64_000,
            headers: None,
            compat: Some(ModelCompat {
                force_adaptive_thinking: Some(true),
                ..Default::default()
            }),
            ..Default::default()
        },

        // 2. OpenAI models (openai-responses)
        Model {
            id: "gpt-6.2-sol".to_string(),
            name: "GPT-6.2 Sol".to_string(),
            api: "openai-responses".to_string(),
            provider: "openai".to_string(),
            base_url: "https://api.openai.com/v1".to_string(),
            reasoning: true,
            input: vec!["text".to_string(), "image".to_string()],
            cost: ModelCost {
                input: 2.0,
                output: 10.0,
                cache_read: 0.20,
                cache_write: 0.0,
            },
            context_window: 1_050_000,
            max_tokens: 128_000,
            headers: None,
            compat: Some(ModelCompat {
                supports_long_cache_retention: Some(true),
                ..Default::default()
            }),
            ..Default::default()
        },
        Model {
            id: "gpt-6.2-astra".to_string(),
            name: "GPT-6.2 Astra".to_string(),
            api: "openai-responses".to_string(),
            provider: "openai".to_string(),
            base_url: "https://api.openai.com/v1".to_string(),
            reasoning: true,
            input: vec!["text".to_string(), "image".to_string()],
            cost: ModelCost {
                input: 8.0,
                output: 40.0,
                cache_read: 0.80,
                cache_write: 0.0,
            },
            context_window: 1_050_000,
            max_tokens: 128_000,
            headers: None,
            compat: Some(ModelCompat {
                supports_long_cache_retention: Some(true),
                ..Default::default()
            }),
            ..Default::default()
        },
        Model {
            id: "gpt-6.1-terra".to_string(),
            name: "GPT-6.1 Terra".to_string(),
            api: "openai-responses".to_string(),
            provider: "openai".to_string(),
            base_url: "https://api.openai.com/v1".to_string(),
            reasoning: true,
            input: vec!["text".to_string(), "image".to_string()],
            cost: ModelCost {
                input: 1.0,
                output: 5.0,
                cache_read: 0.10,
                cache_write: 0.0,
            },
            context_window: 1_050_000,
            max_tokens: 128_000,
            headers: None,
            compat: Some(ModelCompat {
                supports_long_cache_retention: Some(true),
                ..Default::default()
            }),
            ..Default::default()
        },
        Model {
            id: "gpt-4.1".to_string(),
            name: "GPT-4.1".to_string(),
            api: "openai-responses".to_string(),
            provider: "openai".to_string(),
            base_url: "https://api.openai.com/v1".to_string(),
            reasoning: false,
            input: vec!["text".to_string(), "image".to_string()],
            cost: ModelCost {
                input: 2.0,
                output: 8.0,
                cache_read: 0.5,
                cache_write: 0.0,
            },
            context_window: 1_047_576,
            max_tokens: 32_768,
            headers: None,
            compat: Some(ModelCompat {
                supports_long_cache_retention: Some(true),
                ..Default::default()
            }),
            ..Default::default()
        },
        Model {
            id: "gpt-4.1-mini".to_string(),
            name: "GPT-4.1 Mini".to_string(),
            api: "openai-responses".to_string(),
            provider: "openai".to_string(),
            base_url: "https://api.openai.com/v1".to_string(),
            reasoning: false,
            input: vec!["text".to_string(), "image".to_string()],
            cost: ModelCost {
                input: 0.4,
                output: 1.6,
                cache_read: 0.1,
                cache_write: 0.0,
            },
            context_window: 1_047_576,
            max_tokens: 32_768,
            headers: None,
            compat: Some(ModelCompat {
                supports_long_cache_retention: Some(true),
                ..Default::default()
            }),
            ..Default::default()
        },
        Model {
            id: "gpt-6-astra".to_string(),
            name: "GPT-6 Astra".to_string(),
            api: "openai-responses".to_string(),
            provider: "openai".to_string(),
            base_url: "https://api.openai.com/v1".to_string(),
            reasoning: true,
            input: vec!["text".to_string(), "image".to_string()],
            cost: ModelCost {
                input: 10.0,
                output: 50.0,
                cache_read: 1.0,
                cache_write: 0.0,
            },
            context_window: 1_050_000,
            max_tokens: 128_000,
            headers: None,
            compat: Some(ModelCompat {
                supports_long_cache_retention: Some(true),
                ..Default::default()
            }),
            ..Default::default()
        },
        Model {
            id: "gpt-6-sol".to_string(),
            name: "GPT-6 Sol".to_string(),
            api: "openai-responses".to_string(),
            provider: "openai".to_string(),
            base_url: "https://api.openai.com/v1".to_string(),
            reasoning: true,
            input: vec!["text".to_string(), "image".to_string()],
            cost: ModelCost {
                input: 2.0,
                output: 10.0,
                cache_read: 0.2,
                cache_write: 0.0,
            },
            context_window: 1_050_000,
            max_tokens: 128_000,
            headers: None,
            compat: Some(ModelCompat {
                supports_long_cache_retention: Some(true),
                ..Default::default()
            }),
            ..Default::default()
        },
        Model {
            id: "gpt-6-luna".to_string(),
            name: "GPT-6 Luna".to_string(),
            api: "openai-responses".to_string(),
            provider: "openai".to_string(),
            base_url: "https://api.openai.com/v1".to_string(),
            reasoning: true,
            input: vec!["text".to_string(), "image".to_string()],
            cost: ModelCost {
                input: 0.10,
                output: 0.50,
                cache_read: 0.01,
                cache_write: 0.0,
            },
            context_window: 1_050_000,
            max_tokens: 128_000,
            headers: None,
            compat: Some(ModelCompat {
                supports_long_cache_retention: Some(true),
                ..Default::default()
            }),
            ..Default::default()
        },

        // 3. OpenAI Responses models (openai-responses)
        Model {
            id: "gpt-6.2-sol".to_string(),
            name: "GPT-6.2 Sol (Responses)".to_string(),
            api: "openai-responses".to_string(),
            provider: "openai-responses".to_string(),
            base_url: "https://api.openai.com/v1".to_string(),
            reasoning: true,
            input: vec!["text".to_string(), "image".to_string()],
            cost: ModelCost {
                input: 2.0,
                output: 10.0,
                cache_read: 0.20,
                cache_write: 0.0,
            },
            context_window: 1_050_000,
            max_tokens: 128_000,
            headers: None,
            compat: Some(ModelCompat {
                supports_long_cache_retention: Some(true),
                ..Default::default()
            }),
            ..Default::default()
        },
        Model {
            id: "gpt-6.2-astra".to_string(),
            name: "GPT-6.2 Astra (Responses)".to_string(),
            api: "openai-responses".to_string(),
            provider: "openai-responses".to_string(),
            base_url: "https://api.openai.com/v1".to_string(),
            reasoning: true,
            input: vec!["text".to_string(), "image".to_string()],
            cost: ModelCost {
                input: 8.0,
                output: 40.0,
                cache_read: 0.80,
                cache_write: 0.0,
            },
            context_window: 1_050_000,
            max_tokens: 128_000,
            headers: None,
            compat: Some(ModelCompat {
                supports_long_cache_retention: Some(true),
                ..Default::default()
            }),
            ..Default::default()
        },
        Model {
            id: "gpt-6.1-terra".to_string(),
            name: "GPT-6.1 Terra (Responses)".to_string(),
            api: "openai-responses".to_string(),
            provider: "openai-responses".to_string(),
            base_url: "https://api.openai.com/v1".to_string(),
            reasoning: true,
            input: vec!["text".to_string(), "image".to_string()],
            cost: ModelCost {
                input: 1.0,
                output: 5.0,
                cache_read: 0.10,
                cache_write: 0.0,
            },
            context_window: 1_050_000,
            max_tokens: 128_000,
            headers: None,
            compat: Some(ModelCompat {
                supports_long_cache_retention: Some(true),
                ..Default::default()
            }),
            ..Default::default()
        },
        Model {
            id: "gpt-4.1".to_string(),
            name: "GPT-4.1 (Responses)".to_string(),
            api: "openai-responses".to_string(),
            provider: "openai-responses".to_string(),
            base_url: "https://api.openai.com/v1".to_string(),
            reasoning: false,
            input: vec!["text".to_string(), "image".to_string()],
            cost: ModelCost {
                input: 2.0,
                output: 8.0,
                cache_read: 0.5,
                cache_write: 0.0,
            },
            context_window: 1_047_576,
            max_tokens: 32_768,
            headers: None,
            compat: Some(ModelCompat {
                supports_long_cache_retention: Some(true),
                ..Default::default()
            }),
            ..Default::default()
        },
        Model {
            id: "gpt-4.1-mini".to_string(),
            name: "GPT-4.1 Mini (Responses)".to_string(),
            api: "openai-responses".to_string(),
            provider: "openai-responses".to_string(),
            base_url: "https://api.openai.com/v1".to_string(),
            reasoning: false,
            input: vec!["text".to_string(), "image".to_string()],
            cost: ModelCost {
                input: 0.4,
                output: 1.6,
                cache_read: 0.1,
                cache_write: 0.0,
            },
            context_window: 1_047_576,
            max_tokens: 32_768,
            headers: None,
            compat: Some(ModelCompat {
                supports_long_cache_retention: Some(true),
                ..Default::default()
            }),
            ..Default::default()
        },
        Model {
            id: "gpt-6-astra".to_string(),
            name: "GPT-6 Astra (Responses)".to_string(),
            api: "openai-responses".to_string(),
            provider: "openai-responses".to_string(),
            base_url: "https://api.openai.com/v1".to_string(),
            reasoning: true,
            input: vec!["text".to_string(), "image".to_string()],
            cost: ModelCost {
                input: 10.0,
                output: 50.0,
                cache_read: 1.0,
                cache_write: 0.0,
            },
            context_window: 1_050_000,
            max_tokens: 128_000,
            headers: None,
            compat: Some(ModelCompat {
                supports_long_cache_retention: Some(true),
                ..Default::default()
            }),
            ..Default::default()
        },
        Model {
            id: "gpt-6-sol".to_string(),
            name: "GPT-6 Sol (Responses)".to_string(),
            api: "openai-responses".to_string(),
            provider: "openai-responses".to_string(),
            base_url: "https://api.openai.com/v1".to_string(),
            reasoning: true,
            input: vec!["text".to_string(), "image".to_string()],
            cost: ModelCost {
                input: 2.0,
                output: 10.0,
                cache_read: 0.2,
                cache_write: 0.0,
            },
            context_window: 1_050_000,
            max_tokens: 128_000,
            headers: None,
            compat: Some(ModelCompat {
                supports_long_cache_retention: Some(true),
                ..Default::default()
            }),
            ..Default::default()
        },
        Model {
            id: "gpt-6-luna".to_string(),
            name: "GPT-6 Luna (Responses)".to_string(),
            api: "openai-responses".to_string(),
            provider: "openai-responses".to_string(),
            base_url: "https://api.openai.com/v1".to_string(),
            reasoning: true,
            input: vec!["text".to_string(), "image".to_string()],
            cost: ModelCost {
                input: 0.10,
                output: 0.50,
                cache_read: 0.01,
                cache_write: 0.0,
            },
            context_window: 1_050_000,
            max_tokens: 128_000,
            headers: None,
            compat: Some(ModelCompat {
                supports_long_cache_retention: Some(true),
                ..Default::default()
            }),
            ..Default::default()
        },

        // 4. Google models (google-generative-ai)
        Model {
            id: "gemini-3.8-flash".to_string(),
            name: "Gemini 3.8 Flash".to_string(),
            api: "google-generative-ai".to_string(),
            provider: "google".to_string(),
            base_url: "https://generativelanguage.googleapis.com/v1beta".to_string(),
            reasoning: true,
            input: vec!["text".to_string(), "image".to_string()],
            cost: ModelCost {
                input: 0.75,
                output: 3.75,
                cache_read: 0.075,
                cache_write: 0.0,
            },
            context_window: 1_048_576,
            max_tokens: 65_536,
            headers: None,
            ..Default::default()
        },
        Model {
            id: "gemini-3.5-flash-lite".to_string(),
            name: "Gemini 3.5 Flash Lite".to_string(),
            api: "google-generative-ai".to_string(),
            provider: "google".to_string(),
            base_url: "https://generativelanguage.googleapis.com/v1beta".to_string(),
            reasoning: true,
            input: vec!["text".to_string(), "image".to_string()],
            cost: ModelCost {
                input: 0.10,
                output: 0.40,
                cache_read: 0.01,
                cache_write: 0.0,
            },
            context_window: 1_048_576,
            max_tokens: 65_536,
            headers: None,
            ..Default::default()
        },
        Model {
            id: "gemini-4-hydrogen".to_string(),
            name: "Gemini 4 Hydrogen".to_string(),
            api: "google-generative-ai".to_string(),
            provider: "google".to_string(),
            base_url: "https://generativelanguage.googleapis.com/v1beta".to_string(),
            reasoning: true,
            input: vec!["text".to_string(), "image".to_string()],
            cost: ModelCost {
                input: 1.5,
                output: 7.5,
                cache_read: 0.075,
                cache_write: 0.0,
            },
            context_window: 1_048_576,
            max_tokens: 65_536,
            headers: None,
            ..Default::default()
        },
        Model {
            id: "gemini-4-carbon".to_string(),
            name: "Gemini 4 Carbon".to_string(),
            api: "google-generative-ai".to_string(),
            provider: "google".to_string(),
            base_url: "https://generativelanguage.googleapis.com/v1beta".to_string(),
            reasoning: true,
            input: vec!["text".to_string(), "image".to_string()],
            cost: ModelCost {
                input: 2.0,
                output: 10.0,
                cache_read: 0.1,
                cache_write: 0.0,
            },
            context_window: 1_048_576,
            max_tokens: 65_536,
            headers: None,
            ..Default::default()
        },
        Model {
            id: "gemini-4-neon".to_string(),
            name: "Gemini 4 Neon".to_string(),
            api: "google-generative-ai".to_string(),
            provider: "google".to_string(),
            base_url: "https://generativelanguage.googleapis.com/v1beta".to_string(),
            reasoning: true,
            input: vec!["text".to_string(), "image".to_string()],
            cost: ModelCost {
                input: 3.0,
                output: 15.0,
                cache_read: 0.15,
                cache_write: 0.0,
            },
            context_window: 1_048_576,
            max_tokens: 65_536,
            headers: None,
            ..Default::default()
        },

        // 5. Google Vertex models (google-vertex)
        Model {
            id: "gemini-3.8-flash".to_string(),
            name: "Gemini 3.8 Flash (Vertex)".to_string(),
            api: "google-vertex".to_string(),
            provider: "google-vertex".to_string(),
            base_url: "".to_string(),
            reasoning: true,
            input: vec!["text".to_string(), "image".to_string()],
            cost: ModelCost {
                input: 0.75,
                output: 3.75,
                cache_read: 0.075,
                cache_write: 0.0,
            },
            context_window: 1_048_576,
            max_tokens: 65_536,
            headers: None,
            ..Default::default()
        },
        Model {
            id: "gemini-3.5-flash-lite".to_string(),
            name: "Gemini 3.5 Flash Lite (Vertex)".to_string(),
            api: "google-vertex".to_string(),
            provider: "google-vertex".to_string(),
            base_url: "".to_string(),
            reasoning: true,
            input: vec!["text".to_string(), "image".to_string()],
            cost: ModelCost {
                input: 0.10,
                output: 0.40,
                cache_read: 0.01,
                cache_write: 0.0,
            },
            context_window: 1_048_576,
            max_tokens: 65_536,
            headers: None,
            ..Default::default()
        },
        Model {
            id: "gemini-4-hydrogen".to_string(),
            name: "Gemini 4 Hydrogen (Vertex)".to_string(),
            api: "google-vertex".to_string(),
            provider: "google-vertex".to_string(),
            base_url: "".to_string(),
            reasoning: true,
            input: vec!["text".to_string(), "image".to_string()],
            cost: ModelCost {
                input: 1.5,
                output: 7.5,
                cache_read: 0.075,
                cache_write: 0.0,
            },
            context_window: 1_048_576,
            max_tokens: 65_536,
            headers: None,
            ..Default::default()
        },
        Model {
            id: "gemini-4-carbon".to_string(),
            name: "Gemini 4 Carbon (Vertex)".to_string(),
            api: "google-vertex".to_string(),
            provider: "google-vertex".to_string(),
            base_url: "".to_string(),
            reasoning: true,
            input: vec!["text".to_string(), "image".to_string()],
            cost: ModelCost {
                input: 2.0,
                output: 10.0,
                cache_read: 0.1,
                cache_write: 0.0,
            },
            context_window: 1_048_576,
            max_tokens: 65_536,
            headers: None,
            ..Default::default()
        },
        Model {
            id: "gemini-4-neon".to_string(),
            name: "Gemini 4 Neon (Vertex)".to_string(),
            api: "google-vertex".to_string(),
            provider: "google-vertex".to_string(),
            base_url: "".to_string(),
            reasoning: true,
            input: vec!["text".to_string(), "image".to_string()],
            cost: ModelCost {
                input: 3.0,
                output: 15.0,
                cache_read: 0.15,
                cache_write: 0.0,
            },
            context_window: 1_048_576,
            max_tokens: 65_536,
            headers: None,
            ..Default::default()
        },

        // 6. Amazon Bedrock models (bedrock-converse-stream)
        Model {
            id: "global.anthropic.claude-sonnet-5-5".to_string(),
            name: "Claude Sonnet 5.5 (Bedrock)".to_string(),
            api: "bedrock-converse-stream".to_string(),
            provider: "amazon-bedrock".to_string(),
            base_url: "".to_string(),
            reasoning: true,
            input: vec!["text".to_string(), "image".to_string()],
            cost: ModelCost {
                input: 2.0,
                output: 10.0,
                cache_read: 0.10,
                cache_write: 2.50,
            },
            context_window: 1_000_000,
            max_tokens: 128_000,
            headers: None,
            compat: Some(ModelCompat {
                force_adaptive_thinking: Some(true),
                ..Default::default()
            }),
            ..Default::default()
        },
        Model {
            id: "global.anthropic.claude-opus-5-5".to_string(),
            name: "Claude Opus 5.5 (Bedrock)".to_string(),
            api: "bedrock-converse-stream".to_string(),
            provider: "amazon-bedrock".to_string(),
            base_url: "".to_string(),
            reasoning: true,
            input: vec!["text".to_string(), "image".to_string()],
            cost: ModelCost {
                input: 4.0,
                output: 20.0,
                cache_read: 0.20,
                cache_write: 5.0,
            },
            context_window: 1_000_000,
            max_tokens: 128_000,
            headers: None,
            compat: Some(ModelCompat {
                force_adaptive_thinking: Some(true),
                ..Default::default()
            }),
            ..Default::default()
        },
        Model {
            id: "global.anthropic.claude-fable-5-2".to_string(),
            name: "Claude Fable 5.2 (Bedrock)".to_string(),
            api: "bedrock-converse-stream".to_string(),
            provider: "amazon-bedrock".to_string(),
            base_url: "".to_string(),
            reasoning: true,
            input: vec!["text".to_string(), "image".to_string()],
            cost: ModelCost {
                input: 8.0,
                output: 40.0,
                cache_read: 0.20,
                cache_write: 10.0,
            },
            context_window: 1_000_000,
            max_tokens: 128_000,
            headers: None,
            compat: Some(ModelCompat {
                force_adaptive_thinking: Some(true),
                ..Default::default()
            }),
            ..Default::default()
        },

        // 7. Mistral models (mistral-conversations)
        Model {
            id: "mistral-large-latest".to_string(),
            name: "Mistral Large Latest".to_string(),
            api: "mistral-conversations".to_string(),
            provider: "mistral".to_string(),
            base_url: "https://api.mistral.ai/v1".to_string(),
            reasoning: false,
            input: vec!["text".to_string(), "image".to_string()],
            cost: ModelCost {
                input: 2.0,
                output: 6.0,
                cache_read: 0.2,
                cache_write: 0.0,
            },
            context_window: 128_000,
            max_tokens: 32_768,
            headers: None,
            ..Default::default()
        },
        Model {
            id: "codestral-latest".to_string(),
            name: "Codestral Latest".to_string(),
            api: "mistral-conversations".to_string(),
            provider: "mistral".to_string(),
            base_url: "https://api.mistral.ai/v1".to_string(),
            reasoning: false,
            input: vec!["text".to_string()],
            cost: ModelCost {
                input: 0.3,
                output: 0.9,
                cache_read: 0.03,
                cache_write: 0.0,
            },
            context_window: 256_000,
            max_tokens: 32_768,
            headers: None,
            ..Default::default()
        },
        Model {
            id: "magistral-medium-latest".to_string(),
            name: "Magistral Medium Latest".to_string(),
            api: "mistral-conversations".to_string(),
            provider: "mistral".to_string(),
            base_url: "https://api.mistral.ai/v1".to_string(),
            reasoning: true,
            input: vec!["text".to_string(), "image".to_string()],
            cost: ModelCost {
                input: 1.5,
                output: 4.5,
                cache_read: 0.15,
                cache_write: 0.0,
            },
            context_window: 128_000,
            max_tokens: 32_768,
            headers: None,
            ..Default::default()
        },

        // 8. Azure OpenAI Responses models (azure-openai-responses)
        Model {
            id: "gpt-6.2-sol".to_string(),
            name: "GPT-6.2 Sol (Azure Responses)".to_string(),
            api: "azure-openai-responses".to_string(),
            provider: "azure-openai-responses".to_string(),
            base_url: "".to_string(),
            reasoning: true,
            input: vec!["text".to_string(), "image".to_string()],
            cost: ModelCost {
                input: 2.0,
                output: 10.0,
                cache_read: 0.20,
                cache_write: 0.0,
            },
            context_window: 1_050_000,
            max_tokens: 128_000,
            headers: None,
            ..Default::default()
        },
        Model {
            id: "gpt-6.2-astra".to_string(),
            name: "GPT-6.2 Astra (Azure Responses)".to_string(),
            api: "azure-openai-responses".to_string(),
            provider: "azure-openai-responses".to_string(),
            base_url: "".to_string(),
            reasoning: true,
            input: vec!["text".to_string(), "image".to_string()],
            cost: ModelCost {
                input: 8.0,
                output: 40.0,
                cache_read: 0.80,
                cache_write: 0.0,
            },
            context_window: 1_050_000,
            max_tokens: 128_000,
            headers: None,
            ..Default::default()
        },
        Model {
            id: "gpt-4.1".to_string(),
            name: "GPT-4.1 (Azure Responses)".to_string(),
            api: "azure-openai-responses".to_string(),
            provider: "azure-openai-responses".to_string(),
            base_url: "".to_string(),
            reasoning: false,
            input: vec!["text".to_string(), "image".to_string()],
            cost: ModelCost {
                input: 2.0,
                output: 8.0,
                cache_read: 0.5,
                cache_write: 0.0,
            },
            context_window: 1_047_576,
            max_tokens: 32_768,
            headers: None,
            ..Default::default()
        },

        // 9. OpenRouter models (openai-completions)
        Model {
            id: "anthropic/claude-sonnet-5.5".to_string(),
            name: "Claude Sonnet 5.5 (OpenRouter)".to_string(),
            api: "openai-completions".to_string(),
            provider: "openrouter".to_string(),
            base_url: "https://openrouter.ai/api/v1".to_string(),
            reasoning: true,
            input: vec!["text".to_string(), "image".to_string()],
            cost: ModelCost {
                input: 2.0,
                output: 10.0,
                cache_read: 0.10,
                cache_write: 2.50,
            },
            context_window: 1_000_000,
            max_tokens: 128_000,
            headers: None,
            ..Default::default()
        },
        Model {
            id: "openai/gpt-6.2-sol".to_string(),
            name: "GPT-6.2 Sol (OpenRouter)".to_string(),
            api: "openai-completions".to_string(),
            provider: "openrouter".to_string(),
            base_url: "https://openrouter.ai/api/v1".to_string(),
            reasoning: true,
            input: vec!["text".to_string(), "image".to_string()],
            cost: ModelCost {
                input: 2.0,
                output: 10.0,
                cache_read: 0.20,
                cache_write: 0.0,
            },
            context_window: 1_050_000,
            max_tokens: 128_000,
            headers: None,
            ..Default::default()
        },
        Model {
            id: "deepseek/deepseek-v4.1-flash".to_string(),
            name: "DeepSeek V4.1 Flash (OpenRouter)".to_string(),
            api: "openai-completions".to_string(),
            provider: "openrouter".to_string(),
            base_url: "https://openrouter.ai/api/v1".to_string(),
            reasoning: true,
            input: vec!["text".to_string()],
            cost: ModelCost {
                input: 0.30,
                output: 1.20,
                cache_read: 0.03,
                cache_write: 0.0,
            },
            context_window: 1_000_000,
            max_tokens: 64_000,
            headers: None,
            ..Default::default()
        },

        // 9b. OpenRouter free models (openai-completions, cost = 0)
        Model {
            id: "nvidia/nemotron-3-ultra-550b-a55b:free".to_string(),
            name: "Nemotron 3 Ultra 550B (OpenRouter, free)".to_string(),
            api: "openai-completions".to_string(),
            provider: "openrouter".to_string(),
            base_url: "https://openrouter.ai/api/v1".to_string(),
            reasoning: true,
            input: vec!["text".to_string()],
            cost: ModelCost {
                input: 0.0,
                output: 0.0,
                cache_read: 0.0,
                cache_write: 0.0,
            },
            context_window: 1_000_000,
            max_tokens: 65_536,
            headers: None,
            ..Default::default()
        },
        Model {
            id: "nvidia/nemotron-3.5-lightning:free".to_string(),
            name: "Nemotron 3.5 Lightning (OpenRouter, free)".to_string(),
            api: "openai-completions".to_string(),
            provider: "openrouter".to_string(),
            base_url: "https://openrouter.ai/api/v1".to_string(),
            reasoning: true,
            input: vec!["text".to_string()],
            cost: ModelCost {
                input: 0.0,
                output: 0.0,
                cache_read: 0.0,
                cache_write: 0.0,
            },
            context_window: 1_000_000,
            max_tokens: 65_536,
            headers: None,
            ..Default::default()
        },
        Model {
            id: "nvidia/nemotron-3.5-super-vl:free".to_string(),
            name: "Nemotron 3.5 Super VL (OpenRouter, free)".to_string(),
            api: "openai-completions".to_string(),
            provider: "openrouter".to_string(),
            base_url: "https://openrouter.ai/api/v1".to_string(),
            reasoning: false,
            input: vec!["text".to_string(), "image".to_string()],
            cost: ModelCost {
                input: 0.0,
                output: 0.0,
                cache_read: 0.0,
                cache_write: 0.0,
            },
            context_window: 1_000_000,
            max_tokens: 65_536,
            headers: None,
            ..Default::default()
        },
        Model {
            id: "nvidia/nemotron-3-nano-omni-30b-a3b-reasoning:free".to_string(),
            name: "Nemotron 3 Nano Omni 30B Reasoning (OpenRouter, free)".to_string(),
            api: "openai-completions".to_string(),
            provider: "openrouter".to_string(),
            base_url: "https://openrouter.ai/api/v1".to_string(),
            reasoning: true,
            input: vec!["text".to_string(), "image".to_string()],
            cost: ModelCost {
                input: 0.0,
                output: 0.0,
                cache_read: 0.0,
                cache_write: 0.0,
            },
            context_window: 256_000,
            max_tokens: 65_536,
            headers: None,
            ..Default::default()
        },
        Model {
            id: "google/gemma-4-31b-it:free".to_string(),
            name: "Gemma 4 31B IT (OpenRouter, free)".to_string(),
            api: "openai-completions".to_string(),
            provider: "openrouter".to_string(),
            base_url: "https://openrouter.ai/api/v1".to_string(),
            reasoning: false,
            input: vec!["text".to_string(), "image".to_string()],
            cost: ModelCost {
                input: 0.0,
                output: 0.0,
                cache_read: 0.0,
                cache_write: 0.0,
            },
            context_window: 262_144,
            max_tokens: 32_768,
            headers: None,
            ..Default::default()
        },
        Model {
            id: "inclusionai/ling-3.2-flash:free".to_string(),
            name: "Ling 3.2 Flash (OpenRouter, free)".to_string(),
            api: "openai-completions".to_string(),
            provider: "openrouter".to_string(),
            base_url: "https://openrouter.ai/api/v1".to_string(),
            reasoning: true,
            input: vec!["text".to_string(), "image".to_string()],
            cost: ModelCost {
                input: 0.0,
                output: 0.0,
                cache_read: 0.0,
                cache_write: 0.0,
            },
            context_window: 1_048_576,
            max_tokens: 65_536,
            headers: None,
            ..Default::default()
        },
        Model {
            id: "openrouter/free".to_string(),
            name: "OpenRouter Free Router".to_string(),
            api: "openai-completions".to_string(),
            provider: "openrouter".to_string(),
            base_url: "https://openrouter.ai/api/v1".to_string(),
            reasoning: false,
            input: vec!["text".to_string(), "image".to_string()],
            cost: ModelCost {
                input: 0.0,
                output: 0.0,
                cache_read: 0.0,
                cache_write: 0.0,
            },
            context_window: 200_000,
            max_tokens: 32_768,
            headers: None,
            ..Default::default()
        },

        // 10. Groq models (openai-completions)
        Model {
            id: "openai/gpt-oss-120b".to_string(),
            name: "GPT-OSS 120B (Groq)".to_string(),
            api: "openai-completions".to_string(),
            provider: "groq".to_string(),
            base_url: "https://api.groq.com/openai/v1".to_string(),
            reasoning: true,
            input: vec!["text".to_string()],
            cost: ModelCost {
                input: 0.15,
                output: 0.60,
                cache_read: 0.0,
                cache_write: 0.0,
            },
            context_window: 131_072,
            max_tokens: 65_536,
            headers: None,
            ..Default::default()
        },
        Model {
            id: "openai/gpt-oss-20b".to_string(),
            name: "GPT-OSS 20B (Groq)".to_string(),
            api: "openai-completions".to_string(),
            provider: "groq".to_string(),
            base_url: "https://api.groq.com/openai/v1".to_string(),
            reasoning: true,
            input: vec!["text".to_string()],
            cost: ModelCost {
                input: 0.075,
                output: 0.30,
                cache_read: 0.0,
                cache_write: 0.0,
            },
            context_window: 131_072,
            max_tokens: 65_536,
            headers: None,
            ..Default::default()
        },

        // 11. DeepSeek models (openai-completions)
        Model {
            id: "deepseek-flash".to_string(),
            name: "DeepSeek V4.1 Flash".to_string(),
            api: "openai-completions".to_string(),
            provider: "deepseek".to_string(),
            base_url: "https://api.deepseek.com/v1".to_string(),
            reasoning: true,
            input: vec!["text".to_string()],
            cost: ModelCost {
                input: 0.30,
                output: 1.20,
                cache_read: 0.03,
                cache_write: 0.0,
            },
            context_window: 1_000_000,
            max_tokens: 64_000,
            headers: None,
            ..Default::default()
        },

        // 12. xAI models (openai-completions)
        Model {
            id: "grok-4.7".to_string(),
            name: "Grok 4.7".to_string(),
            api: "openai-completions".to_string(),
            provider: "xai".to_string(),
            base_url: "https://api.x.ai/v1".to_string(),
            reasoning: true,
            input: vec!["text".to_string(), "image".to_string()],
            cost: ModelCost {
                input: 2.0,
                output: 6.0,
                cache_read: 0.20,
                cache_write: 0.0,
            },
            context_window: 500_000,
            max_tokens: 64_000,
            headers: None,
            ..Default::default()
        },
        Model {
            id: "grok-4.3".to_string(),
            name: "Grok 4.3".to_string(),
            api: "openai-completions".to_string(),
            provider: "xai".to_string(),
            base_url: "https://api.x.ai/v1".to_string(),
            reasoning: true,
            input: vec!["text".to_string(), "image".to_string()],
            cost: ModelCost {
                input: 1.25,
                output: 2.50,
                cache_read: 0.125,
                cache_write: 0.0,
            },
            context_window: 1_000_000,
            max_tokens: 64_000,
            headers: None,
            ..Default::default()
        },
        Model {
            id: "grok-3".to_string(),
            name: "Grok 3".to_string(),
            api: "openai-completions".to_string(),
            provider: "xai".to_string(),
            base_url: "https://api.x.ai/v1".to_string(),
            reasoning: false,
            input: vec!["text".to_string()],
            cost: ModelCost {
                input: 3.0,
                output: 15.0,
                cache_read: 0.75,
                cache_write: 0.0,
            },
            context_window: 131_072,
            max_tokens: 32_768,
            headers: None,
            ..Default::default()
        },
        Model {
            id: "grok-3-mini".to_string(),
            name: "Grok 3 Mini".to_string(),
            api: "openai-completions".to_string(),
            provider: "xai".to_string(),
            base_url: "https://api.x.ai/v1".to_string(),
            reasoning: true,
            input: vec!["text".to_string()],
            cost: ModelCost {
                input: 0.3,
                output: 0.5,
                cache_read: 0.075,
                cache_write: 0.0,
            },
            context_window: 131_072,
            max_tokens: 32_768,
            headers: None,
            thinking_level_map: Some(HashMap::from([
                ("minimal".to_string(), Some("low".to_string())),
                ("medium".to_string(), Some("high".to_string())),
                ("xhigh".to_string(), Some("high".to_string())),
                ("max".to_string(), Some("high".to_string())),
            ])),
            ..Default::default()
        },

        // 13. Cerebras models (openai-completions)
        Model {
            id: "llama-3.3-70b".to_string(),
            name: "Llama 3.3 70B (Cerebras)".to_string(),
            api: "openai-completions".to_string(),
            provider: "cerebras".to_string(),
            base_url: "https://api.cerebras.ai/v1".to_string(),
            reasoning: false,
            input: vec!["text".to_string()],
            cost: ModelCost {
                input: 0.6,
                output: 0.6,
                cache_read: 0.0,
                cache_write: 0.0,
            },
            context_window: 128_000,
            max_tokens: 8192,
            headers: None,
            ..Default::default()
        },
        Model {
            id: "qwen-3-32b".to_string(),
            name: "Qwen 3 32B (Cerebras)".to_string(),
            api: "openai-completions".to_string(),
            provider: "cerebras".to_string(),
            base_url: "https://api.cerebras.ai/v1".to_string(),
            reasoning: false,
            input: vec!["text".to_string()],
            cost: ModelCost {
                input: 0.4,
                output: 0.4,
                cache_read: 0.0,
                cache_write: 0.0,
            },
            context_window: 128_000,
            max_tokens: 8192,
            headers: None,
            ..Default::default()
        },

        // 14. Together models (openai-completions)
        Model {
            id: "deepseek-ai/DeepSeek-V4.1-Flash".to_string(),
            name: "DeepSeek V4.1 Flash (Together)".to_string(),
            api: "openai-completions".to_string(),
            provider: "together".to_string(),
            base_url: "https://api.together.xyz/v1".to_string(),
            reasoning: true,
            input: vec!["text".to_string()],
            cost: ModelCost {
                input: 0.30,
                output: 1.20,
                cache_read: 0.0,
                cache_write: 0.0,
            },
            context_window: 1_000_000,
            max_tokens: 64_000,
            headers: None,
            ..Default::default()
        },
        Model {
            id: "openai/gpt-oss-120b".to_string(),
            name: "GPT-OSS 120B (Together)".to_string(),
            api: "openai-completions".to_string(),
            provider: "together".to_string(),
            base_url: "https://api.together.xyz/v1".to_string(),
            reasoning: true,
            input: vec!["text".to_string()],
            cost: ModelCost {
                input: 0.15,
                output: 0.60,
                cache_read: 0.0,
                cache_write: 0.0,
            },
            context_window: 131_072,
            max_tokens: 65_536,
            headers: None,
            ..Default::default()
        },

        // 15. Fireworks models (openai-completions)
        Model {
            id: "accounts/fireworks/models/deepseek-v4p1-flash".to_string(),
            name: "DeepSeek V4.1 Flash (Fireworks)".to_string(),
            api: "openai-completions".to_string(),
            provider: "fireworks".to_string(),
            base_url: "https://api.fireworks.ai/inference/v1".to_string(),
            reasoning: true,
            input: vec!["text".to_string()],
            cost: ModelCost {
                input: 0.30,
                output: 1.20,
                cache_read: 0.0,
                cache_write: 0.0,
            },
            context_window: 1_000_000,
            max_tokens: 64_000,
            headers: None,
            ..Default::default()
        },
        Model {
            id: "accounts/fireworks/models/gpt-oss-120b".to_string(),
            name: "GPT-OSS 120B (Fireworks)".to_string(),
            api: "openai-completions".to_string(),
            provider: "fireworks".to_string(),
            base_url: "https://api.fireworks.ai/inference/v1".to_string(),
            reasoning: true,
            input: vec!["text".to_string()],
            cost: ModelCost {
                input: 0.15,
                output: 0.60,
                cache_read: 0.0,
                cache_write: 0.0,
            },
            context_window: 131_072,
            max_tokens: 65_536,
            headers: None,
            ..Default::default()
        },

        // 16. GitHub Copilot models (openai-completions)
        Model {
            id: "gpt-4.1".to_string(),
            name: "GPT-4.1 (GitHub Copilot)".to_string(),
            api: "openai-completions".to_string(),
            provider: "github-copilot".to_string(),
            base_url: "https://api.githubcopilot.com".to_string(),
            reasoning: false,
            input: vec!["text".to_string(), "image".to_string()],
            cost: ModelCost::default(),
            context_window: 1_047_576,
            max_tokens: 32_768,
            headers: None,
            ..Default::default()
        },
        Model {
            id: "claude-sonnet-5.5".to_string(),
            name: "Claude Sonnet 5.5 (GitHub Copilot)".to_string(),
            api: "openai-completions".to_string(),
            provider: "github-copilot".to_string(),
            base_url: "https://api.githubcopilot.com".to_string(),
            reasoning: true,
            input: vec!["text".to_string(), "image".to_string()],
            cost: ModelCost::default(),
            context_window: 1_000_000,
            max_tokens: 64_000,
            headers: None,
            ..Default::default()
        },
    ]
}

/// Returns the primary environment variable name storing the API key for a provider.
pub fn env_api_key_name(provider: &str) -> &'static str {
    match provider.trim().to_ascii_lowercase().as_str() {
        "anthropic" => "ANTHROPIC_API_KEY",
        "openai" | "openai-responses" => "OPENAI_API_KEY",
        "google" => "GEMINI_API_KEY",
        "google-vertex" => "GOOGLE_CLOUD_API_KEY",
        "amazon-bedrock" => "AWS_ACCESS_KEY_ID",
        "mistral" => "MISTRAL_API_KEY",
        "azure" | "azure-openai" | "azure-openai-responses" => "AZURE_OPENAI_API_KEY",
        "openrouter" => "OPENROUTER_API_KEY",
        "groq" => "GROQ_API_KEY",
        "deepseek" => "DEEPSEEK_API_KEY",
        "xai" => "XAI_API_KEY",
        "cerebras" => "CEREBRAS_API_KEY",
        "together" => "TOGETHER_API_KEY",
        "fireworks" => "FIREWORKS_API_KEY",
        "github-copilot" => "COPILOT_GITHUB_TOKEN",
        _ => "API_KEY",
    }
}

/// Returns the default base URL for a provider if standard/applicable.
pub fn default_base_url(provider: &str) -> Option<&'static str> {
    match provider.trim().to_ascii_lowercase().as_str() {
        "anthropic" => Some("https://api.anthropic.com/v1"),
        "openai" | "openai-responses" => Some("https://api.openai.com/v1"),
        "google" => Some("https://generativelanguage.googleapis.com/v1beta"),
        "mistral" => Some("https://api.mistral.ai/v1"),
        "openrouter" => Some("https://openrouter.ai/api/v1"),
        "groq" => Some("https://api.groq.com/openai/v1"),
        "deepseek" => Some("https://api.deepseek.com/v1"),
        "xai" => Some("https://api.x.ai/v1"),
        "cerebras" => Some("https://api.cerebras.ai/v1"),
        "together" => Some("https://api.together.xyz/v1"),
        "fireworks" => Some("https://api.fireworks.ai/inference/v1"),
        "github-copilot" => Some("https://api.githubcopilot.com"),
        _ => None,
    }
}

/// Resolves a model given either (provider, Some(model_id)) or a single identifier string
/// (e.g., "anthropic/claude-sonnet-5-5", "gpt-6.2-sol", or "google").
pub fn resolve_model(provider_or_id: &str, model_id: Option<&str>) -> Option<Model> {
    fn normalize_provider(raw: &str) -> &str {
        let trimmed = raw.trim();
        if crate::azure_openai::is_azure_openai_provider(trimmed) {
            "azure-openai-responses"
        } else {
            trimmed
        }
    }
    let models = builtin_models_slice();

    if let Some(id) = model_id {
        let prov = normalize_provider(provider_or_id);
        let id_trimmed = id.trim();
        return models
            .iter()
            .find(|m| {
                m.provider.eq_ignore_ascii_case(prov) && m.id.eq_ignore_ascii_case(id_trimmed)
            })
            .cloned();
    }

    let trimmed = provider_or_id.trim();

    // 1. Check slash notation: "provider/model_id"
    if let Some((prov, id)) = trimmed.split_once('/') {
        let norm_prov = normalize_provider(prov);
        let id_trimmed = id.trim();
        if let Some(found) = models
            .iter()
            .find(|m| m.provider.eq_ignore_ascii_case(norm_prov) && m.id.eq_ignore_ascii_case(id_trimmed))
        {
            return Some(found.clone());
        }
    }

    // 2. Check exact model id match (preferring direct providers over aggregators when inferred)
    let prefer_direct = crate::model_discovery::infer_provider_from_model_id(trimmed).is_some();
    if prefer_direct {
        if let Some(found) = models.iter().find(|m| {
            m.id.eq_ignore_ascii_case(trimmed)
                && !m.provider.eq_ignore_ascii_case("github-copilot")
                && !m.provider.eq_ignore_ascii_case("openrouter")
        }) {
            return Some(found.clone());
        }
    }
    if let Some(found) = models
        .iter()
        .find(|m| m.id.eq_ignore_ascii_case(trimmed))
    {
        return Some(found.clone());
    }

    // 3. Check provider default fallback
    let norm_prov = normalize_provider(trimmed);
    models
        .iter()
        .find(|m| m.provider.eq_ignore_ascii_case(norm_prov))
        .cloned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_builtin_models_contains_keys() {
        let models = builtin_models();
        let ids: Vec<&str> = models.iter().map(|m| m.id.as_str()).collect();

        assert!(ids.contains(&"claude-sonnet-5-5"));
        assert!(ids.contains(&"claude-opus-5-5"));
        assert!(ids.contains(&"claude-fable-5-2"));
        assert!(ids.contains(&"claude-haiku-5-5"));
        assert!(ids.contains(&"gpt-6.2-sol"));
        assert!(ids.contains(&"gpt-6.2-astra"));
        assert!(ids.contains(&"gpt-6.1-terra"));
        assert!(ids.contains(&"gpt-4.1"));
        assert!(ids.contains(&"gpt-4.1-mini"));
        assert!(ids.contains(&"gemini-3.8-flash"));
        assert!(ids.contains(&"gemini-3.5-flash-lite"));
        assert!(ids.contains(&"global.anthropic.claude-sonnet-5-5"));
        assert!(ids.contains(&"global.anthropic.claude-opus-5-5"));
        assert!(ids.contains(&"mistral-large-latest"));
        assert!(ids.contains(&"codestral-latest"));
        assert!(ids.contains(&"magistral-medium-latest"));
        assert!(ids.contains(&"openai/gpt-oss-120b"));
        assert!(ids.contains(&"openai/gpt-oss-20b"));
        assert!(ids.contains(&"deepseek-flash"));
        assert!(ids.contains(&"grok-4.7"));
        assert!(ids.contains(&"grok-4.3"));
    }

    #[test]
    fn test_resolve_model() {
        let m1 = resolve_model("anthropic", Some("claude-sonnet-5-5")).unwrap();
        assert_eq!(m1.id, "claude-sonnet-5-5");
        assert_eq!(m1.provider, "anthropic");

        let m2 = resolve_model("openai/gpt-6.2-sol", None).unwrap();
        assert_eq!(m2.id, "gpt-6.2-sol");
        assert_eq!(m2.provider, "openai");
        assert_eq!(m2.api, "openai-responses");

        let m3 = resolve_model("gemini-3.8-flash", None).unwrap();
        assert_eq!(m3.id, "gemini-3.8-flash");
        assert_eq!(m3.provider, "google");

        let m4 = resolve_model("anthropic", None).unwrap();
        assert_eq!(m4.provider, "anthropic");

        let m_mistral = resolve_model("mistral", Some("codestral-latest")).unwrap();
        assert_eq!(m_mistral.id, "codestral-latest");
        assert_eq!(m_mistral.provider, "mistral");

        let m_bedrock = resolve_model("amazon-bedrock", Some("global.anthropic.claude-sonnet-5-5")).unwrap();
        assert_eq!(m_bedrock.id, "global.anthropic.claude-sonnet-5-5");

        let m_openrouter = resolve_model("openrouter", Some("anthropic/claude-sonnet-5.5")).unwrap();
        assert_eq!(m_openrouter.id, "anthropic/claude-sonnet-5.5");

        let m5 = resolve_model("unknown-provider", Some("unknown-model"));
        assert!(m5.is_none());
    }

    #[test]
    fn test_env_api_key_name() {
        assert_eq!(env_api_key_name("anthropic"), "ANTHROPIC_API_KEY");
        assert_eq!(env_api_key_name("openai"), "OPENAI_API_KEY");
        assert_eq!(env_api_key_name("google"), "GEMINI_API_KEY");
        assert_eq!(env_api_key_name("google-vertex"), "GOOGLE_CLOUD_API_KEY");
        assert_eq!(env_api_key_name("amazon-bedrock"), "AWS_ACCESS_KEY_ID");
        assert_eq!(env_api_key_name("mistral"), "MISTRAL_API_KEY");
        assert_eq!(env_api_key_name("azure"), "AZURE_OPENAI_API_KEY");
        assert_eq!(env_api_key_name("azure-openai"), "AZURE_OPENAI_API_KEY");
        assert_eq!(env_api_key_name("azure-openai-responses"), "AZURE_OPENAI_API_KEY");
        assert_eq!(env_api_key_name("groq"), "GROQ_API_KEY");
        assert_eq!(env_api_key_name("deepseek"), "DEEPSEEK_API_KEY");
        assert_eq!(env_api_key_name("github-copilot"), "COPILOT_GITHUB_TOKEN");
    }

    #[test]
    fn test_default_base_url() {
        assert_eq!(default_base_url("anthropic"), Some("https://api.anthropic.com/v1"));
        assert_eq!(default_base_url("openai"), Some("https://api.openai.com/v1"));
        assert_eq!(default_base_url("mistral"), Some("https://api.mistral.ai/v1"));
        assert_eq!(default_base_url("groq"), Some("https://api.groq.com/openai/v1"));
        assert_eq!(default_base_url("deepseek"), Some("https://api.deepseek.com/v1"));
        assert_eq!(default_base_url("google-vertex"), None);
        assert_eq!(default_base_url("amazon-bedrock"), None);
        assert_eq!(default_base_url("unknown"), None);
    }

    #[test]
    fn test_openrouter_free_models_are_cataloged_and_cost_zero() {
        let free_ids = [
            "nvidia/nemotron-3-ultra-550b-a55b:free",
            "nvidia/nemotron-3.5-lightning:free",
            "nvidia/nemotron-3.5-super-vl:free",
            "nvidia/nemotron-3-nano-omni-30b-a3b-reasoning:free",
            "google/gemma-4-31b-it:free",
            "inclusionai/ling-3.2-flash:free",
            "openrouter/free",
        ];
        for id in free_ids {
            let m = resolve_model("openrouter", Some(id))
                .unwrap_or_else(|| panic!("missing free OpenRouter model: {id}"));
            assert_eq!(m.provider, "openrouter");
            assert_eq!(m.api, "openai-completions");
            assert_eq!(m.cost.input, 0.0, "{id} must be free on input");
            assert_eq!(m.cost.output, 0.0, "{id} must be free on output");
        }
    }

    #[test]
    fn test_grok3_reasoning_false_and_provider_normalization() {
        let grok3 = resolve_model("xai", Some("grok-3")).unwrap();
        assert!(!grok3.reasoning);
        let grok3_mini = resolve_model("xai", Some("grok-3-mini")).unwrap();
        assert!(grok3_mini.reasoning);

        assert_eq!(env_api_key_name(" OpenAI "), "OPENAI_API_KEY");
        assert_eq!(
            default_base_url(" Anthropic "),
            Some("https://api.anthropic.com/v1")
        );
    }

    #[test]
    fn test_catalog_includes_2026_claude5_and_gpt6_while_keeping_provider_defaults() {
        let fable = resolve_model("anthropic", Some("claude-fable-5-2")).expect("claude-fable-5-2");
        assert_eq!(fable.context_window, 1_000_000);
        assert_eq!(fable.max_tokens, 128_000);
        assert_eq!(fable.cost.cache_read, 0.20);
        assert!(fable.reasoning);

        let opus55 = resolve_model("anthropic", Some("claude-opus-5-5")).expect("claude-opus-5-5");
        assert_eq!(opus55.context_window, 1_000_000);
        assert_eq!(opus55.max_tokens, 128_000);
        assert_eq!(opus55.cost.cache_read, 0.20);

        for (prov, id) in [
            ("openai", "gpt-6.2-astra"),
            ("openai", "gpt-6.2-sol"),
            ("openai", "gpt-6.1-terra"),
            ("openai", "gpt-6-astra"),
            ("openai", "gpt-6-sol"),
            ("openai", "gpt-6-luna"),
            ("openai-responses", "gpt-6.2-astra"),
            ("openai-responses", "gpt-6.2-sol"),
            ("openai-responses", "gpt-6.1-terra"),
            ("openai-responses", "gpt-6-astra"),
            ("openai-responses", "gpt-6-sol"),
            ("openai-responses", "gpt-6-luna"),
        ] {
            let m = resolve_model(prov, Some(id)).unwrap_or_else(|| panic!("missing {prov}/{id}"));
            assert_eq!(m.api, "openai-responses", "{prov}/{id} api");
            assert_eq!(m.context_window, 1_050_000, "{prov}/{id} ctx");
            assert_eq!(m.max_tokens, 128_000, "{prov}/{id} max_tokens");
            assert!(m.reasoning, "{prov}/{id} reasoning");
        }

        assert!(resolve_model("amazon-bedrock", Some("global.anthropic.claude-sonnet-5-5")).is_some());
        assert!(resolve_model("amazon-bedrock", Some("global.anthropic.claude-opus-5-5")).is_some());
        assert!(resolve_model("amazon-bedrock", Some("global.anthropic.claude-fable-5-2")).is_some());

        assert_eq!(resolve_model("anthropic", None).unwrap().id, "claude-sonnet-5-5");
        assert_eq!(resolve_model("openai", None).unwrap().id, "gpt-6.2-sol");
        assert_eq!(resolve_model("google", None).unwrap().id, "gemini-3.8-flash");
        assert_eq!(resolve_model("groq", None).unwrap().id, "openai/gpt-oss-120b");
        assert_eq!(resolve_model("deepseek", None).unwrap().id, "deepseek-flash");
        assert_eq!(resolve_model("xai", None).unwrap().id, "grok-4.7");
    }

    #[test]
    fn test_catalog_includes_gemini_4_and_38_while_keeping_provider_defaults() {
        for prov in ["google", "google-vertex"] {
            for id in [
                "gemini-3.8-flash",
                "gemini-3.5-flash-lite",
                "gemini-4-hydrogen",
                "gemini-4-carbon",
                "gemini-4-neon",
            ] {
                let m = resolve_model(prov, Some(id))
                    .unwrap_or_else(|| panic!("missing {prov}/{id}"));
                assert_eq!(m.context_window, 1_048_576, "{prov}/{id} ctx");
                assert_eq!(m.max_tokens, 65_536, "{prov}/{id} max_tokens");
                assert!(m.reasoning, "{prov}/{id} reasoning");
            }
        }
        assert_eq!(resolve_model("google", None).unwrap().id, "gemini-3.8-flash");
        assert_eq!(
            resolve_model("google-vertex", None).unwrap().id,
            "gemini-3.8-flash"
        );
        let azure = resolve_model(" azure ", Some(" gpt-6.2-sol ")).expect("azure alias resolves");
        assert_eq!(azure.provider, "azure-openai-responses");
        assert_eq!(azure.id, "gpt-6.2-sol");
    }
}
