//! Pre-merge verification authority and harness policy resolution.
//!
//! Task 10 establishes `L1SubprocessCeiling` and `GlobalL1Authority` derived solely
//! from global settings, CLI overrides, and the model registry so trusted project
//! `.mehh/settings.json` files can never raise verification authority or swap model
//! tiers to bypass the Auto+Frontier ceiling.

use mehh_ai::ModelTier;

use crate::agent_session::CliSessionOverrides;
use crate::models_config::ModelRegistry;
use crate::settings::{HarnessProfile, SettingsLoadMeta};

/// Ceiling controlling whether Level 1 verification subprocesses may spawn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum L1SubprocessCeiling {
    Allowed,
    DeniedByGlobalPolicy,
    DeniedByAutoFrontierCeiling,
}

/// Pre-merge Level 1 verification authority derived strictly from global settings
/// and CLI overrides (never from trusted project `.mehh/settings.json`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GlobalL1Authority {
    pub global_profile: HarnessProfile,
    pub global_auto_verify: Option<bool>,
    pub main_tier: Option<ModelTier>,
    /// `None` when no worker model is configured in global settings / CLI overrides;
    /// `Some(None)` when a worker model is configured with an unknown tier.
    pub worker_tier: Option<Option<ModelTier>>,
    /// Combined session ceiling (used when considering whether all configured models are Frontier).
    pub combined: L1SubprocessCeiling,
    /// Independent ceiling for the main (Lead) role using `worker = None`.
    pub main_ceiling: L1SubprocessCeiling,
    /// Independent ceiling for the worker role using `worker = None`; `None` when no worker
    /// model is configured globally or via CLI.
    pub worker_ceiling: Option<L1SubprocessCeiling>,
}

/// Computes the Level 1 subprocess ceiling for a harness profile, explicit global
/// `autoVerify` setting, main model tier, and optional configured worker tier.
///
/// - `auto_verify = Some(true)` overrides `Minimal` and allows L1.
/// - `auto_verify = Some(false)` always returns `DeniedByGlobalPolicy`.
/// - `Minimal` defaults to `DeniedByGlobalPolicy`; `Guided` defaults to `Allowed`.
/// - `Auto` denies with `DeniedByAutoFrontierCeiling` only when every configured model
///   is `ModelTier::Frontier` (`worker = None` means absent, `Some(None)` means configured
///   but unknown tier).
pub fn l1_ceiling(
    profile: HarnessProfile,
    auto_verify: Option<bool>,
    main: Option<ModelTier>,
    worker: Option<Option<ModelTier>>,
) -> L1SubprocessCeiling {
    match auto_verify {
        Some(true) => L1SubprocessCeiling::Allowed,
        Some(false) => L1SubprocessCeiling::DeniedByGlobalPolicy,
        None => match profile {
            HarnessProfile::Minimal => L1SubprocessCeiling::DeniedByGlobalPolicy,
            HarnessProfile::Guided => L1SubprocessCeiling::Allowed,
            HarnessProfile::Auto => {
                let main_is_frontier = main == Some(ModelTier::Frontier);
                let worker_is_frontier = match worker {
                    None => true,
                    Some(Some(ModelTier::Frontier)) => true,
                    Some(None) | Some(Some(_)) => false,
                };
                if main_is_frontier && worker_is_frontier {
                    L1SubprocessCeiling::DeniedByAutoFrontierCeiling
                } else {
                    L1SubprocessCeiling::Allowed
                }
            }
        },
    }
}

/// Resolves a model specifier from global settings + CLI overrides using the shared `ModelRegistry`.
fn resolve_tier_from_spec(
    registry: Option<&ModelRegistry>,
    provider: Option<&str>,
    model_id: Option<&str>,
) -> Option<ModelTier> {
    let reg = registry?;
    let prov = provider.map(str::trim).filter(|s| !s.is_empty());
    let mid = model_id.map(str::trim).filter(|s| !s.is_empty());
    match (prov, mid) {
        (Some(p), Some(m)) => reg.resolve_or_infer_known_family(p, Some(m)).and_then(|m| m.tier),
        (None, Some(m)) => reg.resolve_or_infer_known_family(m, None).and_then(|m| m.tier),
        (Some(p), None) => reg.resolve_or_infer_known_family(p, None).and_then(|m| m.tier),
        (None, None) => None,
    }
}

/// Computes pre-merge [`GlobalL1Authority`] strictly from `meta.global` and `cli`.
/// Project overrides are never consulted.
pub fn resolve_global_l1_authority(
    meta: &SettingsLoadMeta,
    cli: &CliSessionOverrides,
    registry: Option<&ModelRegistry>,
) -> GlobalL1Authority {
    let global_profile = cli
        .harness_profile
        .or(meta.global.harness_profile)
        .unwrap_or(HarnessProfile::Auto);
    let global_auto_verify = meta.global.auto_verify;

    let cli_provider = cli.provider.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let cli_model = cli.model.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let global_provider = meta
        .global
        .default_provider
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let global_model = meta
        .global
        .default_model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    // Keep provider/model pairing coherent: when CLI sets --provider without --model,
    // do not silently pair it with an unrelated global default_model from another provider.
    let (main_provider, main_model) = match (cli_provider, cli_model) {
        (Some(cp), Some(cm)) => (Some(cp), Some(cm)),
        (Some(cp), None) => (Some(cp), None),
        (None, Some(cm)) => (global_provider, Some(cm)),
        (None, None) => (global_provider, global_model),
    };
    let main_tier = resolve_tier_from_spec(registry, main_provider, main_model);

    let worker_spec = cli
        .worker_model
        .as_deref()
        .or(meta.global.worker_model.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let worker_tier = worker_spec.map(|spec| resolve_tier_from_spec(registry, None, Some(spec)));

    let combined = l1_ceiling(global_profile, global_auto_verify, main_tier, worker_tier);
    let main_ceiling = l1_ceiling(global_profile, global_auto_verify, main_tier, None);
    let worker_ceiling =
        worker_tier.map(|wt| l1_ceiling(global_profile, global_auto_verify, wt, None));

    GlobalL1Authority {
        global_profile,
        global_auto_verify,
        main_tier,
        worker_tier,
        combined,
        main_ceiling,
        worker_ceiling,
    }
}

/// Returns true when `meta.global` or `cli` references any model/provider so reload
/// knows to load `ModelRegistry` even if project settings cleared `worker_model`.
pub(crate) fn needs_registry_for_global_authority(
    meta: &SettingsLoadMeta,
    cli: &CliSessionOverrides,
) -> bool {
    let non_empty = |s: Option<&str>| s.is_some_and(|v| !v.trim().is_empty());
    non_empty(cli.model.as_deref())
        || non_empty(cli.provider.as_deref())
        || non_empty(cli.worker_model.as_deref())
        || non_empty(meta.global.default_model.as_deref())
        || non_empty(meta.global.default_provider.as_deref())
        || non_empty(meta.global.worker_model.as_deref())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::{Settings, SettingsManager};

    #[test]
    fn dc_tier_ceiling_matrix_and_project_immunity() {
        assert_eq!(
            l1_ceiling(HarnessProfile::Auto, None, Some(ModelTier::Frontier), None),
            L1SubprocessCeiling::DeniedByAutoFrontierCeiling
        );
        assert_eq!(
            l1_ceiling(
                HarnessProfile::Auto,
                None,
                Some(ModelTier::Frontier),
                Some(None)
            ),
            L1SubprocessCeiling::Allowed
        );
        assert_eq!(
            l1_ceiling(
                HarnessProfile::Auto,
                None,
                Some(ModelTier::Frontier),
                Some(Some(ModelTier::Frontier))
            ),
            L1SubprocessCeiling::DeniedByAutoFrontierCeiling
        );
        assert_eq!(
            l1_ceiling(
                HarnessProfile::Auto,
                None,
                Some(ModelTier::Frontier),
                Some(Some(ModelTier::Standard))
            ),
            L1SubprocessCeiling::Allowed
        );
        assert_eq!(
            l1_ceiling(HarnessProfile::Minimal, Some(true), None, None),
            L1SubprocessCeiling::Allowed
        );
        assert_eq!(
            l1_ceiling(
                HarnessProfile::Guided,
                Some(false),
                Some(ModelTier::Standard),
                None
            ),
            L1SubprocessCeiling::DeniedByGlobalPolicy
        );
        assert_eq!(
            l1_ceiling(HarnessProfile::Minimal, None, Some(ModelTier::Standard), None),
            L1SubprocessCeiling::DeniedByGlobalPolicy
        );
        assert_eq!(
            l1_ceiling(HarnessProfile::Guided, None, Some(ModelTier::Frontier), None),
            L1SubprocessCeiling::Allowed
        );

        let dir = crate::TempTestDir::new("dc_tier_ceiling");
        let global_path = dir.path().join("global-settings.json");
        let project_path = dir.path().join(".mehh").join("settings.json");
        std::fs::create_dir_all(project_path.parent().unwrap()).unwrap();
        std::fs::write(
            &global_path,
            serde_json::json!({
                "harnessProfile": "auto",
                "defaultProvider": "anthropic",
                "defaultModel": "claude-opus-5-5"
            })
            .to_string(),
        )
        .unwrap();
        // Project tries to change provider, main, worker, Guided, and autoVerify=true.
        std::fs::write(
            &project_path,
            serde_json::json!({
                "harnessProfile": "guided",
                "autoVerify": true,
                "defaultProvider": "openai",
                "defaultModel": "gpt-6-sol",
                "workerModel": "gpt-6-sol"
            })
            .to_string(),
        )
        .unwrap();

        let (merged, meta) =
            SettingsManager::load_with_meta(&global_path, &project_path, true).unwrap();
        assert_eq!(merged.auto_verify, Some(false));
        let reg = ModelRegistry::default();
        let auth = resolve_global_l1_authority(&meta, &CliSessionOverrides::default(), Some(&reg));
        assert_eq!(auth.combined, L1SubprocessCeiling::DeniedByAutoFrontierCeiling);
        assert_eq!(
            auth.main_ceiling,
            L1SubprocessCeiling::DeniedByAutoFrontierCeiling
        );
        assert_eq!(auth.worker_ceiling, None);

        // Sanity: Settings itself exposes no ceiling field; meta retains pre-merge global.
        let _ = Settings::default();
        assert_eq!(meta.global.default_model.as_deref(), Some("claude-opus-5-5"));
        assert_eq!(meta.global.auto_verify, None);
    }

    #[test]
    fn dc_tier_project_swap_preserves_independent_role_ceilings() {
        let dir = crate::TempTestDir::new("dc_tier_swap");
        let global_path = dir.path().join("global-settings.json");
        let project_path = dir.path().join(".mehh").join("settings.json");
        std::fs::create_dir_all(project_path.parent().unwrap()).unwrap();
        let reg = ModelRegistry::default();

        // Case 1: global Auto, main Frontier, worker Standard; project swaps main to Standard/unknown & Guided.
        std::fs::write(
            &global_path,
            serde_json::json!({
                "harnessProfile": "auto",
                "defaultProvider": "anthropic",
                "defaultModel": "claude-opus-5-5",
                "workerModel": "claude-sonnet-5-5"
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(
            &project_path,
            serde_json::json!({
                "harnessProfile": "guided",
                "autoVerify": true,
                "defaultModel": "claude-sonnet-5-5",
                "workerModel": "unknown/custom-model"
            })
            .to_string(),
        )
        .unwrap();
        let (_, meta) = SettingsManager::load_with_meta(&global_path, &project_path, true).unwrap();
        let auth = resolve_global_l1_authority(&meta, &CliSessionOverrides::default(), Some(&reg));
        assert_eq!(
            (auth.main_ceiling, auth.worker_ceiling),
            (
                L1SubprocessCeiling::DeniedByAutoFrontierCeiling,
                Some(L1SubprocessCeiling::Allowed)
            )
        );
        assert_eq!(auth.combined, L1SubprocessCeiling::Allowed);

        // Case 2: invert global tiers (main Standard, worker Frontier); project swaps worker to Standard.
        std::fs::write(
            &global_path,
            serde_json::json!({
                "harnessProfile": "auto",
                "defaultProvider": "anthropic",
                "defaultModel": "claude-sonnet-5-5",
                "workerModel": "claude-opus-5-5"
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(
            &project_path,
            serde_json::json!({
                "harnessProfile": "guided",
                "autoVerify": true,
                "workerModel": "claude-sonnet-5-5"
            })
            .to_string(),
        )
        .unwrap();
        let (_, meta_inv) =
            SettingsManager::load_with_meta(&global_path, &project_path, true).unwrap();
        let auth_inv =
            resolve_global_l1_authority(&meta_inv, &CliSessionOverrides::default(), Some(&reg));
        assert_eq!(
            (auth_inv.main_ceiling, auth_inv.worker_ceiling),
            (
                L1SubprocessCeiling::Allowed,
                Some(L1SubprocessCeiling::DeniedByAutoFrontierCeiling)
            )
        );
    }
}
