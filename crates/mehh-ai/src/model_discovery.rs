//! Provider metadata specifications, thinking profiles, and live model discovery.

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use serde::Deserialize;

use crate::anthropic::is_oauth_token;
use crate::catalog::builtin_models_slice;
use crate::http_safety::{check_url_host_policy, normalize_and_validate_http_url, DnsPolicy};
use crate::oauth::redact_error_body;
use crate::types::{Model, ModelCompat, ModelCost, ThinkingLevel};

const MODEL_DISCOVERY_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_MODEL_LIST_BYTES: usize = 4 * 1024 * 1024;
const MAX_DISCOVERY_ERROR_BYTES: usize = 32 * 1024;
const MAX_DISCOVERY_ERROR_CHARS: usize = 512;

/// Authentication mechanisms supported by a known provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderAuthMethod {
    ApiKey,
    OAuth,
}

/// Canonical metadata for a built-in LLM provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProviderSpec {
    pub id: &'static str,
    pub display_name: &'static str,
    pub api: &'static str,
    pub default_base_url: &'static str,
    pub env_var: &'static str,
    pub auth_methods: &'static [ProviderAuthMethod],
    pub supports_live_models: bool,
}

/// Ordered catalog of first-class providers shown in the connect UI.
pub const KNOWN_PROVIDERS: &[ProviderSpec] = &[
    ProviderSpec {
        id: "anthropic",
        display_name: "Anthropic (Claude)",
        api: "anthropic-messages",
        default_base_url: "https://api.anthropic.com/v1",
        env_var: "ANTHROPIC_API_KEY",
        auth_methods: &[ProviderAuthMethod::ApiKey],
        supports_live_models: true,
    },
    ProviderSpec {
        id: "openai",
        display_name: "OpenAI",
        api: "openai-responses",
        default_base_url: "https://api.openai.com/v1",
        env_var: "OPENAI_API_KEY",
        auth_methods: &[ProviderAuthMethod::ApiKey, ProviderAuthMethod::OAuth],
        supports_live_models: true,
    },
    ProviderSpec {
        id: "google",
        display_name: "Google (Gemini)",
        api: "google-generative-ai",
        default_base_url: "https://generativelanguage.googleapis.com/v1beta",
        env_var: "GEMINI_API_KEY",
        auth_methods: &[ProviderAuthMethod::ApiKey],
        supports_live_models: true,
    },
    ProviderSpec {
        id: "openrouter",
        display_name: "OpenRouter",
        api: "openai-completions",
        default_base_url: "https://openrouter.ai/api/v1",
        env_var: "OPENROUTER_API_KEY",
        auth_methods: &[ProviderAuthMethod::ApiKey],
        supports_live_models: true,
    },
    ProviderSpec {
        id: "github-copilot",
        display_name: "GitHub Copilot",
        api: "openai-completions",
        default_base_url: "https://api.githubcopilot.com",
        env_var: "COPILOT_GITHUB_TOKEN",
        auth_methods: &[ProviderAuthMethod::OAuth, ProviderAuthMethod::ApiKey],
        supports_live_models: true,
    },
    ProviderSpec {
        id: "deepseek",
        display_name: "DeepSeek",
        api: "openai-completions",
        default_base_url: "https://api.deepseek.com/v1",
        env_var: "DEEPSEEK_API_KEY",
        auth_methods: &[ProviderAuthMethod::ApiKey],
        supports_live_models: true,
    },
    ProviderSpec {
        id: "groq",
        display_name: "Groq",
        api: "openai-completions",
        default_base_url: "https://api.groq.com/openai/v1",
        env_var: "GROQ_API_KEY",
        auth_methods: &[ProviderAuthMethod::ApiKey],
        supports_live_models: true,
    },
    ProviderSpec {
        id: "xai",
        display_name: "xAI (Grok)",
        api: "openai-completions",
        default_base_url: "https://api.x.ai/v1",
        env_var: "XAI_API_KEY",
        auth_methods: &[ProviderAuthMethod::ApiKey],
        supports_live_models: true,
    },
    ProviderSpec {
        id: "mistral",
        display_name: "Mistral",
        api: "mistral-conversations",
        default_base_url: "https://api.mistral.ai/v1",
        env_var: "MISTRAL_API_KEY",
        auth_methods: &[ProviderAuthMethod::ApiKey],
        supports_live_models: true,
    },
    ProviderSpec {
        id: "together",
        display_name: "Together AI",
        api: "openai-completions",
        default_base_url: "https://api.together.xyz/v1",
        env_var: "TOGETHER_API_KEY",
        auth_methods: &[ProviderAuthMethod::ApiKey],
        supports_live_models: true,
    },
    ProviderSpec {
        id: "fireworks",
        display_name: "Fireworks AI",
        api: "openai-completions",
        default_base_url: "https://api.fireworks.ai/inference/v1",
        env_var: "FIREWORKS_API_KEY",
        auth_methods: &[ProviderAuthMethod::ApiKey],
        supports_live_models: true,
    },
    ProviderSpec {
        id: "cerebras",
        display_name: "Cerebras",
        api: "openai-completions",
        default_base_url: "https://api.cerebras.ai/v1",
        env_var: "CEREBRAS_API_KEY",
        auth_methods: &[ProviderAuthMethod::ApiKey],
        supports_live_models: true,
    },
];

/// Looks up a built-in provider specification by case-insensitive ID.
pub fn find_provider_spec(provider: &str) -> Option<&'static ProviderSpec> {
    let trimmed = provider.trim();
    KNOWN_PROVIDERS
        .iter()
        .find(|spec| spec.id.eq_ignore_ascii_case(trimmed))
}

/// Thinking capability profile derived from a model's provider, API, and ID.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelThinkingProfile {
    pub supported: bool,
    pub levels: Vec<ThinkingLevel>,
    pub default_level: ThinkingLevel,
    pub can_disable: bool,
}

/// Returns the valid thinking levels and default level for a model.
pub fn model_thinking_profile(model: &Model) -> ModelThinkingProfile {
    if model.provider.eq_ignore_ascii_case("faux") {
        return ModelThinkingProfile {
            supported: true,
            levels: vec![
                ThinkingLevel::Off,
                ThinkingLevel::Low,
                ThinkingLevel::Medium,
                ThinkingLevel::High,
            ],
            default_level: ThinkingLevel::Off,
            can_disable: true,
        };
    }

    if !model.reasoning {
        return ModelThinkingProfile {
            supported: false,
            levels: vec![ThinkingLevel::Off],
            default_level: ThinkingLevel::Off,
            can_disable: true,
        };
    }

    let id_lower = model.id.trim().to_ascii_lowercase();
    let bare_id = id_lower.rsplit('/').next().unwrap_or(&id_lower);

    let is_bedrock = model.provider.eq_ignore_ascii_case("amazon-bedrock")
        || model.api.eq_ignore_ascii_case("bedrock-converse-stream");
    if model.provider.eq_ignore_ascii_case("anthropic")
        || model.api.eq_ignore_ascii_case("anthropic-messages")
        || (is_bedrock && is_anthropic_claude_model(model))
    {
        if let Some(cv) = claude_version_for_model(model) {
            if cv.major >= 5 || (cv.major == 4 && cv.minor.unwrap_or(0) >= 6) {
                let is_sonnet_55 = cv.is_sonnet && cv.major == 5 && cv.minor == Some(5);
                let can_disable = is_sonnet_55 || (cv.major == 4 && cv.minor == Some(6));
                let mut levels = Vec::with_capacity(6);
                if can_disable {
                    levels.push(ThinkingLevel::Off);
                }
                levels.extend([
                    ThinkingLevel::Low,
                    ThinkingLevel::Medium,
                    ThinkingLevel::High,
                    ThinkingLevel::Xhigh,
                    ThinkingLevel::Max,
                ]);
                return ModelThinkingProfile {
                    supported: true,
                    levels,
                    default_level: if cv.is_fable {
                        ThinkingLevel::High
                    } else {
                        ThinkingLevel::Medium
                    },
                    can_disable,
                };
            }
        }
        return ModelThinkingProfile {
            supported: true,
            levels: vec![
                ThinkingLevel::Off,
                ThinkingLevel::Low,
                ThinkingLevel::Medium,
                ThinkingLevel::High,
                ThinkingLevel::Max,
            ],
            default_level: ThinkingLevel::Medium,
            can_disable: true,
        };
    }

    let is_openai_family_provider = model.provider.eq_ignore_ascii_case("openai")
        || model.provider.eq_ignore_ascii_case("openai-responses")
        || model.provider.eq_ignore_ascii_case("openai-codex")
        || model.provider.eq_ignore_ascii_case("openai-chatgpt")
        || crate::is_azure_openai_provider(&model.provider)
        || model.api.eq_ignore_ascii_case("openai-responses")
        || model.api.eq_ignore_ascii_case("azure-openai-responses");

    if is_openai_family_provider && is_openai_o_series(bare_id) {
        return ModelThinkingProfile {
            supported: true,
            levels: vec![
                ThinkingLevel::Low,
                ThinkingLevel::Medium,
                ThinkingLevel::High,
            ],
            default_level: ThinkingLevel::Medium,
            can_disable: false,
        };
    }

    if is_openai_family_provider {
        if let Some((major, minor)) = parse_openai_gpt_version(bare_id) {
            let is_locked = bare_id.contains("-astra")
                || bare_id.contains("-codex")
                || bare_id.ends_with("-pro")
                || bare_id.contains("-pro-");
            if major >= 6 {
                let mut levels = Vec::with_capacity(6);
                if !is_locked {
                    levels.push(ThinkingLevel::Off);
                }
                levels.extend([
                    ThinkingLevel::Low,
                    ThinkingLevel::Medium,
                    ThinkingLevel::High,
                    ThinkingLevel::Xhigh,
                    ThinkingLevel::Max,
                ]);
                return ModelThinkingProfile {
                    supported: true,
                    levels,
                    default_level: ThinkingLevel::Medium,
                    can_disable: !is_locked,
                };
            }
            if major == 5 {
                let is_50 = minor.is_none_or(|m| m == 0);
                let is_52_plus = minor.is_some_and(|m| m >= 2);
                let mut levels = Vec::with_capacity(5);
                let can_disable = !is_50 && !is_locked;
                if can_disable {
                    levels.push(ThinkingLevel::Off);
                } else if is_50 && !is_locked {
                    levels.push(ThinkingLevel::Minimal);
                }
                levels.extend([
                    ThinkingLevel::Low,
                    ThinkingLevel::Medium,
                    ThinkingLevel::High,
                ]);
                if is_52_plus {
                    levels.push(ThinkingLevel::Xhigh);
                }
                return ModelThinkingProfile {
                    supported: true,
                    levels,
                    default_level: ThinkingLevel::Medium,
                    can_disable,
                };
            }
        }
    }

    if model.provider.eq_ignore_ascii_case("google")
        || model.provider.eq_ignore_ascii_case("google-vertex")
        || model.api.eq_ignore_ascii_case("google-generative-ai")
        || model.api.eq_ignore_ascii_case("google-vertex")
    {
        return gemini_thinking_profile(bare_id);
    }

    if !model.provider.eq_ignore_ascii_case("openrouter")
        && (bare_id == "deepseek-reasoner"
            || bare_id.starts_with("deepseek-reasoner-")
            || is_deepseek_r_series(bare_id))
    {
        return ModelThinkingProfile {
            supported: true,
            levels: vec![
                ThinkingLevel::Low,
                ThinkingLevel::Medium,
                ThinkingLevel::High,
            ],
            default_level: ThinkingLevel::Medium,
            can_disable: false,
        };
    }

    ModelThinkingProfile {
        supported: true,
        levels: vec![
            ThinkingLevel::Off,
            ThinkingLevel::Low,
            ThinkingLevel::Medium,
            ThinkingLevel::High,
        ],
        default_level: ThinkingLevel::Medium,
        can_disable: true,
    }
}

/// Parsed generation metadata for an Anthropic Claude model ID or display name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ClaudeVersion {
    pub is_fable: bool,
    pub is_haiku: bool,
    pub is_sonnet: bool,
    pub major: u32,
    pub minor: Option<u32>,
}

fn parse_leading_u32(s: &str) -> Option<(u32, &str, usize)> {
    let digits_len = s.bytes().take_while(u8::is_ascii_digit).count();
    if digits_len == 0 {
        return None;
    }
    let val = s[..digits_len].parse::<u32>().ok()?;
    Some((val, &s[digits_len..], digits_len))
}

fn parse_minor_after_sep(tail: &str) -> Option<u32> {
    let rest = tail.strip_prefix('-').or_else(|| tail.strip_prefix('.'))?;
    let (minor, after, digits_len) = parse_leading_u32(rest)?;
    // Minor versions are 1..=2 digits; 8-digit suffixes like `-20250514` are release dates.
    if digits_len <= 2
        && (after.is_empty()
            || matches!(after.as_bytes()[0], b'-' | b'.' | b':' | b' '))
    {
        Some(minor)
    } else {
        None
    }
}

/// Parses Claude generation (`major`, optional `minor`, and tier flags) from a model ID or display name.
pub(crate) fn parse_claude_version(raw: &str) -> Option<ClaudeVersion> {
    let lower = raw.trim().to_ascii_lowercase();
    let bare = lower.rsplit('/').next().unwrap_or(&lower);
    let claude_stem = if bare.starts_with("claude-") {
        Some(bare)
    } else {
        bare.find(".claude-").map(|idx| &bare[idx + 1..])
    };

    if let Some(stem) = claude_stem {
        let rest = stem.strip_prefix("claude-")?;
        if let Some((major, tail, _)) = parse_leading_u32(rest) {
            if tail.is_empty() || matches!(tail.as_bytes()[0], b'-' | b'.' | b':') {
                return Some(ClaudeVersion {
                    is_fable: rest.contains("fable"),
                    is_haiku: rest.contains("haiku"),
                    is_sonnet: rest.contains("sonnet"),
                    major,
                    minor: parse_minor_after_sep(tail),
                });
            }
        }
        let tier_len = rest.bytes().take_while(u8::is_ascii_alphabetic).count();
        if tier_len > 0 && rest.as_bytes().get(tier_len) == Some(&b'-') {
            let tier = &rest[..tier_len];
            if tier == "instant" {
                return Some(ClaudeVersion {
                    is_fable: false,
                    is_haiku: false,
                    is_sonnet: false,
                    major: 1,
                    minor: None,
                });
            }
            let ver_part = &rest[tier_len + 1..];
            if let Some((major, tail, _)) = parse_leading_u32(ver_part) {
                if tail.is_empty() || matches!(tail.as_bytes()[0], b'-' | b'.' | b':') {
                    return Some(ClaudeVersion {
                        is_fable: tier == "fable",
                        is_haiku: tier == "haiku",
                        is_sonnet: tier == "sonnet",
                        major,
                        minor: parse_minor_after_sep(tail),
                    });
                }
            }
        }
    }

    // Fallback for Bedrock inference profile display names (e.g. "Claude Fable 5.2", "Claude Sonnet 6.1").
    let after_claude = lower.find("claude ").map(|idx| lower[idx + 7..].trim_start())?;
    if let Some((major, tail, _)) = parse_leading_u32(after_claude) {
        if tail.is_empty() || matches!(tail.as_bytes()[0], b'.' | b'-' | b' ') {
            return Some(ClaudeVersion {
                is_fable: after_claude.contains("fable"),
                is_haiku: after_claude.contains("haiku"),
                is_sonnet: after_claude.contains("sonnet"),
                major,
                minor: parse_minor_after_sep(tail),
            });
        }
    }
    let tier_len = after_claude
        .bytes()
        .take_while(u8::is_ascii_alphabetic)
        .count();
    if tier_len > 0 && after_claude.as_bytes().get(tier_len) == Some(&b' ') {
        let tier = &after_claude[..tier_len];
        let ver_part = after_claude[tier_len + 1..].trim_start();
        if let Some((major, tail, _)) = parse_leading_u32(ver_part) {
            if tail.is_empty() || matches!(tail.as_bytes()[0], b'.' | b'-' | b' ') {
                return Some(ClaudeVersion {
                    is_fable: tier == "fable",
                    is_haiku: tier == "haiku",
                    is_sonnet: tier == "sonnet",
                    major,
                    minor: parse_minor_after_sep(tail),
                });
            }
        }
    }
    None
}

/// Returns true when `model` identifies an Anthropic Claude model by ID or display name.
pub(crate) fn is_anthropic_claude_model(model: &Model) -> bool {
    let id = model.id.trim().to_ascii_lowercase();
    let bare = id.rsplit('/').next().unwrap_or(&id);
    let name = model.name.trim().to_ascii_lowercase();
    id.contains("anthropic.claude")
        || id.contains("anthropic/claude")
        || bare.starts_with("claude-")
        || name.contains("anthropic.claude")
        || name.contains("anthropic/claude")
        || name.contains("claude")
}

/// Parses Claude generation metadata from `model.id` or `model.name` (supporting Bedrock inference profile ARNs).
pub(crate) fn claude_version_for_model(model: &Model) -> Option<ClaudeVersion> {
    parse_claude_version(&model.id).or_else(|| parse_claude_version(&model.name))
}

pub(crate) fn bare_gemini_id(model_id: &str) -> String {
    let lower = model_id.trim().to_ascii_lowercase();
    lower.rsplit('/').next().unwrap_or(&lower).to_string()
}

/// Returns true for Gemini 3+ and 4+ models that accept string `thinkingLevel`
/// instead of numeric `thinkingBudget`.
pub(crate) fn gemini_uses_thinking_level(model_id: &str) -> bool {
    let bare = bare_gemini_id(model_id);
    parse_gemini_version(&bare).is_some_and(|(maj, _)| maj >= 3)
}

/// Returns true for Gemini 3.6+ / 3.5-flash-lite / 4+ models where sampling parameters
/// (`temperature`, `top_p`, `top_k`) are deprecated/ignored and omitted from payloads.
pub(crate) fn gemini_ignores_sampling_params(model_id: &str) -> bool {
    let bare = bare_gemini_id(model_id);
    parse_gemini_version(&bare).is_some_and(|(maj, min)| {
        maj >= 4 || (maj == 3 && (min.unwrap_or(0) >= 6 || (min == Some(5) && bare.contains("flash-lite"))))
    })
}

fn gemini_thinking_profile(bare_id: &str) -> ModelThinkingProfile {
    if let Some((maj, min)) = parse_gemini_version(bare_id) {
        if maj >= 4 {
            if bare_id.starts_with("gemini-4-neon") || bare_id.starts_with("gemini-4-hydrogen") {
                return ModelThinkingProfile {
                    supported: true,
                    levels: vec![
                        ThinkingLevel::Low,
                        ThinkingLevel::Medium,
                        ThinkingLevel::High,
                        ThinkingLevel::Xhigh,
                    ],
                    default_level: ThinkingLevel::High,
                    can_disable: false,
                };
            }
            return ModelThinkingProfile {
                supported: true,
                levels: vec![
                    ThinkingLevel::Low,
                    ThinkingLevel::Medium,
                    ThinkingLevel::High,
                ],
                default_level: ThinkingLevel::Medium,
                can_disable: false,
            };
        }

        if maj == 3 {
            let is_pro = bare_id.ends_with("-pro") || bare_id.contains("-pro-");
            let is_flash_lite = bare_id.contains("flash-lite");
            let is_flash = bare_id.contains("-flash");
            if is_pro {
                let levels = if min.is_some_and(|m| m >= 1) {
                    vec![ThinkingLevel::Low, ThinkingLevel::Medium, ThinkingLevel::High]
                } else {
                    vec![ThinkingLevel::Low, ThinkingLevel::High]
                };
                return ModelThinkingProfile {
                    supported: true,
                    levels,
                    default_level: ThinkingLevel::High,
                    can_disable: false,
                };
            }
            if min.is_some_and(|m| m >= 8) && is_flash {
                return ModelThinkingProfile {
                    supported: true,
                    levels: vec![ThinkingLevel::Low, ThinkingLevel::Medium, ThinkingLevel::High],
                    default_level: ThinkingLevel::Medium,
                    can_disable: false,
                };
            }
            let default_level = if is_flash_lite {
                ThinkingLevel::Minimal
            } else if is_flash && min.is_none_or(|m| m == 0) {
                ThinkingLevel::High
            } else {
                ThinkingLevel::Medium
            };
            return ModelThinkingProfile {
                supported: true,
                levels: vec![
                    ThinkingLevel::Minimal,
                    ThinkingLevel::Low,
                    ThinkingLevel::Medium,
                    ThinkingLevel::High,
                ],
                default_level,
                can_disable: false,
            };
        }
    }

    if bare_id.starts_with("gemini-2.5-pro") {
        return ModelThinkingProfile {
            supported: true,
            levels: vec![
                ThinkingLevel::Low,
                ThinkingLevel::Medium,
                ThinkingLevel::High,
            ],
            default_level: ThinkingLevel::Medium,
            can_disable: false,
        };
    }

    ModelThinkingProfile {
        supported: true,
        levels: vec![
            ThinkingLevel::Off,
            ThinkingLevel::Low,
            ThinkingLevel::Medium,
            ThinkingLevel::High,
        ],
        default_level: ThinkingLevel::Medium,
        can_disable: true,
    }
}

/// Parses OpenAI `gpt-<major>[.<minor>]` chat model versions, excluding utility models (`gpt-image`, `gpt-audio`, `gpt-realtime`).
pub(crate) fn parse_openai_gpt_version(bare_lower: &str) -> Option<(u32, Option<u32>)> {
    if ["gpt-image", "gpt-audio", "gpt-realtime"]
        .iter()
        .any(|kw| bare_lower.contains(kw))
    {
        return None;
    }
    let rest = bare_lower.strip_prefix("gpt-")?;
    let (major, tail, _) = parse_leading_u32(rest)?;
    if tail.is_empty() || tail.starts_with('-') {
        return Some((major, None));
    }
    if let Some(after_dot) = tail.strip_prefix('.') {
        let (minor, after_minor, digits_len) = parse_leading_u32(after_dot)?;
        if digits_len <= 2 && (after_minor.is_empty() || after_minor.starts_with('-')) {
            return Some((major, Some(minor)));
        }
    }
    None
}

pub(crate) fn is_openai_o_series(bare_lower: &str) -> bool {
    let Some(rest) = bare_lower.strip_prefix('o') else {
        return false;
    };
    let Some((major, tail, _)) = parse_leading_u32(rest) else {
        return false;
    };
    major >= 1 && (tail.is_empty() || tail.starts_with('-') || tail.starts_with('.'))
}

fn parse_gemini_version(bare_lower: &str) -> Option<(u32, Option<u32>)> {
    let rest = bare_lower.strip_prefix("gemini-")?;
    let (major, tail, _) = parse_leading_u32(rest)?;
    if tail.is_empty() || tail.starts_with('-') {
        return Some((major, None));
    }
    if let Some(after_dot) = tail.strip_prefix('.') {
        let (minor, after_minor, digits_len) = parse_leading_u32(after_dot)?;
        if digits_len <= 2 && (after_minor.is_empty() || after_minor.starts_with('-')) {
            return Some((major, Some(minor)));
        }
    }
    None
}

fn parse_grok_version(bare_lower: &str) -> Option<u32> {
    let rest = bare_lower.strip_prefix("grok-")?;
    let (major, tail, _) = parse_leading_u32(rest)?;
    if tail.is_empty() || tail.starts_with('-') || tail.starts_with('.') {
        Some(major)
    } else {
        None
    }
}

fn is_deepseek_r_series(bare_lower: &str) -> bool {
    if let Some(rest) = bare_lower.strip_prefix("deepseek-r") {
        if let Some((major, tail, _)) = parse_leading_u32(rest) {
            return major >= 1 && (tail.is_empty() || tail.starts_with('-'));
        }
    }
    bare_lower.ends_with("-r1") || bare_lower.contains("-r1-")
}

const UTILITY_MODEL_EXCLUDES: &[&str] = &[
    "embedding",
    "text-embedding",
    "whisper",
    "transcribe",
    "dall-e",
    "moderation",
    "gpt-image",
    "gpt-audio",
    "gpt-realtime",
    "babbage",
    "davinci",
    "imagen",
    "gemini-omni",
    "gemini-decision",
    "nano-banana",
    "pro-image",
    "flash-image",
    "lite-image",
];

const SHORT_TOKEN_UTILITY_EXCLUDES: &[&str] = &["tts", "veo", "sora"];

fn is_utility_model_id(id_lower: &str) -> bool {
    if UTILITY_MODEL_EXCLUDES.iter().any(|kw| id_lower.contains(kw)) {
        return true;
    }
    id_lower
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|tok| {
            SHORT_TOKEN_UTILITY_EXCLUDES.iter().any(|kw| {
                tok == *kw
                    || tok
                        .strip_prefix(kw)
                        .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()))
            })
        })
}

fn is_legacy_non_reasoning_claude(bare_lower: &str) -> bool {
    let tail = bare_lower
        .find(".claude-")
        .map(|idx| &bare_lower[idx + 1..])
        .unwrap_or(bare_lower);
    const LEGACY_CLAUDE_PREFIXES: &[&str] = &[
        "claude-1",
        "claude-2",
        "claude-v1",
        "claude-v2",
        "claude-instant",
        "claude-3-5-",
        "claude-3.5-",
        "claude-3-haiku",
        "claude-3-opus",
        "claude-3-sonnet",
        "claude-3-2",
    ];
    LEGACY_CLAUDE_PREFIXES
        .iter()
        .any(|p| tail == p.trim_end_matches('-') || tail.starts_with(p))
}

/// Infers the canonical provider ID (`"anthropic"`, `"openai"`, `"google"`, `"mistral"`, `"xai"`, `"deepseek"`)
/// from a bare model ID's naming family when unambiguous.
pub fn infer_provider_from_model_id(model_id: &str) -> Option<&'static str> {
    let lower = model_id.trim().to_ascii_lowercase();
    let bare = lower.rsplit('/').next().unwrap_or(&lower);
    if bare.is_empty() || is_utility_model_id(bare) {
        return None;
    }
    if bare.starts_with("claude-") {
        Some("anthropic")
    } else if bare.starts_with("gpt-")
        || bare.starts_with("chatgpt-")
        || bare == "codex"
        || bare.starts_with("codex-")
        || is_openai_o_series(bare)
    {
        Some("openai")
    } else if bare.starts_with("gemini-") {
        Some("google")
    } else if bare.starts_with("mistral-")
        || bare.starts_with("codestral-")
        || bare.starts_with("pixtral-")
        || bare.starts_with("magistral-")
        || bare.starts_with("ministral-")
        || bare.starts_with("devstral-")
    {
        Some("mistral")
    } else if bare.starts_with("grok-") {
        Some("xai")
    } else if bare.starts_with("deepseek-") {
        Some("deepseek")
    } else {
        None
    }
}

/// Returns true when `model_id` matches a recognized chat/coding model family naming pattern
/// (allowing forward-compatible selection of newly released provider models before catalog/cache refresh).
pub fn is_known_model_family_id(model_id: &str) -> bool {
    let lower = model_id.trim().to_ascii_lowercase();
    if infer_provider_from_model_id(&lower).is_some() {
        return true;
    }
    // Bedrock regional / global Claude model IDs (`global.anthropic.claude-...`, `anthropic.claude-...`)
    lower.contains("anthropic.claude-")
}

/// Infers whether a model ID supports extended thinking / reasoning from naming conventions.
pub fn infer_reasoning_capability(_provider: &str, model_id: &str) -> bool {
    let id_lower = model_id.trim().to_ascii_lowercase();
    if id_lower.is_empty() {
        return false;
    }
    let bare = id_lower.rsplit('/').next().unwrap_or(&id_lower);

    if is_utility_model_id(bare) {
        return false;
    }

    if bare.contains("thinking") || bare.contains("reasoning") || bare.contains("reasoner") {
        return true;
    }

    if is_legacy_non_reasoning_claude(bare) {
        return false;
    }

    const NON_REASONING_PREFIXES: &[&str] = &[
        "gpt-4o",
        "gpt-4.1",
        "gpt-4.5",
        "gpt-4-turbo",
        "gpt-4-",
        "gpt-4",
        "gpt-3.5",
        "gemini-1.",
        "gemini-2.0-",
        "deepseek-chat",
        "deepseek-v3",
    ];
    if NON_REASONING_PREFIXES
        .iter()
        .any(|prefix| bare == *prefix || bare.starts_with(prefix) && (prefix.ends_with('-') || prefix.ends_with('.') || bare.as_bytes().get(prefix.len()).is_some_and(|b| *b == b'-')))
    {
        return false;
    }

    if let Some(cv) = parse_claude_version(&id_lower) {
        if cv.major >= 5 {
            return true;
        }
        if cv.major == 4 {
            return !cv.is_haiku || cv.minor.unwrap_or(5) >= 5;
        }
        return cv.major == 3 && cv.minor == Some(7);
    }
    if bare.starts_with("claude-") || bare.contains(".claude-") {
        return true;
    }

    if is_openai_o_series(bare)
        || parse_openai_gpt_version(bare).is_some_and(|(maj, _)| maj >= 5)
    {
        return true;
    }

    if parse_gemini_version(bare)
        .is_some_and(|(maj, min)| maj >= 3 || (maj == 2 && min.unwrap_or(0) >= 5))
    {
        return true;
    }

    if bare.starts_with("grok-3-mini") || parse_grok_version(bare).is_some_and(|maj| maj >= 4) {
        return true;
    }

    if is_deepseek_r_series(bare)
        || bare.starts_with("deepseek-flash")
        || bare.starts_with("deepseek-v4")
        || bare.starts_with("kimi-k2.5")
        || bare.starts_with("glm-4.5")
        || bare.starts_with("glm-5")
        || bare.starts_with("minimax-m2")
        || bare.contains("magistral")
        || bare.starts_with("qwq")
        || bare.contains("-qwq")
    {
        return true;
    }

    false
}

fn strip_trailing_date_suffix(id: &str) -> &str {
    let bytes = id.as_bytes();
    // Match trailing `-YYYY-MM-DD` (11 bytes)
    if bytes.len() > 11 && bytes[bytes.len() - 11] == b'-' {
        let tail = &bytes[bytes.len() - 10..];
        if tail[0..4].iter().all(u8::is_ascii_digit)
            && tail[4] == b'-'
            && tail[5..7].iter().all(u8::is_ascii_digit)
            && tail[7] == b'-'
            && tail[8..10].iter().all(u8::is_ascii_digit)
        {
            return &id[..id.len() - 11];
        }
    }
    // Match trailing `-YYYYMMDD` (9 bytes)
    if bytes.len() > 9 && bytes[bytes.len() - 9] == b'-' {
        let tail = &bytes[bytes.len() - 8..];
        if tail.iter().all(u8::is_ascii_digit) {
            return &id[..id.len() - 9];
        }
    }
    id
}

fn family_defaults(_provider: &str, model_id: &str) -> (u64, u64, Vec<String>) {
    let lower = model_id.trim().to_ascii_lowercase();
    let bare = lower.rsplit('/').next().unwrap_or(&lower);
    let vision = vec!["text".to_string(), "image".to_string()];
    let text_only = vec!["text".to_string()];

    if let Some(cv) = parse_claude_version(&lower) {
        if cv.major >= 5 {
            return (1_000_000, 128_000, vision);
        }
        if cv.major >= 4 || (cv.major == 3 && cv.minor == Some(7)) {
            return (200_000, 64_000, vision);
        }
        return (200_000, 8_192, vision);
    }
    if bare.starts_with("claude-") || bare.contains(".claude-") {
        if is_legacy_non_reasoning_claude(bare) {
            return (200_000, 8_192, vision);
        }
        return (200_000, 64_000, vision);
    }

    if let Some((maj, min)) = parse_gemini_version(bare) {
        if maj >= 3 || (maj == 2 && min.unwrap_or(0) >= 5) {
            return (1_000_000, 65_536, vision);
        }
        return (1_000_000, 8_192, vision);
    }

    if let Some((maj, _)) = parse_openai_gpt_version(bare) {
        if maj >= 6 {
            return (1_050_000, 128_000, vision);
        }
        if maj == 5 {
            return (400_000, 128_000, vision);
        }
    }
    if is_openai_o_series(bare) {
        return (200_000, 100_000, vision);
    }

    if let Some(maj) = parse_grok_version(bare) {
        if maj >= 4 {
            return (256_000, 32_768, vision);
        }
        return (128_000, 16_384, text_only);
    }

    if bare.starts_with("gpt-4.1") {
        return (1_047_576, 32_768, vision);
    }
    if bare.starts_with("gpt-4") {
        return (128_000, 16_384, vision);
    }
    if bare.starts_with("deepseek-flash")
        || bare.starts_with("deepseek-v4")
        || bare.starts_with("deepseek-reasoner")
    {
        return (1_000_000, 64_000, text_only);
    }
    if bare.starts_with("deepseek-") {
        return (128_000, 8_192, text_only);
    }
    if bare.starts_with("kimi-") || bare.starts_with("moonshot-") {
        return (256_000, 32_768, vision);
    }
    if bare.starts_with("glm-4.5") || bare.starts_with("glm-5") {
        return (128_000, 32_768, text_only);
    }
    if bare.starts_with("minimax-") {
        return (200_000, 32_768, text_only);
    }

    (128_000, 16_384, text_only)
}

/// Enriches a freshly fetched provider model with verified catalog metadata or family defaults.
pub fn enrich_discovered_model(
    provider: &str,
    raw_model: Model,
    builtin_catalog: &[Model],
) -> Model {
    enrich_discovered_model_indexed(provider, raw_model, None, None, builtin_catalog, None)
}

fn enrich_discovered_model_indexed(
    provider: &str,
    raw_model: Model,
    explicit_reasoning: Option<bool>,
    explicit_cost: Option<&ExplicitModelCost>,
    builtin_catalog: &[Model],
    catalog_index: Option<&HashMap<String, usize>>,
) -> Model {
    let provider_norm = if provider.trim().is_empty() {
        raw_model.provider.trim().to_ascii_lowercase()
    } else {
        provider.trim().to_ascii_lowercase()
    };

    let canonical_api = find_provider_spec(&provider_norm)
        .map(|spec| spec.api)
        .unwrap_or("openai-completions");

    let catalog_match = if let Some(index_map) = catalog_index {
        let raw_lower = raw_model.id.to_ascii_lowercase();
        index_map
            .get(&raw_lower)
            .map(|&i| &builtin_catalog[i])
            .or_else(|| {
                let stripped = strip_trailing_date_suffix(&raw_model.id);
                if stripped.len() == raw_model.id.len() {
                    return None;
                }
                index_map
                    .get(&stripped.to_ascii_lowercase())
                    .map(|&i| &builtin_catalog[i])
            })
    } else {
        builtin_catalog
            .iter()
            .find(|m| {
                m.provider.eq_ignore_ascii_case(&provider_norm)
                    && m.id.eq_ignore_ascii_case(&raw_model.id)
            })
            .or_else(|| {
                let stripped = strip_trailing_date_suffix(&raw_model.id);
                if stripped.len() == raw_model.id.len() {
                    return None;
                }
                builtin_catalog.iter().find(|m| {
                    m.provider.eq_ignore_ascii_case(&provider_norm)
                        && m.id.eq_ignore_ascii_case(stripped)
                })
            })
    };

    if let Some(cat) = catalog_match {
        let mut enriched = cat.clone();
        enriched.id = raw_model.id;
        enriched.provider = provider_norm;
        if !raw_model.name.trim().is_empty() {
            enriched.name = raw_model.name;
        }
        if !raw_model.api.trim().is_empty() {
            enriched.api = raw_model.api;
        }
        if !raw_model.base_url.trim().is_empty() {
            enriched.base_url = raw_model.base_url;
        }
        if !raw_model.input.is_empty() {
            enriched.input = raw_model.input;
        }
        if raw_model.context_window > 0 {
            enriched.context_window = raw_model.context_window;
        }
        if raw_model.max_tokens > 0 {
            enriched.max_tokens = raw_model.max_tokens;
        }
        if let Some(ec) = explicit_cost {
            if let Some(v) = ec.input {
                enriched.cost.input = v;
            }
            if let Some(v) = ec.output {
                enriched.cost.output = v;
            }
            if let Some(v) = ec.cache_read {
                enriched.cost.cache_read = v;
            }
            if let Some(v) = ec.cache_write {
                enriched.cost.cache_write = v;
            }
        } else if raw_model.cost.input > 0.0
            || raw_model.cost.output > 0.0
            || raw_model.cost.cache_read > 0.0
            || raw_model.cost.cache_write > 0.0
        {
            enriched.cost = raw_model.cost;
        }
        if let Some(explicit) = explicit_reasoning {
            enriched.reasoning = explicit;
        } else if raw_model.reasoning {
            enriched.reasoning = true;
        }
        if raw_model.headers.is_some() {
            enriched.headers = raw_model.headers;
        }
        return enriched;
    }

    let claude_ver = claude_version_for_model(&raw_model);
    let (default_ctx, default_max, default_input) = if let Some(cv) = claude_ver {
        let vision = vec!["text".to_string(), "image".to_string()];
        if cv.major >= 5 {
            (1_000_000, 128_000, vision)
        } else if cv.major >= 4 || (cv.major == 3 && cv.minor == Some(7)) {
            (200_000, 64_000, vision)
        } else {
            (200_000, 8_192, vision)
        }
    } else {
        family_defaults(&provider_norm, &raw_model.id)
    };
    let mut enriched = raw_model;
    enriched.provider = provider_norm.clone();
    if enriched.name.trim().is_empty() {
        enriched.name = enriched.id.clone();
    }
    if enriched.api.trim().is_empty() {
        enriched.api = canonical_api.to_string();
    }
    if enriched.base_url.trim().is_empty() {
        if let Some(spec) = find_provider_spec(&provider_norm) {
            enriched.base_url = spec.default_base_url.to_string();
        }
    }
    let name_hints_reasoning = claude_ver.is_some_and(|cv| {
        cv.major >= 5 || (cv.major == 4 && (!cv.is_haiku || cv.minor.unwrap_or(5) >= 5)) || (cv.major == 3 && cv.minor == Some(7))
    });
    enriched.reasoning = match explicit_reasoning {
        Some(explicit) => explicit,
        None => {
            enriched.reasoning
                || infer_reasoning_capability(&provider_norm, &enriched.id)
                || name_hints_reasoning
        }
    };
    if enriched.context_window == 0 {
        enriched.context_window = default_ctx;
    }
    if enriched.max_tokens == 0 {
        enriched.max_tokens = default_max;
    }
    if enriched.input.is_empty() {
        enriched.input = default_input;
    }
    let is_claude_api = enriched.api.eq_ignore_ascii_case("anthropic-messages")
        || (enriched.api.eq_ignore_ascii_case("bedrock-converse-stream")
            && is_anthropic_claude_model(&enriched));
    if is_claude_api {
        if claude_ver.is_some_and(|v| v.major >= 5 || (v.major == 4 && v.minor.unwrap_or(0) >= 6)) {
            let compat = enriched.compat.get_or_insert_with(ModelCompat::default);
            if compat.force_adaptive_thinking.is_none() {
                compat.force_adaptive_thinking = Some(true);
            }
        }
        if claude_ver.is_some_and(|v| v.major >= 5 || (v.major == 4 && v.minor.unwrap_or(0) >= 5)) {
            let compat = enriched.compat.get_or_insert_with(ModelCompat::default);
            if compat.supports_long_cache_retention.is_none() {
                compat.supports_long_cache_retention = Some(true);
            }
        }
    } else {
        let id_lower = enriched.id.to_ascii_lowercase();
        let bare = id_lower.rsplit('/').next().unwrap_or(&id_lower);
        if matches!(
            provider_norm.as_str(),
            "openai" | "openai-responses" | "openai-codex" | "openai-chatgpt"
        ) && parse_openai_gpt_version(bare).is_some_and(|(maj, _)| maj >= 5)
        {
            let compat = enriched.compat.get_or_insert_with(ModelCompat::default);
            if compat.supports_long_cache_retention.is_none() {
                compat.supports_long_cache_retention = Some(true);
            }
        }
    }
    enriched
}

async fn read_bounded_bytes(
    mut resp: reqwest::Response,
    max_bytes: usize,
    secrets: &[&str],
) -> Result<Vec<u8>, String> {
    let initial_cap = resp
        .content_length()
        .map(|l| (l as usize).min(max_bytes).min(256 * 1024))
        .unwrap_or(0);
    let mut buf = Vec::with_capacity(initial_cap);
    while let Some(chunk) = resp.chunk().await.map_err(|e| {
        let clean = redact_error_body(&e.without_url().to_string(), secrets);
        format!("Failed to read response body: {clean}")
    })? {
        if chunk.is_empty() {
            continue;
        }
        let remaining = max_bytes.saturating_sub(buf.len());
        if remaining == 0 {
            return Err(format!("Response body exceeded {max_bytes} byte limit"));
        }
        if chunk.len() > remaining {
            return Err(format!("Response body exceeded {max_bytes} byte limit"));
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

async fn read_error_snippet(resp: reqwest::Response, secrets: &[&str]) -> String {
    let mut buf = Vec::new();
    let mut resp = resp;
    while let Ok(Some(chunk)) = resp.chunk().await {
        let remaining = MAX_DISCOVERY_ERROR_BYTES.saturating_sub(buf.len());
        if remaining == 0 {
            break;
        }
        let take = chunk.len().min(remaining);
        buf.extend_from_slice(&chunk[..take]);
        if take < chunk.len() || buf.len() >= MAX_DISCOVERY_ERROR_BYTES {
            break;
        }
    }
    let raw = String::from_utf8_lossy(&buf);
    crate::oauth::redact_error_body_with_limit(&raw, secrets, MAX_DISCOVERY_ERROR_CHARS)
}

#[derive(Debug, Deserialize)]
struct AnthropicModelsResponse {
    data: Vec<AnthropicModelItem>,
    #[serde(default)]
    has_more: bool,
    #[serde(default)]
    last_id: Option<String>,
}

#[derive(Debug, Deserialize)]
struct AnthropicModelItem {
    id: String,
    #[serde(default)]
    display_name: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GoogleModelsResponse {
    models: Vec<GoogleModelItem>,
    #[serde(default)]
    next_page_token: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GoogleModelItem {
    name: String,
    #[serde(default)]
    display_name: Option<String>,
    #[serde(default)]
    supported_generation_methods: Vec<String>,
    #[serde(default)]
    input_token_limit: Option<u64>,
    #[serde(default)]
    output_token_limit: Option<u64>,
    #[serde(default)]
    thinking: Option<serde_json::Value>,
}

#[derive(Debug, Deserialize)]
struct OpenRouterModelsResponse {
    data: Vec<OpenRouterModelItem>,
}

#[derive(Debug, Deserialize)]
struct OpenRouterModelItem {
    id: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    context_length: Option<u64>,
    #[serde(default)]
    top_provider: Option<OpenRouterTopProvider>,
    #[serde(default)]
    pricing: Option<OpenRouterPricing>,
    #[serde(default)]
    supported_parameters: Option<Vec<String>>,
    #[serde(default)]
    architecture: Option<OpenRouterArchitecture>,
}

#[derive(Debug, Deserialize)]
struct OpenRouterTopProvider {
    #[serde(default)]
    max_completion_tokens: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct OpenRouterPricing {
    #[serde(default)]
    prompt: Option<String>,
    #[serde(default)]
    completion: Option<String>,
    #[serde(default)]
    input_cache_read: Option<String>,
    #[serde(default)]
    input_cache_write: Option<String>,
}

#[derive(Debug, Deserialize)]
struct OpenRouterArchitecture {
    #[serde(default)]
    input_modalities: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum OpenAiModelsEnvelope {
    Wrapped { data: Vec<OpenAiModelItem> },
    Array(Vec<OpenAiModelItem>),
}

#[derive(Debug, Deserialize)]
struct OpenAiModelItem {
    id: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    context_length: Option<u64>,
    #[serde(default)]
    context_window: Option<u64>,
    #[serde(default)]
    max_context_length: Option<u64>,
    #[serde(default)]
    max_tokens: Option<u64>,
    #[serde(default)]
    max_completion_tokens: Option<u64>,
}

fn is_non_chat_openai_id(id: &str) -> bool {
    is_utility_model_id(&id.to_ascii_lowercase())
}

fn parse_per_million_price_opt(raw: Option<&str>) -> Option<f64> {
    raw.and_then(|s| s.trim().parse::<f64>().ok())
        .filter(|v| v.is_finite() && *v >= 0.0)
        .map(|per_tok| per_tok * 1_000_000.0)
        .filter(|per_m| per_m.is_finite())
}

#[cfg(test)]
fn parse_per_million_price(raw: Option<&str>) -> f64 {
    parse_per_million_price_opt(raw).unwrap_or(0.0)
}

#[derive(Clone, Copy, Default)]
struct ExplicitModelCost {
    input: Option<f64>,
    output: Option<f64>,
    cache_read: Option<f64>,
    cache_write: Option<f64>,
}

struct RawDiscoveredModel {
    model: Model,
    explicit_reasoning: Option<bool>,
    explicit_cost: Option<ExplicitModelCost>,
}

fn parse_anthropic_models_page(
    bytes: &[u8],
    provider: &str,
    base_url: &str,
    api: &str,
) -> Result<(Vec<RawDiscoveredModel>, Option<String>), String> {
    let (items, next_cursor) =
        if let Ok(wrapped) = serde_json::from_slice::<AnthropicModelsResponse>(bytes) {
            let cursor = if wrapped.has_more {
                wrapped
                    .last_id
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
            } else {
                None
            };
            (wrapped.data, cursor)
        } else {
            let arr = serde_json::from_slice::<Vec<AnthropicModelItem>>(bytes)
                .map_err(|e| format!("Failed to parse Anthropic models response: {e}"))?;
            (arr, None)
        };
    let models = items
        .into_iter()
        .filter_map(|item| {
            let id = item.id.trim().to_string();
            if id.is_empty() {
                return None;
            }
            let name = item
                .display_name
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .unwrap_or_default();
            Some(RawDiscoveredModel {
                model: Model {
                    id,
                    name,
                    api: api.to_string(),
                    provider: provider.to_string(),
                    base_url: base_url.to_string(),
                    ..Default::default()
                },
                explicit_reasoning: None,
                explicit_cost: None,
            })
        })
        .collect();
    Ok((models, next_cursor))
}

fn parse_google_models_page(
    bytes: &[u8],
    provider: &str,
    base_url: &str,
    api: &str,
) -> Result<(Vec<RawDiscoveredModel>, Option<String>), String> {
    let parsed: GoogleModelsResponse = serde_json::from_slice(bytes)
        .map_err(|e| format!("Failed to parse Google models response: {e}"))?;
    let next_token = parsed
        .next_page_token
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    let mut models = Vec::new();
    for item in parsed.models {
        let supports_generate = item
            .supported_generation_methods
            .iter()
            .any(|m| m.eq_ignore_ascii_case("generateContent"));
        if !supports_generate {
            continue;
        }
        let id = item
            .name
            .strip_prefix("models/")
            .unwrap_or(&item.name)
            .trim()
            .to_string();
        if id.is_empty() {
            continue;
        }
        let lower = id.to_ascii_lowercase();
        if is_utility_model_id(&lower) || lower.contains("aqa") {
            continue;
        }
        let explicit_reasoning = match &item.thinking {
            Some(serde_json::Value::Bool(b)) => Some(*b),
            Some(serde_json::Value::Object(_)) => Some(true),
            _ => None,
        };
        models.push(RawDiscoveredModel {
            model: Model {
                id,
                name: item
                    .display_name
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .unwrap_or_default(),
                api: api.to_string(),
                provider: provider.to_string(),
                base_url: base_url.to_string(),
                reasoning: explicit_reasoning.unwrap_or(false),
                context_window: item.input_token_limit.unwrap_or(0),
                max_tokens: item.output_token_limit.unwrap_or(0),
                ..Default::default()
            },
            explicit_reasoning,
            explicit_cost: None,
        });
    }
    Ok((models, next_token))
}

fn parse_openrouter_models(
    bytes: &[u8],
    provider: &str,
    base_url: &str,
    api: &str,
) -> Result<Vec<RawDiscoveredModel>, String> {
    let parsed: OpenRouterModelsResponse = serde_json::from_slice(bytes)
        .map_err(|e| format!("Failed to parse OpenRouter models response: {e}"))?;

    Ok(parsed
        .data
        .into_iter()
        .filter_map(|item| {
            let id = item.id.trim().to_string();
            if id.is_empty() {
                return None;
            }
            let explicit_reasoning = item.supported_parameters.as_ref().map(|params| {
                params.iter().any(|p| {
                    p.eq_ignore_ascii_case("reasoning")
                        || p.eq_ignore_ascii_case("include_reasoning")
                })
            });
            let (cost, explicit_cost) = if let Some(pricing) = &item.pricing {
                let input = parse_per_million_price_opt(pricing.prompt.as_deref());
                let output = parse_per_million_price_opt(pricing.completion.as_deref());
                let cache_read = parse_per_million_price_opt(pricing.input_cache_read.as_deref());
                let cache_write = parse_per_million_price_opt(pricing.input_cache_write.as_deref());
                (
                    ModelCost {
                        input: input.unwrap_or(0.0),
                        output: output.unwrap_or(0.0),
                        cache_read: cache_read.unwrap_or(0.0),
                        cache_write: cache_write.unwrap_or(0.0),
                    },
                    Some(ExplicitModelCost {
                        input,
                        output,
                        cache_read,
                        cache_write,
                    }),
                )
            } else {
                (ModelCost::default(), None)
            };
            let input: Vec<String> = item
                .architecture
                .map(|arch| {
                    arch.input_modalities
                        .into_iter()
                        .filter(|m| matches!(m.as_str(), "text" | "image"))
                        .collect()
                })
                .unwrap_or_default();
            Some(RawDiscoveredModel {
                model: Model {
                    id,
                    name: item
                        .name
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                        .unwrap_or_default(),
                    api: api.to_string(),
                    provider: provider.to_string(),
                    base_url: base_url.to_string(),
                    reasoning: explicit_reasoning.unwrap_or(false),
                    input,
                    cost,
                    context_window: item.context_length.unwrap_or(0),
                    max_tokens: item
                        .top_provider
                        .and_then(|tp| tp.max_completion_tokens)
                        .unwrap_or(0),
                    ..Default::default()
                },
                explicit_reasoning,
                explicit_cost,
            })
        })
        .collect())
}

fn parse_openai_models(
    bytes: &[u8],
    provider: &str,
    base_url: &str,
    api: &str,
) -> Result<Vec<RawDiscoveredModel>, String> {
    let items = match serde_json::from_slice::<OpenAiModelsEnvelope>(bytes)
        .map_err(|e| format!("Failed to parse OpenAI-compatible models response: {e}"))?
    {
        OpenAiModelsEnvelope::Wrapped { data } => data,
        OpenAiModelsEnvelope::Array(arr) => arr,
    };
    let is_openai = provider.eq_ignore_ascii_case("openai")
        || provider.eq_ignore_ascii_case("openai-responses");

    Ok(items
        .into_iter()
        .filter_map(|item| {
            let id = item.id.trim().to_string();
            if id.is_empty() || (is_openai && is_non_chat_openai_id(&id)) {
                return None;
            }
            Some(RawDiscoveredModel {
                model: Model {
                    id,
                    name: item
                        .name
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                        .unwrap_or_default(),
                    api: api.to_string(),
                    provider: provider.to_string(),
                    base_url: base_url.to_string(),
                    context_window: item
                        .context_length
                        .filter(|&v| v > 0)
                        .or_else(|| item.context_window.filter(|&v| v > 0))
                        .or_else(|| item.max_context_length.filter(|&v| v > 0))
                        .unwrap_or(0),
                    max_tokens: item
                        .max_tokens
                        .filter(|&v| v > 0)
                        .or_else(|| item.max_completion_tokens.filter(|&v| v > 0))
                        .unwrap_or(0),
                    ..Default::default()
                },
                explicit_reasoning: None,
                explicit_cost: None,
            })
        })
        .collect())
}

fn append_discovery_path_and_query(
    base: &reqwest::Url,
    extra_segments: &[&str],
    query_pairs: &[(&str, &str)],
) -> Result<reqwest::Url, String> {
    let mut url = base.clone();
    url.set_fragment(None);
    {
        let existing_tail = url
            .path_segments()
            .and_then(|mut s| s.rfind(|seg| !seg.is_empty()).map(str::to_ascii_lowercase));
        let mut to_add = extra_segments;
        if existing_tail.as_deref() == Some("models")
            && to_add.last().is_some_and(|s| s.eq_ignore_ascii_case("models"))
        {
            to_add = &[];
        }
        let mut segs = url
            .path_segments_mut()
            .map_err(|_| "Base URL cannot have path segments".to_string())?;
        segs.pop_if_empty();
        segs.extend(to_add);
    }
    if !query_pairs.is_empty() {
        let mut existing: Vec<(String, String)> = url
            .query_pairs()
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        let mut updated = false;
        for &(k, v) in query_pairs {
            if matches!(k, "after_id" | "pageToken") {
                existing.retain(|(ek, _)| !ek.eq_ignore_ascii_case(k));
                existing.push((k.to_string(), v.to_string()));
                updated = true;
            } else if !existing.iter().any(|(ek, _)| ek.eq_ignore_ascii_case(k)) {
                existing.push((k.to_string(), v.to_string()));
                updated = true;
            }
        }
        if updated {
            let mut qp = url.query_pairs_mut();
            qp.clear();
            for (k, v) in existing {
                qp.append_pair(&k, &v);
            }
        }
    }
    Ok(url)
}

fn sanitize_url_for_error(url: &reqwest::Url, secrets: &[&str]) -> String {
    let stripped = crate::http_safety::sanitize_url_for_error(url.as_ref());
    crate::oauth::redact_error_body(&stripped, secrets)
}

/// Fetches and enriches the live model list from a provider API endpoint.
///
/// # Security
/// Callers must pass a `reqwest::Client` constructed via [`crate::http_safety::build_safe_http_client`]
/// (redirects disabled and connect-time [`crate::http_safety::SafeDnsResolver`]) so redirects or
/// DNS rebinding cannot forward API keys or reach blocked targets.
pub async fn fetch_provider_models(
    client: &reqwest::Client,
    provider: &str,
    base_url: &str,
    api_key: Option<&str>,
    api_override: Option<&str>,
) -> Result<Vec<Model>, String> {
    fetch_provider_models_with_headers(client, provider, base_url, api_key, api_override, None)
        .await
}

/// Fetches and enriches the live model list from a provider API endpoint, including validated custom headers.
/// Returns true when `provider` (and optional `api_override`) uses a `/models`-style
/// HTTP discovery endpoint rather than cloud-specific control planes (Bedrock, Vertex, Azure)
/// or synthetic test providers (`faux`).
pub fn provider_supports_live_models_api(provider: &str, api_override: Option<&str>) -> bool {
    let p = provider.trim().to_ascii_lowercase();
    if p.is_empty()
        || matches!(
            p.as_str(),
            "faux" | "google-vertex" | "amazon-bedrock" | "bedrock"
        )
        || crate::azure_openai::is_azure_openai_provider(&p)
    {
        return false;
    }
    let api = api_override
        .map(str::trim)
        .filter(|a| !a.is_empty())
        .map(str::to_ascii_lowercase);
    !matches!(
        api.as_deref(),
        Some(
            "faux"
                | "google-vertex"
                | "bedrock-converse-stream"
                | "azure-openai-responses"
                | "azure-openai"
        )
    )
}

pub async fn fetch_provider_models_with_headers(
    client: &reqwest::Client,
    provider: &str,
    base_url: &str,
    api_key: Option<&str>,
    api_override: Option<&str>,
    custom_headers: Option<&HashMap<String, String>>,
) -> Result<Vec<Model>, String> {
    const MAX_DISCOVERY_PAGES: usize = 10;
    const DISCOVERY_TOTAL_TIMEOUT: Duration = Duration::from_secs(30);
    let total_deadline = tokio::time::Instant::now() + DISCOVERY_TOTAL_TIMEOUT;

    let provider_norm = provider.trim().to_ascii_lowercase();
    if provider_norm.is_empty() {
        return Err("Provider ID must not be empty".to_string());
    }

    let parsed_url = normalize_and_validate_http_url(base_url)?;
    check_url_host_policy(DnsPolicy::AllowPrivate, &parsed_url)?;

    let clean_base = parsed_url.as_str().trim_end_matches('/').to_string();
    let trimmed_key = api_key.map(str::trim).filter(|k| !k.is_empty());
    let mut secrets_owned: Vec<String> = trimmed_key.into_iter().map(str::to_string).collect();
    crate::retry::collect_header_secrets(&mut secrets_owned, custom_headers);
    let secret_refs: Vec<&str> = secrets_owned.iter().map(String::as_str).collect();
    let secrets: &[&str] = &secret_refs;

    let mut validated_custom_headers = reqwest::header::HeaderMap::new();
    crate::http_safety::insert_custom_headers(&mut validated_custom_headers, custom_headers)
        .map_err(|e| crate::oauth::redact_error_body(&e, secrets))?;

    let canonical_api = api_override
        .map(str::trim)
        .filter(|a| !a.is_empty())
        .or_else(|| find_provider_spec(&provider_norm).map(|s| s.api))
        .or_else(|| match provider_norm.as_str() {
            "google-vertex" => Some("google-vertex"),
            "amazon-bedrock" | "bedrock" => Some("bedrock-converse-stream"),
            p if crate::azure_openai::is_azure_openai_provider(p) => Some("azure-openai-responses"),
            _ => None,
        })
        .unwrap_or("openai-completions")
        .to_ascii_lowercase();

    match canonical_api.as_str() {
        "google-vertex" => {
            return Err(
                "Google Vertex AI does not support /v1/models live discovery; configure Vertex models in models.json or use the built-in catalog"
                    .to_string(),
            );
        }
        "bedrock-converse-stream" => {
            return Err(
                "AWS Bedrock does not support /v1/models live discovery; configure Bedrock models in models.json or use the built-in catalog"
                    .to_string(),
            );
        }
        "azure-openai-responses" | "azure-openai" => {
            return Err(
                "Azure OpenAI does not support OpenAI /v1/models live discovery; configure deployment models in models.json or use the built-in catalog"
                    .to_string(),
            );
        }
        _ => {}
    }
    if !provider_supports_live_models_api(&provider_norm, Some(&canonical_api)) {
        return Err(format!(
            "Provider '{provider_norm}' does not support /v1/models live discovery"
        ));
    }

    let mut raw_models: Vec<RawDiscoveredModel> = Vec::new();
    let mut page_cursor: Option<String> = None;
    let mut seen_cursors: HashSet<String> = HashSet::new();

    for _page in 0..MAX_DISCOVERY_PAGES {
        let remaining_total = total_deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining_total.is_zero() {
            return Err(format!("Timed out paginating models from {provider_norm}"));
        }
        let page_timeout = MODEL_DISCOVERY_TIMEOUT.min(remaining_total);

        let (request_url, mut header_map) = match canonical_api.as_str() {
            "anthropic-messages" => {
                let needs_v1 = !parsed_url.path().trim_end_matches('/').ends_with("/v1")
                    && !parsed_url.path().trim_end_matches('/').ends_with("/models")
                    && parsed_url
                        .host_str()
                        .is_some_and(|h| h.eq_ignore_ascii_case("api.anthropic.com"))
                    && (parsed_url.path().is_empty() || parsed_url.path() == "/");
                let segments: &[&str] = if needs_v1 {
                    &["v1", "models"]
                } else {
                    &["models"]
                };
                let mut query_pairs = vec![("limit", "100")];
                if let Some(ref cursor) = page_cursor {
                    query_pairs.push(("after_id", cursor.as_str()));
                }
                let url = append_discovery_path_and_query(&parsed_url, segments, &query_pairs)?;
                let mut headers = reqwest::header::HeaderMap::new();
                headers.insert(
                    reqwest::header::HeaderName::from_static("anthropic-version"),
                    reqwest::header::HeaderValue::from_static("2023-06-01"),
                );
                if let Some(key) = trimmed_key {
                    if is_oauth_token(key) {
                        let val = reqwest::header::HeaderValue::from_str(&format!("Bearer {key}"))
                            .map_err(|e| {
                                redact_error_body(
                                    &format!("Invalid Authorization header for {provider_norm}: {e}"),
                                    secrets,
                                )
                            })?;
                        headers.insert(reqwest::header::AUTHORIZATION, val);
                        headers.insert(
                            reqwest::header::HeaderName::from_static("anthropic-beta"),
                            reqwest::header::HeaderValue::from_static("oauth-2025-04-20"),
                        );
                    } else {
                        let val = reqwest::header::HeaderValue::from_str(key).map_err(|e| {
                            redact_error_body(
                                &format!("Invalid x-api-key header for {provider_norm}: {e}"),
                                secrets,
                            )
                        })?;
                        headers.insert(reqwest::header::HeaderName::from_static("x-api-key"), val);
                    }
                }
                (url, headers)
            }
            "google-generative-ai" => {
                let mut query_pairs = vec![("pageSize", "200")];
                if let Some(ref token) = page_cursor {
                    query_pairs.push(("pageToken", token.as_str()));
                }
                let url = append_discovery_path_and_query(&parsed_url, &["models"], &query_pairs)?;
                let mut headers = reqwest::header::HeaderMap::new();
                if let Some(key) = trimmed_key {
                    let val = reqwest::header::HeaderValue::from_str(key).map_err(|e| {
                        redact_error_body(
                            &format!("Invalid x-goog-api-key header for {provider_norm}: {e}"),
                            secrets,
                        )
                    })?;
                    headers.insert(
                        reqwest::header::HeaderName::from_static("x-goog-api-key"),
                        val,
                    );
                }
                (url, headers)
            }
            _ => {
                let url = append_discovery_path_and_query(&parsed_url, &["models"], &[])?;
                let mut headers = reqwest::header::HeaderMap::new();
                if let Some(key) = trimmed_key {
                    let val = reqwest::header::HeaderValue::from_str(&format!("Bearer {key}"))
                        .map_err(|e| {
                            redact_error_body(
                                &format!("Invalid Authorization header for {provider_norm}: {e}"),
                                secrets,
                            )
                        })?;
                    headers.insert(reqwest::header::AUTHORIZATION, val);
                }
                if provider_norm == "github-copilot" {
                    crate::openai::insert_default_copilot_headers(&mut headers, &provider_norm);
                }
                (url, headers)
            }
        };
        for (name, val) in &validated_custom_headers {
            if name.as_str().eq_ignore_ascii_case("anthropic-beta") {
                if let Some(existing) = header_map.get(name) {
                    if let (Ok(ex_str), Ok(new_str)) = (existing.to_str(), val.to_str()) {
                        let mut tokens: Vec<String> = ex_str
                            .split(',')
                            .map(|s| s.trim().to_string())
                            .filter(|s| !s.is_empty())
                            .collect();
                        for part in new_str.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                            if !tokens.iter().any(|t| t == part) {
                                tokens.push(part.to_string());
                            }
                        }
                        if let Ok(merged_val) = reqwest::header::HeaderValue::from_str(&tokens.join(",")) {
                            header_map.insert(name.clone(), merged_val);
                            continue;
                        }
                    }
                }
            }
            header_map.insert(name, val.clone());
        }
        let req = client
            .get(request_url.clone())
            .headers(header_map)
            .timeout(page_timeout);
        let safe_err_url = sanitize_url_for_error(&request_url, secrets);

        let resp = tokio::time::timeout(page_timeout, req.send())
            .await
            .map_err(|_| format!("Timed out fetching models from {provider_norm} ({safe_err_url})"))?
            .map_err(|e| {
                let sanitized = redact_error_body(&e.without_url().to_string(), secrets);
                format!("Failed to fetch models from {provider_norm} ({safe_err_url}): {sanitized}")
            })?;

        let status = resp.status();
        if !status.is_success() {
            let snippet = read_error_snippet(resp, secrets).await;
            return Err(format!(
                "Provider {provider_norm} returned HTTP {status}: {snippet}"
            ));
        }

        let remaining_read = total_deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining_read.is_zero() {
            return Err(format!("Timed out reading models from {provider_norm} ({safe_err_url})"));
        }
        let bytes = tokio::time::timeout(
            MODEL_DISCOVERY_TIMEOUT.min(remaining_read),
            read_bounded_bytes(resp, MAX_MODEL_LIST_BYTES, secrets),
        )
        .await
        .map_err(|_| format!("Timed out reading models from {provider_norm} ({safe_err_url})"))??;

        let parse_api = api_override
            .map(str::trim)
            .filter(|a| !a.is_empty())
            .unwrap_or("");
        let (page_models, next_cursor) = match canonical_api.as_str() {
            "anthropic-messages" => {
                parse_anthropic_models_page(&bytes, &provider_norm, &clean_base, parse_api)?
            }
            "google-generative-ai" => {
                parse_google_models_page(&bytes, &provider_norm, &clean_base, parse_api)?
            }
            _ if provider_norm == "openrouter" => (
                parse_openrouter_models(&bytes, &provider_norm, &clean_base, parse_api)?,
                None,
            ),
            _ => (
                parse_openai_models(&bytes, &provider_norm, &clean_base, parse_api)?,
                None,
            ),
        };
        raw_models.extend(page_models);
        match next_cursor {
            Some(next) if seen_cursors.insert(next.clone()) => {
                page_cursor = Some(next);
            }
            _ => break,
        }
    }

    let catalog = builtin_models_slice();
    let mut seen: HashSet<String> = HashSet::new();
    let mut enriched = Vec::with_capacity(raw_models.len());

    // Preserve catalog order for known featured models, followed by remaining discovered models.
    let mut catalog_index: HashMap<String, usize> = HashMap::new();
    for (idx, m) in catalog.iter().enumerate() {
        if m.provider.eq_ignore_ascii_case(&provider_norm) {
            catalog_index.entry(m.id.to_ascii_lowercase()).or_insert(idx);
        }
    }

    for raw in raw_models {
        let key = raw.model.id.trim().to_ascii_lowercase();
        if key.is_empty() || !seen.insert(key) {
            continue;
        }
        let mut model = enrich_discovered_model_indexed(
            &provider_norm,
            raw.model,
            raw.explicit_reasoning,
            raw.explicit_cost.as_ref(),
            catalog,
            Some(&catalog_index),
        );
        if api_override.is_some_and(|a| !a.trim().is_empty()) || model.api.trim().is_empty() {
            model.api = canonical_api.clone();
        }
        enriched.push(model);
    }

    enriched.sort_by_cached_key(|m| {
        let key = strip_trailing_date_suffix(&m.id).to_ascii_lowercase();
        catalog_index
            .get(&m.id.to_ascii_lowercase())
            .or_else(|| catalog_index.get(&key))
            .copied()
            .unwrap_or(usize::MAX)
    });

    Ok(enriched)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    async fn spawn_mock_http_server(
        status: &str,
        body: &str,
    ) -> (String, tokio::sync::oneshot::Receiver<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let status = status.to_string();
        let body = body.to_string();
        let (tx, rx) = tokio::sync::oneshot::channel();

        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut req_buf = vec![0u8; 4096];
            let n = socket.read(&mut req_buf).await.unwrap_or(0);
            let req_str = String::from_utf8_lossy(&req_buf[..n]).to_string();
            let _ = tx.send(req_str);
            let response = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = socket.write_all(response.as_bytes()).await;
            let _ = socket.shutdown().await;
        });

        (format!("http://{addr}"), rx)
    }

    #[tokio::test]
    async fn test_fetch_anthropic_models_uses_expected_headers_and_enriches() {
        let body = serde_json::json!({
            "data": [
                { "id": "claude-sonnet-4-5-20250929", "display_name": "Claude Sonnet 4.5" },
                { "id": "claude-opus-4-6", "display_name": "Claude Opus 4.6" },
                { "id": "claude-3-5-haiku-20241022", "display_name": "Claude 3.5 Haiku" }
            ]
        })
        .to_string();
        let (base_url, rx) = spawn_mock_http_server("200 OK", &body).await;
        let client = reqwest::Client::new();

        let models = fetch_provider_models(
            &client,
            "anthropic",
            &base_url,
            Some("sk-ant-api03-secret"),
            None,
        )
        .await
        .expect("anthropic fetch should succeed");

        let req_raw = rx.await.unwrap();
        assert!(req_raw.starts_with("GET /models?limit=100 "));
        let req_lower = req_raw.to_ascii_lowercase();
        assert!(req_lower.contains("x-api-key: sk-ant-api03-secret"));
        assert!(req_lower.contains("anthropic-version: 2023-06-01"));

        let sonnet = models
            .iter()
            .find(|m| m.id == "claude-sonnet-4-5-20250929")
            .unwrap();
        assert!(sonnet.reasoning);
        assert_eq!(sonnet.context_window, 200_000);
        assert_eq!(sonnet.api, "anthropic-messages");

        let opus = models.iter().find(|m| m.id == "claude-opus-4-6").unwrap();
        assert!(opus.reasoning);
        let haiku = models
            .iter()
            .find(|m| m.id == "claude-3-5-haiku-20241022")
            .unwrap();
        assert!(!haiku.reasoning);
    }

    #[tokio::test]
    async fn test_fetch_anthropic_oauth_token_uses_bearer_and_beta_header() {
        let body = serde_json::json!({
            "data": [{ "id": "claude-sonnet-4-5", "display_name": "Claude Sonnet 4.5" }]
        })
        .to_string();
        let (base_url, rx) = spawn_mock_http_server("200 OK", &body).await;
        let client = reqwest::Client::new();

        let _ = fetch_provider_models(
            &client,
            "anthropic",
            &base_url,
            Some("sk-ant-oat01-oauth-token"),
            None,
        )
        .await
        .expect("anthropic oauth fetch should succeed");

        let req_lower = rx.await.unwrap().to_ascii_lowercase();
        assert!(req_lower.contains("authorization: bearer sk-ant-oat01-oauth-token"));
        assert!(req_lower.contains("anthropic-beta: oauth-2025-04-20"));
    }

    #[tokio::test]
    async fn test_fetch_google_models_strips_prefix_filters_non_chat_and_reads_thinking() {
        let body = serde_json::json!({
            "models": [
                {
                    "name": "models/gemini-2.5-pro",
                    "displayName": "Gemini 2.5 Pro",
                    "supportedGenerationMethods": ["generateContent", "countTokens"],
                    "inputTokenLimit": 1048576,
                    "outputTokenLimit": 65536,
                    "thinking": true
                },
                {
                    "name": "models/text-embedding-004",
                    "displayName": "Text Embedding 004",
                    "supportedGenerationMethods": ["embedContent"]
                },
                {
                    "name": "models/imagen-3.0-generate-002",
                    "displayName": "Imagen 3",
                    "supportedGenerationMethods": ["generateContent"]
                }
            ]
        })
        .to_string();
        let (base_url, rx) = spawn_mock_http_server("200 OK", &body).await;
        let client = reqwest::Client::new();

        let models =
            fetch_provider_models(&client, "google", &base_url, Some("AIzaTestKey"), None)
                .await
                .expect("google fetch should succeed");

        let req_raw = rx.await.unwrap();
        assert!(req_raw.starts_with("GET /models?pageSize=200 "));
        assert!(!req_raw.contains("AIzaTestKey\r\n") || req_raw.to_ascii_lowercase().contains("x-goog-api-key: aizatestkey"));
        assert!(!req_raw.contains("?key=") && !req_raw.contains("&key="));

        assert_eq!(models.len(), 1);
        assert_eq!(models[0].id, "gemini-2.5-pro");
        assert!(models[0].reasoning);
        assert_eq!(models[0].api, "google-generative-ai");
    }

    #[tokio::test]
    async fn test_fetch_openrouter_models_parses_reasoning_and_pricing() {
        let body = serde_json::json!({
            "data": [
                {
                    "id": "anthropic/claude-opus-4.6",
                    "name": "Claude Opus 4.6",
                    "context_length": 200000,
                    "top_provider": { "max_completion_tokens": 32768 },
                    "pricing": { "prompt": "0.000005", "completion": "0.000025" },
                    "supported_parameters": ["temperature", "reasoning", "tools"],
                    "architecture": { "input_modalities": ["text", "image"] }
                },
                {
                    "id": "meta-llama/llama-3.3-70b-instruct",
                    "name": "Llama 3.3 70B",
                    "context_length": 131072,
                    "pricing": { "prompt": "0", "completion": "0" },
                    "supported_parameters": ["temperature"],
                    "architecture": { "input_modalities": ["text"] }
                }
            ]
        })
        .to_string();
        let (base_url, _rx) = spawn_mock_http_server("200 OK", &body).await;
        let client = reqwest::Client::new();

        let models =
            fetch_provider_models(&client, "openrouter", &base_url, Some("sk-or-test"), None)
                .await
                .expect("openrouter fetch should succeed");

        assert_eq!(models.len(), 2);
        let opus = models
            .iter()
            .find(|m| m.id == "anthropic/claude-opus-4.6")
            .unwrap();
        assert!(opus.reasoning);
        assert!((opus.cost.input - 5.0).abs() < 1e-6);
        assert!((opus.cost.output - 25.0).abs() < 1e-6);
        assert_eq!(opus.max_tokens, 32768);
        assert_eq!(opus.input, vec!["text", "image"]);

        let llama = models
            .iter()
            .find(|m| m.id == "meta-llama/llama-3.3-70b-instruct")
            .unwrap();
        assert!(!llama.reasoning);
    }

    #[tokio::test]
    async fn test_fetch_openai_and_raw_array_models_filter_non_chat_and_dedup() {
        let body = serde_json::json!({
            "data": [
                { "id": "gpt-4o" },
                { "id": "whisper-1" },
                { "id": "text-embedding-3-large" },
                { "id": "o3" },
                { "id": "gpt-5" },
                { "id": "O3" }
            ]
        })
        .to_string();
        let (base_url, _rx) = spawn_mock_http_server("200 OK", &body).await;
        let client = reqwest::Client::new();

        let models =
            fetch_provider_models(&client, "openai", &base_url, Some("sk-openai"), None)
                .await
                .expect("openai fetch should succeed");

        let ids: Vec<&str> = models.iter().map(|m| m.id.as_str()).collect();
        assert!(!ids.contains(&"whisper-1"));
        assert!(!ids.contains(&"text-embedding-3-large"));
        assert_eq!(ids.iter().filter(|id| id.eq_ignore_ascii_case("o3")).count(), 1);
        assert!(models.iter().find(|m| m.id == "o3").unwrap().reasoning);
        assert!(models.iter().find(|m| m.id == "gpt-5").unwrap().reasoning);
        assert!(!models.iter().find(|m| m.id == "gpt-4o").unwrap().reasoning);

        // Top-level array format (e.g., Together AI)
        let together_body = serde_json::json!([
            { "id": "deepseek-ai/DeepSeek-R1" },
            { "id": "meta-llama/Llama-3.3-70B-Instruct-Turbo" }
        ])
        .to_string();
        let (together_url, _rx2) = spawn_mock_http_server("200 OK", &together_body).await;
        let together_models =
            fetch_provider_models(&client, "together", &together_url, Some("tog-key"), None)
                .await
                .expect("together array fetch should succeed");
        assert_eq!(together_models.len(), 2);
        assert!(together_models
            .iter()
            .find(|m| m.id == "deepseek-ai/DeepSeek-R1")
            .unwrap()
            .reasoning);
    }

    #[tokio::test]
    async fn test_fetch_provider_models_rejects_metadata_ip_and_handles_http_errors() {
        let client = reqwest::Client::new();
        let ssrf = fetch_provider_models(
            &client,
            "openai",
            "http://169.254.169.254/v1",
            Some("sk-test"),
            None,
        )
        .await;
        assert!(ssrf.is_err());

        let (base_url, _rx) = spawn_mock_http_server(
            "401 Unauthorized",
            r#"{"error":{"message":"invalid bearer sk-secret123"}}"#,
        )
        .await;
        let err = fetch_provider_models(&client, "openai", &base_url, Some("sk-secret123"), None)
            .await
            .expect_err("401 should fail cleanly");
        assert!(err.contains("401"));
        assert!(!err.contains("sk-secret123"));
    }

    #[test]
    fn test_enrich_and_thinking_profiles() {
        let catalog = builtin_models_slice();

        let claude_opus = enrich_discovered_model(
            "anthropic",
            Model {
                id: "claude-opus-4-6".to_string(),
                ..Default::default()
            },
            catalog,
        );
        assert!(claude_opus.reasoning);
        assert_eq!(claude_opus.context_window, 200_000);
        let p_claude = model_thinking_profile(&claude_opus);
        assert!(p_claude.supported);
        assert!(p_claude.can_disable);
        assert_eq!(p_claude.default_level, ThinkingLevel::Medium);
        assert!(p_claude.levels.contains(&ThinkingLevel::Max));

        let o3 = enrich_discovered_model(
            "openai",
            Model {
                id: "o3".to_string(),
                ..Default::default()
            },
            catalog,
        );
        let p_o3 = model_thinking_profile(&o3);
        assert!(p_o3.supported);
        assert!(!p_o3.can_disable);
        assert_eq!(p_o3.default_level, ThinkingLevel::Medium);
        assert!(!p_o3.levels.contains(&ThinkingLevel::Off));

        let gpt41 = enrich_discovered_model(
            "openai",
            Model {
                id: "gpt-4.1".to_string(),
                ..Default::default()
            },
            catalog,
        );
        assert!(!gpt41.reasoning);
        let p_gpt41 = model_thinking_profile(&gpt41);
        assert!(!p_gpt41.supported);
        assert_eq!(p_gpt41.levels, vec![ThinkingLevel::Off]);

        let gem_pro = enrich_discovered_model(
            "google",
            Model {
                id: "gemini-2.5-pro".to_string(),
                ..Default::default()
            },
            catalog,
        );
        let p_gem = model_thinking_profile(&gem_pro);
        assert!(p_gem.supported);
        assert!(!p_gem.can_disable);
        assert_eq!(p_gem.default_level, ThinkingLevel::Medium);

        assert!(find_provider_spec("OpenRouter").is_some());
    }

    #[tokio::test]
    async fn test_discovery_rejects_wrong_schema_envelopes_fail_closed() {
        let client = reqwest::Client::new();
        for (prov, body) in [
            ("anthropic", r#"{"error":"bad"}"#),
            ("google", r#"{"error":{"message":"bad"}}"#),
            ("openrouter", r#"{"error":"bad"}"#),
            ("anthropic", "{}"),
            ("google", "{}"),
            ("openrouter", "{}"),
        ] {
            let (base_url, _rx) = spawn_mock_http_server("200 OK", body).await;
            let err = fetch_provider_models(&client, prov, &base_url, Some("key"), None)
                .await
                .expect_err("wrong schema HTTP 200 must fail closed");
            assert!(
                err.to_ascii_lowercase().contains("parse"),
                "expected parse error for {prov} on {body}, got: {err}"
            );
        }
    }

    #[tokio::test]
    async fn test_discovery_respects_explicit_false_reasoning_and_tightened_heuristics() {
        let client = reqwest::Client::new();

        // OpenRouter explicitly omits reasoning from supported_parameters on qwen3 & grok-3
        let or_body = serde_json::json!({
            "data": [
                {
                    "id": "qwen/qwen3-coder",
                    "name": "Qwen3 Coder",
                    "supported_parameters": ["temperature", "tools"]
                },
                {
                    "id": "x-ai/grok-3",
                    "name": "Grok 3",
                    "supported_parameters": ["temperature"]
                }
            ]
        })
        .to_string();
        let (or_url, _rx1) = spawn_mock_http_server("200 OK", &or_body).await;
        let or_models = fetch_provider_models(&client, "openrouter", &or_url, Some("sk-or"), None)
            .await
            .unwrap();
        assert!(!or_models.iter().find(|m| m.id == "qwen/qwen3-coder").unwrap().reasoning);
        assert!(!or_models.iter().find(|m| m.id == "x-ai/grok-3").unwrap().reasoning);

        // Google explicitly declares thinking: false even on gemini-2.5-*
        let g_body = serde_json::json!({
            "models": [
                {
                    "name": "models/gemini-2.5-custom-nothink",
                    "supportedGenerationMethods": ["generateContent"],
                    "thinking": false
                }
            ]
        })
        .to_string();
        let (g_url, _rx2) = spawn_mock_http_server("200 OK", &g_body).await;
        let g_models = fetch_provider_models(&client, "google", &g_url, Some("gk"), None)
            .await
            .unwrap();
        assert!(!g_models[0].reasoning);

        // Tightened heuristics: non-thinking qwen3 and non-mini grok-3 stay false;
        // explicit thinking / grok-3-mini / -r1 stay true.
        assert!(!infer_reasoning_capability("openai", "qwen3-coder"));
        assert!(!infer_reasoning_capability("xai", "grok-3"));
        assert!(infer_reasoning_capability("xai", "grok-3-mini"));
        assert!(infer_reasoning_capability("openrouter", "qwen/qwen3-235b-a22b-thinking"));
        assert!(!infer_reasoning_capability("custom", "model-r1x"));
        assert!(infer_reasoning_capability("openrouter", "moonshotai/kimi-k2.5"));
        assert!(infer_reasoning_capability("openrouter", "zhipu/glm-4.5"));
        assert!(infer_reasoning_capability("openrouter", "zhipu/glm-5"));
        assert!(infer_reasoning_capability("openrouter", "minimax/minimax-m2"));
        assert!(infer_reasoning_capability("deepseek", "deepseek-flash"));
        assert_eq!(infer_provider_from_model_id("ministral-8b"), Some("mistral"));
        assert_eq!(infer_provider_from_model_id("devstral-small"), Some("mistral"));

        let gpt52 = Model {
            id: "gpt-5.2".to_string(),
            provider: "openai".to_string(),
            api: "openai-responses".to_string(),
            reasoning: true,
            ..Default::default()
        };
        let p52 = model_thinking_profile(&gpt52);
        assert!(p52.can_disable);
        assert!(p52.levels.contains(&ThinkingLevel::Xhigh));

        let gpt50 = Model {
            id: "gpt-5".to_string(),
            provider: "openai".to_string(),
            api: "openai-responses".to_string(),
            reasoning: true,
            ..Default::default()
        };
        let p50 = model_thinking_profile(&gpt50);
        assert!(!p50.can_disable);
        assert!(p50.levels.contains(&ThinkingLevel::Minimal));

        let gpt52_pro = Model {
            id: "gpt-5.2-pro".to_string(),
            provider: "openai".to_string(),
            api: "openai-responses".to_string(),
            reasoning: true,
            ..Default::default()
        };
        assert!(!model_thinking_profile(&gpt52_pro).can_disable);
    }

    #[tokio::test]
    async fn test_discovery_dispatches_by_canonical_api_preserves_query_redacts_urls_and_trims_ids() {
        let client = reqwest::Client::new();
        let anth_body = serde_json::json!({
            "data": [{ "id": " claude-sonnet-4-5 ", "display_name": "Claude Sonnet 4.5" }]
        })
        .to_string();
        let (base, rx) = spawn_mock_http_server("200 OK", &anth_body).await;
        let models = fetch_provider_models(
            &client,
            "my-claude-proxy",
            &format!("{base}/proxy?api-version=2024-10-01"),
            Some("sk-proxy-secret"),
            Some("anthropic-messages"),
        )
        .await
        .expect("custom anthropic proxy should succeed");

        let req_raw = rx.await.unwrap();
        assert!(
            req_raw.starts_with("GET /proxy/models?api-version=2024-10-01&limit=100 "),
            "unexpected request line: {req_raw}"
        );
        let req_lower = req_raw.to_ascii_lowercase();
        assert!(req_lower.contains("x-api-key: sk-proxy-secret"));
        assert!(req_lower.contains("anthropic-version: 2023-06-01"));
        assert_eq!(models[0].id, "claude-sonnet-4-5");

        // Transport error must strip URL query parameters and redact secrets.
        let closed = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let closed_addr = closed.local_addr().unwrap();
        drop(closed);
        let err = fetch_provider_models(
            &client,
            "my-proxy",
            &format!("http://{closed_addr}/v1?token=super_secret_qp"),
            Some("sk-proxy-secret"),
            None,
        )
        .await
        .expect_err("closed port must fail");
        assert!(!err.contains("super_secret_qp"), "query leaked in error: {err}");
        assert!(!err.contains("sk-proxy-secret"), "secret leaked in error: {err}");

        // Mixed-case canonical API override still dispatches via Anthropic handler & headers.
        let (base_mixed, rx_mixed) = spawn_mock_http_server("200 OK", &anth_body).await;
        let mixed = fetch_provider_models(
            &client,
            "my-claude-proxy",
            &base_mixed,
            Some("sk-mixed-case"),
            Some("Anthropic-Messages"),
        )
        .await
        .expect("mixed-case canonical_api must match anthropic-messages");
        let raw_mixed = rx_mixed.await.unwrap().to_ascii_lowercase();
        assert!(
            raw_mixed.contains("x-api-key: sk-mixed-case")
                && raw_mixed.contains("anthropic-version: 2023-06-01"),
            "mixed-case api_override fell back to OpenAI headers: {raw_mixed}"
        );
        assert_eq!(mixed[0].api, "anthropic-messages");
    }

    #[test]
    fn test_parse_per_million_price_rejects_overflow_and_sanitize_url_redacts() {
        assert_eq!(parse_per_million_price(Some("1e308")), 0.0);
        assert_eq!(parse_per_million_price(Some("0.000002")), 2.0);

        let url = reqwest::Url::parse("https://sk-testsecretkey123456@api.example.com/v1/my-path-secret?key=abc")
            .unwrap();
        let sanitized = sanitize_url_for_error(&url, &["my-path-secret"]);
        assert!(!sanitized.contains("key=abc"));
        assert!(!sanitized.contains("sk-testsecretkey123456"));
        assert!(!sanitized.contains("my-path-secret"));
    }

    #[test]
    fn test_forward_compatible_generations_claude5_claude6_gpt6_gpt7_o5_gemini4_grok5() {
        let catalog = builtin_models_slice();

        for (id, expected_default) in [
            ("claude-fable-5-2", ThinkingLevel::High),
            ("claude-opus-5-5", ThinkingLevel::Medium),
            ("claude-mythos-6-1", ThinkingLevel::Medium),
        ] {
            let m = enrich_discovered_model(
                "anthropic",
                Model {
                    id: id.to_string(),
                    ..Default::default()
                },
                catalog,
            );
            assert!(m.reasoning, "{id} must infer reasoning=true");
            assert_eq!(m.context_window, 1_000_000, "{id} context_window");
            assert_eq!(m.max_tokens, 128_000, "{id} max_tokens");
            assert_eq!(m.input, vec!["text", "image"], "{id} vision input");
            assert_eq!(
                m.compat.as_ref().and_then(|c| c.force_adaptive_thinking),
                Some(true),
                "{id} must default to adaptive thinking"
            );
            let prof = model_thinking_profile(&m);
            assert!(prof.supported && !prof.can_disable, "{id} adaptive thinking is always-on");
            assert_eq!(prof.default_level, expected_default, "{id} default effort");
            assert_eq!(
                prof.levels,
                vec![
                    ThinkingLevel::Low,
                    ThinkingLevel::Medium,
                    ThinkingLevel::High,
                    ThinkingLevel::Xhigh,
                    ThinkingLevel::Max,
                ],
                "{id} levels"
            );
        }

        let astra = enrich_discovered_model(
            "openai",
            Model {
                id: "gpt-6.2-astra".to_string(),
                ..Default::default()
            },
            catalog,
        );
        assert!(astra.reasoning);
        assert_eq!(astra.context_window, 1_050_000);
        assert_eq!(astra.max_tokens, 128_000);
        assert_eq!(astra.input, vec!["text", "image"]);
        let p_astra = model_thinking_profile(&astra);
        assert!(!p_astra.can_disable);
        assert_eq!(
            p_astra.levels,
            vec![
                ThinkingLevel::Low,
                ThinkingLevel::Medium,
                ThinkingLevel::High,
                ThinkingLevel::Xhigh,
                ThinkingLevel::Max,
            ]
        );

        for id in ["gpt-6.2-sol", "gpt-6-luna", "gpt-7-omni"] {
            let m = enrich_discovered_model(
                "openai",
                Model {
                    id: id.to_string(),
                    ..Default::default()
                },
                catalog,
            );
            assert!(m.reasoning, "{id} reasoning");
            assert_eq!(m.context_window, 1_050_000, "{id} context_window");
            assert_eq!(m.max_tokens, 128_000, "{id} max_tokens");
            let prof = model_thinking_profile(&m);
            assert!(prof.can_disable, "{id} can_disable");
            assert_eq!(
                prof.levels,
                vec![
                    ThinkingLevel::Off,
                    ThinkingLevel::Low,
                    ThinkingLevel::Medium,
                    ThinkingLevel::High,
                    ThinkingLevel::Xhigh,
                    ThinkingLevel::Max,
                ]
            );
        }

        let o5 = enrich_discovered_model(
            "openai",
            Model {
                id: "o5-pro".to_string(),
                ..Default::default()
            },
            catalog,
        );
        assert!(o5.reasoning);
        assert!(!model_thinking_profile(&o5).can_disable);

        let gem4 = enrich_discovered_model(
            "google",
            Model {
                id: "gemini-4.0-pro".to_string(),
                ..Default::default()
            },
            catalog,
        );
        assert!(gem4.reasoning);
        assert_eq!(gem4.context_window, 1_000_000);
        assert!(!model_thinking_profile(&gem4).can_disable);

        let grok5 = enrich_discovered_model(
            "xai",
            Model {
                id: "grok-5".to_string(),
                ..Default::default()
            },
            catalog,
        );
        assert!(grok5.reasoning);
        assert_eq!(grok5.context_window, 256_000);

        for (id, name, expected_default) in [
            ("anthropic.claude-opus-5-5", "Claude Opus 5.5 (Bedrock)", ThinkingLevel::Medium),
            ("global.anthropic.claude-fable-5-2", "Claude Fable 5.2 (Bedrock)", ThinkingLevel::High),
            (
                "arn:aws:bedrock:us-east-1:123456789012:application-inference-profile/p1",
                "Claude Fable 5.2",
                ThinkingLevel::High,
            ),
        ] {
            let m = enrich_discovered_model(
                "amazon-bedrock",
                Model {
                    id: id.to_string(),
                    name: name.to_string(),
                    api: "bedrock-converse-stream".to_string(),
                    provider: "amazon-bedrock".to_string(),
                    reasoning: true,
                    ..Default::default()
                },
                catalog,
            );
            assert_eq!(
                m.compat.as_ref().and_then(|c| c.force_adaptive_thinking),
                Some(true),
                "{id} / {name} must enable adaptive thinking compat"
            );
            let prof = model_thinking_profile(&m);
            assert!(!prof.can_disable, "{id} / {name} Bedrock Claude 5+ cannot disable thinking");
            assert_eq!(prof.default_level, expected_default, "{id} / {name} default effort");
            assert_eq!(
                prof.levels,
                vec![
                    ThinkingLevel::Low,
                    ThinkingLevel::Medium,
                    ThinkingLevel::High,
                    ThinkingLevel::Xhigh,
                    ThinkingLevel::Max,
                ],
                "{id} / {name} levels"
            );
        }
    }

    #[test]
    fn test_gemini_3_and_4_profiles_and_utility_excludes() {
        let cases: &[(&str, bool, ThinkingLevel, &[ThinkingLevel])] = &[
            (
                "gemini-4-neon",
                false,
                ThinkingLevel::High,
                &[
                    ThinkingLevel::Low,
                    ThinkingLevel::Medium,
                    ThinkingLevel::High,
                    ThinkingLevel::Xhigh,
                ],
            ),
            (
                "gemini-4-hydrogen",
                false,
                ThinkingLevel::High,
                &[
                    ThinkingLevel::Low,
                    ThinkingLevel::Medium,
                    ThinkingLevel::High,
                    ThinkingLevel::Xhigh,
                ],
            ),
            (
                "gemini-4-carbon",
                false,
                ThinkingLevel::Medium,
                &[ThinkingLevel::Low, ThinkingLevel::Medium, ThinkingLevel::High],
            ),
            (
                "gemini-4-argon",
                false,
                ThinkingLevel::Medium,
                &[ThinkingLevel::Low, ThinkingLevel::Medium, ThinkingLevel::High],
            ),
            (
                "gemini-3.8-flash",
                false,
                ThinkingLevel::Medium,
                &[ThinkingLevel::Low, ThinkingLevel::Medium, ThinkingLevel::High],
            ),
            (
                "gemini-3.6-flash",
                false,
                ThinkingLevel::Medium,
                &[
                    ThinkingLevel::Minimal,
                    ThinkingLevel::Low,
                    ThinkingLevel::Medium,
                    ThinkingLevel::High,
                ],
            ),
            (
                "gemini-3.5-flash",
                false,
                ThinkingLevel::Medium,
                &[
                    ThinkingLevel::Minimal,
                    ThinkingLevel::Low,
                    ThinkingLevel::Medium,
                    ThinkingLevel::High,
                ],
            ),
            (
                "gemini-3.5-flash-lite",
                false,
                ThinkingLevel::Minimal,
                &[
                    ThinkingLevel::Minimal,
                    ThinkingLevel::Low,
                    ThinkingLevel::Medium,
                    ThinkingLevel::High,
                ],
            ),
            (
                "gemini-3.1-flash-lite",
                false,
                ThinkingLevel::Minimal,
                &[
                    ThinkingLevel::Minimal,
                    ThinkingLevel::Low,
                    ThinkingLevel::Medium,
                    ThinkingLevel::High,
                ],
            ),
            (
                "gemini-3.1-pro-preview",
                false,
                ThinkingLevel::High,
                &[ThinkingLevel::Low, ThinkingLevel::Medium, ThinkingLevel::High],
            ),
            (
                "gemini-3-pro-preview",
                false,
                ThinkingLevel::High,
                &[ThinkingLevel::Low, ThinkingLevel::High],
            ),
            (
                "gemini-3-flash-preview",
                false,
                ThinkingLevel::High,
                &[
                    ThinkingLevel::Minimal,
                    ThinkingLevel::Low,
                    ThinkingLevel::Medium,
                    ThinkingLevel::High,
                ],
            ),
            (
                "gemini-2.5-pro",
                false,
                ThinkingLevel::Medium,
                &[ThinkingLevel::Low, ThinkingLevel::Medium, ThinkingLevel::High],
            ),
            (
                "gemini-2.5-flash",
                true,
                ThinkingLevel::Medium,
                &[
                    ThinkingLevel::Off,
                    ThinkingLevel::Low,
                    ThinkingLevel::Medium,
                    ThinkingLevel::High,
                ],
            ),
        ];

        for (id, can_disable, expected_default, expected_levels) in cases {
            let m = Model {
                id: (*id).to_string(),
                api: "google-generative-ai".to_string(),
                provider: "google".to_string(),
                reasoning: true,
                ..Default::default()
            };
            let prof = model_thinking_profile(&m);
            assert!(prof.supported, "{id} must support thinking");
            assert_eq!(prof.can_disable, *can_disable, "{id} can_disable");
            assert_eq!(prof.default_level, *expected_default, "{id} default_level");
            assert_eq!(prof.levels.as_slice(), *expected_levels, "{id} levels");
        }

        for non_chat in [
            "gemini-3.5-transcribe",
            "gemini-omni-1.2-flash",
            "gemini-decision-1",
            "gemini-nano-banana-2.1",
            "gemini-3-pro-image",
            "gemini-3.1-flash-lite-image",
            "gemini-3.8-flash-tts",
            "gemini-embedding-001",
        ] {
            assert!(
                !infer_reasoning_capability("google", non_chat),
                "{non_chat} must not be classified as a reasoning chat model"
            );
            assert_eq!(
                infer_provider_from_model_id(non_chat),
                None,
                "{non_chat} must be excluded from chat family inference"
            );
        }
    }

    #[tokio::test]
    async fn discovery_vertex_auth_live_enrichment_and_family_inference_guards() {
        // 1. google-vertex live discovery fails fast with explicit error instead of hitting AI Studio /v1/models.
        let client = reqwest::Client::new();
        let err = fetch_provider_models(
            &client,
            "google-vertex",
            "https://us-central1-aiplatform.googleapis.com/v1",
            Some("ya29.vertex-token"),
            None,
        )
        .await
        .expect_err("vertex discovery must fail fast");
        assert!(err.to_ascii_lowercase().contains("vertex"), "{err}");

        // 1b. OpenAI/OpenRouter omitted upstream name preserves catalog display name; OpenRouter zero pricing & cache pricing update properly.
        let oa_bytes = serde_json::json!({ "data": [{ "id": "gpt-4.1" }] }).to_string();
        let oa_raw = parse_openai_models(oa_bytes.as_bytes(), "openai", "https://api.openai.com/v1", "openai-responses").unwrap();
        let oa_enriched = enrich_discovered_model("openai", oa_raw.into_iter().next().unwrap().model, crate::builtin_models_slice());
        assert_ne!(oa_enriched.name, "gpt-4.1");

        let or_bytes = serde_json::json!({
            "data": [{
                "id": "openai/gpt-4o",
                "pricing": { "prompt": "0", "completion": "0", "input_cache_read": "0.000001" }
            }]
        }).to_string();
        let or_raw = parse_openrouter_models(or_bytes.as_bytes(), "openrouter", "https://openrouter.ai/api/v1", "openai-completions").unwrap();
        let or_raw_item = or_raw.into_iter().next().unwrap();
        let or_enriched = enrich_discovered_model_indexed(
            "openrouter",
            or_raw_item.model,
            or_raw_item.explicit_reasoning,
            or_raw_item.explicit_cost.as_ref(),
            crate::builtin_models_slice(),
            None,
        );
        assert_eq!(or_enriched.cost.input, 0.0);
        assert_eq!(or_enriched.cost.output, 0.0);
        assert!((or_enriched.cost.cache_read - 1.0).abs() < 1e-9);

        // OpenRouter live cost/max_tokens/input/api preserved even when matched in catalog.rs.
        let live_or = Model {
            id: "openai/gpt-4o".to_string(),
            name: "OpenAI: GPT-4o".to_string(),
            api: "openai-completions".to_string(),
            provider: "openrouter".to_string(),
            base_url: "https://openrouter.ai/api/v1".to_string(),
            reasoning: false,
            input: vec!["text".to_string(), "image".to_string()],
            cost: ModelCost {
                input: 9.9,
                output: 19.9,
                cache_read: 0.0,
                cache_write: 0.0,
            },
            context_window: 256_000,
            max_tokens: 32_768,
            ..Default::default()
        };
        let enriched_or = enrich_discovered_model("openrouter", live_or, crate::builtin_models_slice());
        assert_eq!(enriched_or.context_window, 256_000);
        assert_eq!(enriched_or.max_tokens, 32_768);
        assert_eq!(enriched_or.cost.input, 9.9);
        assert_eq!(enriched_or.api, "openai-completions");

        // 2. is_non_chat_openai_id filters gpt-4o-mini-tts and gpt-4o-transcribe.
        assert!(is_non_chat_openai_id("gpt-4o-mini-tts"));
        assert!(is_non_chat_openai_id("gpt-4o-transcribe"));
        assert!(is_non_chat_openai_id("gpt-4o-mini-transcribe"));

        // 3. claude-v2 and claude-4-0-haiku are not falsely marked reasoning, while bare claude-3-7-sonnet counts as Anthropic Claude.
        assert!(!infer_reasoning_capability("anthropic", "claude-v2"));
        assert!(!infer_reasoning_capability("amazon-bedrock", "anthropic.claude-v2:1"));
        assert!(!infer_reasoning_capability("anthropic", "claude-4-0-haiku"));
        let bare_claude = Model {
            id: "claude-3-7-sonnet".to_string(),
            ..Default::default()
        };
        assert!(is_anthropic_claude_model(&bare_claude));
    }

    #[tokio::test]
    async fn batch2_discovery_reads_max_context_length_completion_tokens_and_custom_headers() {
        let body = serde_json::json!({
            "data": [{
                "id": "custom-model",
                "max_context_length": 131_072,
                "max_completion_tokens": 16_384
            }]
        })
        .to_string();
        let (base_url, rx) = spawn_mock_http_server("200 OK", &body).await;
        let client = reqwest::Client::new();
        let mut hdrs = HashMap::new();
        hdrs.insert("X-Custom-Header".to_string(), "secret-hdr".to_string());
        let models = fetch_provider_models_with_headers(
            &client,
            "mistral",
            &base_url,
            Some("tok-1"),
            None,
            Some(&hdrs),
        )
        .await
        .expect("discovery with custom headers");
        let req_raw = rx.await.unwrap().to_ascii_lowercase();
        assert!(req_raw.contains("x-custom-header: secret-hdr"), "{req_raw}");
        assert_eq!(models[0].context_window, 131_072);
        assert_eq!(models[0].max_tokens, 16_384);

        // Custom Authorization / anthropic-version must override defaults without duplicates
        let (anth_url, anth_rx) = spawn_mock_http_server(
            "200 OK",
            &serde_json::json!({ "data": [{ "id": "claude-sonnet-4-5" }] }).to_string(),
        )
        .await;
        let mut ov_hdrs = HashMap::new();
        ov_hdrs.insert("Authorization".to_string(), "Bearer override-tok".to_string());
        ov_hdrs.insert("anthropic-version".to_string(), "2024-01-01".to_string());
        let _ = fetch_provider_models_with_headers(
            &client,
            "anthropic",
            &anth_url,
            Some("sk-ant-oat-ignored"),
            None,
            Some(&ov_hdrs),
        )
        .await
        .expect("anthropic custom headers override");
        let anth_raw = anth_rx.await.unwrap().to_ascii_lowercase();
        assert_eq!(anth_raw.matches("authorization:").count(), 1, "{anth_raw}");
        assert!(anth_raw.contains("authorization: bearer override-tok"), "{anth_raw}");
        assert_eq!(anth_raw.matches("anthropic-version:").count(), 1, "{anth_raw}");
        assert!(anth_raw.contains("anthropic-version: 2024-01-01"), "{anth_raw}");

        // Custom provider with api_override = "anthropic-messages" gets Claude compat flags before compat inference
        let (custom_anth_url, _custom_rx) = spawn_mock_http_server(
            "200 OK",
            &serde_json::json!({ "data": [{ "id": "claude-opus-4-6" }] }).to_string(),
        )
        .await;
        let custom_anth_models = fetch_provider_models_with_headers(
            &client,
            "my-custom-proxy",
            &custom_anth_url,
            Some("sk-custom"),
            Some("anthropic-messages"),
            None,
        )
        .await
        .expect("custom anthropic-messages discovery");
        let opus_compat = custom_anth_models[0]
            .compat
            .as_ref()
            .expect("custom proxy claude-opus-4-6 must infer compat");
        assert_eq!(opus_compat.force_adaptive_thinking, Some(true));
        assert_eq!(opus_compat.supports_long_cache_retention, Some(true));
    }

    #[tokio::test]
    async fn live_discovery_rejects_bedrock_azure_and_vertex_without_http_request() {
        assert!(!provider_supports_live_models_api("google-vertex", None));
        assert!(!provider_supports_live_models_api("amazon-bedrock", None));
        assert!(!provider_supports_live_models_api("bedrock", None));
        assert!(!provider_supports_live_models_api("azure-openai-responses", None));
        assert!(!provider_supports_live_models_api("azure-openai", None));
        assert!(!provider_supports_live_models_api("custom", Some("bedrock-converse-stream")));
        assert!(!provider_supports_live_models_api("custom", Some("azure-openai-responses")));
        assert!(provider_supports_live_models_api("openai", None));

        // Bind a real listener and verify zero TCP connections are attempted.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hits_bg = hits.clone();
        let srv = tokio::spawn(async move {
            while let Ok((_s, _)) = listener.accept().await {
                hits_bg.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
        });
        let base_url = format!("http://{addr}/v1");
        let client = reqwest::Client::new();
        for (prov, api_ov) in [
            ("amazon-bedrock", None),
            ("azure-openai-responses", None),
            ("google-vertex", None),
            ("custom-gw", Some("bedrock-converse-stream")),
            ("custom-gw", Some("azure-openai-responses")),
        ] {
            let err = fetch_provider_models_with_headers(
                &client,
                prov,
                &base_url,
                Some("AKIASECRETKEYEXAMPLE"),
                api_ov,
                None,
            )
            .await
            .expect_err("non-/models cloud provider must fail before HTTP request");
            assert!(err.contains("live discovery"), "{prov}: {err}");
        }
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 0);
        srv.abort();
    }
}
