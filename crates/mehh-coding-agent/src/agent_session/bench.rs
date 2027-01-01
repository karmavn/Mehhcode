//! Offline zero-recording multi-turn harness microbenchmark (`BenchProvider`).

use std::cell::Cell;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Instant;

use async_trait::async_trait;
use mehh_agent::{AgentTool, AgentToolResult, AgentToolUpdateCallback};
use mehh_ai::{
    create_event_stream, AssistantContentBlock, AssistantEventStream, AssistantMessage,
    AssistantMessageEvent, Context, ContextRef, LlmProvider, Model, StopReason, StreamOptions,
    TextContent, ToolCall,
};
use tokio_util::sync::CancellationToken;

use super::AgentSession;
use crate::session::SessionManager;
use crate::settings::Settings;

// Each microbench runs on its own current-thread Tokio runtime.
thread_local! {
    static SESSION_COW_CLONES: Cell<u64> = const { Cell::new(0) };
    static SESSION_EXPLICIT_CLONES: Cell<u64> = const { Cell::new(0) };
    static SESSION_GROWTHS: Cell<u64> = const { Cell::new(0) };
}

pub(super) const MEASUREMENT_POINTS: &[&str] = &[
    "session.prepare_request.prune_make_mut",
    "session.prepare_request.user_fallback_make_mut",
    "session.prepare_request.user_fallback_push",
    "session.combined_prefix.extend_from_slice",
    "session.combined_prefix.extend",
    "loop.current_messages.make_mut",
    "loop.current_messages.push",
    "loop.new_messages.push",
    "loop.agent_end.clone",
];

pub(super) fn reset_session_counters() {
    SESSION_COW_CLONES.set(0);
    SESSION_EXPLICIT_CLONES.set(0);
    SESSION_GROWTHS.set(0);
}

pub(super) fn record_history_extend(before: usize, after: usize, copied_slice: bool) {
    if copied_slice {
        SESSION_EXPLICIT_CLONES.set(SESSION_EXPLICIT_CLONES.get() + 1);
    }
    if after > before {
        SESSION_GROWTHS.set(SESSION_GROWTHS.get() + 1);
    }
}

pub(super) fn record_session_make_mut(arc: &Arc<Vec<mehh_ai::Message>>) {
    if Arc::strong_count(arc) > 1 && !arc.is_empty() {
        SESSION_COW_CLONES.set(SESSION_COW_CLONES.get() + 1);
    }
}

fn snapshot_session_counters() -> HistoryCopyStats {
    let cow_clones = SESSION_COW_CLONES.get();
    let explicit_clones = SESSION_EXPLICIT_CLONES.get();
    let growths = SESSION_GROWTHS.get();
    HistoryCopyStats {
        cow_clones,
        explicit_clones,
        growths,
        // Copying a slice into `history` via `extend_from_slice` does not
        // allocate a second Vec; only COW clones and capacity growths allocate
        // a backing buffer.
        allocations: cow_clones + growths,
    }
}

#[cfg(feature = "bench-history")]
fn reset_loop_counters() {
    mehh_agent::history_counters::reset();
}

#[cfg(not(feature = "bench-history"))]
fn reset_loop_counters() {}

#[cfg(feature = "bench-history")]
fn snapshot_loop_counters() -> HistoryCopyStats {
    let s = mehh_agent::history_counters::snapshot();
    HistoryCopyStats {
        cow_clones: s.cow_clones,
        explicit_clones: s.explicit_clones,
        growths: s.growths,
        allocations: s.allocations(),
    }
}

#[cfg(not(feature = "bench-history"))]
fn snapshot_loop_counters() -> HistoryCopyStats {
    HistoryCopyStats::default()
}

#[derive(Debug, Clone, Default, serde::Serialize)]
pub(super) struct HistoryCopyStats {
    pub cow_clones: u64,
    pub explicit_clones: u64,
    pub growths: u64,
    pub allocations: u64,
}

#[derive(Debug, Clone, serde::Serialize)]
pub(super) struct Sample {
    pub turns: usize,
    pub provider_calls: usize,
    pub owned_calls: usize,
    pub retained_requests: usize,
    pub wall_ms: f64,
    pub session: HistoryCopyStats,
    #[serde(rename = "loop")]
    pub loop_stats: HistoryCopyStats,
    pub measurement_points: Vec<String>,
}

/// Zero-recording provider implementing `stream_borrowed` directly.
/// Calling `stream()` panics to guarantee no owned-context fallback occurs.
pub(super) struct BenchProvider {
    target_turns: usize,
    provider_calls: AtomicUsize,
    owned_calls: AtomicUsize,
}

impl BenchProvider {
    pub fn new(target_turns: usize) -> Self {
        Self {
            target_turns: target_turns.max(1),
            provider_calls: AtomicUsize::new(0),
            owned_calls: AtomicUsize::new(0),
        }
    }

    pub fn provider_calls(&self) -> usize {
        self.provider_calls.load(Ordering::Relaxed)
    }

    pub fn owned_calls(&self) -> usize {
        self.owned_calls.load(Ordering::Relaxed)
    }
}

impl LlmProvider for BenchProvider {
    fn stream(
        &self,
        _model: &Model,
        _context: &Context,
        _options: &StreamOptions,
        _cancel: CancellationToken,
    ) -> AssistantEventStream {
        self.owned_calls.fetch_add(1, Ordering::Relaxed);
        panic!("BenchProvider::stream must never be called; expected stream_borrowed");
    }

    fn stream_borrowed(
        &self,
        model: &Model,
        context: ContextRef<'_>,
        _options: &StreamOptions,
        _cancel: CancellationToken,
    ) -> AssistantEventStream {
        let idx = self.provider_calls.fetch_add(1, Ordering::Relaxed);
        let _msg_count = context.messages.len();
        let (tx, rx) = create_event_stream();
        let mut msg = AssistantMessage::empty_for_model(model);
        if idx + 1 < self.target_turns {
            msg.stop_reason = StopReason::ToolUse;
            let mut args = serde_json::Map::new();
            args.insert("path".to_string(), serde_json::json!(format!("f{idx}.rs")));
            msg.content = vec![AssistantContentBlock::ToolCall(ToolCall {
                id: format!("bench_tc_{idx}"),
                name: "read".to_string(),
                arguments: args,
                arguments_error: None,
                thought_signature: None,
            })];
        } else {
            msg.stop_reason = StopReason::Stop;
            msg.content = vec![AssistantContentBlock::Text(TextContent {
                text: "done".to_string(),
                text_signature: None,
            })];
        }
        msg.usage.input = 100;
        msg.usage.output = 10;
        msg.usage.total_tokens = 110;
        let _ = tx.push(AssistantMessageEvent::Done {
            reason: msg.stop_reason,
            message: msg,
        });
        rx
    }
}

// #[cfg(test)] kept despite the module-level gate: the wiring-manifest
// auto-discovery keys off it to exclude this fixture from production tools.
#[cfg(test)]
struct FakeReadTool;

#[cfg(test)]
#[async_trait]
impl AgentTool for FakeReadTool {
    fn name(&self) -> &str {
        "read"
    }

    fn description(&self) -> &str {
        "Fixed offline read fixture tool"
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": { "path": { "type": "string" } },
            "required": ["path"]
        })
    }

    fn is_read_only(&self) -> Option<bool> {
        Some(true)
    }

    async fn execute(
        &self,
        _tool_call_id: &str,
        _params: serde_json::Map<String, serde_json::Value>,
        _cancel: CancellationToken,
        _on_update: Option<AgentToolUpdateCallback>,
    ) -> Result<AgentToolResult, String> {
        Ok(AgentToolResult::text("fn fixture() { let x = 1; }\n"))
    }
}

pub(super) async fn run_sample(turns: usize) -> Sample {
    let dir = crate::TempTestDir::new("dc_micro_bench");
    let mut model = mehh_ai::faux_model();
    model.context_window = 1_000_000;
    let provider = Arc::new(BenchProvider::new(turns));
    let settings = Settings {
        auto_compact: Some(false),
        ..Default::default()
    };
    let mut session = AgentSession::new_with_trust(
        dir.path().to_path_buf(),
        model,
        provider.clone(),
        SessionManager::in_memory(dir.path()),
        settings,
        true,
    );
    session.set_tools(vec![Arc::new(FakeReadTool)]);
    let _ledger = session.enable_bench_meter();

    reset_session_counters();
    reset_loop_counters();
    let started = Instant::now();
    let _ = session
        .prompt_content_with_expand(
            mehh_ai::UserContent::Text("run microbench".to_string()),
            None,
            false,
        )
        .await
        .expect("microbench prompt succeeds");
    let wall_ms = started.elapsed().as_secs_f64() * 1000.0;
    let session_stats = snapshot_session_counters();
    let loop_stats = snapshot_loop_counters();

    Sample {
        turns,
        provider_calls: provider.provider_calls(),
        owned_calls: provider.owned_calls(),
        // `BenchProvider` never retains contexts; kept as 0 for the `tools/bench/micro.py` schema.
        retained_requests: 0,
        wall_ms,
        session: session_stats,
        loop_stats,
        measurement_points: MEASUREMENT_POINTS.iter().map(|s| s.to_string()).collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dc_micro_session_history_copy_and_growth() {
        let message = mehh_ai::Message::Assistant(AssistantMessage::empty_for_model(
            &mehh_ai::faux_model(),
        ));
        let mut history = Vec::new();
        reset_session_counters();
        super::super::prompt::extend_prompt_history(&mut history, std::slice::from_ref(&message));
        let stats = snapshot_session_counters();
        // Copying a slice into empty capacity records one copy and one growth,
        // which share the single backing allocation.
        assert_eq!((stats.explicit_clones, stats.growths, stats.allocations), (1, 1, 1));
        history.reserve(1);
        super::super::prompt::extend_prompt_history(&mut history, std::slice::from_ref(&message));
        let stats = snapshot_session_counters();
        assert_eq!((stats.explicit_clones, stats.growths, stats.allocations), (2, 1, 1));
    }

    #[tokio::test]
    async fn dc_micro_borrowed_only() {
        let sample = run_sample(10).await;
        assert_eq!(sample.provider_calls, 10);
        assert_eq!(sample.owned_calls, 0);
        // Without bench-history the loop counters are a stubbed Default,
        // so this assert would pass vacuously (0 == 0); only check it
        // when the counters are actually collected.
        #[cfg(feature = "bench-history")]
        assert_eq!(sample.loop_stats.explicit_clones, 0);
        assert!(!sample.measurement_points.is_empty());
    }

    #[tokio::test]
    #[ignore]
    async fn dc_micro_measure() {
        println!();
        for turns in [10usize, 50, 100, 200] {
            // 1 warm-up (not recorded)
            let _ = run_sample(turns).await;
            for _ in 0..7 {
                let sample = run_sample(turns).await;
                println!("MICRO_JSON:{}", serde_json::to_string(&sample).unwrap());
            }
        }
    }
}
