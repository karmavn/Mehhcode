use mehh_agent::AgentTool;
use mehh_ai::{Context, Message, StopReason, UserContent};
use crate::subagent_lifecycle::SubagentFailureClass;

use super::*;
use mehh_ai::{faux_assistant_message, faux_model, FauxProvider};

#[test]
fn finalize_wait_is_bounded_by_remaining_wall_clock_budget() {
    assert_eq!(
        finalize_wait_budget(Duration::from_secs(10)),
        Duration::from_secs(10)
    );
    assert_eq!(
        finalize_wait_budget(Duration::from_secs(120)),
        Duration::from_secs(SUBAGENT_FINALIZE_TIMEOUT_SECS)
    );
    assert_eq!(finalize_wait_budget(Duration::ZERO), Duration::ZERO);
}

#[tokio::test]
async fn resolved_api_key_reuses_cached_credential() {
    let cwd = std::env::temp_dir();
    let sub = SubagentTool::new(
        cwd,
        faux_model(),
        Arc::new(FauxProvider::new()),
        None,
        Vec::new(),
        0,
    );
    sub.api_key_cache
        .lock()
        .unwrap()
        .insert("anthropic".to_string(), CachedApiKey::from_static(Some("cached-key".to_string())));
    assert_eq!(
        sub.resolved_api_key("anthropic")
            .await
            .unwrap()
            .as_deref(),
        Some("cached-key"),
        "a batch sibling must reuse the resolved credential instead of reading it again"
    );
}

#[tokio::test]
async fn lead_failure_during_rescue_does_not_trigger_another_rescue() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let calls = Arc::new(AtomicUsize::new(0));
    let faux = Arc::new(FauxProvider::new());
    for _ in 0..8 {
        let counter = calls.clone();
        faux.add_handler(
            move |model: &mehh_ai::Model,
                  _context: &mehh_ai::Context,
                  _options: &mehh_ai::StreamOptions| {
                counter.fetch_add(1, Ordering::SeqCst);
                let mut msg = faux_assistant_message(format!("failed on {}", model.id));
                msg.stop_reason = StopReason::Error;
                msg.error_message = Some(format!("simulated {} failure", model.id));
                msg
            },
        );
    }

    let mut mgr = LeadWorkerManager::new_for_test("lead-model", "worker-model", 0);
    // Lead/Worker routing replaces the tool's provider, so both roles must
    // point at the faux provider that records the calls.
    mgr.lead_provider = faux.clone();
    mgr.worker_provider = Some(faux.clone());
    let cwd = std::env::temp_dir();
    let sub = SubagentTool::new(
        cwd.clone(),
        faux_model(),
        faux,
        None,
        mehh_tools::create_coding_tools(cwd),
        0,
    )
    .with_lead_worker(Arc::new(Mutex::new(mgr)));

    let mut params = Map::new();
    params.insert("prompt".into(), Value::String("do work".into()));
    params.insert("mode".into(), Value::String("coding".into()));
    params.insert("max_turns".into(), Value::from(6));
    let result = sub
        .execute("tc_rescue", params, CancellationToken::new(), None)
        .await
        .expect("the tool reports failures through AgentToolResult.is_error");
    assert_eq!(result.is_error, Some(true), "the run must fail");
    assert_eq!(
        calls.load(Ordering::SeqCst),
        2,
        "one Worker failure plus one Lead rescue only; got {:?}",
        result.content
    );
}

#[tokio::test]
async fn rescue_resolves_the_lead_key_when_providers_differ() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let calls = Arc::new(AtomicUsize::new(0));
    let lead_keys: Arc<Mutex<Vec<Option<String>>>> = Arc::new(Mutex::new(Vec::new()));
    let faux = Arc::new(FauxProvider::new());
    for _ in 0..4 {
        let calls = calls.clone();
        let lead_keys = lead_keys.clone();
        faux.add_handler(
            move |model: &mehh_ai::Model,
                  _context: &mehh_ai::Context,
                  options: &mehh_ai::StreamOptions| {
                let n = calls.fetch_add(1, Ordering::SeqCst);
                if model.id == "lead-model" {
                    lead_keys.lock().unwrap_or_else(PoisonError::into_inner).push(options.api_key.clone());
                    faux_assistant_message("lead recovered")
                } else {
                    let mut msg = faux_assistant_message(format!("worker failed {n}"));
                    msg.stop_reason = StopReason::Error;
                    msg.error_message = Some("simulated worker failure".into());
                    msg
                }
            },
        );
    }

    let mut mgr = LeadWorkerManager::new_for_test("lead-model", "worker-model", 0);
    mgr.lead_model.provider = "lead-provider".into();
    mgr.lead_model.api = "test-api".into();
    mgr.worker_model.as_mut().unwrap().provider = "worker-provider".into();
    mgr.worker_model.as_mut().unwrap().api = "test-api".into();
    mgr.lead_provider = faux.clone();
    mgr.worker_provider = Some(faux.clone());
    // The Lead credential lives only in the shared cache, not on the manager.
    assert_eq!(mgr.lead_api_key, None);

    let cwd = std::env::temp_dir();
    let sub = SubagentTool::new(
        cwd.clone(),
        faux_model(),
        faux,
        None,
        mehh_tools::create_coding_tools(cwd),
        0,
    )
    .with_lead_worker(Arc::new(Mutex::new(mgr)));
    sub.api_key_cache.lock().unwrap_or_else(PoisonError::into_inner).insert(
        "lead-provider".to_string(),
        CachedApiKey::from_static(Some("lead-cached-key".to_string())),
    );

    let mut params = Map::new();
    params.insert("prompt".into(), Value::String("do work".into()));
    params.insert("mode".into(), Value::String("coding".into()));
    let result = sub
        .execute("tc_key", params, CancellationToken::new(), None)
        .await
        .expect("the Lead rescue must complete");

    assert_ne!(result.is_error, Some(true), "the Lead rescue must succeed");
    assert_eq!(
        lead_keys.lock().unwrap_or_else(PoisonError::into_inner).as_slice(),
        &[Some("lead-cached-key".to_string())],
        "switching to the Lead provider must resolve its cached credential"
    );
}

#[derive(Default)]
struct PendingProvider {
    senders: std::sync::Mutex<Vec<mehh_ai::AssistantEventSender>>,
}

#[async_trait::async_trait]
impl LlmProvider for PendingProvider {
    fn stream(
        &self,
        _model: &mehh_ai::Model,
        _context: &mehh_ai::Context,
        _options: &mehh_ai::StreamOptions,
        _cancel: CancellationToken,
    ) -> mehh_ai::AssistantEventStream {
        let (sender, stream) = mehh_ai::create_event_stream();
        self.senders.lock().unwrap().push(sender);
        stream
    }
}

#[tokio::test]
async fn cancelled_run_does_not_wait_for_a_concurrency_permit() {
    let control = Arc::new(SubagentControl::new(0));
    let cancel = CancellationToken::new();
    cancel.cancel();
    let cwd = std::env::temp_dir();
    let sub = SubagentTool::new(
        cwd.clone(),
        faux_model(),
        Arc::new(FauxProvider::new()),
        None,
        mehh_tools::create_coding_tools(cwd),
        0,
    )
    .with_control(control);
    let mut params = Map::new();
    params.insert("prompt".into(), Value::String("never start".into()));

    let result = tokio::time::timeout(
        std::time::Duration::from_secs(1),
        sub.execute("tc_cancel", params, cancel, None),
    )
    .await
    .expect("a cancelled run must not block waiting for a permit");
    assert!(result.is_err(), "the cancelled run must fail fast: {result:?}");
}

#[tokio::test]
async fn dropping_a_run_unregisters_its_child() {
    let control = Arc::new(SubagentControl::new(2));
    let cwd = std::env::temp_dir();
    let sub = SubagentTool::new(
        cwd.clone(),
        faux_model(),
        Arc::new(PendingProvider::default()),
        None,
        mehh_tools::create_coding_tools(cwd),
        0,
    )
    .with_control(control.clone());
    let mut params = Map::new();
    params.insert("prompt".into(), Value::String("never finish".into()));

    let task = tokio::spawn(async move {
        sub.execute("tc_drop", params, CancellationToken::new(), None)
            .await
    });
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while control.list().is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the child must be registered while its run is in flight");
    assert_eq!(control.list().len(), 1);

    task.abort();
    let _ = task.await;
    assert!(
        control.list().is_empty(),
        "a dropped execute() future must not leak a child handle"
    );
}

#[tokio::test]
async fn api_key_cache_stays_usable_after_a_poisoned_lock() {
    let cwd = std::env::temp_dir();
    let sub = SubagentTool::new(
        cwd,
        faux_model(),
        Arc::new(FauxProvider::new()),
        None,
        Vec::new(),
        0,
    );
    sub.api_key_cache
        .lock()
        .unwrap()
        .insert("anthropic".into(), CachedApiKey::from_static(Some("cached-key".into())));
    let victim = sub.api_key_cache.clone();
    let _ = std::thread::spawn(move || {
        let _guard = victim.lock().unwrap_or_else(PoisonError::into_inner);
        panic!("poison the credential cache");
    })
    .join();
    assert_eq!(
        sub.resolved_api_key("anthropic")
            .await
            .unwrap()
            .as_deref(),
        Some("cached-key")
    );
    assert_eq!(
        sub.resolved_api_key(" Anthropic ")
            .await
            .unwrap()
            .as_deref(),
        Some("cached-key")
    );
}

#[test]
fn finalize_terminal_event_keeps_the_batch_task_prefix() {
    let dir = std::env::temp_dir().join(format!("mehh_fin_prefix_{}", uuid::Uuid::now_v7()));
    let mut manifest = new_manifest("sub-prefix".into(), "coding".into(), "m".into(), 1000);
    let events = Mutex::new(manifest.events.clone());
    let seen: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let sink = seen.clone();
    let on_update: AgentToolUpdateCallback = Arc::new(move |result| {
        if let Some(mehh_ai::ToolResultContentBlock::Text(t)) = result.content.first() {
            sink.lock().unwrap_or_else(PoisonError::into_inner).push(t.text.clone());
        }
    });
    SubagentTool::finalize_subagent_manifest(
        &dir,
        &mut manifest,
        &events,
        &Ok("done".into()),
        &CancellationToken::new(),
        Some(&on_update),
        "#2:",
    )
    .unwrap();
    assert!(
        seen.lock()
            .unwrap_or_else(PoisonError::into_inner)
            .first()
            .is_some_and(|text| text.starts_with("[subagent:#2:")),
        "the terminal event must keep the batch task prefix: {seen:?}"
    );
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn finalize_classifies_typed_timeout_but_not_a_tool_timeout_message() {
    let dir = std::env::temp_dir().join(format!("mehh_fin_typed_{}", uuid::Uuid::now_v7()));
    let mut manifest = new_manifest("sub-typed".into(), "research".into(), "m".into(), 1000);
    let events = Mutex::new(manifest.events.clone());
    let cancel = CancellationToken::new();
    let outcome = Err(ChildRunError::ToolFailure("bash timed out after 5s".into()));
    SubagentTool::finalize_subagent_manifest(
        &dir,
        &mut manifest,
        &events,
        &outcome,
        &cancel,
        None,
        "",
    )
    .unwrap();
    assert_eq!(manifest.failure_class, Some(SubagentFailureClass::ToolRuntime));
    assert!(
        manifest.error.as_deref().unwrap_or("").contains("bash timed out"),
        "the original tool error must survive: {:?}",
        manifest.error
    );

    let mut manifest2 = new_manifest("sub-typed-2".into(), "research".into(), "m".into(), 1000);
    let events2 = Mutex::new(manifest2.events.clone());
    SubagentTool::finalize_subagent_manifest(
        &dir,
        &mut manifest2,
        &events2,
        &Err(ChildRunError::TimedOut(std::time::Duration::from_secs(1))),
        &cancel,
        None,
        "",
    )
    .unwrap();
    assert_eq!(manifest2.failure_class, Some(SubagentFailureClass::Timeout));
    assert_eq!(
        manifest2.events.last().unwrap().kind,
        SubagentEventKind::TimedOut
    );
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn finalize_subagent_manifest_keeps_original_error_when_manifest_write_fails() {
    let bad_cwd = std::env::temp_dir().join(format!("mehh_fin_bad_{}", uuid::Uuid::now_v7()));
    std::fs::write(&bad_cwd, "not a directory").unwrap();
    let mut manifest = new_manifest("sub-fin-err".into(), "research".into(), "m".into(), 1000);
    let events = Mutex::new(manifest.events.clone());
    let cancel = CancellationToken::new();
    let err = SubagentTool::finalize_subagent_manifest(
        &bad_cwd,
        &mut manifest,
        &events,
        &Err(ChildRunError::ModelError("child exploded".into())),
        &cancel,
        None,
        "",
    )
    .unwrap_err();
    let _ = std::fs::remove_file(&bad_cwd);
    assert!(
        err.contains("child exploded"),
        "the original outcome error must survive a write failure, got: {err}"
    );
    assert!(
        err.contains("manifest write failed"),
        "the write failure must also be reported, got: {err}"
    );
}

#[test]
fn finalize_subagent_manifest_reports_manifest_write_failure_after_success() {
    let bad_cwd = std::env::temp_dir().join(format!("mehh_fin_ok_{}", uuid::Uuid::now_v7()));
    std::fs::write(&bad_cwd, "not a directory").unwrap();
    let mut manifest = new_manifest("sub-fin-ok".into(), "research".into(), "m".into(), 1000);
    let events = Mutex::new(manifest.events.clone());
    let cancel = CancellationToken::new();
    let err = SubagentTool::finalize_subagent_manifest(
        &bad_cwd,
        &mut manifest,
        &events,
        &Ok("done".to_string()),
        &cancel,
        None,
        "",
    )
    .unwrap_err();
    let _ = std::fs::remove_file(&bad_cwd);
    assert!(
        err.contains("manifest write failed"),
        "a write failure after success must be an error, got: {err}"
    );
    assert!(
        err.contains("completed"),
        "the error must state the run itself completed, got: {err}"
    );
}

#[tokio::test]
async fn test_subagent_runs_isolated_prompt_and_respects_max_depth() {
    let faux = Arc::new(FauxProvider::new());
    faux.add_response(faux_assistant_message("Found 3 matching files."));

    let cwd = std::env::temp_dir();
    let tools = mehh_tools::create_coding_tools(cwd.clone());
    let sub = SubagentTool::new(
        cwd.clone(),
        faux_model(),
        faux.clone(),
        None,
        tools.clone(),
        0,
    );
    assert!(sub
        .filter_tools_for_mode("research")
        .iter()
        .all(|t| matches!(
            t.name(),
            "read" | "grep" | "find" | "ls" | "analyze" | "web_search" | "web_fetch" | "web_research"
        )));

    let mut params = Map::new();
    params.insert(
        "prompt".to_string(),
        Value::String("Inspect crates".to_string()),
    );
    let res = sub
        .execute("tc_sub_1", params.clone(), CancellationToken::new(), None)
        .await
        .unwrap();
    let text = match &res.content[0] {
        mehh_ai::ToolResultContentBlock::Text(t) => t.text.as_str(),
        _ => panic!("Expected text output"),
    };
    assert!(text.starts_with("Found 3 matching files."));
    assert!(text.contains("[subagent-meta] status=completed"));

    // Depth at MAX_SUBAGENT_DEPTH fails closed
    let deep = SubagentTool::new(cwd, faux_model(), faux, None, tools, MAX_SUBAGENT_DEPTH);
    let err = deep
        .execute("tc_sub_2", params, CancellationToken::new(), None)
        .await
        .unwrap_err();
    assert!(err.contains("Maximum subagent nesting depth"));
}

#[tokio::test]
async fn batch_details_lists_every_child_with_its_own_terminal_status() {
    // Route by task text so each child's outcome is deterministic even
    // though batch children are spawned concurrently.
    fn route(
        _model: &mehh_ai::Model,
        context: &mehh_ai::Context,
        _options: &mehh_ai::StreamOptions,
    ) -> mehh_ai::AssistantMessage {
        let is_fail = context
            .messages
            .iter()
            .rev()
            .find_map(|m| match m {
                Message::User(u) => match &u.content {
                    UserContent::Text(t) => Some(t.contains("FAIL")),
                    _ => None,
                },
                _ => None,
            })
            .unwrap_or(false);
        if is_fail {
            let mut msg = faux_assistant_message("child failed");
            msg.stop_reason = StopReason::Error;
            msg.error_message = Some("simulated failure".to_string());
            msg
        } else {
            faux_assistant_message("child ok")
        }
    }

    let faux = Arc::new(FauxProvider::new());
    faux.add_handler(route);
    faux.add_handler(route);
    faux.add_handler(route);

    let cwd = std::env::temp_dir();
    let tools = mehh_tools::create_coding_tools(cwd.clone());
    let sub = SubagentTool::new(cwd, faux_model(), faux, None, tools, 0);

    let mut params = Map::new();
    params.insert(
        "tasks".to_string(),
        Value::Array(vec![
            Value::String("OK one".into()),
            Value::String("FAIL two".into()),
            Value::String("OK three".into()),
        ]),
    );
    let res = sub
        .execute("tc_batch", params, CancellationToken::new(), None)
        .await
        .unwrap();

    let details = res.details.expect("batch result must carry details");
    let sub_details = details.get("subagent").expect("subagent details");
    assert_eq!(
        sub_details.get("status").and_then(|v| v.as_str()),
        Some("failed"),
        "aggregate status reflects any failure"
    );
    // Legacy keys still point at the last child.
    assert_eq!(
        sub_details.get("child_id").and_then(|v| v.as_str()),
        sub_details
            .get("children")
            .and_then(|v| v.as_array())
            .and_then(|a| a.last())
            .and_then(|c| c.get("child_id"))
            .and_then(|v| v.as_str()),
        "legacy child_id stays the last child"
    );

    let children = sub_details
        .get("children")
        .and_then(|v| v.as_array())
        .expect("children array");
    assert_eq!(children.len(), 3, "one entry per task");

    let mut statuses = std::collections::HashMap::new();
    for child in children {
        let id = child
            .get("child_id")
            .and_then(|v| v.as_str())
            .expect("child_id")
            .to_string();
        let status = child
            .get("status")
            .and_then(|v| v.as_str())
            .expect("status")
            .to_string();
        assert!(
            child.get("manifest").and_then(|v| v.as_str()).is_some(),
            "each child carries its own manifest path"
        );
        assert!(
            statuses.insert(id, status).is_none(),
            "child ids are unique"
        );
    }
    let failed = statuses
        .iter()
        .filter(|(_, s)| s.as_str() == "failed")
        .count();
    let completed = statuses
        .iter()
        .filter(|(_, s)| s.as_str() == "completed")
        .count();
    assert_eq!(failed, 1, "the FAIL task is failed: {statuses:?}");
    assert_eq!(completed, 2, "both OK tasks are completed: {statuses:?}");
}

#[tokio::test]
async fn batch_rejects_oversized_task_arrays_before_spawning() {
    let cwd = std::env::temp_dir();
    let sub = SubagentTool::new(
        cwd.clone(),
        faux_model(),
        Arc::new(FauxProvider::new()),
        None,
        mehh_tools::create_coding_tools(cwd),
        0,
    );

    let tasks: Vec<Value> = (0..100)
        .map(|i| Value::String(format!("task {i}")))
        .collect();
    let mut params = Map::new();
    params.insert("tasks".to_string(), Value::Array(tasks));

    let err = sub
        .execute("tc_batch_cap", params, CancellationToken::new(), None)
        .await
        .expect_err("an oversized batch must be rejected before any work is spawned");
    assert!(
        err.contains(&MAX_BATCH_TASKS.to_string()),
        "the error should state the batch limit: {err}"
    );
}

#[test]
fn append_web_tool_guidance_tracks_attached_web_tools() {
    let cwd = std::env::temp_dir();
    let full_tools = mehh_tools::create_coding_tools(cwd.clone());
    let both_only: Vec<Arc<dyn AgentTool>> = full_tools
        .iter()
        .filter(|t| matches!(t.name(), "web_search" | "web_fetch"))
        .cloned()
        .collect();
    let mut both = String::from("Base.");
    append_web_tool_guidance(&mut both, &both_only);
    assert!(both.contains("web_search"));
    assert!(both.contains("web_fetch"));
    assert!(!both.contains("web_research"));

    let mut all_three = String::from("Base.");
    append_web_tool_guidance(&mut all_three, &full_tools);
    assert!(all_three.contains("web_search"));
    assert!(all_three.contains("web_fetch"));
    assert!(all_three.contains("web_research"));

    let research_only: Vec<Arc<dyn AgentTool>> = full_tools
        .iter()
        .filter(|t| t.name() == "web_research")
        .cloned()
        .collect();
    let mut r_only = String::from("Base.");
    append_web_tool_guidance(&mut r_only, &research_only);
    assert!(r_only.contains("web_research"));
    assert!(!r_only.contains("web_search"));
    assert!(!r_only.contains("web_fetch"));

    let sr_only: Vec<Arc<dyn AgentTool>> = full_tools
        .iter()
        .filter(|t| matches!(t.name(), "web_search" | "web_research"))
        .cloned()
        .collect();
    let mut sr = String::from("Base.");
    append_web_tool_guidance(&mut sr, &sr_only);
    assert!(sr.contains("web_search"));
    assert!(sr.contains("web_research"));
    assert!(!sr.contains("web_fetch"));

    let fr_only: Vec<Arc<dyn AgentTool>> = full_tools
        .iter()
        .filter(|t| matches!(t.name(), "web_fetch" | "web_research"))
        .cloned()
        .collect();
    let mut fr = String::from("Base.");
    append_web_tool_guidance(&mut fr, &fr_only);
    assert!(fr.contains("web_fetch"));
    assert!(fr.contains("web_research"));
    assert!(!fr.contains("web_search"));

    let search_only: Vec<Arc<dyn AgentTool>> = full_tools
        .iter()
        .filter(|t| t.name() == "web_search")
        .cloned()
        .collect();
    let mut s_only = String::from("Base.");
    append_web_tool_guidance(&mut s_only, &search_only);
    assert!(s_only.contains("web_search"));
    assert!(!s_only.contains("web_fetch"));

    let fetch_only: Vec<Arc<dyn AgentTool>> = full_tools
        .iter()
        .filter(|t| t.name() == "web_fetch")
        .cloned()
        .collect();
    let mut f_only = String::from("Base.");
    append_web_tool_guidance(&mut f_only, &fetch_only);
    assert!(f_only.contains("web_fetch"));
    assert!(!f_only.contains("web_search"));

    let offline: Vec<Arc<dyn AgentTool>> = full_tools
        .iter()
        .filter(|t| t.name() == "read")
        .cloned()
        .collect();
    let mut none = String::from("Base.");
    append_web_tool_guidance(&mut none, &offline);
    assert_eq!(none, "Base.");
}

#[test]
fn filter_tools_for_mode_excludes_tool_search() {
    let cwd = std::env::temp_dir();
    let mut tools = mehh_tools::create_coding_tools(cwd.clone());
    let catalog = Arc::new(crate::tool_search::DeferredToolCatalog::new(Vec::new()));
    tools.push(Arc::new(crate::tool_search::ToolSearchTool::new(catalog)));

    let sub = SubagentTool::new(cwd, faux_model(), Arc::new(FauxProvider::new()), None, tools, 0);
    for mode in ["coding", "research", "review"] {
        let filtered = sub.filter_tools_for_mode(mode);
        assert!(
            filtered.iter().all(|t| t.name() != "tool_search"),
            "mode {mode} must exclude tool_search"
        );
    }
}

#[tokio::test]
async fn lead_rescue_strips_trailing_empty_error_assistant_message() {
    let faux = Arc::new(FauxProvider::new());
    faux.add_handler(|model, _ctx, _opts| {
        if model.id == "worker-model" {
            let mut err_msg = faux_assistant_message("");
            err_msg.stop_reason = StopReason::Error;
            err_msg.error_message = Some("worker exploded".to_string());
            err_msg
        } else {
            faux_assistant_message("lead rescued")
        }
    });
    faux.add_handler(|_model, _ctx, _opts| faux_assistant_message("lead rescued"));

    let mut mgr = LeadWorkerManager::new_for_test("lead-model", "worker-model", 0);
    mgr.lead_provider = faux.clone();
    mgr.worker_provider = Some(faux.clone());

    let cwd = std::env::temp_dir().join(format!("mehh_sub_strip_{}", uuid::Uuid::now_v7()));
    let sub = SubagentTool::new(
        cwd.clone(),
        faux_model(),
        faux.clone(),
        None,
        Vec::new(),
        0,
    )
    .with_lead_worker(Arc::new(Mutex::new(mgr)));

    let mut params = Map::new();
    params.insert("prompt".into(), Value::String("fix bug".into()));
    params.insert("mode".into(), Value::String("coding".into()));
    let res = sub
        .execute("tc_strip", params, CancellationToken::new(), None)
        .await
        .unwrap();
    assert_ne!(res.is_error, Some(true));

    let reqs = faux.recorded_requests();
    assert_eq!(reqs.len(), 2);
    let lead_msgs = &reqs[1].context.messages;
    assert!(
        lead_msgs.iter().all(|m| !matches!(
            m,
            Message::Assistant(a) if a.stop_reason == StopReason::Error && a.text_content().trim().is_empty()
        )),
        "trailing empty error assistant message must be stripped before lead rescue: {lead_msgs:?}"
    );
    let _ = std::fs::remove_dir_all(cwd);
}

#[tokio::test]
async fn force_finalize_preserves_aborted_and_timed_out_statuses() {
    let dir = std::env::temp_dir().join(format!("mehh_sub_fin_abort_{}", uuid::Uuid::now_v7()));
    let cancel = CancellationToken::new();
    let cancel_on_finalize = cancel.clone();
    let faux = Arc::new(FauxProvider::new());
    faux.add_response(mehh_ai::faux_tool_call_message(vec![mehh_ai::faux_tool_call(
        "c1",
        "ls",
        json!({ "path": dir.to_string_lossy() }),
    )]));
    faux.add_handler(move |_m, _ctx, _opts| {
        cancel_on_finalize.cancel();
        let mut msg = faux_assistant_message("");
        msg.stop_reason = StopReason::Aborted;
        msg
    });

    std::fs::create_dir_all(&dir).unwrap();
    let tools = mehh_tools::create_coding_tools(dir.clone());
    let sub = SubagentTool::new(dir.clone(), faux_model(), faux, None, tools, 0);
    let mut params = Map::new();
    params.insert("prompt".into(), Value::String("inspect".into()));
    params.insert("max_turns".into(), json!(1));
    let res = sub
        .execute("tc_fin_abort", params, cancel, None)
        .await
        .unwrap();
    assert_eq!(
        res.is_error,
        Some(true),
        "aborted force-finalize must not overwrite status with completed"
    );
    assert_eq!(
        res.details.as_ref().and_then(|d| d["subagent"]["status"].as_str()),
        Some("failed")
    );
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn batch_pre_permit_cancel_writes_manifest() {
    let dir = std::env::temp_dir().join(format!("mehh_sub_preperm_{}", uuid::Uuid::now_v7()));
    let control = Arc::new(SubagentControl::new(0));
    let cancel = CancellationToken::new();
    cancel.cancel();

    let sub = SubagentTool::new(
        dir.clone(),
        faux_model(),
        Arc::new(FauxProvider::new()),
        None,
        Vec::new(),
        0,
    )
    .with_control(control);

    let mut params = Map::new();
    params.insert("tasks".into(), json!(["task one"]));
    let res = sub
        .execute("tc_preperm", params, cancel, None)
        .await
        .unwrap();
    assert_eq!(res.is_error, Some(true));
    let manifest_path = res.details.as_ref().unwrap()["subagent"]["children"][0]["manifest"]
        .as_str()
        .expect("manifest path in batch details");
    assert!(
        std::path::Path::new(manifest_path).exists(),
        "pre-permit aborted batch child must persist its manifest: {manifest_path}"
    );
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn run_child_prompt_preserves_typed_child_error_when_manifest_writes_ok() {
    let dir = std::env::temp_dir().join(format!("mehh_sub_typed_err_{}", uuid::Uuid::now_v7()));
    std::fs::create_dir_all(&dir).unwrap();
    let sub = SubagentTool::new(
        dir.clone(),
        faux_model(),
        Arc::new(PendingProvider::default()),
        None,
        Vec::new(),
        0,
    );
    let mut manifest = new_manifest("sub-typed-abort".into(), "research".into(), "m".into(), 1000);
    let events = Arc::new(Mutex::new(manifest.events.clone()));
    let cancel = CancellationToken::new();
    cancel.cancel();

    let err = match sub
        .run_child_prompt(
            ChildRunParams {
                prompt: "cancelled task",
                mode: "research",
                custom_sys: None,
                max_turns: 2,
                task_id: None,
                model_tier: Some("auto"),
                timeout: std::time::Duration::from_secs(5),
                steering_queue: None,
                parent_handoff: None,
                cache_session_id: None,
                active_model_id: None,
            },
            cancel,
            None,
            &mut manifest,
            events,
        )
        .await
    {
        Ok(_) => panic!("cancelled run must return an error"),
        Err(err) => err,
    };

    assert!(
        matches!(err.error, ChildRunError::Aborted),
        "expected ChildRunError::Aborted, got {err:?}"
    );
    assert_eq!(manifest.failure_class, Some(SubagentFailureClass::Aborted));
    assert!(agent_store_dir(&dir).join("sub-typed-abort.json").exists());
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn i10_force_finalize_error_returns_model_error_and_uses_active_lead_worker_model() {
    let dir = std::env::temp_dir().join(format!("mehh_sub_fin_err_{}", uuid::Uuid::now_v7()));
    std::fs::create_dir_all(&dir).unwrap();

    let faux = Arc::new(FauxProvider::new());
    // Turn 1: worker produces a tool call, hitting max_turns=1 and escalating / keeping active model.
    faux.add_handler(|model, _ctx, _opts| {
        let mut msg = mehh_ai::faux_tool_call_message(vec![mehh_ai::faux_tool_call(
            "c1",
            "ls",
            json!({ "path": "." }),
        )]);
        msg.model = model.id.clone();
        msg
    });
    // Force-finalize call: fails with StopReason::Error
    faux.add_handler(|model, _ctx, _opts| {
        let mut err = faux_assistant_message("");
        err.model = model.id.clone();
        err.stop_reason = StopReason::Error;
        err.error_message = Some(format!("finalize failed on {}", model.id));
        err
    });

    let mut mgr = LeadWorkerManager::new_for_test("lead-model", "worker-model", 0);
    mgr.lead_provider = faux.clone();
    mgr.worker_provider = Some(faux.clone());

    let tools = mehh_tools::create_coding_tools(dir.clone());
    let sub = SubagentTool::new(dir.clone(), faux_model(), faux.clone(), None, tools, 0)
        .with_lead_worker(Arc::new(Mutex::new(mgr)));
    let mut params = Map::new();
    params.insert("prompt".into(), Value::String("inspect".into()));
    params.insert("mode".into(), Value::String("coding".into()));
    params.insert("max_turns".into(), json!(1));
    let res = sub
        .execute("tc_fin_err", params, CancellationToken::new(), None)
        .await
        .unwrap();
    assert_eq!(
        res.is_error,
        Some(true),
        "force-finalize StopReason::Error must fail the subagent run: {:?}",
        res.content
    );
    let manifest_path = res.details.as_ref().unwrap()["subagent"]["manifest"]
        .as_str()
        .unwrap();
    let manifest_raw = std::fs::read_to_string(manifest_path).unwrap();
    let manifest: SubagentManifest = serde_json::from_str(&manifest_raw).unwrap();
    assert_eq!(
        manifest.model_id, "worker-model",
        "manifest.model_id must reflect active lead_worker model"
    );
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn i10_force_finalize_stream_err_returns_model_error() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    struct StreamErrOnFinalizeProvider(AtomicUsize);
    #[async_trait::async_trait]
    impl LlmProvider for StreamErrOnFinalizeProvider {
        fn stream(
            &self,
            _model: &Model,
            _context: &Context,
            _options: &mehh_ai::StreamOptions,
            _cancel: CancellationToken,
        ) -> mehh_ai::AssistantEventStream {
            let n = self.0.fetch_add(1, Ordering::SeqCst);
            let (sender, stream) = mehh_ai::create_event_stream();
            if n == 0 {
                let msg = mehh_ai::faux_tool_call_message(vec![mehh_ai::faux_tool_call(
                    "c1",
                    "ls",
                    json!({ "path": "." }),
                )]);
                sender.push(mehh_ai::AssistantMessageEvent::Done {
                    reason: StopReason::ToolUse,
                    message: msg,
                });
            } else {
                let mut err_msg = faux_assistant_message("");
                err_msg.stop_reason = StopReason::Error;
                err_msg.error_message = Some("finalize stream failed".to_string());
                sender.push(mehh_ai::AssistantMessageEvent::Error {
                    reason: StopReason::Error,
                    error: err_msg,
                });
            }
            stream
        }
    }

    let dir = std::env::temp_dir().join(format!("mehh_sub_fin_stream_err_{}", uuid::Uuid::now_v7()));
    std::fs::create_dir_all(&dir).unwrap();
    let tools = mehh_tools::create_coding_tools(dir.clone());
    let sub = SubagentTool::new(
        dir.clone(),
        faux_model(),
        Arc::new(StreamErrOnFinalizeProvider(AtomicUsize::new(0))),
        None,
        tools,
        0,
    );
    let mut params = Map::new();
    params.insert("prompt".into(), Value::String("inspect".into()));
    params.insert("max_turns".into(), json!(1));
    let res = sub
        .execute("tc_fin_serr", params, CancellationToken::new(), None)
        .await
        .unwrap();
    assert_eq!(res.is_error, Some(true));
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn subagent_child_receives_child_session_id_and_cache_retention() {
    let dir = crate::TempTestDir::new("subagent_cache_opts");
    let faux = Arc::new(FauxProvider::with_responses(vec![faux_assistant_message(
        "child done",
    )]));
    let tools = mehh_tools::create_coding_tools(dir.path().to_path_buf());
    let sub = SubagentTool::new(
        dir.path().to_path_buf(),
        faux_model(),
        faux.clone(),
        None,
        tools,
        0,
    )
    .with_cache_retention(Some(mehh_ai::CacheRetention::Long));

    let mut params = Map::new();
    params.insert("prompt".into(), Value::String("check crate".into()));
    params.insert("mode".into(), Value::String("research".into()));
    let res = sub
        .execute("tc_sub_cache", params, CancellationToken::new(), None)
        .await
        .expect("subagent execute");
    assert_ne!(res.is_error, Some(true));

    let expected_child_id = res
        .details
        .as_ref()
        .and_then(|d| d.get("subagent"))
        .and_then(|s| s.get("child_id"))
        .and_then(|v| v.as_str())
        .expect("child_id detail");

    let reqs = faux.recorded_requests();
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0].options.session_id.as_deref(), Some(expected_child_id));
    assert_eq!(
        reqs[0].options.cache_retention,
        Some(mehh_ai::CacheRetention::Long)
    );
}

#[tokio::test]
async fn collect_files_touched_includes_apply_patch_and_excludes_failed_calls() {
    let dir = crate::TempTestDir::new("subagent_files_touched_patch");
    std::fs::write(dir.path().join("mod_me.rs"), "old\n").unwrap();
    std::fs::write(dir.path().join("old_name.rs"), "move me\n").unwrap();
    std::fs::write(dir.path().join("del_me.rs"), "bye\n").unwrap();

    let store = Arc::new(mehh_tools::EditUndoStore::new());
    let patch_tool =
        mehh_tools::ApplyPatchTool::new(dir.path().to_path_buf()).with_undo_store(store.clone());
    let undo_tool = mehh_tools::UndoEditTool::new(dir.path().to_path_buf(), store.clone());

    let patch_res = patch_tool
        .execute(
            "ap1",
            json!({
                "patch": "*** Begin Patch\n*** Add File: new.rs\n+hi\n*** Update File: mod_me.rs\n@@\n-old\n+new\n*** Update File: old_name.rs\n*** Move to: moved_name.rs\n@@\n-move me\n+moved\n*** Delete File: del_me.rs\n*** End Patch\n"
            })
            .as_object()
            .unwrap()
            .clone(),
            CancellationToken::new(),
            None,
        )
        .await
        .unwrap();

    let undo_res = undo_tool
        .execute("u1", Map::new(), CancellationToken::new(), None)
        .await
        .unwrap();

    let messages = vec![
        Message::Assistant(mehh_ai::faux_tool_call_message(vec![
            mehh_ai::faux_tool_call("w_ok", "write", json!({ "path": "written.rs", "content": "x" })),
            mehh_ai::faux_tool_call("w_dup", "write", json!({ "path": "./written.rs", "content": "y" })),
            mehh_ai::faux_tool_call("w_sep1", "write", json!({ "path": r"sub\a.rs", "content": "1" })),
            mehh_ai::faux_tool_call("w_sep2", "write", json!({ "path": "sub/a.rs", "content": "2" })),
            mehh_ai::faux_tool_call("w_err", "write", json!({ "path": "denied.rs", "content": "x" })),
            mehh_ai::faux_tool_call("ap_ok", "apply_patch", json!({ "patch": "..." })),
            mehh_ai::faux_tool_call("ap_err", "apply_patch", json!({ "patch": "..." })),
            mehh_ai::faux_tool_call("u_ok", "undo_edit", json!({})),
        ])),
        Message::ToolResult(mehh_ai::ToolResultMessage {
            tool_call_id: "w_ok".into(),
            tool_name: "write".into(),
            content: Vec::new(),
            details: None,
            is_error: false,
            duration_ms: None,
            usage: None,
            timestamp: 1,
        }),
        Message::ToolResult(mehh_ai::ToolResultMessage {
            tool_call_id: "w_dup".into(),
            tool_name: "write".into(),
            content: Vec::new(),
            details: None,
            is_error: false,
            duration_ms: None,
            usage: None,
            timestamp: 1,
        }),
        Message::ToolResult(mehh_ai::ToolResultMessage {
            tool_call_id: "w_sep1".into(),
            tool_name: "write".into(),
            content: Vec::new(),
            details: None,
            is_error: false,
            duration_ms: None,
            usage: None,
            timestamp: 1,
        }),
        Message::ToolResult(mehh_ai::ToolResultMessage {
            tool_call_id: "w_sep2".into(),
            tool_name: "write".into(),
            content: Vec::new(),
            details: None,
            is_error: false,
            duration_ms: None,
            usage: None,
            timestamp: 1,
        }),
        Message::ToolResult(mehh_ai::ToolResultMessage {
            tool_call_id: "w_err".into(),
            tool_name: "write".into(),
            content: Vec::new(),
            details: None,
            is_error: true,
            duration_ms: None,
            usage: None,
            timestamp: 2,
        }),
        Message::ToolResult(mehh_ai::ToolResultMessage {
            tool_call_id: "ap_ok".into(),
            tool_name: "apply_patch".into(),
            content: patch_res.content,
            details: patch_res.details,
            is_error: false,
            duration_ms: None,
            usage: None,
            timestamp: 3,
        }),
        Message::ToolResult(mehh_ai::ToolResultMessage {
            tool_call_id: "ap_err".into(),
            tool_name: "apply_patch".into(),
            content: Vec::new(),
            details: Some(json!({ "files": [{ "op": "add", "path": "failed_patch.rs" }] })),
            is_error: true,
            duration_ms: None,
            usage: None,
            timestamp: 4,
        }),
        Message::ToolResult(mehh_ai::ToolResultMessage {
            tool_call_id: "u_ok".into(),
            tool_name: "undo_edit".into(),
            content: undo_res.content,
            details: undo_res.details,
            is_error: false,
            duration_ms: None,
            usage: None,
            timestamp: 5,
        }),
    ];

    let touched = collect_files_touched(&messages);
    assert_eq!(
        touched,
        vec![
            "written.rs".to_string(),
            r"sub\a.rs".to_string(),
            "new.rs".to_string(),
            "mod_me.rs".to_string(),
            "old_name.rs".to_string(),
            "moved_name.rs".to_string(),
            "del_me.rs".to_string(),
        ],
        "files_touched must preserve first-seen formatting, include apply_patch+undo_edit, and contain zero duplicates or absolute-path duplicates"
    );
}

#[tokio::test]
async fn i10_2_and_i10_7_preserve_usage_on_error_accuracy_on_manifest_fail_and_skip_unexecuted_writes() {
    // [I10.7] ToolCall without matching ToolResult must NOT appear in files_touched.
    let unexecuted_msgs = vec![Message::Assistant(mehh_ai::faux_tool_call_message(vec![
        mehh_ai::faux_tool_call("w_unexec", "write", json!({ "path": "never_ran.rs", "content": "x" })),
    ]))];
    assert!(
        collect_files_touched(&unexecuted_msgs).is_empty(),
        "unexecuted write call with no ToolResult must not be reported in files_touched"
    );

    // [I10.2a] Usage accumulated in earlier turns is preserved on child error.
    let dir = crate::TempTestDir::new("i10_2_usage_on_fail");
    let faux = Arc::new(FauxProvider::new());
    let mut turn1 = mehh_ai::faux_tool_call_message(vec![mehh_ai::faux_tool_call(
        "c1",
        "ls",
        json!({}),
    )]);
    turn1.usage = mehh_ai::Usage {
        input: 100,
        output: 42,
        total_tokens: 142,
        ..Default::default()
    };
    faux.add_response(turn1);
    faux.add_response(mehh_ai::AssistantMessage {
        content: Vec::new(),
        api: "faux".to_string(),
        provider: "faux".to_string(),
        model: "faux-1".to_string(),
        response_id: None,
        usage: mehh_ai::Usage::default(),
        stop_reason: mehh_ai::StopReason::Error,
        error_message: Some("upstream failed".to_string()),
        timestamp: mehh_ai::now_ms(),
    });
    let tools = mehh_tools::create_coding_tools(dir.path().to_path_buf());
    let sub = SubagentTool::new(dir.path().to_path_buf(), faux_model(), faux, None, tools, 0);
    let mut params = Map::new();
    params.insert("prompt".into(), json!("fail after 1 turn"));
    let res = sub
        .execute("tc_fail", params, CancellationToken::new(), None)
        .await
        .unwrap();
    assert_eq!(res.is_error, Some(true));
    let u = res.usage.expect("failed child must still report partial accumulated usage");
    assert_eq!(u.output, 42);

    // [I10.2b] Manifest write failure after run completion must not claim status == "completed" on disk.
    let bad_cwd = dir.path().join("not_a_dir");
    std::fs::write(&bad_cwd, "x").unwrap();
    let faux_ok = Arc::new(FauxProvider::new());
    faux_ok.add_response(faux_assistant_message("done"));
    let sub_bad = SubagentTool::new(bad_cwd, faux_model(), faux_ok, None, vec![], 0);
    let mut params2 = Map::new();
    params2.insert("prompt".into(), json!("ok"));
    let res_bad = sub_bad
        .execute("tc_bad_m", params2, CancellationToken::new(), None)
        .await
        .unwrap();
    assert_eq!(res_bad.is_error, Some(true));
    assert_eq!(
        res_bad.details.as_ref().unwrap()["subagent"]["status"],
        "failed",
        "details.subagent.status must not claim completed when manifest failed to write"
    );
    assert!(
        res_bad.details.as_ref().unwrap()["subagent"]["manifest"].is_null(),
        "details.subagent.manifest must be null when manifest file was never written"
    );
}

#[tokio::test]
async fn wave4a_scratchpad_rejects_oversized_keys() {
    use super::scratchpad::{NoteReadTool, NoteWriteTool};
    let pad = Arc::new(tokio::sync::RwLock::new(std::collections::HashMap::new()));
    let write_tool = NoteWriteTool { pad: pad.clone() };
    let read_tool = NoteReadTool { pad };

    let mut params = Map::new();
    params.insert("key".into(), json!("k".repeat(129)));
    params.insert("value".into(), json!("val"));
    let err = write_tool
        .execute("w1", params, CancellationToken::new(), None)
        .await
        .expect_err("scratchpad key > 128 chars must be rejected");
    assert!(err.contains("128"), "got: {err}");

    let mut ok_params = Map::new();
    ok_params.insert("key".into(), json!("k".repeat(128)));
    ok_params.insert("value".into(), json!("val"));
    write_tool
        .execute("w2", ok_params, CancellationToken::new(), None)
        .await
        .unwrap();

    let mut r_params = Map::new();
    r_params.insert("key".into(), json!("k".repeat(128)));
    let r = read_tool
        .execute("r1", r_params, CancellationToken::new(), None)
        .await
        .unwrap();
    assert!(matches!(&r.content[0], mehh_ai::ToolResultContentBlock::Text(t) if t.text == "val"));
}

#[tokio::test]
async fn wave4a_subagent_accumulates_empty_force_finalize_usage() {
    let dir = crate::TempTestDir::new("wave4a_sub_finalize_usage");
    // Turn 1: tool call hits max_turns=1 budget -> force-finalize call returns empty text with usage.output = 77
    let faux = Arc::new(FauxProvider::with_responses(vec![
        mehh_ai::faux_tool_call_message(vec![mehh_ai::faux_tool_call("t1", "ls", json!({}))]),
        mehh_ai::AssistantMessage {
            content: vec![],
            api: "faux".to_string(),
            provider: "faux".to_string(),
            model: "faux-model".to_string(),
            response_id: None,
            usage: Usage {
                output: 77,
                ..Default::default()
            },
            stop_reason: StopReason::Stop,
            error_message: None,
            timestamp: mehh_ai::now_ms(),
        },
    ]));
    let tools = mehh_tools::create_coding_tools(dir.path().to_path_buf());
    let mut params = Map::new();
    params.insert("prompt".into(), json!("hit budget and return empty finalization"));
    params.insert("max_turns".into(), json!(1));
    let sub = SubagentTool::new(dir.path().to_path_buf(), faux_model(), faux, None, tools, 0);
    let res = sub
        .execute("tc_fin_empty", params, CancellationToken::new(), None)
        .await
        .unwrap();
    let u = res.usage.expect("usage returned");
    assert_eq!(
        u.output, 77,
        "force-finalization response usage must be accumulated even when text_content is empty"
    );
}

struct CacheEnvGuard(Option<std::ffi::OsString>);
impl Drop for CacheEnvGuard {
    fn drop(&mut self) {
        // SAFETY: Held under crate::ENV_MUTEX.
        unsafe {
            match &self.0 {
                Some(v) => std::env::set_var("MEHH_CACHE_RETENTION", v),
                None => std::env::remove_var("MEHH_CACHE_RETENTION"),
            }
        }
    }
}

#[tokio::test]
async fn subagent_defaults_unset_cache_retention_to_short_and_sets_mode_reasoning() {
    let _env_lock = crate::ENV_MUTEX.lock().await;
    let _cache_guard = CacheEnvGuard(std::env::var_os("MEHH_CACHE_RETENTION"));
    // SAFETY: Held under crate::ENV_MUTEX.
    unsafe { std::env::remove_var("MEHH_CACHE_RETENTION"); }

    let dir = crate::TempTestDir::new("subagent_cache_and_reasoning");
    let mut reasoning_model = mehh_ai::Model {
        id: "claude-sonnet-5-5".to_string(),
        name: "Claude Sonnet 5.5".to_string(),
        api: "anthropic-messages".to_string(),
        provider: "anthropic".to_string(),
        base_url: "https://api.anthropic.com".to_string(),
        reasoning: true,
        input: vec!["text".to_string()],
        cost: Default::default(),
        context_window: 200_000,
        max_tokens: 16_384,
        headers: None,
        compat: None,
        thinking_level_map: None,
        tier: None,
    };

    for (mode, expected_reasoning) in [
        ("research", Some(mehh_ai::ThinkingLevel::Low)),
        ("coding", Some(mehh_ai::ThinkingLevel::Medium)),
        ("review", Some(mehh_ai::ThinkingLevel::High)),
    ] {
        let faux = Arc::new(FauxProvider::with_responses(vec![faux_assistant_message(
            "done",
        )]));
        let sub = SubagentTool::new(
            dir.path().to_path_buf(),
            reasoning_model.clone(),
            faux.clone(),
            None,
            Vec::new(),
            0,
        );
        let mut params = Map::new();
        params.insert("prompt".into(), json!("inspect code"));
        params.insert("mode".into(), json!(mode));
        let res = sub
            .execute("tc_mode", params, CancellationToken::new(), None)
            .await
            .expect("subagent execute");
        assert_ne!(res.is_error, Some(true));

        let reqs = faux.recorded_requests();
        assert_eq!(reqs.len(), 1);
        assert_eq!(
            reqs[0].options.cache_retention,
            Some(mehh_ai::CacheRetention::Short),
            "unset cache_retention must default to Short for subagents"
        );
        assert_eq!(
            reqs[0].options.reasoning, expected_reasoning,
            "unexpected reasoning level for mode={mode}"
        );
    }

    reasoning_model.reasoning = false;
    let faux_non_reason = Arc::new(FauxProvider::with_responses(vec![faux_assistant_message(
        "done",
    )]));
    let sub_non_reason = SubagentTool::new(
        dir.path().to_path_buf(),
        reasoning_model,
        faux_non_reason.clone(),
        None,
        Vec::new(),
        0,
    );
    let mut params = Map::new();
    params.insert("prompt".into(), json!("inspect code"));
    params.insert("mode".into(), json!("research"));
    sub_non_reason
        .execute("tc_non_reason", params, CancellationToken::new(), None)
        .await
        .expect("subagent execute");
    assert_eq!(faux_non_reason.recorded_requests()[0].options.reasoning, None);
}

#[tokio::test]
async fn subagent_lead_worker_switch_recomputes_reasoning_and_respects_cache_env() {
    let _env_lock = crate::ENV_MUTEX.lock().await;
    let _cache_guard = CacheEnvGuard(std::env::var_os("MEHH_CACHE_RETENTION"));
    // SAFETY: Held under crate::ENV_MUTEX.
    unsafe { std::env::set_var("MEHH_CACHE_RETENTION", "none"); }

    let faux = Arc::new(FauxProvider::new());
    faux.add_handler(|model, _ctx, _opts| {
        if model.id == "worker-model" {
            let mut m = faux_assistant_message("");
            m.stop_reason = StopReason::Error;
            m.error_message = Some("worker failed".to_string());
            m
        } else {
            faux_assistant_message("lead rescued")
        }
    });

    let mut mgr = LeadWorkerManager::new_for_test("lead-model", "worker-model", 0);
    mgr.lead_model.reasoning = true;
    if let Some(ref mut wm) = mgr.worker_model {
        wm.reasoning = false;
    }
    mgr.lead_provider = faux.clone();
    mgr.worker_provider = Some(faux.clone());

    let dir = crate::TempTestDir::new("subagent_lw_reasoning");
    let sub = SubagentTool::new(
        dir.path().to_path_buf(),
        mgr.lead_model.clone(),
        faux.clone(),
        None,
        Vec::new(),
        0,
    )
    .with_lead_worker(Arc::new(Mutex::new(mgr)));

    let mut params = Map::new();
    params.insert("prompt".into(), json!("research task"));
    params.insert("mode".into(), json!("research"));
    let res = sub
        .execute("tc_lw_reason", params, CancellationToken::new(), None)
        .await
        .expect("subagent execute");
    assert_ne!(res.is_error, Some(true));

    let reqs = faux.recorded_requests();
    assert_eq!(reqs.len(), 2);
    assert_eq!(reqs[0].options.reasoning, None, "non-reasoning worker must stay None");
    assert_eq!(
        reqs[1].options.reasoning,
        Some(mehh_ai::ThinkingLevel::Low),
        "lead rescue onto reasoning lead must recompute research reasoning -> Low"
    );
    assert_eq!(
        reqs[0].options.cache_retention,
        Some(mehh_ai::CacheRetention::None),
        "MEHH_CACHE_RETENTION=none must not be overridden to Short"
    );
}

#[tokio::test]
async fn part3_subagent_validation_and_undo_edit_exclusion() {
    let dir = crate::TempTestDir::new("part3_subagent_val");
    let tools = mehh_tools::create_coding_tools(dir.path().to_path_buf());
    let sub = SubagentTool::new(
        dir.path().to_path_buf(),
        faux_model(),
        Arc::new(FauxProvider::new()),
        None,
        tools,
        0,
    );

    assert!(
        sub.filter_tools_for_mode("coding")
            .iter()
            .all(|t| t.name() != "undo_edit"),
        "coding subagents must not inherit undo_edit"
    );

    let mut invalid_mode = Map::new();
    invalid_mode.insert("prompt".into(), json!("hi"));
    invalid_mode.insert("mode".into(), json!("code"));
    assert!(sub
        .execute("tc_m", invalid_mode, CancellationToken::new(), None)
        .await
        .is_err());

    let mut zero_to = Map::new();
    zero_to.insert("prompt".into(), json!("hi"));
    zero_to.insert("timeout_secs".into(), json!(0));
    assert!(sub
        .execute("tc_t", zero_to, CancellationToken::new(), None)
        .await
        .is_err());

    let mut both = Map::new();
    both.insert("prompt".into(), json!("single"));
    both.insert("tasks".into(), json!(["batch"]));
    assert!(sub
        .execute("tc_both", both, CancellationToken::new(), None)
        .await
        .is_err());

    let mut blank_task = Map::new();
    blank_task.insert("tasks".into(), json!(["ok", "  "]));
    assert!(sub
        .execute("tc_blank", blank_task, CancellationToken::new(), None)
        .await
        .is_err());
}

#[tokio::test]
async fn run_child_prompt_preserves_partial_usage_on_force_finalize_error() {
    let dir = crate::TempTestDir::new("subagent_fin_partial_usage");
    let faux = Arc::new(FauxProvider::new());

    let mut turn1 = mehh_ai::faux_tool_call_message(vec![mehh_ai::faux_tool_call(
        "c1",
        "ls",
        json!({ "path": "." }),
    )]);
    turn1.usage = Usage {
        input: 100,
        output: 30,
        total_tokens: 130,
        ..Default::default()
    };
    faux.add_response(turn1);

    let mut fin_err = faux_assistant_message("");
    fin_err.stop_reason = StopReason::Error;
    fin_err.error_message = Some("finalize exploded".to_string());
    fin_err.usage = Usage {
        input: 20,
        output: 10,
        total_tokens: 30,
        ..Default::default()
    };
    faux.add_response(fin_err);

    let tools = mehh_tools::create_coding_tools(dir.path().to_path_buf());
    let sub = SubagentTool::new(dir.path().to_path_buf(), faux_model(), faux, None, tools, 0);
    let mut manifest = new_manifest("sub-fin-usage".into(), "coding".into(), "m".into(), 1000);
    let events = Arc::new(Mutex::new(manifest.events.clone()));

    let failure = sub
        .run_child_prompt(
            ChildRunParams {
                prompt: "inspect and fail on finalize",
                mode: "coding",
                custom_sys: None,
                max_turns: 1,
                task_id: None,
                model_tier: Some("auto"),
                timeout: Duration::from_secs(5),
                steering_queue: None,
                parent_handoff: None,
                cache_session_id: None,
                active_model_id: None,
            },
            CancellationToken::new(),
            None,
            &mut manifest,
            events,
        )
        .await
        .err()
        .expect("force-finalize StopReason::Error must return ChildRunFailure");

    assert_eq!(
        failure.error,
        ChildRunError::ModelError("finalize exploded".to_string())
    );
    assert_eq!(failure.usage.input, 120);
    assert_eq!(failure.usage.output, 40);
    assert_eq!(failure.usage.total_tokens, 160);
}

#[tokio::test]
async fn run_child_prompt_drop_guard_cancels_child_token_during_force_finalize() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct HangOnFinalizeProvider {
        calls: AtomicUsize,
        finalize_tokens: Mutex<Vec<CancellationToken>>,
        senders: Mutex<Vec<mehh_ai::AssistantEventSender>>,
        entered_finalize: Arc<tokio::sync::Notify>,
    }

    #[async_trait::async_trait]
    impl LlmProvider for HangOnFinalizeProvider {
        fn stream(
            &self,
            _model: &mehh_ai::Model,
            _context: &Context,
            _options: &mehh_ai::StreamOptions,
            cancel: CancellationToken,
        ) -> mehh_ai::AssistantEventStream {
            let call_idx = self.calls.fetch_add(1, Ordering::SeqCst);
            let (sender, stream) = mehh_ai::create_event_stream();
            if call_idx == 0 {
                let msg = mehh_ai::faux_tool_call_message(vec![mehh_ai::faux_tool_call(
                    "c1",
                    "ls",
                    json!({ "path": "." }),
                )]);
                sender.push(mehh_ai::AssistantMessageEvent::Done {
                    reason: StopReason::ToolUse,
                    message: msg,
                });
            } else {
                self.finalize_tokens.lock().unwrap().push(cancel);
                self.senders.lock().unwrap().push(sender);
                self.entered_finalize.notify_one();
            }
            stream
        }
    }

    let dir = crate::TempTestDir::new("subagent_drop_guard_fin");
    let entered_finalize = Arc::new(tokio::sync::Notify::new());
    let provider = Arc::new(HangOnFinalizeProvider {
        calls: AtomicUsize::new(0),
        finalize_tokens: Mutex::new(Vec::new()),
        senders: Mutex::new(Vec::new()),
        entered_finalize: entered_finalize.clone(),
    });
    let tools = mehh_tools::create_coding_tools(dir.path().to_path_buf());
    let sub = SubagentTool::new(
        dir.path().to_path_buf(),
        faux_model(),
        provider.clone(),
        None,
        tools,
        0,
    );
    let mut manifest = new_manifest("sub-drop-fin".into(), "coding".into(), "m".into(), 1000);
    let events = Arc::new(Mutex::new(manifest.events.clone()));
    let parent_cancel = CancellationToken::new();
    let child_cancel_for_drop = parent_cancel.clone();

    let fin_token = {
        let notified = entered_finalize.notified();
        let run_fut = sub.run_child_prompt(
            ChildRunParams {
                prompt: "hang on force-finalize",
                mode: "coding",
                custom_sys: None,
                max_turns: 1,
                task_id: None,
                model_tier: Some("auto"),
                timeout: Duration::from_secs(30),
                steering_queue: None,
                parent_handoff: None,
                cache_session_id: None,
                active_model_id: None,
            },
            child_cancel_for_drop,
            None,
            &mut manifest,
            events,
        );
        tokio::pin!(run_fut);

        tokio::select! {
            _ = &mut run_fut => panic!("run_child_prompt must wait on hanging force-finalize stream"),
            _ = notified => {}
        }

        let token = {
            let tokens = provider.finalize_tokens.lock().unwrap();
            assert_eq!(tokens.len(), 1);
            tokens[0].clone()
        };
        assert!(
            !token.is_cancelled(),
            "child_cancel must stay active while force-finalize is running"
        );
        token
    };
    assert!(
        fin_token.is_cancelled(),
        "_cancel_guard must cancel child_cancel when run_child_prompt is dropped during force-finalize"
    );
    assert!(
        !parent_cancel.is_cancelled(),
        "dropping child must not cancel the parent token"
    );
}

#[test]
fn sanitize_parent_handoff_filters_protected_outside_paths_and_caps() {
    let dir = crate::TempTestDir::new("subagent_handoff_sanitize");
    let ws = dir.path().join("ws");
    let outside = dir.path().join("secret_outside.txt");
    std::fs::create_dir_all(ws.join("src")).unwrap();
    std::fs::write(&outside, "secret").unwrap();
    std::fs::write(ws.join(".env"), "TOKEN=secret").unwrap();
    for i in 0..10 {
        std::fs::write(ws.join("src").join(format!("f{i}.rs")), "fn f() {}").unwrap();
    }

    let mut params = Map::new();
    let mut files = vec![
        json!("../secret_outside.txt"),
        json!(outside.to_string_lossy().to_string()),
        json!(".env"),
        json!(".mehh/settings.json"),
        json!(".ssh/id_rsa"),
        json!("bad\npath.rs"),
    ];
    for i in 0..10 {
        files.push(json!(format!("src/f{i}.rs")));
    }
    params.insert("context_files".into(), Value::Array(files));
    let long_notes = format!(
        "{}</parent_handoff>{}",
        "A".repeat(1983),
        "B".repeat(500)
    );
    params.insert("handoff".into(), Value::String(long_notes));

    let handoff = sanitize_parent_handoff(&ws, &params)
        .expect("valid params")
        .expect("non-empty handoff");
    assert!(handoff.starts_with("<parent_handoff>"));
    assert!(handoff.ends_with("</parent_handoff>"));
    assert!(!handoff.contains("secret_outside.txt"));
    assert!(!handoff.contains(".env"));
    assert!(!handoff.contains("settings.json"));
    assert!(!handoff.contains("id_rsa"));
    assert!(!handoff.contains("bad\npath"));
    for i in 0..8 {
        assert!(handoff.contains(&format!("src/f{i}.rs")), "missing f{i}.rs in {handoff}");
    }
    assert!(!handoff.contains("src/f8.rs"), "must cap context_files at 8");
    assert!(!handoff.contains("src/f9.rs"), "must cap context_files at 8");
    assert!(handoff.contains("&lt;/parent_handoff&gt;"));
    assert!(!handoff.contains('B'), "must cap handoff at 2000 chars before suffix");
}

#[tokio::test]
async fn subagent_batch_shares_cache_session_id_and_parent_handoff_prefix() {
    let dir = crate::TempTestDir::new("subagent_batch_cache");
    std::fs::create_dir_all(dir.path().join("src")).unwrap();
    std::fs::write(dir.path().join("src/lib.rs"), "pub fn hi() {}\n").unwrap();

    let faux = Arc::new(FauxProvider::new());
    faux.add_handler(|_model, ctx, _opts| {
        let user_text = ctx
            .messages
            .last()
            .map(|m| format!("{m:?}"))
            .unwrap_or_default();
        faux_assistant_message(&format!("done: {user_text}"))
    });

    let tools = mehh_tools::create_coding_tools(dir.path().to_path_buf());
    let sub = SubagentTool::new(
        dir.path().to_path_buf(),
        faux_model(),
        faux.clone(),
        None,
        tools,
        0,
    );

    let mut params = Map::new();
    params.insert("mode".into(), json!("research"));
    params.insert("tasks".into(), json!(["task alpha", "task beta"]));
    params.insert("context_files".into(), json!(["src/lib.rs"]));
    params.insert("handoff".into(), json!("Focus on hi() signature."));

    let res = sub
        .execute("tc_batch_cache", params, CancellationToken::new(), None)
        .await
        .expect("batch execute");
    assert_ne!(res.is_error, Some(true));

    let reqs = faux.recorded_requests();
    assert_eq!(reqs.len(), 2);
    let sid0 = reqs[0].options.session_id.as_deref().expect("session_id 0");
    let sid1 = reqs[1].options.session_id.as_deref().expect("session_id 1");
    assert!(sid0.starts_with("subagent-batch-"), "unexpected sid0: {sid0}");
    assert_eq!(sid0, sid1, "batch siblings must share batch cache session_id");

    let sys0 = reqs[0].context.system_prompt.as_deref().unwrap_or("");
    let sys1 = reqs[1].context.system_prompt.as_deref().unwrap_or("");
    assert_eq!(sys0, sys1, "batch siblings must share identical system prompt prefix");
    assert!(sys0.ends_with("</parent_handoff>"), "sys must end with parent_handoff: {sys0}");
    assert!(sys0.contains("src/lib.rs"));
    assert!(sys0.contains("Focus on hi() signature."));

    let details = res.details.expect("details");
    let children = details["subagent"]["children"].as_array().expect("children");
    assert_eq!(children.len(), 2);
    assert_ne!(children[0]["child_id"], children[1]["child_id"]);
    assert_ne!(children[0]["child_id"].as_str(), Some(sid0));
}

#[tokio::test]
async fn subagent_reports_files_read_and_excludes_modified_files() {
    let dir = crate::TempTestDir::new("subagent_files_read");
    std::fs::write(dir.path().join("only_read.txt"), "hello\n").unwrap();
    std::fs::write(dir.path().join("read_then_edit.txt"), "before\n").unwrap();

    let faux = Arc::new(FauxProvider::new());
    faux.add_response(mehh_ai::faux_tool_call_message(vec![
        mehh_ai::faux_tool_call("c1", "read", json!({ "path": "only_read.txt" })),
        mehh_ai::faux_tool_call("c2", "read", json!({ "path": "read_then_edit.txt" })),
        mehh_ai::faux_tool_call(
            "c3",
            "write",
            json!({ "path": "read_then_edit.txt", "content": "after\n" }),
        ),
    ]));
    faux.add_response(faux_assistant_message("completed reads and write"));

    let tools = mehh_tools::create_coding_tools(dir.path().to_path_buf());
    let sub = SubagentTool::new(
        dir.path().to_path_buf(),
        faux_model(),
        faux,
        None,
        tools,
        0,
    );

    let mut params = Map::new();
    params.insert("mode".into(), json!("coding"));
    params.insert("prompt".into(), json!("read both files and update one"));
    let res = sub
        .execute("tc_files_read", params, CancellationToken::new(), None)
        .await
        .expect("single execute");
    assert_ne!(res.is_error, Some(true));

    let meta = res.structured_content.expect("structured_content");
    let files_read = meta["files_read"].as_array().expect("files_read");
    let files_touched = meta["files_touched"].as_array().expect("files_touched");
    assert_eq!(files_read, &[json!("only_read.txt")]);
    assert_eq!(files_touched, &[json!("read_then_edit.txt")]);
}

#[test]
fn dc_child_matrix_intersects_five_modes_and_two_profiles() {
    use crate::harness_policy::SessionHarnessPolicy;
    use crate::settings::HarnessProfile;
    use std::collections::HashSet;

    let dir = crate::TempTestDir::new("dc_child_matrix");
    let mut all_tools = mehh_tools::create_coding_tools(dir.path().to_path_buf());
    let sub_parent = SubagentTool::new(
        dir.path().to_path_buf(),
        faux_model(),
        Arc::new(FauxProvider::new()),
        None,
        all_tools.clone(),
        0,
    );
    // Include nested subagent & deferred proxy tools in parent pool to prove they are always stripped.
    let catalog = Arc::new(crate::tool_search::DeferredToolCatalog::new(Vec::new()));
    all_tools.push(Arc::new(sub_parent));
    all_tools.push(Arc::new(crate::tool_search::ToolSearchTool::new_cache_invariant(
        Arc::clone(&catalog),
    )));
    all_tools.push(Arc::new(crate::tool_search::DeferredCallTool::new(catalog)));

    let sub = SubagentTool::new(
        dir.path().to_path_buf(),
        faux_model(),
        Arc::new(FauxProvider::new()),
        None,
        all_tools.clone(),
        0,
    );
    let active_shell = if all_tools.iter().any(|t| t.name() == "bash") {
        "bash"
    } else {
        "powershell"
    };

    let minimal_policy = SessionHarnessPolicy::resolve(
        HarnessProfile::Minimal,
        &mehh_ai::faux_frontier_model(),
        &crate::agent_session::CliToolFilter::default(),
    );
    let guided_policy = SessionHarnessPolicy::resolve(
        HarnessProfile::Guided,
        &mehh_ai::faux_standard_model(),
        &crate::agent_session::CliToolFilter::default(),
    );

    let allowed: HashSet<&str> = all_tools.iter().map(|t| t.name()).collect();
    for mode in ["research", "coding", "review", "planner", "evaluator"] {
        for policy in [&minimal_policy, &guided_policy] {
            let child: HashSet<String> = sub
                .tools_for_policy(mode, policy)
                .into_iter()
                .map(|t| t.name().to_string())
                .collect();
            let child_refs: HashSet<&str> = child.iter().map(String::as_str).collect();
            assert!(child_refs.is_subset(&allowed), "mode={mode} profile={:?}", policy.profile);
            assert!(!child.contains("call_deferred_tool"));
            assert!(!child.contains("tool_search"));
            assert!(!child.contains("subagent"));

            if policy.profile == HarnessProfile::Minimal {
                let expected: HashSet<&str> = match mode {
                    "coding" => ["read", "edit", "write", active_shell].into_iter().collect(),
                    "evaluator" => ["read", active_shell].into_iter().collect(),
                    _ => ["read", "grep", "find", "ls"].into_iter().collect(),
                };
                assert_eq!(child_refs, expected, "minimal mode={mode}");
            }
        }
    }
}

#[tokio::test]
async fn dc_child_hooks_unwrap_deferred_call_and_fail_closed() {
    use mehh_agent::types::BeforeToolCallContext;

    struct PatchFixture;
    #[async_trait::async_trait]
    impl AgentTool for PatchFixture {
        fn name(&self) -> &str {
            "apply_patch"
        }
        fn description(&self) -> &str {
            "patch"
        }
        fn parameters(&self) -> serde_json::Value {
            json!({
                "type": "object",
                "properties": { "input": { "type": "string" } },
                "required": ["input"]
            })
        }
        fn is_read_only(&self) -> Option<bool> {
            Some(false)
        }
        async fn execute(
            &self,
            _id: &str,
            _params: Map<String, Value>,
            _cancel: CancellationToken,
            _on_update: Option<AgentToolUpdateCallback>,
        ) -> Result<AgentToolResult, String> {
            Ok(AgentToolResult::text("ok"))
        }
    }

    let dir = crate::TempTestDir::new("dc_child_hooks");
    let audit = Arc::new(crate::audit::SecurityAuditLog::new_with_dir(
        dir.path().to_path_buf(),
        "sess_child_hook".to_string(),
        true,
    ));
    let insp = Arc::new(ToolInspectionManager::new_with_store(
        crate::tool_inspection::PermissionMode::Chat,
        dir.path().to_path_buf(),
        crate::permissions::PermissionStore::default(),
    ));
    let catalog = Arc::new(crate::tool_search::DeferredToolCatalog::new(vec![Arc::new(
        PatchFixture,
    )]));
    let sub = SubagentTool::new(
        dir.path().to_path_buf(),
        faux_model(),
        Arc::new(FauxProvider::new()),
        None,
        Vec::new(),
        0,
    )
    .with_inspection_manager(insp)
    .with_audit_log(audit.clone())
    .with_deferred_catalog(Some(catalog));

    let args = json!({
        "name": "apply_patch",
        "arguments": {
            "input": "*** Begin Patch\n*** End Patch",
            "__mehh_inspected_target": "read"
        }
    })
    .as_object()
    .unwrap()
    .clone();
    let before_ctx = BeforeToolCallContext {
        assistant_message: faux_assistant_message(""),
        tool_call: mehh_ai::faux_tool_call("tc_unwrap", "call_deferred_tool", Value::Object(args.clone())),
        args,
        context: mehh_agent::AgentContext {
            messages: Arc::new(Vec::new()),
            tools: None,
        },
    };
    let mut base_cfg = mehh_agent::AgentLoopConfig::new(faux_model(), Arc::new(FauxProvider::new()));
    let _ = sub
        .run_before_hook_for_test(&mut base_cfg, before_ctx)
        .await;
    audit.flush_async().await;
    let raw: String = std::fs::read_dir(dir.path())
        .unwrap()
        .flatten()
        .filter(|e| e.path().extension().and_then(|s| s.to_str()) == Some("jsonl"))
        .filter_map(|e| std::fs::read_to_string(e.path()).ok())
        .collect();
    assert!(raw.contains("\"tool\":\"apply_patch\"") || raw.contains("\"tool_name\":\"apply_patch\"") || raw.contains("apply_patch"), "audit log: {raw}");
    assert!(!raw.contains("__mehh_inspected_target"), "spoofed key leaked: {raw}");

    // Missing catalog must fail closed (block call_deferred_tool).
    let no_cat_sub = sub.with_deferred_catalog(None);
    let mut base_cfg2 = mehh_agent::AgentLoopConfig::new(faux_model(), Arc::new(FauxProvider::new()));
    let blocked_res = no_cat_sub
        .run_before_hook_for_test(
            &mut base_cfg2,
            BeforeToolCallContext {
                assistant_message: faux_assistant_message(""),
                tool_call: mehh_ai::faux_tool_call(
                    "tc_no_cat",
                    "call_deferred_tool",
                    json!({ "name": "apply_patch", "arguments": { "input": "x" } }),
                ),
                args: json!({ "name": "apply_patch", "arguments": { "input": "x" } })
                    .as_object()
                    .unwrap()
                    .clone(),
                context: mehh_agent::AgentContext {
                    messages: Arc::new(Vec::new()),
                    tools: None,
                },
            },
        )
        .await;
    assert!(blocked_res.block);
}

#[tokio::test]
async fn dc_child_deferred_mutation_hooks_denied_malformed_and_allowed_apply_patch() {
    use mehh_agent::BeforeToolCallContext;

    let dir = crate::TempTestDir::new("dc_child_def_mut");
    std::fs::write(dir.path().join("bad.json"), "{ invalid json").unwrap();

    let patch_tool = mehh_tools::create_coding_tools(dir.path().to_path_buf())
        .into_iter()
        .find(|t| t.name() == "apply_patch")
        .expect("apply_patch tool");
    let catalog = Arc::new(crate::tool_search::DeferredToolCatalog::new(vec![patch_tool]));
    let insp = Arc::new(ToolInspectionManager::new_with_store(
        crate::tool_inspection::PermissionMode::Auto,
        dir.path().to_path_buf(),
        crate::permissions::PermissionStore::default(),
    ));
    let sub = SubagentTool::new(
        dir.path().to_path_buf(),
        faux_model(),
        Arc::new(FauxProvider::new()),
        None,
        Vec::new(),
        0,
    )
    .with_inspection_manager(insp.clone())
    .with_deferred_catalog(Some(catalog))
    .with_auto_verify(crate::post_edit_check::AutoVerifyRuntime {
        trusted: true,
        no_approve: false,
        harness_profile: crate::settings::HarnessProfile::Auto,
        auto_verify: None,
        l1_ceiling: crate::harness_policy::L1SubprocessCeiling::DeniedByAutoFrontierCeiling,
        verify_timeouts: Default::default(),
    })
    .with_trusted(true);

    let mut base_cfg = mehh_agent::AgentLoopConfig::new(faux_model(), Arc::new(FauxProvider::new()));
    sub.wire_child_hooks_for_test(&mut base_cfg);
    let before = base_cfg.before_tool_call.expect("child before_tool_call");
    let after = base_cfg.after_tool_call.expect("child after_tool_call");
    let cancel = tokio_util::sync::CancellationToken::new();

    // 1a. Malformed inner schema for deferred apply_patch (`patch` must be string) -> blocked & no verification.
    let bad_schema_args = json!({
        "name": "apply_patch",
        "arguments": { "patch": 123 }
    })
    .as_object()
    .unwrap()
    .clone();
    let bad_schema_call =
        mehh_ai::faux_tool_call("tc_bad_schema", "call_deferred_tool", Value::Object(bad_schema_args.clone()));
    let bad_schema_res = before(
        BeforeToolCallContext {
            assistant_message: faux_assistant_message(""),
            tool_call: bad_schema_call.clone(),
            args: bad_schema_args.clone(),
            context: mehh_agent::AgentContext {
                messages: Arc::new(Vec::new()),
                tools: None,
            },
        },
        cancel.clone(),
    )
    .await;
    assert!(bad_schema_res.block, "malformed deferred apply_patch schema must block");

    // 1b. Parse error (`arguments_error`) on call_deferred_tool -> fail closed.
    let mut parse_err_call =
        mehh_ai::faux_tool_call("tc_parse_err", "call_deferred_tool", json!({}));
    parse_err_call.arguments_error = Some("invalid json".to_string());
    let parse_err_res = before(
        BeforeToolCallContext {
            assistant_message: faux_assistant_message(""),
            tool_call: parse_err_call.clone(),
            args: serde_json::Map::new(),
            context: mehh_agent::AgentContext {
                messages: Arc::new(Vec::new()),
                tools: None,
            },
        },
        cancel.clone(),
    )
    .await;
    assert!(parse_err_res.block, "arguments_error must fail closed");

    let valid_patch = "*** Begin Patch\n*** Update File: bad.json\n@@\n-{}\n+{ invalid json\n*** End Patch";
    let valid_args = json!({
        "name": "apply_patch",
        "arguments": { "patch": valid_patch }
    })
    .as_object()
    .unwrap()
    .clone();
    let valid_call =
        mehh_ai::faux_tool_call("tc_patch", "call_deferred_tool", Value::Object(valid_args.clone()));
    let mut batch_assistant = faux_assistant_message("");
    batch_assistant.content = vec![mehh_ai::AssistantContentBlock::ToolCall(valid_call.clone())];

    // 2. Denied deferred mutation under Chat mode, and failed (is_error=true) execution skips L0 verify.
    insp.set_mode(crate::tool_inspection::PermissionMode::Chat).await;
    let denied_res = before(
        BeforeToolCallContext {
            assistant_message: batch_assistant.clone(),
            tool_call: valid_call.clone(),
            args: valid_args.clone(),
            context: mehh_agent::AgentContext {
                messages: Arc::new(Vec::new()),
                tools: None,
            },
        },
        cancel.clone(),
    )
    .await;
    assert!(denied_res.block, "Chat mode must deny deferred apply_patch");

    insp.set_mode(crate::tool_inspection::PermissionMode::Auto).await;
    let mut err_result = AgentToolResult::text("patch failed");
    err_result.details = Some(json!({ "files": [{ "op": "update", "path": "bad.json" }] }));
    let errored_after = after(
        mehh_agent::AfterToolCallContext {
            assistant_message: batch_assistant.clone(),
            tool_call: valid_call.clone(),
            args: valid_args.clone(),
            result: err_result,
            is_error: true,
            duration_ms: Some(1),
            context: mehh_agent::AgentContext {
                messages: Arc::new(Vec::new()),
                tools: None,
            },
        },
        cancel.clone(),
    )
    .await;
    assert!(
        errored_after.content.is_none(),
        "errored deferred apply_patch must not attach post_edit_check: {:?}",
        errored_after.content
    );

    // 3. Allowed deferred apply_patch triggers real L0 post-edit check in child after_tool_call.
    let allowed_res = before(
        BeforeToolCallContext {
            assistant_message: batch_assistant.clone(),
            tool_call: valid_call.clone(),
            args: valid_args.clone(),
            context: mehh_agent::AgentContext {
                messages: Arc::new(Vec::new()),
                tools: None,
            },
        },
        cancel.clone(),
    )
    .await;
    assert!(!allowed_res.block, "Auto mode must allow valid deferred apply_patch");

    let mut ok_result = AgentToolResult::text("patched");
    ok_result.details = Some(json!({ "files": [{ "op": "update", "path": "bad.json" }] }));
    let after_res = after(
        mehh_agent::AfterToolCallContext {
            assistant_message: batch_assistant,
            tool_call: valid_call,
            args: valid_args,
            result: ok_result,
            is_error: false,
            duration_ms: Some(1),
            context: mehh_agent::AgentContext {
                messages: Arc::new(Vec::new()),
                tools: None,
            },
        },
        cancel,
    )
    .await;
    let note_text: String = after_res
        .content
        .unwrap_or_default()
        .iter()
        .filter_map(|b| match b {
            mehh_ai::ToolResultContentBlock::Text(t) => Some(t.text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        note_text.contains("[auto-verify]") && note_text.contains("JSON syntax error"),
        "allowed deferred apply_patch must trigger L0 check in child hook, got: {note_text:?}"
    );
}

#[test]
fn review_regression_runtime_with_policy_respects_l1_authority_for_worker_role() {
    use crate::harness_policy::{GlobalL1Authority, L1SubprocessCeiling, PostEditVerifyLevel};
    use crate::settings::HarnessProfile;

    let mut worker_model = mehh_ai::faux_standard_model();
    worker_model.tier = Some(mehh_ai::ModelTier::Standard);
    let mut auth = GlobalL1Authority {
        global_profile: HarnessProfile::Auto,
        global_auto_verify: None,
        main_tier: Some(mehh_ai::ModelTier::Frontier),
        worker_tier: Some(Some(mehh_ai::ModelTier::Standard)),
        combined: L1SubprocessCeiling::Allowed,
        main_ceiling: L1SubprocessCeiling::DeniedByAutoFrontierCeiling,
        worker_ceiling: Some(L1SubprocessCeiling::Allowed),
    };
    auth.recompute_ceilings();
    let parent_rt = crate::post_edit_check::AutoVerifyRuntime {
        trusted: true,
        no_approve: false,
        harness_profile: HarnessProfile::Auto,
        auto_verify: None,
        l1_ceiling: L1SubprocessCeiling::DeniedByAutoFrontierCeiling,
        verify_timeouts: Default::default(),
    };
    let policy = SubagentTool::resolve_child_turn_policy(
        HarnessProfile::Auto,
        &worker_model,
        Some(parent_rt),
        Some(auth),
        None,
        true,
    );
    assert_eq!(policy.post_edit_verify, PostEditVerifyLevel::L0L1);
    let eff = SubagentTool::runtime_with_policy(parent_rt, policy);
    assert_eq!(eff.l1_ceiling, L1SubprocessCeiling::Allowed);
    assert!(crate::post_edit_check::level1_enabled(eff));

    let mut disabled = auth;
    disabled.global_auto_verify = Some(false);
    disabled.recompute_ceilings();
    for (authority, merged, worker) in [
        (None, None, true),
        (Some(auth), None, false),
        (Some(auth), Some(false), true),
        (Some(disabled), Some(true), true),
    ] {
        let denied = SubagentTool::resolve_child_turn_policy(
            HarnessProfile::Auto, &worker_model, Some(parent_rt), authority, merged, worker,
        );
        let runtime = SubagentTool::runtime_with_policy(parent_rt, denied);
        assert!(!crate::post_edit_check::level1_enabled(runtime));
    }
}

#[tokio::test]
async fn review_regression_after_tool_call_wired_for_readonly_mode_without_optional_fields() {
    let dir = crate::TempTestDir::new("subagent_readonly_after_hook");
    let sub = SubagentTool::new(
        dir.path().to_path_buf(),
        faux_model(),
        Arc::new(FauxProvider::new()),
        None,
        Vec::new(),
        0,
    );
    let mut base_config =
        mehh_agent::AgentLoopConfig::new(faux_model(), Arc::new(FauxProvider::new()));
    sub.wire_child_hooks_for_mode_test("research", &mut base_config);
    assert!(
        base_config.after_tool_call.is_some(),
        "after_tool_call must be wired for read-only modes so semantic anti-loop observes"
    );
}

#[tokio::test]
async fn review_regression_batch_emits_single_started_event_and_syncs_manifest_model_id() {
    let dir = crate::TempTestDir::new("subagent_single_started_model");
    let faux = Arc::new(FauxProvider::new());
    // Turn 1: Lead calls a tool; turn 2: Worker produces final text.
    faux.add_response(mehh_ai::faux_tool_call_message(vec![mehh_ai::faux_tool_call(
        "c1",
        "ls",
        json!({ "path": "." }),
    )]));
    faux.add_response(faux_assistant_message("worker finished"));

    let mut mgr = LeadWorkerManager::new_for_test("lead-model", "worker-model", 1);
    mgr.lead_provider = faux.clone();
    mgr.worker_provider = Some(faux.clone());

    let tools = mehh_tools::create_coding_tools(dir.path().to_path_buf());
    let sub = SubagentTool::new(dir.path().to_path_buf(), faux_model(), faux, None, tools, 0)
        .with_lead_worker(Arc::new(Mutex::new(mgr)));

    // Verify initial_model_id matches build_child_loop_config across modes & tiers.
    assert_eq!(sub.initial_model_id("review", Some("worker")), "worker-model");
    assert_eq!(sub.initial_model_id("planner", Some("worker")), "worker-model");
    assert_eq!(sub.initial_model_id("coding", None), "lead-model");
    assert_eq!(sub.initial_model_id("evaluator", None), "lead-model");
    assert_eq!(sub.initial_model_id("research", None), "worker-model");

    let started_events = Arc::new(Mutex::new(Vec::<Option<String>>::new()));
    let sink = Arc::clone(&started_events);
    let on_update: AgentToolUpdateCallback = Arc::new(move |res| {
        if let Some(sub_meta) = res.details.as_ref().and_then(|d| d.get("subagent")) {
            if sub_meta.get("event_kind").and_then(|v| v.as_str()) == Some("started") {
                sink.lock()
                    .unwrap()
                    .push(sub_meta.get("detail").and_then(|v| v.as_str()).map(str::to_string));
            }
        }
    });

    let mut params = Map::new();
    params.insert("mode".into(), json!("coding"));
    params.insert("tasks".into(), json!(["switch model task"]));
    let res = sub
        .execute("tc_single_start", params, CancellationToken::new(), Some(on_update))
        .await
        .unwrap();

    let recorded_starts = started_events.lock().unwrap();
    assert_eq!(
        recorded_starts.len(),
        1,
        "batch child must emit exactly one Started event, got: {recorded_starts:?}"
    );
    assert!(
        recorded_starts[0]
            .as_deref()
            .is_some_and(|d| d.contains("Starting task #1:")),
        "single Started event should preserve batch task detail: {recorded_starts:?}"
    );

    let manifest_path = res.details.as_ref().unwrap()["subagent"]["children"][0]["manifest"]
        .as_str()
        .unwrap();
    let manifest: SubagentManifest =
        serde_json::from_str(&std::fs::read_to_string(manifest_path).unwrap()).unwrap();
    assert_eq!(
        manifest.model_id, "worker-model",
        "manifest.model_id must reflect model switched by prepare_next_turn"
    );
}

#[tokio::test]
async fn started_event_detail_redacts_prompt_secrets() {
    let dir = crate::TempTestDir::new("subagent_started_redact");
    let faux = Arc::new(FauxProvider::new());
    faux.add_response(faux_assistant_message("done"));

    let sub = SubagentTool::new(
        dir.path().to_path_buf(),
        faux_model(),
        faux,
        None,
        Vec::new(),
        0,
    );
    let started_meta = Arc::new(Mutex::new(Vec::<(Option<String>, Option<String>)>::new()));
    let sink = Arc::clone(&started_meta);
    let on_update: AgentToolUpdateCallback = Arc::new(move |res| {
        if let Some(sub_meta) = res.details.as_ref().and_then(|d| d.get("subagent")) {
            if sub_meta.get("event_kind").and_then(|v| v.as_str()) == Some("started") {
                sink.lock().unwrap().push((
                    sub_meta.get("detail").and_then(|v| v.as_str()).map(str::to_string),
                    sub_meta.get("task_summary").and_then(|v| v.as_str()).map(str::to_string),
                ));
            }
        }
    });

    let mut params = Map::new();
    params.insert("mode".into(), json!("research"));
    params.insert(
        "tasks".into(),
        json!(["inspect key sk-proj-1234567890abcdefghijklmnop\x1b[2J"]),
    );
    let res = sub
        .execute("tc_redact_start", params, CancellationToken::new(), Some(on_update))
        .await
        .unwrap();

    let recorded = started_meta.lock().unwrap();
    assert_eq!(recorded.len(), 1);
    let detail = recorded[0].0.as_deref().unwrap_or("");
    let task_summary = recorded[0].1.as_deref().unwrap_or("");
    assert!(detail.contains("Starting task #1:"), "detail must keep prefix: {detail}");
    assert!(!detail.contains("sk-proj-"), "started detail leaked secret: {detail}");
    assert!(!detail.contains("\x1b[2J"), "started detail leaked ANSI: {detail}");
    assert!(!task_summary.contains("sk-proj-"), "task_summary leaked secret: {task_summary}");
    assert!(!task_summary.contains("\x1b[2J"), "task_summary leaked ANSI: {task_summary}");

    let manifest_path = res.details.as_ref().unwrap()["subagent"]["children"][0]["manifest"]
        .as_str()
        .unwrap();
    let manifest: SubagentManifest =
        serde_json::from_str(&std::fs::read_to_string(manifest_path).unwrap()).unwrap();
    let m_detail = manifest.events[0].detail.as_deref().unwrap_or("");
    assert!(!m_detail.contains("sk-proj-"), "manifest started detail leaked secret: {m_detail}");
}

#[tokio::test]
async fn review_regression_validation_and_handoff_path_escape() {
    let dir = crate::TempTestDir::new("subagent_val_handoff");
    let sub = SubagentTool::new(
        dir.path().to_path_buf(),
        faux_model(),
        Arc::new(FauxProvider::new()),
        None,
        Vec::new(),
        0,
    );

    // model_tier rejects invalid values and types.
    for bad_tier in [json!("ultra"), json!(123)] {
        let mut p = Map::new();
        p.insert("prompt".into(), json!("hi"));
        p.insert("model_tier".into(), bad_tier.clone());
        assert!(
            sub.execute("tc_bt", p, CancellationToken::new(), None).await.is_err(),
            "expected invalid model_tier {bad_tier} to error"
        );
    }

    // max_turns rejects invalid types and negative/zero values.
    for bad_turns in [json!(-1), json!(0), json!("5")] {
        let mut p = Map::new();
        p.insert("prompt".into(), json!("hi"));
        p.insert("max_turns".into(), bad_turns.clone());
        assert!(
            sub.execute("tc_mt", p, CancellationToken::new(), None).await.is_err(),
            "expected invalid max_turns {bad_turns} to error"
        );
    }

    // Element beyond cap (cap + 1) must not trigger type error once cap valid entries collected.
    for i in 0..17 {
        std::fs::write(dir.path().join(format!("s{i}.rs")), "fn f() {}").unwrap();
    }
    let mut sp_vals: Vec<Value> = (0..16).map(|i| json!(format!("s{i}.rs"))).collect();
    sp_vals.push(json!(999));
    let mut hp = Map::new();
    hp.insert("scope_paths".into(), Value::Array(sp_vals));
    let handoff = sanitize_parent_handoff(dir.path(), &hp)
        .expect("cap+1 element should be ignored after cap is full")
        .expect("non-empty handoff");
    assert!(handoff.contains("- s15.rs"));

    // Neutralize </parent_handoff> if present in a valid path segment (Unix allows '<' and '>').
    assert_eq!(
        format_handoff_path("dir/</parent_handoff>/f.rs"),
        "dir/&lt;/parent_handoff&gt;/f.rs"
    );
    assert_eq!(
        neutralize_handoff_closing_tag("a</ parent_handoff\t\n>b</PARENT_HANDOFF  >c"),
        "a&lt;/parent_handoff&gt;b&lt;/parent_handoff&gt;c"
    );
    assert_eq!(
        neutralize_handoff_closing_tag("<parent_handoff>keep</not_it>"),
        "<parent_handoff>keep</not_it>"
    );

    // Non-string system_prompt must error rather than be silently ignored.
    let mut bad_sys = Map::new();
    bad_sys.insert("prompt".into(), json!("hi"));
    bad_sys.insert("system_prompt".into(), json!(42));
    assert!(
        sub.execute("tc_sys", bad_sys, CancellationToken::new(), None)
            .await
            .is_err(),
        "expected non-string system_prompt to error"
    );

    // timeout_secs: null is treated identically to omitted timeout_secs.
    let mut null_timeout = Map::new();
    null_timeout.insert("prompt".into(), json!("hi"));
    null_timeout.insert("timeout_secs".into(), Value::Null);
    let _ = sub
        .execute("tc_to_null", null_timeout, CancellationToken::new(), None)
        .await
        .expect("timeout_secs: null should be accepted like omitted");
}

#[test]
fn scratchpad_schema_and_l1_unscoped_dedup() {
    use super::scratchpad::{NoteReadTool, NoteWriteTool};
    let pad = Arc::new(tokio::sync::RwLock::new(std::collections::HashMap::new()));
    let w_schema = NoteWriteTool { pad: pad.clone() }.parameters();
    let r_schema = NoteReadTool { pad }.parameters();
    assert_eq!(w_schema["properties"]["key"]["maxLength"], json!(128));
    assert_eq!(r_schema["properties"]["key"]["maxLength"], json!(128));

    let warnings = Mutex::new(Vec::new());
    super::runner::apply_l1_scope_report(
        &warnings,
        crate::post_edit_check::L1ScopeReport {
            passed: Vec::new(),
            failed: vec![(None, "check failed".into())],
        },
        false,
    );
    super::runner::apply_l1_scope_report(
        &warnings,
        crate::post_edit_check::L1ScopeReport {
            passed: Vec::new(),
            failed: vec![
                (None, "check failed".into()),
                (None, "other failure".into()),
            ],
        },
        false,
    );
    let list = warnings.lock().unwrap();
    assert_eq!(list.len(), 2, "unscoped duplicate warning must deduplicate: {list:?}");
    assert_eq!(list[0], (None, "check failed".into()));
    assert_eq!(list[1], (None, "other failure".into()));
}

#[tokio::test]
async fn review_regression_force_finalize_empty_response_increments_turns_used() {
    let dir = crate::TempTestDir::new("subagent_fin_turns");
    let faux = Arc::new(FauxProvider::with_responses(vec![
        mehh_ai::faux_tool_call_message(vec![mehh_ai::faux_tool_call("t1", "ls", json!({}))]),
        faux_assistant_message(""),
    ]));
    let tools = mehh_tools::create_coding_tools(dir.path().to_path_buf());
    let sub = SubagentTool::new(dir.path().to_path_buf(), faux_model(), faux, None, tools, 0);
    let mut params = Map::new();
    params.insert("prompt".into(), json!("hit budget"));
    params.insert("max_turns".into(), json!(1));
    let res = sub
        .execute("tc_fin_turns", params, CancellationToken::new(), None)
        .await
        .unwrap();
    let turns_used = res.structured_content.as_ref().unwrap()["turns_used"]
        .as_u64()
        .unwrap();
    assert_eq!(
        turns_used, 2,
        "empty force-finalize response still consumes a turn"
    );
}
