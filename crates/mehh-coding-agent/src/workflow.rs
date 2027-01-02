pub(crate) mod review;

use crate::{AgentSession, HarnessProfile};

pub const ALL_SKIP_REASONS: &[&str] = &[
    "profile_or_trust",
    "no_worker",
    "no_eligible_review",
    "pair_disallowed",
    "unsafe_content",
    "incomplete_diff",
    "unattributed_change",
    "undo_invalidated",
    "missing_edit_evidence",
];

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Workflow {
    #[default]
    Default,
    Code,
    Economy,
    Adaptive,
    Deep,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WorkflowConfig {
    pub base: Workflow,
    pub lead: Option<String>,
    pub worker: Option<String>,
    pub max_extra_calls: Option<u8>,
    pub max_output_tokens_per_call: Option<u32>,
    pub timeout_seconds: Option<u64>,
    pub allowed_tools: Option<Vec<String>>,
    #[serde(default)]
    pub allowed_provider_pairs: Vec<String>,
}

impl WorkflowConfig {
    pub fn allows(&self, name: &str) -> bool {
        self.allowed_tools
            .as_ref()
            .is_none_or(|tools| tools.iter().any(|t| t == name))
    }

    pub fn calls(&self) -> u8 {
        self.max_extra_calls.unwrap_or(match self.base {
            Workflow::Deep => 2,
            Workflow::Adaptive => 1,
            _ => 0,
        })
    }
}

pub fn resolve_workflow(name: &str, global: &crate::Settings) -> Result<WorkflowConfig, String> {
    let base = match name {
        "default" => Some(Workflow::Default),
        "code" => Some(Workflow::Code),
        "economy" => Some(Workflow::Economy),
        "adaptive" => Some(Workflow::Adaptive),
        "deep" => Some(Workflow::Deep),
        _ => None,
    };
    let named = global.workflows.as_ref().and_then(|map| map.get(name));
    if option_env!("MEHH_BENCH_VARIANT").is_some() && name != "default" {
        return Err("Benchmark builds only support the default workflow".into());
    }
    let cfg = match (base, named) {
        (Some(base), None) => WorkflowConfig {
            base,
            ..Default::default()
        },
        (None, Some(config)) => config.clone(),
        (Some(_), Some(_)) => return Err("A built-in workflow cannot be overridden".into()),
        _ => return Err("Unknown workflow in global settings".into()),
    };
    let limit = match cfg.base {
        Workflow::Adaptive => 1,
        Workflow::Deep => 2,
        _ => 0,
    };
    if cfg.calls() > limit
        || !matches!(cfg.max_output_tokens_per_call, None | Some(1..=1024))
        || !matches!(cfg.timeout_seconds, None | Some(1..=30))
    {
        return Err("Workflow exceeds the allowed call, token or time limit".into());
    }
    Ok(cfg)
}

#[derive(Clone, Debug, Default)]
pub struct RouteSignals {
    pub remaining_calls: u8,
    pub changed_code_files: usize,
    pub failed_then_edited_and_retested: bool,
    pub requested_survey: bool,
    pub surveyed: bool,
    pub reviewed: bool,
    pub has_distinct_worker: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RouteDecision {
    Direct,
    Survey,
    Review,
}

pub fn decide_route(workflow: Workflow, signals: &RouteSignals) -> RouteDecision {
    if signals.reviewed || signals.remaining_calls == 0 || !signals.has_distinct_worker {
        return RouteDecision::Direct;
    }
    match workflow {
        Workflow::Deep if signals.changed_code_files > 0 => RouteDecision::Review,
        Workflow::Deep
            if signals.requested_survey && !signals.surveyed && signals.remaining_calls >= 2 =>
        {
            RouteDecision::Survey
        }
        Workflow::Adaptive
            if signals.changed_code_files >= 3
                || (signals.changed_code_files > 0 && signals.failed_then_edited_and_retested) =>
        {
            RouteDecision::Review
        }
        _ => RouteDecision::Direct,
    }
}

fn is_builtin_workflow(name: &str) -> bool {
    matches!(name, "default" | "code" | "economy" | "adaptive" | "deep")
}

pub fn provider_pair_allowed(lead_provider: &str, worker_provider: &str, allowed: &[String]) -> bool {
    worker_provider.eq_ignore_ascii_case(lead_provider)
        || allowed
            .iter()
            .any(|pair| pair.eq_ignore_ascii_case(&format!("{lead_provider}>{worker_provider}")))
}

impl AgentSession {
    pub fn workflow(&self) -> Workflow {
        self.workflow
    }

    pub fn code_guidance(&self) -> bool {
        matches!(
            self.workflow,
            Workflow::Code | Workflow::Adaptive | Workflow::Deep
        ) && self.session_policy().profile == HarnessProfile::Guided
    }

    pub fn configure_named_workflow(&mut self, name: &str, config: WorkflowConfig) {
        self.configure_workflow(config);
        self.workflow_name = Some(name.to_owned());
    }

    pub(crate) fn narrow_workflow_on_reload(&mut self) {
        let Some(name) = self.workflow_name.clone() else {
            return;
        };
        let Some(current_base) = self.workflow_config.as_ref().map(|c| c.base) else {
            return;
        };
        // Preserve the original model endpoints. A removed or invalid custom preset
        // cannot authorize new work until the user starts another session.
        // For built-in workflows, ignore accidental global overrides with a warning
        // instead of bricking the active session's tools.
        let resolved = resolve_workflow(&name, &self.settings);
        let warning = match (&resolved, is_builtin_workflow(&name)) {
            (Err(err), true) => Some(format!(
                "Ignoring invalid global override for built-in workflow '{name}': {err}"
            )),
            _ => None,
        };
        if let Some(msg) = warning {
            self.pending_warnings.push(msg);
            return;
        }
        let Some(current) = &mut self.workflow_config else {
            return;
        };
        let next = resolved.ok().filter(|n| n.base == current_base);
        if let Some(next) = next {
            if let Some(tools) = &mut current.allowed_tools {
                tools.retain(|tool| next.allows(tool));
            } else {
                current.allowed_tools = next.allowed_tools.clone();
            }
            current.allowed_provider_pairs.retain(|pair| {
                next.allowed_provider_pairs
                    .iter()
                    .any(|np| np.eq_ignore_ascii_case(pair))
            });
            if next.calls() < current.calls() {
                current.max_extra_calls = Some(next.calls());
            }
            if next.timeout_seconds.unwrap_or(30) < current.timeout_seconds.unwrap_or(30) {
                current.timeout_seconds = next.timeout_seconds;
            }
            if next.max_output_tokens_per_call.unwrap_or(1024)
                < current.max_output_tokens_per_call.unwrap_or(1024)
            {
                current.max_output_tokens_per_call = next.max_output_tokens_per_call;
            }
        } else {
            current.allowed_tools = Some(Vec::new());
            current.allowed_provider_pairs.clear();
            current.max_extra_calls = Some(0);
        }
        let mut roles = mehh_ai::lock_recover(&self.lead_worker);
        if roles.worker_model.as_ref().is_some_and(|worker| {
            !provider_pair_allowed(
                &roles.lead_model.provider,
                &worker.provider,
                &current.allowed_provider_pairs,
            )
        }) {
            roles.worker_model = None;
            roles.worker_provider = None;
            roles.worker_api_key = None;
            self.review_targets = None;
            self.configured_review_targets = None;
            let mut state = mehh_ai::lock_recover(&self.review_state);
            state.pair_disallowed = true;
            if state.skip_reason.is_none() {
                state.skip_reason = Some("pair_disallowed");
            }
        }
    }

    pub fn mark_workflow_pair_disallowed(&self) {
        let mut state = mehh_ai::lock_recover(&self.review_state);
        state.pair_disallowed = true;
        state.skip_reason = Some("pair_disallowed");
    }

    pub fn configure_workflow(&mut self, config: WorkflowConfig) {
        self.workflow_name = None;
        let mut roles = mehh_ai::lock_recover(&self.lead_worker);
        if matches!(config.base, Workflow::Adaptive | Workflow::Deep) {
            roles.lead_turns = usize::MAX;
        }
        self.review_targets = match roles.worker_model.clone() {
            Some(m)
                if provider_pair_allowed(
                    &roles.lead_model.provider,
                    &m.provider,
                    &config.allowed_provider_pairs,
                ) =>
            {
                let mut state = mehh_ai::lock_recover(&self.review_state);
                state.pair_disallowed = false;
                if state.skip_reason == Some("pair_disallowed") {
                    state.skip_reason = None;
                }
                Some((roles.lead_model.clone(), m))
            }
            Some(_) => {
                roles.worker_model = None;
                roles.worker_provider = None;
                roles.worker_api_key = None;
                let mut state = mehh_ai::lock_recover(&self.review_state);
                state.pair_disallowed = true;
                state.skip_reason = Some("pair_disallowed");
                None
            }
            None => {
                let mut state = mehh_ai::lock_recover(&self.review_state);
                state.pair_disallowed = false;
                if state.skip_reason == Some("pair_disallowed") {
                    state.skip_reason = None;
                }
                None
            }
        };
        self.configured_review_targets = self.review_targets.clone();
        drop(roles);
        self.workflow = config.base;
        self.workflow_config = Some(config);
        self.rebuild_tool_exposure();
    }

    pub fn workflow_config(&self) -> Option<&WorkflowConfig> {
        self.workflow_config.as_ref()
    }

    /// Returns the effective resolved workflow snapshot with active lead/worker
    /// model identifiers populated for benchmark evidence hashing.
    pub fn effective_workflow_config(&self) -> Option<WorkflowConfig> {
        let mut cfg = self.workflow_config.clone()?;
        cfg.lead = Some(format!("{}/{}", self.model.provider, self.model.id));
        cfg.worker = self
            .review_targets
            .as_ref()
            .map(|(_, w)| format!("{}/{}", w.provider, w.id))
            .or_else(|| {
                mehh_ai::lock_recover(&self.lead_worker)
                    .worker_model
                    .as_ref()
                    .map(|w| format!("{}/{}", w.provider, w.id))
            });
        Some(cfg)
    }

    pub fn workflow_metrics(&self) -> (u64, Option<&'static str>) {
        let state = mehh_ai::lock_recover(&self.review_state);
        let reason = if !matches!(self.workflow, Workflow::Adaptive | Workflow::Deep) {
            None
        } else if !self.trusted || !self.code_guidance() {
            Some("profile_or_trust")
        } else if self.review_targets.is_none() {
            if state.pair_disallowed || state.skip_reason == Some("pair_disallowed") {
                Some("pair_disallowed")
            } else {
                Some("no_worker")
            }
        } else if let Some(skip) = state.skip_reason {
            Some(skip)
        } else if state.calls == 0 {
            Some("no_eligible_review")
        } else {
            None
        };
        (state.calls, reason)
    }

    pub fn workflow_report(&self) -> String {
        if !matches!(self.workflow, Workflow::Adaptive | Workflow::Deep) {
            return "Direct".into();
        }
        if !self.code_guidance() || !self.trusted {
            return "Direct · requires trusted Guided mode".into();
        }
        if self.review_targets.is_none() {
            return "Direct · no permitted worker".into();
        }
        mehh_ai::lock_recover(&self.review_state)
            .result
            .clone()
            .unwrap_or_else(|| "No review completed".into())
    }

    fn review_route_eligible(
        &self,
    ) -> Option<(&WorkflowConfig, &mehh_ai::Model, &mehh_ai::Model)> {
        let cfg = self.workflow_config.as_ref()?;
        if !self.code_guidance()
            || !self.trusted
            || cfg.calls() == 0
            || !cfg.allows("subagent")
            || !self
                .allowed_builtin_tools_pool()
                .iter()
                .any(|t| t.name() == "subagent")
        {
            return None;
        }
        let (lead, worker) = self.review_targets.as_ref()?;
        if self.model != *lead || (worker.id == lead.id && worker.provider == lead.provider) {
            return None;
        }
        if !provider_pair_allowed(&lead.provider, &worker.provider, &cfg.allowed_provider_pairs) {
            return None;
        }
        Some((cfg, lead, worker))
    }

    pub(crate) fn has_active_review_route(&self) -> bool {
        matches!(self.workflow, Workflow::Adaptive | Workflow::Deep)
            && self.review_route_eligible().is_some()
    }

    pub(crate) fn review_route(
        &self,
        content: &mehh_ai::UserContent,
    ) -> Option<review::ReviewRoute> {
        let (cfg, lead, worker) = self.review_route_eligible()?;
        let text = match content {
            mehh_ai::UserContent::Text(text) => text,
            mehh_ai::UserContent::Blocks(blocks) => match blocks.as_slice() {
                [mehh_ai::UserContentBlock::Text(block)] if block.text_signature.is_none() => {
                    &block.text
                }
                _ => return None,
            },
        };
        let objective = {
            let mut state = mehh_ai::lock_recover(&self.review_state);
            if !text.is_empty() {
                if text.len() > 1024 || text.contains('@') {
                    return None;
                }
                if !review::safe(text) || mehh_sandbox::redact_secrets(text).0 != *text {
                    if state.skip_reason.is_none() {
                        state.skip_reason = Some("unsafe_content");
                    }
                    return None;
                }
                state.objective = Some(text.clone());
            }
            state.objective.clone()?
        };
        Some(review::ReviewRoute {
            tool: mehh_ai::lock_recover(&self.review_tool).clone(),
            config: cfg.clone(),
            state: self.review_state.clone(),
            lead: lead.clone(),
            worker: worker.clone(),
            steering: self.steering_queue(),
            follow: self.follow_up_queue(),
            objective,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::review::*;
    use super::*;

    #[test]
    fn workflow_global_is_authoritative() {
        let global: crate::Settings = serde_json::from_str(r#"{"workflows":{"rust-review":{"base":"adaptive","maxExtraCalls":1,"allowedTools":["read","grep"]}}}"#).unwrap();
        let project: crate::Settings = serde_json::from_str(r#"{"workflows":{"rust-review":{"base":"deep","maxExtraCalls":2,"allowedTools":["bash"]}}}"#).unwrap();
        let merged = crate::SettingsManager::merge(global.clone(), project);
        assert_eq!(merged.workflows, global.workflows);
        let cfg = resolve_workflow("rust-review", &global).unwrap();
        assert_eq!(cfg.base, Workflow::Adaptive);
        assert!(cfg.allows("read"));
        assert!(!cfg.allows("bash"));
        assert!(resolve_workflow("unregistered", &global).is_err());
        assert!(
            serde_json::from_str::<WorkflowConfig>(r#"{"base":"deep","token":"secret"}"#).is_err()
        );
    }

    #[tokio::test]
    async fn workflow_review_one_request_no_tools() {
        let worker = std::sync::Arc::new(mehh_ai::FauxProvider::with_responses(vec![
            mehh_ai::faux_assistant_message("CLEAR"),
        ]));
        let model = mehh_ai::faux_model();
        let config = WorkflowConfig {
            base: Workflow::Adaptive,
            ..Default::default()
        };
        let cancel = tokio_util::sync::CancellationToken::new();
        let packet = ReviewPacket {
            objective: "Check changes".into(),
            evidence: vec!["src/lib.rs:1 let answer = 42;".into()],
            checks: "NoEvidence".into(),
        };
        let state = std::sync::Mutex::new(ReviewState::default());
        let outcome = review_once(
            &model,
            worker.clone(),
            None,
            &config,
            &packet,
            cancel,
            &state,
        )
        .await;
        assert_eq!(mehh_ai::lock_recover(&state).calls, 1);
        assert_eq!(outcome, ReviewOutcome::Clear);
        let requests = worker.recorded_requests();
        assert_eq!(requests.len(), 1);
        assert!(requests[0].context.tools.is_none());
        assert_eq!(requests[0].options.max_retries, Some(0));
        assert_eq!(requests[0].context.messages.len(), 1);
    }

    #[test]
    fn workflow_route_matrix() {
        let mut signals = RouteSignals {
            remaining_calls: 1,
            has_distinct_worker: true,
            ..Default::default()
        };
        signals.changed_code_files = 2;
        assert_eq!(
            decide_route(Workflow::Adaptive, &signals),
            RouteDecision::Direct
        );
        signals.changed_code_files = 3;
        assert_eq!(
            decide_route(Workflow::Adaptive, &signals),
            RouteDecision::Review
        );
        signals.reviewed = true;
        assert_eq!(
            decide_route(Workflow::Adaptive, &signals),
            RouteDecision::Direct
        );
        signals.reviewed = false;
        signals.changed_code_files = 1;
        signals.failed_then_edited_and_retested = true;
        assert_eq!(
            decide_route(Workflow::Adaptive, &signals),
            RouteDecision::Review
        );
        assert_eq!(
            decide_route(Workflow::Economy, &signals),
            RouteDecision::Direct
        );
        signals.remaining_calls = 0;
        assert_eq!(
            decide_route(Workflow::Deep, &signals),
            RouteDecision::Direct
        );
    }

    #[test]
    fn workflow_pair_disallowed_clears_worker_and_metrics() {
        let dir = crate::TempTestDir::new("workflow_pair_disallowed");
        let mut session = AgentSession::new_with_trust(
            dir.path().into(),
            mehh_ai::faux_model(),
            std::sync::Arc::new(mehh_ai::FauxProvider::new()),
            crate::SessionManager::in_memory(dir.path()),
            crate::Settings {
                harness_profile: Some(HarnessProfile::Guided),
                ..Default::default()
            },
            true,
        );
        {
            let mut roles = mehh_ai::lock_recover(&session.lead_worker);
            let mut worker = mehh_ai::faux_model();
            worker.provider = "other-provider".into();
            worker.id = "worker-1".into();
            roles.worker_model = Some(worker);
            roles.worker_provider = Some(std::sync::Arc::new(mehh_ai::FauxProvider::new()));
            roles.worker_api_key = Some("sk-temp".into());
        }
        session.configure_workflow(WorkflowConfig {
            base: Workflow::Adaptive,
            ..Default::default()
        });
        {
            let roles = mehh_ai::lock_recover(&session.lead_worker);
            assert!(roles.worker_model.is_none());
            assert!(roles.worker_provider.is_none());
            assert!(roles.worker_api_key.is_none());
        }
        assert!(mehh_ai::lock_recover(&session.review_state).pair_disallowed);
        assert_eq!(session.workflow_metrics().1, Some("pair_disallowed"));
        assert!(ALL_SKIP_REASONS.contains(&"pair_disallowed"));
        assert_eq!(ALL_SKIP_REASONS.len(), 9);

        // mark_workflow_pair_disallowed persists even if skip_reason is cleared directly.
        mehh_ai::lock_recover(&session.review_state).skip_reason = None;
        assert_eq!(session.workflow_metrics().1, Some("pair_disallowed"));
        mehh_ai::lock_recover(&session.review_state).pair_disallowed = false;
        assert_eq!(session.workflow_metrics().1, Some("no_worker"));
        session.mark_workflow_pair_disallowed();
        assert!(mehh_ai::lock_recover(&session.review_state).pair_disallowed);
        assert_eq!(session.workflow_metrics().1, Some("pair_disallowed"));

        // Reconfiguring with no worker clears stale pair_disallowed state so metrics report no_worker.
        session.configure_workflow(WorkflowConfig {
            base: Workflow::Adaptive,
            ..Default::default()
        });
        assert!(!mehh_ai::lock_recover(&session.review_state).pair_disallowed);
        assert_eq!(session.workflow_metrics().1, Some("no_worker"));
    }
}
