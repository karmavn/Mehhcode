//! Pre-merge verification authority and harness policy resolution.
//!
//! Task 10 establishes `L1SubprocessCeiling` and `GlobalL1Authority` derived solely
//! from global settings, CLI overrides, and the model registry so trusted project
//! `.mehh/settings.json` files can never raise verification authority or swap model
//! tiers to bypass the Auto+Frontier ceiling.

use mehh_ai::{Model, ModelTier};

use crate::agent_session::{CliSessionOverrides, CliToolFilter};
use crate::models_config::ModelRegistry;
use crate::settings::{HarnessProfile, SettingsLoadMeta};

/// Tool exposure strategy pinned for the lifetime of a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolExposure {
    Core4WithDeferred,
    Full,
    ExactAllowlist,
}

/// System prompt style pinned for the lifetime of a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PromptStyle {
    DescriptiveMinimal,
    GuidedRules,
}

/// Post-edit verification level recomputed per turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PostEditVerifyLevel {
    L0Only,
    L0L1,
}

/// Completion verification nudge policy recomputed per turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompletionGatePolicy {
    Off,
    SoftNudge { max_nudges: u8 },
}

/// Anti-loop policy recomputed per turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AntiLoopPolicy {
    ExactOnly,
    SemanticNudge {
        window: usize,
        warn_at: usize,
        deny_at: usize,
    },
}

/// Resolves a raw [`HarnessProfile`] against a model's [`ModelTier`].
/// `Auto` resolves to `Minimal` only for `ModelTier::Frontier`, else `Guided`.
/// Explicit `Minimal` and `Guided` always override tier.
pub fn resolve_profile(raw: HarnessProfile, tier: Option<ModelTier>) -> HarnessProfile {
    match raw {
        HarnessProfile::Auto => match tier {
            Some(ModelTier::Frontier) => HarnessProfile::Minimal,
            Some(ModelTier::Standard) | Some(ModelTier::Compact) | None => HarnessProfile::Guided,
        },
        explicit => explicit,
    }
}

/// Session-scoped policy frozen at startup / `/new` / `/handoff` / resume
/// (updated live only by explicit interactive `/settings` changes).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionHarnessPolicy {
    pub profile: HarnessProfile,
    pub tool_exposure: ToolExposure,
    pub prompt_style: PromptStyle,
}

/// Independent compaction gates resolved from the session profile and the
/// user's `autoCompact` setting (Task 14): overflow recovery stays available
/// for `Minimal + None` so a full context can always recover, while adaptive
/// pre-turn pruning and proactive compaction follow the explicit setting
/// (default on for `Guided`, opt-in for `Minimal`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompactionFlags {
    pub adaptive_preturn_pruning: bool,
    pub proactive_compaction: bool,
    pub overflow_recovery: bool,
}

impl SessionHarnessPolicy {
    pub fn compaction_flags(&self, auto_compact: Option<bool>) -> CompactionFlags {
        let proactive = match auto_compact {
            Some(v) => v,
            None => self.profile == HarnessProfile::Guided,
        };
        CompactionFlags {
            adaptive_preturn_pruning: proactive,
            proactive_compaction: proactive,
            overflow_recovery: auto_compact.unwrap_or(true),
        }
    }

    pub fn resolve(raw: HarnessProfile, model: &Model, filter: &CliToolFilter) -> Self {
        let profile = resolve_profile(raw, model.tier);
        let tool_exposure = if filter.include.is_some() {
            ToolExposure::ExactAllowlist
        } else if profile == HarnessProfile::Minimal {
            ToolExposure::Core4WithDeferred
        } else {
            ToolExposure::Full
        };
        let prompt_style = if profile == HarnessProfile::Minimal {
            PromptStyle::DescriptiveMinimal
        } else {
            PromptStyle::GuidedRules
        };
        Self {
            profile,
            tool_exposure,
            prompt_style,
        }
    }
}

/// Turn-scoped policy refreshed before the first request, after active model
/// switches in `prepare_next_turn`, on reload, and on explicit interactive settings changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TurnHarnessPolicy {
    pub profile: HarnessProfile,
    pub post_edit_verify: PostEditVerifyLevel,
    pub completion_gate: CompletionGatePolicy,
    pub anti_loop: AntiLoopPolicy,
}

impl TurnHarnessPolicy {
    pub fn resolve(
        raw: HarnessProfile,
        model: &Model,
        auto_verify: Option<bool>,
        ceiling: L1SubprocessCeiling,
    ) -> Self {
        let profile = resolve_profile(raw, model.tier);
        let wants_l1 = auto_verify.unwrap_or(matches!(profile, HarnessProfile::Guided));
        let post_edit_verify = if ceiling == L1SubprocessCeiling::Allowed && wants_l1 {
            PostEditVerifyLevel::L0L1
        } else {
            PostEditVerifyLevel::L0Only
        };
        let (completion_gate, anti_loop) = if profile == HarnessProfile::Minimal {
            (CompletionGatePolicy::Off, AntiLoopPolicy::ExactOnly)
        } else {
            (
                CompletionGatePolicy::SoftNudge { max_nudges: 1 },
                AntiLoopPolicy::SemanticNudge {
                    window: 8,
                    warn_at: 3,
                    deny_at: 5,
                },
            )
        };
        Self {
            profile,
            post_edit_verify,
            completion_gate,
            anti_loop,
        }
    }
}

/// Computes the independent Level 1 ceiling for the currently active role (`Lead` or `Worker`)
/// without allowing cross-role escalation or project-introduced workers to inherit Lead's rights.
pub fn effective_role_l1_ceiling(
    auth: &GlobalL1Authority,
    is_worker_role: bool,
) -> L1SubprocessCeiling {
    if auth.global_auto_verify == Some(false) {
        return L1SubprocessCeiling::DeniedByGlobalPolicy;
    }
    if auth.global_auto_verify == Some(true) {
        return L1SubprocessCeiling::Allowed;
    }
    if is_worker_role {
        auth.worker_ceiling
            .unwrap_or(L1SubprocessCeiling::DeniedByGlobalPolicy)
    } else {
        auth.main_ceiling
    }
}

/// Resolves [`TurnHarnessPolicy`] for an active role using pre-merge [`GlobalL1Authority`].
/// `merged_auto_verify` may only tighten (`Some(false)`); project `Some(true)` can never opt in.
/// Likewise, a project escalating `harnessProfile` from `Auto`/`Minimal` to `Guided` can never
/// opt the user into Level 1 verification — L1 intent is derived strictly from `auth.global_profile`
/// (allowing project tightening down to `Minimal`).
pub fn resolve_turn_policy_for_role(
    raw: HarnessProfile,
    model: &Model,
    merged_auto_verify: Option<bool>,
    auth: &GlobalL1Authority,
    is_worker_role: bool,
) -> TurnHarnessPolicy {
    let ceiling = effective_role_l1_ceiling(auth, is_worker_role);
    let effective_auto_verify = if merged_auto_verify == Some(false) {
        Some(false)
    } else {
        auth.global_auto_verify
    };
    let effective_raw_for_l1 = match (auth.global_profile, raw) {
        (HarnessProfile::Minimal, _) => HarnessProfile::Minimal,
        (HarnessProfile::Auto, HarnessProfile::Guided) => HarnessProfile::Auto,
        (_, chosen) => chosen,
    };
    TurnHarnessPolicy::resolve(effective_raw_for_l1, model, effective_auto_verify, ceiling)
}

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

impl GlobalL1Authority {
    pub(crate) fn recompute_ceilings(&mut self) {
        self.main_ceiling = l1_ceiling(
            self.global_profile,
            self.global_auto_verify,
            self.main_tier,
            None,
        );
        self.worker_ceiling = self.worker_tier.map(|wt| {
            l1_ceiling(self.global_profile, self.global_auto_verify, wt, None)
        });
        self.combined = l1_ceiling(
            self.global_profile,
            self.global_auto_verify,
            self.main_tier,
            self.worker_tier,
        );
    }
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

    // Keep provider/model pairing coherent:
    // - When CLI sets --provider matching global_provider (case-insensitive) without --model,
    //   retain global default_model so its Frontier tier is not lost.
    // - When CLI sets --provider to a different provider without --model, do not pair it with
    //   an unrelated global default_model.
    // - When CLI sets --model without --provider, fall back to bare model-id lookup if pairing
    //   with global_provider yields no tier (e.g. cross-provider `--model claude-opus-5-5`).
    let main_tier = match (cli_provider, cli_model) {
        (Some(cp), Some(cm)) => resolve_tier_from_spec(registry, Some(cp), Some(cm)),
        (Some(cp), None) => {
            let matching_model = global_provider
                .filter(|gp| gp.eq_ignore_ascii_case(cp))
                .and(global_model);
            match matching_model {
                Some(gm) => resolve_tier_from_spec(registry, Some(cp), Some(gm)),
                None => None,
            }
        }
        (None, Some(cm)) => resolve_tier_from_spec(registry, global_provider, Some(cm))
            .or_else(|| resolve_tier_from_spec(registry, None, Some(cm))),
        (None, None) => match global_model.filter(|gm| gm.contains('/')) {
            Some(gm) => resolve_tier_from_spec(registry, global_provider, Some(gm))
                .or_else(|| resolve_tier_from_spec(registry, None, Some(gm))),
            None => resolve_tier_from_spec(registry, global_provider, global_model),
        },
    };

    let worker_spec = cli
        .worker_model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            meta.global
                .worker_model
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        });
    let worker_tier = worker_spec.map(|spec| {
        resolve_tier_from_spec(registry, global_provider, Some(spec))
            .or_else(|| resolve_tier_from_spec(registry, None, Some(spec)))
    });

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
    fn dc_compaction_six_rows() {
        let minimal = SessionHarnessPolicy {
            profile: HarnessProfile::Minimal,
            tool_exposure: ToolExposure::Core4WithDeferred,
            prompt_style: PromptStyle::DescriptiveMinimal,
        };
        let guided = SessionHarnessPolicy {
            profile: HarnessProfile::Guided,
            tool_exposure: ToolExposure::Full,
            prompt_style: PromptStyle::GuidedRules,
        };
        let triple = |p: &SessionHarnessPolicy, auto: Option<bool>| {
            let f = p.compaction_flags(auto);
            (
                f.adaptive_preturn_pruning,
                f.proactive_compaction,
                f.overflow_recovery,
            )
        };
        assert_eq!(triple(&minimal, None), (false, false, true));
        assert_eq!(triple(&minimal, Some(true)), (true, true, true));
        assert_eq!(triple(&minimal, Some(false)), (false, false, false));
        assert_eq!(triple(&guided, None), (true, true, true));
        assert_eq!(triple(&guided, Some(true)), (true, true, true));
        assert_eq!(triple(&guided, Some(false)), (false, false, false));
    }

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
        assert_eq!(merged.auto_verify, None);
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

        // Matching CLI --provider (case-insensitive) without --model keeps global defaultModel tier.
        let auth_same_prov = resolve_global_l1_authority(
            &meta_inv,
            &CliSessionOverrides {
                provider: Some("ANTHROPIC".to_string()),
                ..Default::default()
            },
            Some(&reg),
        );
        assert_eq!(auth_same_prov.main_tier, Some(ModelTier::Standard));

        // Mismatched CLI --provider without --model must not pair with unrelated global defaultModel.
        let auth_other_prov = resolve_global_l1_authority(
            &meta_inv,
            &CliSessionOverrides {
                provider: Some("openai".to_string()),
                ..Default::default()
            },
            Some(&reg),
        );
        assert_eq!(auth_other_prov.main_tier, None);

        // Specifically verify against anthropic (whose catalog default is Standard) so the test
        // does not pass by catalog ordering accident.
        let mut meta_openai_global = meta_inv.clone();
        meta_openai_global.global.default_provider = Some("openai".to_string());
        meta_openai_global.global.default_model = Some("gpt-6-astra".to_string());
        let auth_anthropic_only = resolve_global_l1_authority(
            &meta_openai_global,
            &CliSessionOverrides {
                provider: Some("anthropic".to_string()),
                ..Default::default()
            },
            Some(&reg),
        );
        assert_eq!(auth_anthropic_only.main_tier, None);

        // Cross-provider CLI --model without --provider falls back to bare model lookup.
        let mut meta_openai = meta_inv.clone();
        meta_openai.global.default_provider = Some("openai".to_string());
        let auth_cross_model = resolve_global_l1_authority(
            &meta_openai,
            &CliSessionOverrides {
                model: Some("claude-opus-5-5".to_string()),
                ..Default::default()
            },
            Some(&reg),
        );
        assert_eq!(auth_cross_model.main_tier, Some(ModelTier::Frontier));
        assert_eq!(
            auth_cross_model.main_ceiling,
            L1SubprocessCeiling::DeniedByAutoFrontierCeiling
        );
    }
}
