---
name: mehh-models
description: >-
  Guides provider and model family updates, live discovery caching, thinking
  profiles, and wire request adapters in Mehhcode. Use when adding or updating
  built-in models, capability inference, `/model`, `/connect`, `models_config`,
  RPC model handlers, CLI `--model` resolution, or `mehh-ai` provider adapters.
---

# Mehhcode Provider & Model Forward-Compatibility

Keep capability profiling, model resolution, and wire serialization driven by one shared version-aware source of truth across `mehh-ai`, `mehh-coding-agent`, and `mehh-cli`.

## Steps

1. **Keep generation rules centralized in `crates/mehh-ai/src/model_discovery.rs`:**
   - Parse `major.minor` versions and share helpers (`bare_gemini_id`, `parse_gemini_version`, `is_anthropic_claude_model`, `claude_version_for_model`, `model_thinking_profile`, and `mehh_ai::is_azure_openai_provider`) across `google.rs`, `anthropic.rs`, `bedrock.rs`, `openai.rs`, `openai_responses.rs`, `models_config.rs`, and `mehh-cli`.
   - Never duplicate hardcoded model-prefix or `-pro` / Claude 5+ lists inside provider wire builders (`google_model_can_disable_thinking`, `requires_tool_call_id`, Bedrock `additionalModelRequestFields`).
   - **Blocklist known legacy variants rather than failing new/unparsed IDs closed:** e.g., match explicit legacy IDs via `is_legacy_non_reasoning_claude` (`claude-1`, `claude-2`, `claude-v1`, `claude-v2`, `claude-instant`, including `.claude-` vendor tails) so custom/future IDs like `claude-future-v1` stay reasoning-enabled, and construct uncatalogued fallback `Model` structs with `input: Vec::new()` before calling `enrich_discovered_model`.

2. **Normalize IDs and inspect `model.name`:**
   - Strip path/gateway prefixes (e.g., `models/`, `global.anthropic.`) via shared helpers before version checks.
   - Check both `model.id` and `model.name` wherever gateways or ARNs obscure the underlying family (such as Bedrock application inference profiles).

3. **Preserve empty `base_url` on env-configured regional providers:**
   - In `crates/mehh-coding-agent/src/models_config.rs` (`resolve_or_infer_known_family` and synthetic model builders), leave `Model.base_url` empty unless `provider_has_explicit_endpoint` is true for `amazon-bedrock`, `google-vertex`, and Azure OpenAI providers (`mehh_ai::is_azure_openai_provider`: `azure`, `azure-openai`, `azure-openai-responses`).
   - Keep `default_api_for_provider` aligned with each provider's canonical `api` (e.g., `google-vertex` -> `"google-vertex"`).

4. **Keep CLI, TUI, and RPC backed by live discovery:**
   - Ensure `/model`, `/scoped-models`, RPC `set_model` / `get_available_models`, and CLI `--model` load `discovered-models.json` with TTL refresh (`ModelRegistry::load_default_or_discovered`) and fall back through `resolve_or_infer_known_family`.
   - Update `FEATURE_MAP.md` Section 5 if adding or moving provider/discovery modules.

5. **Verify offline (never use live API keys):**
   ```powershell
   cargo test -p mehh-ai --lib -j 2
   cargo test -p mehh-coding-agent --lib -j 2 -- models_config rpc_loads_discovered slash_model
   cargo test -p mehh-cli --bin mehh -j 2 -- resolve_or_custom_model select_startup_model
   ```
