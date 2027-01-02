use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex, RwLock};
use tokio_util::sync::CancellationToken;
use mehh_ai::{
    now_ms, AssistantMessage, AssistantMessageEvent, ContextRef, LlmProvider,
    Message, Model, StopReason, StreamOptions, ToolCall, ToolDefinition,
    ToolResultMessage,
};
use crate::types::{
    tool_to_definition, AfterToolCallContext, AfterToolCallHook, AgentEvent,
    AgentTool, AgentToolResult, AgentToolUpdateCallback,
    BeforeToolCallContext, BeforeToolCallHook, QueueMode, ToolExecutionMode,
};

/// Default upper bound on assistant turns per `run_agent_loop` invocation.
pub const DEFAULT_MAX_AGENT_TURNS: usize = 200;

/// Opt-in (`bench-history` feature or tests) harness history copy/allocation counters.
#[cfg(any(test, feature = "bench-history"))]
pub mod history_counters {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Arc;
    use mehh_ai::Message;

    static COW_CLONES: AtomicU64 = AtomicU64::new(0);
    static EXPLICIT_CLONES: AtomicU64 = AtomicU64::new(0);
    static GROWTHS: AtomicU64 = AtomicU64::new(0);

    #[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
    pub struct HistoryCounterSnapshot {
        pub cow_clones: u64,
        pub explicit_clones: u64,
        pub growths: u64,
    }

    impl HistoryCounterSnapshot {
        pub const fn allocations(self) -> u64 {
            self.cow_clones + self.explicit_clones + self.growths
        }
    }

    #[cfg(test)]
    thread_local! {
        static LOCAL_COW_CLONES: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
        static LOCAL_EXPLICIT_CLONES: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
        static LOCAL_GROWTHS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    }

    pub fn reset() {
        COW_CLONES.store(0, Ordering::Relaxed);
        EXPLICIT_CLONES.store(0, Ordering::Relaxed);
        GROWTHS.store(0, Ordering::Relaxed);
    }

    #[cfg(test)]
    pub fn reset_local() {
        LOCAL_COW_CLONES.with(|c| c.set(0));
        LOCAL_EXPLICIT_CLONES.with(|c| c.set(0));
        LOCAL_GROWTHS.with(|c| c.set(0));
    }

    pub fn snapshot() -> HistoryCounterSnapshot {
        HistoryCounterSnapshot {
            cow_clones: COW_CLONES.load(Ordering::Relaxed),
            explicit_clones: EXPLICIT_CLONES.load(Ordering::Relaxed),
            growths: GROWTHS.load(Ordering::Relaxed),
        }
    }

    #[cfg(test)]
    pub fn local_snapshot() -> HistoryCounterSnapshot {
        HistoryCounterSnapshot {
            cow_clones: LOCAL_COW_CLONES.with(|c| c.get()),
            explicit_clones: LOCAL_EXPLICIT_CLONES.with(|c| c.get()),
            growths: LOCAL_GROWTHS.with(|c| c.get()),
        }
    }

    pub fn make_mut_counted(arc: &mut Arc<Vec<Message>>) -> &mut Vec<Message> {
        if Arc::strong_count(arc) > 1 && !arc.is_empty() {
            COW_CLONES.fetch_add(1, Ordering::Relaxed);
            #[cfg(test)]
            LOCAL_COW_CLONES.with(|c| c.set(c.get() + 1));
        }
        Arc::make_mut(arc)
    }

    pub fn push_counted(vec: &mut Vec<Message>, item: Message) {
        let cap_before = vec.capacity();
        vec.push(item);
        if vec.capacity() > cap_before {
            GROWTHS.fetch_add(1, Ordering::Relaxed);
            #[cfg(test)]
            LOCAL_GROWTHS.with(|c| c.set(c.get() + 1));
        }
    }

    pub fn clone_vec_counted(vec: &[Message]) -> Vec<Message> {
        if !vec.is_empty() {
            EXPLICIT_CLONES.fetch_add(1, Ordering::Relaxed);
            #[cfg(test)]
            LOCAL_EXPLICIT_CLONES.with(|c| c.set(c.get() + 1));
        }
        vec.to_vec()
    }
}

#[inline]
fn make_mut_current(arc: &mut Arc<Vec<Message>>) -> &mut Vec<Message> {
    #[cfg(any(test, feature = "bench-history"))]
    {
        history_counters::make_mut_counted(arc)
    }
    #[cfg(not(any(test, feature = "bench-history")))]
    {
        Arc::make_mut(arc)
    }
}

#[inline]
fn push_msg(vec: &mut Vec<Message>, msg: Message) {
    #[cfg(any(test, feature = "bench-history"))]
    {
        history_counters::push_counted(vec, msg);
    }
    #[cfg(not(any(test, feature = "bench-history")))]
    {
        vec.push(msg);
    }
}

#[inline]
fn clone_new_for_agent_end(vec: &[Message]) -> Vec<Message> {
    #[cfg(any(test, feature = "bench-history"))]
    {
        history_counters::clone_vec_counted(vec)
    }
    #[cfg(not(any(test, feature = "bench-history")))]
    {
        vec.to_vec()
    }
}

/// Maximum number of consecutive turns whose tool-call response was truncated
/// at the output token limit. Retrying such a turn re-sends a strictly larger
/// context, so without a bound the loop can spin up to `max_turns` times.
const MAX_CONSECUTIVE_TRUNCATED_TURNS: usize = 2;

/// Maximum number of consecutive `pause_turn` continuations with no local tool calls.
const MAX_CONSECUTIVE_PAUSE_TURNS: usize = 8;

/// Shared thread-safe handle to dynamic tools list.
pub type DynamicToolsList = Arc<RwLock<Vec<Arc<dyn AgentTool>>>>;

#[derive(Clone)]
pub struct AgentLoopConfig {
    pub model: Model,
    pub provider: Arc<dyn LlmProvider>,
    pub stream_options: StreamOptions,
    pub system_prompt: Option<String>,
    pub tools: Vec<Arc<dyn AgentTool>>,
    pub cached_tool_defs: Option<Arc<[ToolDefinition]>>,
    pub dynamic_tools: Option<DynamicToolsList>,
    pub max_turns: Option<usize>,
    pub steering_queue: Arc<Mutex<MessageQueue>>,
    pub follow_up_queue: Arc<Mutex<MessageQueue>>,
    pub steering_mode: QueueMode,
    pub follow_up_mode: QueueMode,
    pub before_tool_call: Option<BeforeToolCallHook>,
    pub can_speculate_tool_call: Option<crate::types::CanSpeculateHook>,
    pub after_tool_call: Option<AfterToolCallHook>,
    pub prepare_request: Option<crate::types::PrepareRequestHook>,
    pub prepare_next_turn: Option<crate::types::PrepareNextTurnHook>,
    pub transform_context: Option<crate::types::TransformContextHook>,
    pub finish_turn: Option<crate::types::FinishTurnHook>,
    pub cancel: CancellationToken,
    pub read_limits: Arc<crate::scheduling::ReadLimits>,
}

impl AgentLoopConfig {
    pub fn new(model: Model, provider: Arc<dyn LlmProvider>) -> Self {
        Self {
            model,
            provider,
            stream_options: StreamOptions::default(),
            system_prompt: None,
            tools: Vec::new(),
            cached_tool_defs: None,
            dynamic_tools: None,
            max_turns: Some(DEFAULT_MAX_AGENT_TURNS),
            steering_queue: Arc::new(Mutex::new(MessageQueue::default())),
            follow_up_queue: Arc::new(Mutex::new(MessageQueue::default())),
            steering_mode: QueueMode::OneAtATime,
            follow_up_mode: QueueMode::OneAtATime,
            before_tool_call: None,
            can_speculate_tool_call: None,
            after_tool_call: None,
            prepare_request: None,
            prepare_next_turn: None,
            transform_context: None,
            finish_turn: None,
            cancel: CancellationToken::new(),
            read_limits: crate::scheduling::shared_read_limits(),
        }
    }
}

fn resolve_tools(config: &AgentLoopConfig) -> Vec<Arc<dyn AgentTool>> {
    let mut tools = config.tools.clone();
    if let Some(ref dynamic_lock) = config.dynamic_tools {
        let dyn_guard = mehh_ai::read_recover(dynamic_lock);
        if dyn_guard.is_empty() {
            return tools;
        }
        let mut names: HashSet<&str> = config.tools.iter().map(|t| t.name()).collect();
        for tool in dyn_guard.iter() {
            if names.insert(tool.name()) {
                tools.push(Arc::clone(tool));
            }
        }
    }
    tools
}

#[derive(Clone, Debug)]
pub struct QueuedMessage {
    pub id: u64,
    pub message: Message,
    pub label: String,
    pub attachments: usize,
}

#[derive(Default, Debug)]
pub struct MessageQueue(VecDeque<QueuedMessage>);

impl MessageQueue {
    pub fn push_back(&mut self, message: Message) {
        self.enqueue(message, String::new(), 0);
    }

    pub fn enqueue(&mut self, message: Message, label: String, attachments: usize) {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let id = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.0.push_back(QueuedMessage { id, message, label, attachments });
    }

    pub fn cancel(&mut self, id: u64) -> bool {
        self.0.iter().position(|m| m.id == id).and_then(|i| self.0.remove(i)).is_some()
    }

    pub fn entries(&self) -> impl Iterator<Item = &QueuedMessage> { self.0.iter() }
    pub fn iter(&self) -> impl Iterator<Item = &Message> { self.0.iter().map(|m| &m.message) }
    pub fn pop_back(&mut self) -> Option<Message> { self.0.pop_back().map(|m| m.message) }
    pub fn clear(&mut self) { self.0.clear(); }
    pub fn len(&self) -> usize { self.0.len() }
    pub fn is_empty(&self) -> bool { self.0.is_empty() }
}

fn drain_queue(queue: &Mutex<MessageQueue>, mode: QueueMode) -> Vec<QueuedMessage> {
    let mut q = mehh_ai::lock_recover(queue);
    match mode {
        QueueMode::All => q.0.drain(..).collect(),
        QueueMode::OneAtATime => q.0.pop_front().into_iter().collect(),
    }
}

#[derive(Clone)]
enum PendingSource {
    Steering(u64, String, usize),
    FollowUp(u64, String, usize),
    HarnessGate(Option<std::sync::Arc<std::sync::atomic::AtomicBool>>),
}

fn restore_pending_messages(
    pending_messages: &mut Vec<(PendingSource, Message)>,
    steering_queue: &Mutex<MessageQueue>,
    follow_up_queue: &Mutex<MessageQueue>,
) {
    for (source, msg) in pending_messages.drain(..).rev() {
        let (queue, id, label, attachments) = match source {
            PendingSource::Steering(id, label, attachments) => (steering_queue, id, label, attachments),
            PendingSource::FollowUp(id, label, attachments) => (follow_up_queue, id, label, attachments),
            PendingSource::HarnessGate(_) => continue,
        };
        mehh_ai::lock_recover(queue).0.push_front(QueuedMessage { id, message: msg, label, attachments });
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal loop helper forwarding message buffers, error state, hooks, and emitter"
)]
async fn finish_loop_with_synthetic_error(
    current_messages: &mut Arc<Vec<Message>>,
    new_messages: &mut Vec<Message>,
    error_msg: AssistantMessage,
    tool_results: Vec<ToolResultMessage>,
    turns_completed: usize,
    config: &AgentLoopConfig,
    on_event: &Option<Arc<dyn Fn(AgentEvent) + Send + Sync>>,
    replace_trailing_assistant: bool,
) -> Vec<Message> {
    let emit = |event: AgentEvent| {
        if let Some(ref cb) = on_event {
            cb(event);
        }
    };
    if replace_trailing_assistant
        && matches!(current_messages.last(), Some(Message::Assistant(_)))
    {
        // The trailing pause_turn assistant is already persisted; appending a
        // second consecutive assistant message is rejected by strict providers.
        let trailing = current_messages.last().cloned();
        let msgs = make_mut_current(current_messages);
        if let Some(Message::Assistant(slot)) = msgs.last_mut() {
            *slot = error_msg.clone();
        }
        // Mirror the tail_replacement sync guard: only rewrite new_messages
        // when its tail is still the same message we just replaced.
        if new_messages.last().is_some_and(|n| Some(n) == trailing.as_ref()) {
            if let Some(Message::Assistant(slot)) = new_messages.last_mut() {
                *slot = error_msg.clone();
            }
        }
        emit(AgentEvent::MessageEnd {
            message: Message::Assistant(error_msg.clone()),
        });
    } else {
        push_msg(
            make_mut_current(current_messages),
            Message::Assistant(error_msg.clone()),
        );
        push_msg(new_messages, Message::Assistant(error_msg.clone()));
        emit(AgentEvent::MessageStart {
            message: Message::Assistant(error_msg.clone()),
        });
        emit(AgentEvent::MessageEnd {
            message: Message::Assistant(error_msg.clone()),
        });
    }
    if let Some(ref hook) = config.finish_turn {
        let turn_ctx = crate::types::AgentTurnContext {
            turn_index: turns_completed,
            messages: Arc::clone(current_messages),
            assistant_message: error_msg.clone(),
            tool_results: tool_results.clone(),
        };
        let _ = hook(turn_ctx, config.cancel.clone()).await;
    }
    emit(AgentEvent::TurnEnd {
        message: error_msg,
        tool_results,
    });
    if on_event.is_some() {
        emit(AgentEvent::AgentEnd {
            messages: clone_new_for_agent_end(new_messages),
        });
    }
    std::mem::take(new_messages)
}

pub async fn run_agent_loop(
    prompts: Vec<Message>,
    history: Vec<Message>,
    config: AgentLoopConfig,
    on_event: Option<Arc<dyn Fn(AgentEvent) + Send + Sync>>,
) -> Vec<Message> {
    let emit = |event: AgentEvent| {
        if let Some(ref cb) = on_event {
            cb(event);
        }
    };

    // A caller-supplied cache is only trusted when its names line up
    // positionally with `config.tools`; a same-length tool swap with a stale
    // cache would otherwise send the old schemas to the model. Contract:
    // same-name tools are assumed to carry the same schema — callers that
    // change a tool's schema must also refresh/drop `cached_tool_defs`.
    let cache_matches = |defs: &[ToolDefinition]| {
        defs.len() == config.tools.len()
            && defs
                .iter()
                .zip(config.tools.iter())
                .all(|(d, t)| d.name == t.name())
    };
    let static_tool_defs: Arc<[ToolDefinition]> = match &config.cached_tool_defs {
        Some(defs) if cache_matches(defs) => Arc::clone(defs),
        _ => config
            .tools
            .iter()
            .map(|t| tool_to_definition(t.as_ref()))
            .collect::<Vec<_>>()
            .into(),
    };

    let mut current_messages = Arc::new(history);
    let mut new_messages: Vec<Message> = Vec::new();
    let mut turns_completed: usize = 0;
    let mut current_model = config.model.clone();
    let mut current_provider = config.provider.clone();
    let mut current_api_key = config.stream_options.api_key.clone();
    let mut current_thinking_level = config.stream_options.reasoning;

    emit(AgentEvent::AgentStart);
    if config.max_turns == Some(0) || config.cancel.is_cancelled() {
        for prompt in prompts {
            emit(AgentEvent::MessageStart {
                message: prompt.clone(),
            });
            emit(AgentEvent::MessageEnd {
                message: prompt.clone(),
            });
            push_msg(&mut new_messages, prompt);
        }
        if on_event.is_some() {
            emit(AgentEvent::AgentEnd {
                messages: clone_new_for_agent_end(&new_messages),
            });
        }
        return new_messages;
    }

    emit(AgentEvent::TurnStart);
    let mut turn_open = true;

    for prompt in prompts {
        emit(AgentEvent::MessageStart {
            message: prompt.clone(),
        });
        emit(AgentEvent::MessageEnd {
            message: prompt.clone(),
        });
        push_msg(make_mut_current(&mut current_messages), prompt.clone());
        push_msg(&mut new_messages, prompt);
    }

    let mut pending_messages: Vec<(PendingSource, Message)> =
        drain_queue(&config.steering_queue, config.steering_mode)
            .into_iter()
            .map(|m| (PendingSource::Steering(m.id, m.label, m.attachments), m.message))
            .collect();
    let mut last_completed_turn: Option<crate::types::AgentTurnContext> = None;
    let mut consecutive_truncated_turns: usize = 0;
    let mut consecutive_pause_turns: usize = 0;

    'outer: loop {
        let mut has_more_tool_calls = true;

        while has_more_tool_calls || !pending_messages.is_empty() {
            if config.cancel.is_cancelled()
                || config.max_turns.is_some_and(|cap| turns_completed >= cap)
            {
                break 'outer;
            }

            let mut prepared_tools: Option<Vec<Arc<dyn AgentTool>>> = None;
            if let Some(turn_ctx) = last_completed_turn.take() {
                if let Some(ref hook) = config.prepare_next_turn {
                    let update = hook(turn_ctx, config.cancel.clone()).await;
                    if config.cancel.is_cancelled() {
                        break 'outer;
                    }
                    if let Some(update) = update {
                        if let Some(ctx) = update.context {
                            current_messages = ctx.messages;
                            if ctx.tools.is_some() {
                                prepared_tools = ctx.tools;
                            }
                        }
                        if let Some(msgs) = update.messages {
                            if !msgs.is_empty() {
                                let msgs_mut = make_mut_current(&mut current_messages);
                                for msg in msgs {
                                    emit(AgentEvent::MessageStart {
                                        message: msg.clone(),
                                    });
                                    emit(AgentEvent::MessageEnd {
                                        message: msg.clone(),
                                    });
                                    push_msg(msgs_mut, msg.clone());
                                    push_msg(&mut new_messages, msg);
                                }
                            }
                        }
                        if let Some(m) = update.model {
                            current_model = m;
                        }
                        if let Some(p) = update.provider {
                            current_provider = p;
                        }
                        if let Some(ak) = update.api_key {
                            current_api_key = ak;
                        }
                        if let Some(tl) = update.thinking_level {
                            current_thinking_level = tl;
                        }
                    }
                }

                if pending_messages.is_empty()
                    || config.steering_mode == crate::types::QueueMode::All
                {
                    let extra_steering = drain_queue(&config.steering_queue, config.steering_mode);
                    pending_messages.extend(
                        extra_steering
                            .into_iter()
                            .map(|m| (PendingSource::Steering(m.id, m.label, m.attachments), m.message)),
                    );
                }
            }

            // Input may have arrived during prepare_next_turn. A gate is never
            // queued with user input, even in OneAtATime mode.
            if matches!(pending_messages.first(), Some((PendingSource::HarnessGate(_), _))) {
                let steering = drain_queue(&config.steering_queue, config.steering_mode);
                pending_messages.extend(steering.into_iter().map(|m| (PendingSource::Steering(m.id, m.label, m.attachments), m.message)));
                if pending_messages.len() == 1 {
                    let follow = drain_queue(&config.follow_up_queue, config.follow_up_mode);
                    pending_messages.extend(follow.into_iter().map(|m| (PendingSource::FollowUp(m.id, m.label, m.attachments), m.message)));
                }
                if pending_messages.len() > 1 {
                    pending_messages.remove(0);
                }
            }
            let mut pending_gate_consumed: Option<std::sync::Arc<std::sync::atomic::AtomicBool>> =
                None;
            let mut drained_user_messages: Vec<(PendingSource, Message)> = Vec::new();
            let mut drained_emit_messages: Vec<Message> = Vec::new();
            let drained_new_len = new_messages.len();
            if !pending_messages.is_empty() {
                let msgs_mut = make_mut_current(&mut current_messages);
                for (source, msg) in pending_messages.drain(..) {
                    let is_gate = match source {
                        PendingSource::HarnessGate(ref consumed) => {
                            pending_gate_consumed = consumed.clone();
                            true
                        }
                        PendingSource::Steering(..) | PendingSource::FollowUp(..) => false,
                    };
                    drained_emit_messages.push(msg.clone());
                    push_msg(msgs_mut, msg.clone());
                    if !is_gate {
                        push_msg(&mut new_messages, msg.clone());
                        drained_user_messages.push((source, msg));
                    }
                }
            }

            if let Some(ref hook) = config.transform_context {
                let owned = std::mem::take(make_mut_current(&mut current_messages));
                current_messages = Arc::new(hook(owned, config.cancel.clone()).await);
                if config.cancel.is_cancelled() {
                    new_messages.truncate(drained_new_len);
                    restore_pending_messages(
                        &mut drained_user_messages,
                        &config.steering_queue,
                        &config.follow_up_queue,
                    );
                    break 'outer;
                }
            }

            let mut tools_overridden = prepared_tools.is_some();
            let mut active_tools = prepared_tools.unwrap_or_else(|| resolve_tools(&config));

            if let Some(ref hook) = config.prepare_request {
                let req_ctx = crate::types::PrepareRequestContext {
                    context: crate::types::AgentContext {
                        messages: Arc::clone(&current_messages),
                        tools: Some(active_tools.clone()),
                    },
                    model: current_model.clone(),
                    thinking_level: current_thinking_level,
                };
                if let Some(update) = hook(req_ctx, config.cancel.clone()).await {
                    if let Some(ctx) = update.context {
                        let len = current_messages.len();
                        if len > 0
                            && ctx.messages.len() == len
                            && !new_messages.is_empty()
                            && new_messages.last() == current_messages.last()
                            && current_messages.last() != ctx.messages.last()
                            && current_messages[..len - 1] == ctx.messages[..len - 1]
                        {
                            if let (Some(dst), Some(src)) =
                                (new_messages.last_mut(), ctx.messages.last())
                            {
                                *dst = src.clone();
                            }
                        }
                        current_messages = ctx.messages;
                        if let Some(tools) = ctx.tools {
                            active_tools = tools;
                            tools_overridden = true;
                        }
                    }
                    // Apply tail_replacement even when context is also set;
                    // silently dropping it (old `else if`) diverged the
                    // persisted history from the hook's intent.
                    if let Some(tail_msg) = update.tail_replacement {
                        let messages = make_mut_current(&mut current_messages);
                        if let Some(last_cur) = messages.last_mut() {
                            let sync_new = new_messages.last().is_some_and(|n| n == last_cur);
                            *last_cur = tail_msg.clone();
                            if sync_new {
                                if let Some(last_new) = new_messages.last_mut() {
                                    *last_new = tail_msg;
                                }
                            }
                        }
                    }
                    if let Some(m) = update.model {
                        current_model = m;
                    }
                    if let Some(p) = update.provider {
                        current_provider = p;
                    }
                    if let Some(ak) = update.api_key {
                        current_api_key = ak;
                    }
                    if let Some(tl) = update.thinking_level {
                        current_thinking_level = tl;
                    }
                }
            }

            if config.cancel.is_cancelled() {
                new_messages.truncate(drained_new_len);
                restore_pending_messages(
                    &mut drained_user_messages,
                    &config.steering_queue,
                    &config.follow_up_queue,
                );
                break 'outer;
            }
            // Refresh drained clones through transform_context/prepare_request:
            // listeners must see the messages actually sent to the model, not
            // the pre-hook copies captured at drain time.
            let drained_emit_messages = {
                let count = drained_emit_messages.len();
                let same_kind = |a: &Message, b: &Message| {
                    matches!(
                        (a, b),
                        (Message::System(_), Message::System(_))
                            | (Message::User(_), Message::User(_))
                            | (Message::Assistant(_), Message::Assistant(_))
                            | (Message::ToolResult(_), Message::ToolResult(_))
                    )
                };
                let timestamp_of = |m: &Message| match m {
                    Message::System(s) => s.timestamp,
                    Message::User(u) => u.timestamp,
                    Message::Assistant(a) => a.timestamp,
                    Message::ToolResult(t) => t.timestamp,
                };
                // Positional tail alignment is only trusted when variants line
                // up and timestamps match; the final position may differ in
                // timestamp because tail_replacement legitimately creates a
                // fresh message for the tail.
                let aligned = count > 0
                    && current_messages.len() >= count
                    && current_messages[current_messages.len() - count..]
                        .iter()
                        .zip(drained_emit_messages.iter())
                        .enumerate()
                        .all(|(idx, (cur, drained))| {
                            same_kind(cur, drained)
                                && (timestamp_of(cur) == timestamp_of(drained)
                                    || idx + 1 == count)
                        });
                if aligned {
                    current_messages[current_messages.len() - count..].to_vec()
                } else {
                    drained_emit_messages
                }
            };
            for msg in drained_emit_messages {
                emit(AgentEvent::MessageStart {
                    message: msg.clone(),
                });
                emit(AgentEvent::MessageEnd { message: msg });
            }
            drained_user_messages.clear();
            if let Some(flag) = pending_gate_consumed.take() {
                flag.store(true, std::sync::atomic::Ordering::Release);
            }

            let (assistant_message, mut spec_pool) = stream_assistant_response(
                StreamRequest {
                    messages: &current_messages,
                    tools: &active_tools,
                    static_tool_defs: (!tools_overridden).then_some(&*static_tool_defs),
                    model: &current_model,
                    provider: &current_provider,
                    api_key: current_api_key.as_deref(),
                    thinking_level: current_thinking_level,
                },
                &config,
                &on_event,
            )
            .await;
            turns_completed += 1;

            push_msg(
                make_mut_current(&mut current_messages),
                Message::Assistant(assistant_message.clone()),
            );
            push_msg(&mut new_messages, Message::Assistant(assistant_message.clone()));

            if assistant_message.stop_reason.is_terminal_failure() {
                if let Some(ref hook) = config.finish_turn {
                    let turn_ctx = crate::types::AgentTurnContext {
                        turn_index: turns_completed,
                        messages: Arc::clone(&current_messages),
                        assistant_message: assistant_message.clone(),
                        tool_results: Vec::new(),
                    };
                    let _ = hook(turn_ctx, config.cancel.clone()).await;
                }
                emit(AgentEvent::TurnEnd {
                    message: assistant_message,
                    tool_results: Vec::new(),
                });
                if on_event.is_some() {
                    emit(AgentEvent::AgentEnd {
                        messages: clone_new_for_agent_end(&new_messages),
                    });
                }
                return new_messages;
            }

            let tool_calls = assistant_message.tool_calls();
            let mut tool_results: Vec<ToolResultMessage> = Vec::new();
            has_more_tool_calls = false;

            let is_truncated_tool_turn =
                !tool_calls.is_empty() && assistant_message.stop_reason == StopReason::Length;
            if is_truncated_tool_turn {
                consecutive_truncated_turns += 1;
            } else {
                consecutive_truncated_turns = 0;
            }

            if !tool_calls.is_empty() {
                consecutive_pause_turns = 0;
                if is_truncated_tool_turn {
                    let batch = fail_truncated_tool_calls(&tool_calls, &on_event);
                    let msgs_mut = make_mut_current(&mut current_messages);
                    for tr in &batch {
                        push_msg(msgs_mut, Message::ToolResult(tr.clone()));
                        push_msg(&mut new_messages, Message::ToolResult(tr.clone()));
                    }
                    tool_results.extend(batch);

                    if consecutive_truncated_turns >= MAX_CONSECUTIVE_TRUNCATED_TURNS {
                        let mut error_msg = AssistantMessage::empty_for_model(&current_model);
                        error_msg.stop_reason = StopReason::Error;
                        error_msg.error_message = Some(format!(
                            "Tool call arguments were truncated {consecutive_truncated_turns} consecutive times at the output token limit; stopping to avoid an unbounded retry loop."
                        ));
                        return finish_loop_with_synthetic_error(
                            &mut current_messages,
                            &mut new_messages,
                            error_msg,
                            tool_results,
                            turns_completed,
                            &config,
                            &on_event,
                            false,
                        )
                        .await;
                    }

                    has_more_tool_calls = true;
                } else {
                    let spec_opt = (assistant_message.stop_reason == StopReason::ToolUse)
                        .then_some(&mut spec_pool);
                    let (batch, terminate) = execute_tool_calls(
                        &assistant_message,
                        &tool_calls,
                        &active_tools,
                        (!tools_overridden).then_some(&*static_tool_defs),
                        &current_messages,
                        &config,
                        &on_event,
                        spec_opt,
                    )
                    .await;
                    drop(spec_pool);
                    let msgs_mut = make_mut_current(&mut current_messages);
                    for tr in &batch {
                        push_msg(msgs_mut, Message::ToolResult(tr.clone()));
                        push_msg(&mut new_messages, Message::ToolResult(tr.clone()));
                    }
                    tool_results.extend(batch);
                    has_more_tool_calls = !terminate;
                }
            } else if assistant_message.stop_reason == StopReason::PauseTurn {
                consecutive_pause_turns += 1;
                if consecutive_pause_turns > MAX_CONSECUTIVE_PAUSE_TURNS {
                    let mut error_msg = AssistantMessage::empty_for_model(&current_model);
                    error_msg.stop_reason = StopReason::Error;
                    error_msg.error_message = Some(format!(
                        "Provider returned pause_turn {consecutive_pause_turns} consecutive times without tool execution; stopping to avoid an unbounded loop."
                    ));
                    return finish_loop_with_synthetic_error(
                        &mut current_messages,
                        &mut new_messages,
                        error_msg,
                        tool_results,
                        turns_completed,
                        &config,
                        &on_event,
                        true,
                    )
                    .await;
                }
                has_more_tool_calls = true;
            } else {
                consecutive_pause_turns = 0;
            }

            let mut finish_decision = None;
            if let Some(ref hook) = config.finish_turn {
                let turn_ctx = crate::types::AgentTurnContext {
                    turn_index: turns_completed,
                    messages: Arc::clone(&current_messages),
                    assistant_message: assistant_message.clone(),
                    tool_results: tool_results.clone(),
                };
                finish_decision = hook(turn_ctx, config.cancel.clone()).await;
            }

            emit(AgentEvent::TurnEnd {
                message: assistant_message.clone(),
                tool_results: tool_results.clone(),
            });
            turn_open = false;

            let mut injection = None;
            let mut inject_consumed = None;
            if let Some(decision) = finish_decision {
                match decision.action {
                    crate::types::TurnAction::End => break 'outer,
                    crate::types::TurnAction::Continue => {
                        injection = decision.inject_message;
                        inject_consumed = decision.inject_consumed;
                        has_more_tool_calls |= injection.is_none();
                    }
                }
            }

            if config.cancel.is_cancelled()
                || config.max_turns.is_some_and(|cap| turns_completed >= cap)
            {
                break 'outer;
            }

            if config.prepare_next_turn.is_some() {
                last_completed_turn = Some(crate::types::AgentTurnContext {
                    turn_index: turns_completed,
                    messages: Arc::clone(&current_messages),
                    assistant_message: assistant_message.clone(),
                    tool_results: tool_results.clone(),
                });
            }

            pending_messages = drain_queue(&config.steering_queue, config.steering_mode)
                .into_iter()
                .map(|m| (PendingSource::Steering(m.id, m.label, m.attachments), m.message))
                .collect();

            if let Some(msg) = injection {
                if pending_messages.is_empty() && mehh_ai::lock_recover(&config.follow_up_queue).is_empty() {
                    pending_messages.push((PendingSource::HarnessGate(inject_consumed), msg));
                }
            }
            if (has_more_tool_calls || !pending_messages.is_empty())
                && !config.cancel.is_cancelled()
            {
                emit(AgentEvent::TurnStart);
                turn_open = true;
            }
        }

        let follow_up_messages: Vec<QueuedMessage> = drain_queue(&config.follow_up_queue, config.follow_up_mode);

        if !follow_up_messages.is_empty() {
            pending_messages = follow_up_messages
                .into_iter()
                .map(|m| (PendingSource::FollowUp(m.id, m.label, m.attachments), m.message))
                .collect();
            if config.cancel.is_cancelled() {
                break 'outer;
            }
            emit(AgentEvent::TurnStart);
            turn_open = true;
            continue 'outer;
        }

        break 'outer;
    }

    restore_pending_messages(
        &mut pending_messages,
        &config.steering_queue,
        &config.follow_up_queue,
    );

    if turn_open {
        let mut empty_msg = AssistantMessage::empty_for_model(&current_model);
        empty_msg.stop_reason = if config.cancel.is_cancelled() {
            StopReason::Aborted
        } else {
            StopReason::Stop
        };
        emit(AgentEvent::TurnEnd {
            message: empty_msg,
            tool_results: Vec::new(),
        });
    }

    if on_event.is_some() {
        emit(AgentEvent::AgentEnd {
            messages: clone_new_for_agent_end(&new_messages),
        });
    }

    new_messages
}

const MAX_SPECULATIVE_TASKS: usize = 4;

type SpeculativeFuture = futures::future::BoxFuture<'static, (Result<AgentToolResult, String>, u64)>;
type SpeculativeMeta = (
    String,
    serde_json::Map<String, serde_json::Value>,
    crate::types::SpeculativeApproval,
    CancellationToken,
);

enum SpeculativeOutcome {
    Ready((Result<AgentToolResult, String>, u64)),
    Pending(SpeculativeFuture),
}

struct SpeculativeEntry {
    approval: crate::types::SpeculativeApproval,
    cancel: CancellationToken,
    consumed: bool,
    outcome: SpeculativeOutcome,
}

impl Drop for SpeculativeEntry {
    fn drop(&mut self) {
        if !self.consumed {
            self.cancel.cancel();
        }
    }
}

struct SpeculativePool {
    cancel: CancellationToken,
    metas: HashMap<String, SpeculativeMeta>,
    in_flight: Vec<(String, SpeculativeFuture)>,
    ready: HashMap<String, (Result<AgentToolResult, String>, u64)>,
    seen_sequential_barrier: bool,
}

impl SpeculativePool {
    fn new(parent_cancel: &CancellationToken) -> Self {
        Self {
            cancel: parent_cancel.child_token(),
            metas: HashMap::new(),
            in_flight: Vec::new(),
            ready: HashMap::new(),
            seen_sequential_barrier: false,
        }
    }

    fn poll_in_flight(&mut self, cx: &mut std::task::Context<'_>) {
        let mut i = 0;
        while i < self.in_flight.len() {
            match self.in_flight[i].1.as_mut().poll(cx) {
                std::task::Poll::Ready(res) => {
                    let (id, _) = self.in_flight.swap_remove(i);
                    self.ready.insert(id, res);
                }
                std::task::Poll::Pending => {
                    i += 1;
                }
            }
        }
    }

    fn cancel_all(&mut self) {
        self.cancel.cancel();
        self.in_flight.clear();
        self.ready.clear();
        self.metas.clear();
    }

    /// Drop speculative work that cannot be consumed by `tool_calls`.
    /// Unpopped futures are never polled again, so retaining one would
    /// hold its `ReadLimits` permit indefinitely and can deadlock a later
    /// fresh execution waiting on `acquire_owned`.
    fn retain_for(&mut self, tool_calls: &[ToolCall]) {
        let mut counts: HashMap<&str, usize> = HashMap::new();
        for tc in tool_calls {
            *counts.entry(tc.id.as_str()).or_insert(0) += 1;
        }
        let keep: HashMap<&str, (&str, &serde_json::Map<String, serde_json::Value>)> =
            tool_calls
                .iter()
                .filter(|tc| counts.get(tc.id.as_str()) == Some(&1))
                .map(|tc| (tc.id.as_str(), (tc.name.as_str(), &tc.arguments)))
                .collect();
        let mut any_dropped = false;
        self.metas.retain(|id, (name, arguments, _approval, cancel)| {
            let matched = keep
                .get(id.as_str())
                .is_some_and(|(n, a)| *n == name.as_str() && *a == arguments);
            if !matched {
                cancel.cancel();
                any_dropped = true;
            }
            matched
        });
        if any_dropped {
            self.in_flight.retain(|(id, _)| self.metas.contains_key(id));
            self.ready.retain(|id, _| self.metas.contains_key(id));
        }
    }

    /// Drop every remaining speculative future (freeing its permit).
    /// Used before sequential execution, where later futures would sit
    /// unpolled while the current call may block acquiring a permit.
    fn discard_all(&mut self) {
        for (_name, _args, _approval, cancel) in self.metas.values() {
            cancel.cancel();
        }
        self.in_flight.clear();
        self.ready.clear();
        self.metas.clear();
    }
}

impl Drop for SpeculativePool {
    fn drop(&mut self) {
        self.cancel_all();
    }
}

fn find_tool_def<'a>(
    tool: &Arc<dyn AgentTool>,
    tool_idx: usize,
    static_tool_defs: Option<&'a [ToolDefinition]>,
    owned: &'a mut Option<ToolDefinition>,
) -> &'a ToolDefinition {
    match static_tool_defs.and_then(|defs| {
        defs.get(tool_idx)
            .filter(|d| d.name == tool.name())
            .or_else(|| defs.iter().find(|d| d.name == tool.name()))
    }) {
        Some(d) => d,
        None => owned.insert(tool_to_definition(tool.as_ref())),
    }
}

/// Validated (coerced, inspected-target-stripped) args used for every
/// scheduling decision, so spawn-time batching and execute-time batching
/// cannot diverge on raw-vs-validated argument shapes.
fn validated_scheduling_args(
    tc: &ToolCall,
    tool: &Arc<dyn AgentTool>,
    tool_idx: usize,
    static_tool_defs: Option<&[ToolDefinition]>,
) -> Option<serde_json::Map<String, serde_json::Value>> {
    let mut owned_def = None;
    let tool_def = find_tool_def(tool, tool_idx, static_tool_defs, &mut owned_def);
    let mut validated = mehh_ai::validation::validate_tool_arguments(tool_def, tc).ok()?;
    crate::types::strip_inspected_target_args(&mut validated);
    Some(validated)
}

fn maybe_spawn_speculative(
    pool: &mut SpeculativePool,
    tc: &ToolCall,
    tools: &[Arc<dyn AgentTool>],
    static_tool_defs: Option<&[ToolDefinition]>,
    config: &AgentLoopConfig,
) {
    if pool.seen_sequential_barrier {
        return;
    }
    let Some((tool_idx, tool)) = tools.iter().enumerate().find(|(_, t)| t.name() == tc.name) else {
        pool.seen_sequential_barrier = true;
        return;
    };
    if tool.is_read_only() != Some(true) {
        pool.seen_sequential_barrier = true;
        return;
    }
    let validated_args = if tc.arguments_error.is_none() {
        validated_scheduling_args(tc, tool, tool_idx, static_tool_defs)
    } else {
        None
    };
    let sched_policy = match validated_args.as_ref() {
        Some(args) => tool.scheduling_policy(args),
        None => tool.scheduling_policy(&tc.arguments),
    };
    if sched_policy.mode == ToolExecutionMode::Sequential {
        pool.seen_sequential_barrier = true;
        return;
    }
    if pool.metas.len() >= MAX_SPECULATIVE_TASKS
        || pool.metas.contains_key(&tc.id)
        || tc.arguments_error.is_some()
        || !tool.is_speculatable()
    {
        return;
    }
    let Some(mut validated_args) = validated_args else {
        return;
    };
    if tool.is_safe_for_auto_approve(&validated_args) != Some(true) {
        return;
    }

    let approval = if let Some(ref hook) = config.can_speculate_tool_call {
        match hook(tc, &validated_args) {
            Some(a) => a,
            None => return,
        }
    } else if config.before_tool_call.is_some() {
        return;
    } else {
        crate::types::SpeculativeApproval::default()
    };

    let Ok(spec_permit) = config
        .read_limits
        .try_acquire_owned(&sched_policy.concurrency_bucket)
    else {
        return;
    };

    crate::types::bind_inspected_target_args(
        &mut validated_args,
        approval.approved_path.clone(),
        approval.approved_paths.clone(),
    );

    let tool_owned = Arc::clone(tool);
    let id_owned = tc.id.clone();
    let spec_cancel = pool.cancel.child_token();
    let spec_cancel_meta = spec_cancel.clone();
    let fut: futures::future::BoxFuture<'static, (Result<AgentToolResult, String>, u64)> =
        Box::pin(async move {
            let _spec_permit = spec_permit;
            let start = std::time::Instant::now();
            let res = tool_owned
                .execute(&id_owned, validated_args, spec_cancel, None)
                .await;
            let dur = start.elapsed().as_millis() as u64;
            (res, dur)
        });

    pool.metas.insert(
        tc.id.clone(),
        (
            tc.name.clone(),
            tc.arguments.clone(),
            approval,
            spec_cancel_meta,
        ),
    );
    pool.in_flight.push((tc.id.clone(), fut));
}

fn pop_matching_speculative(
    pool: Option<&mut SpeculativePool>,
    tc: &ToolCall,
) -> Option<SpeculativeEntry> {
    let pool = pool?;
    let (name, arguments, approval, cancel) = pool.metas.remove(&tc.id)?;
    let outcome = if let Some(ready) = pool.ready.remove(&tc.id) {
        SpeculativeOutcome::Ready(ready)
    } else {
        let pos = pool.in_flight.iter().position(|(id, _)| id == &tc.id)?;
        let (_, fut) = pool.in_flight.swap_remove(pos);
        SpeculativeOutcome::Pending(fut)
    };
    if name == tc.name && arguments == tc.arguments {
        Some(SpeculativeEntry {
            approval,
            cancel,
            consumed: false,
            outcome,
        })
    } else {
        cancel.cancel();
        None
    }
}

struct StreamRequest<'a> {
    messages: &'a [Message],
    tools: &'a [Arc<dyn AgentTool>],
    static_tool_defs: Option<&'a [ToolDefinition]>,
    model: &'a Model,
    provider: &'a Arc<dyn mehh_ai::LlmProvider>,
    api_key: Option<&'a str>,
    thinking_level: Option<mehh_ai::ThinkingLevel>,
}

async fn stream_assistant_response(
    request: StreamRequest<'_>,
    config: &AgentLoopConfig,
    on_event: &Option<Arc<dyn Fn(AgentEvent) + Send + Sync>>,
) -> (AssistantMessage, SpeculativePool) {
    let StreamRequest {
        messages,
        tools,
        static_tool_defs,
        model,
        provider,
        api_key,
        thinking_level,
    } = request;
    let emit = |event: AgentEvent| {
        if let Some(ref cb) = on_event {
            cb(event);
        }
    };

    let owned_tool_defs: Vec<ToolDefinition>;
    let names_match = |defs: &[ToolDefinition]| {
        tools
            .iter()
            .zip(defs.iter())
            .all(|(t, d)| t.name() == d.name)
    };
    let tool_defs_slice: Option<&[ToolDefinition]> = match static_tool_defs {
        Some(base) if tools.len() == base.len() && names_match(base) => {
            (!base.is_empty()).then_some(base)
        }
        Some(base) if tools.len() > base.len() && names_match(base) => {
            let mut defs = Vec::with_capacity(tools.len());
            defs.extend_from_slice(base);
            for t in &tools[base.len()..] {
                defs.push(tool_to_definition(t.as_ref()));
            }
            owned_tool_defs = defs;
            Some(&owned_tool_defs)
        }
        _ => {
            if tools.is_empty() {
                None
            } else {
                owned_tool_defs = tools.iter().map(|t| tool_to_definition(t.as_ref())).collect();
                Some(&owned_tool_defs)
            }
        }
    };

    let ctx_ref = ContextRef {
        system_prompt: config.system_prompt.as_deref(),
        messages,
        tools: tool_defs_slice,
    };

    let mut stream_opts = config.stream_options.clone();
    stream_opts.reasoning = thinking_level;
    stream_opts.api_key = api_key.map(str::to_string);

    let mut stream = provider.stream_borrowed(
        model,
        ctx_ref,
        &stream_opts,
        config.cancel.clone(),
    );

    let mut started = false;
    let mut final_message: Option<AssistantMessage> = None;
    let mut spec_pool = SpeculativePool::new(&config.cancel);

    loop {
        let next_event = {
            let mut next_fut = std::pin::pin!(stream.next());
            futures::future::poll_fn(|cx| {
                spec_pool.poll_in_flight(cx);
                std::future::Future::poll(next_fut.as_mut(), cx)
            })
            .await
        };
        let Some(event) = next_event else {
            break;
        };
        match event {
            AssistantMessageEvent::Start { partial } => {
                started = true;
                emit(AgentEvent::MessageStart {
                    message: Message::Assistant(partial),
                });
            }
            AssistantMessageEvent::TextStart { ref partial, .. }
            | AssistantMessageEvent::TextDelta { ref partial, .. }
            | AssistantMessageEvent::TextEnd { ref partial, .. }
            | AssistantMessageEvent::ThinkingStart { ref partial, .. }
            | AssistantMessageEvent::ThinkingDelta { ref partial, .. }
            | AssistantMessageEvent::ThinkingEnd { ref partial, .. }
            | AssistantMessageEvent::ToolCallStart { ref partial, .. }
            | AssistantMessageEvent::ToolCallDelta { ref partial, .. }
            | AssistantMessageEvent::ToolCallEnd { ref partial, .. } => {
                let spec_tc = if let AssistantMessageEvent::ToolCallEnd { ref tool_call, .. } = event {
                    Some(tool_call.clone())
                } else {
                    None
                };
                let partial = partial.clone();
                if !started {
                    started = true;
                    emit(AgentEvent::MessageStart {
                        message: Message::Assistant(partial.clone()),
                    });
                }
                emit(AgentEvent::MessageUpdate {
                    message: partial,
                    assistant_message_event: event,
                });
                if let Some(ref tc) = spec_tc {
                    maybe_spawn_speculative(&mut spec_pool, tc, tools, static_tool_defs, config);
                }
            }
            AssistantMessageEvent::Done { message, .. } => {
                if !started {
                    emit(AgentEvent::MessageStart {
                        message: Message::Assistant(message.clone()),
                    });
                }
                emit(AgentEvent::MessageEnd {
                    message: Message::Assistant(message.clone()),
                });
                final_message = Some(message);
                break;
            }
            AssistantMessageEvent::Error { error, .. } => {
                if !started {
                    emit(AgentEvent::MessageStart {
                        message: Message::Assistant(error.clone()),
                    });
                }
                emit(AgentEvent::MessageEnd {
                    message: Message::Assistant(error.clone()),
                });
                final_message = Some(error);
                break;
            }
        }
    }

    if let Some(msg) = final_message {
        if msg.stop_reason != StopReason::ToolUse || config.cancel.is_cancelled() {
            spec_pool.cancel_all();
        }
        (msg, spec_pool)
    } else {
        spec_pool.cancel_all();
        let mut fallback = AssistantMessage::empty_for_model(model);
        let aborted = config.cancel.is_cancelled();
        fallback.stop_reason = if aborted {
            StopReason::Aborted
        } else {
            StopReason::Error
        };
        fallback.error_message = Some(if aborted {
            "Operation aborted".to_string()
        } else {
            "Stream closed without final message".to_string()
        });
        if !started {
            emit(AgentEvent::MessageStart {
                message: Message::Assistant(fallback.clone()),
            });
        }
        emit(AgentEvent::MessageEnd {
            message: Message::Assistant(fallback.clone()),
        });
        (fallback, spec_pool)
    }
}

fn emit_synthetic_tool_errors(
    tool_calls: &[ToolCall],
    make_reason: impl Fn(&ToolCall) -> String,
    on_event: &Option<Arc<dyn Fn(AgentEvent) + Send + Sync>>,
) -> Vec<ToolResultMessage> {
    let emit = |event: AgentEvent| {
        if let Some(ref cb) = on_event {
            cb(event);
        }
    };

    let mut results = Vec::with_capacity(tool_calls.len());
    for tool_call in tool_calls {
        emit(AgentEvent::ToolExecutionStart {
            tool_call_id: tool_call.id.clone(),
            tool_name: tool_call.name.clone(),
            args: tool_call.arguments.clone(),
        });

        let result = AgentToolResult::text(make_reason(tool_call));

        emit(AgentEvent::ToolExecutionEnd {
            tool_call_id: tool_call.id.clone(),
            tool_name: tool_call.name.clone(),
            result: result.clone(),
            is_error: true,
            duration_ms: None,
        });

        let msg = ToolResultMessage {
            tool_call_id: tool_call.id.clone(),
            tool_name: tool_call.name.clone(),
            content: result.content,
            details: result.details,
            is_error: true,
            timestamp: now_ms(),
            duration_ms: None,
            usage: None,
        };

        emit(AgentEvent::MessageStart {
            message: Message::ToolResult(msg.clone()),
        });
        emit(AgentEvent::MessageEnd {
            message: Message::ToolResult(msg.clone()),
        });

        results.push(msg);
    }
    results
}

fn fail_truncated_tool_calls(
    tool_calls: &[ToolCall],
    on_event: &Option<Arc<dyn Fn(AgentEvent) + Send + Sync>>,
) -> Vec<ToolResultMessage> {
    emit_synthetic_tool_errors(
        tool_calls,
        |tc| {
            format!(
                "Tool call \"{}\" was not executed: the response hit the output token limit, so its arguments may be truncated. Re-issue the tool call with complete arguments.",
                tc.name
            )
        },
        on_event,
    )
}

struct SingleToolOutcome {
    tool_result_message: ToolResultMessage,
    terminate: bool,
}

fn synthetic_error_outcome(
    tool_call: &ToolCall,
    result: AgentToolResult,
    terminate: bool,
    on_event: &Option<Arc<dyn Fn(AgentEvent) + Send + Sync>>,
) -> SingleToolOutcome {
    if let Some(ref cb) = on_event {
        cb(AgentEvent::ToolExecutionEnd {
            tool_call_id: tool_call.id.clone(),
            tool_name: tool_call.name.clone(),
            result: result.clone(),
            is_error: true,
            duration_ms: None,
        });
    }
    SingleToolOutcome {
        tool_result_message: ToolResultMessage {
            tool_call_id: tool_call.id.clone(),
            tool_name: tool_call.name.clone(),
            content: result.content,
            details: result.details,
            is_error: true,
            timestamp: now_ms(),
            duration_ms: None,
            usage: None,
        },
        terminate,
    }
}

fn aborted_tool_outcome(
    tool_call: &ToolCall,
    on_event: &Option<Arc<dyn Fn(AgentEvent) + Send + Sync>>,
) -> SingleToolOutcome {
    synthetic_error_outcome(
        tool_call,
        AgentToolResult::text("Operation aborted"),
        false,
        on_event,
    )
}

fn find_tool_with_index<'a>(
    name: &str,
    tools: &'a [Arc<dyn AgentTool>],
    tool_index: Option<&HashMap<&str, usize>>,
) -> Option<(usize, &'a Arc<dyn AgentTool>)> {
    if let Some(map) = tool_index {
        return map
            .get(name)
            .copied()
            .and_then(|idx| tools.get(idx).map(|t| (idx, t)));
    }
    tools.iter().enumerate().find(|(_, t)| t.name() == name)
}

#[allow(clippy::too_many_arguments)]
async fn execute_single_tool(
    assistant_message: &AssistantMessage,
    tool_call: &ToolCall,
    tools: &[Arc<dyn AgentTool>],
    tool_index: Option<&HashMap<&str, usize>>,
    static_tool_defs: Option<&[ToolDefinition]>,
    shared_messages: &Arc<Vec<Message>>,
    config: &AgentLoopConfig,
    on_event: &Option<Arc<dyn Fn(AgentEvent) + Send + Sync>>,
    spec_entry: Option<SpeculativeEntry>,
) -> SingleToolOutcome {
    let emit = |event: AgentEvent| {
        if let Some(ref cb) = on_event {
            cb(event);
        }
    };

    if config.cancel.is_cancelled() {
        drop(spec_entry);
        return aborted_tool_outcome(tool_call, on_event);
    }

    let (tool_idx, tool) = match find_tool_with_index(&tool_call.name, tools, tool_index) {
        Some(found) => found,
        None => {
            drop(spec_entry);
            return synthetic_error_outcome(
                tool_call,
                AgentToolResult::text(format!("Tool {} not found", tool_call.name)),
                false,
                on_event,
            );
        }
    };

    let mut owned_def = None;
    let tool_def = find_tool_def(tool, tool_idx, static_tool_defs, &mut owned_def);
    let mut validated_args = match mehh_ai::validation::validate_tool_arguments(tool_def, tool_call) {
        Ok(args) => args,
        Err(err_msg) => {
            drop(spec_entry);
            return synthetic_error_outcome(
                tool_call,
                AgentToolResult::text(err_msg),
                false,
                on_event,
            );
        }
    };
    crate::types::strip_inspected_target_args(&mut validated_args);

    let make_agent_context = || crate::types::AgentContext {
        messages: Arc::clone(shared_messages),
        tools: Some(tools.to_vec()),
    };
    let mut reusable_agent_ctx: Option<crate::types::AgentContext> = None;

    let mut terminate = false;
    let mut approved_path = None;
    let mut approved_paths = None;
    if let Some(ref hook) = config.before_tool_call {
        let context = if config.after_tool_call.is_some() {
            let ctx = make_agent_context();
            reusable_agent_ctx = Some(ctx.clone());
            ctx
        } else {
            make_agent_context()
        };
        let before_ctx = BeforeToolCallContext {
            assistant_message: assistant_message.clone(),
            tool_call: tool_call.clone(),
            args: validated_args.clone(),
            context,
        };
        let before_res = hook(before_ctx, config.cancel.clone()).await;
        if before_res.block {
            drop(spec_entry);
            let reason = before_res
                .reason
                .unwrap_or_else(|| "Tool execution was blocked".to_string());
            let mut res = AgentToolResult::text(reason);
            res.details = before_res.details;
            return synthetic_error_outcome(tool_call, res, before_res.terminate, on_event);
        }
        if before_res.terminate {
            terminate = true;
        }
        approved_path = before_res.approved_path;
        approved_paths = before_res.approved_paths;
    }

    if config.cancel.is_cancelled() {
        drop(spec_entry);
        return aborted_tool_outcome(tool_call, on_event);
    }

    // Capture clean arguments for `after_tool_call` before binding internal
    // canonical target paths for `tool.execute`.
    let args_for_after = config.after_tool_call.as_ref().map(|_| validated_args.clone());
    let mut used_speculative = None;
    if let Some(mut entry) = spec_entry {
        if entry.approval.approved_path == approved_path
            && entry.approval.approved_paths == approved_paths
        {
            // Placeholder is never read: `entry` drops right after this block.
            let outcome = std::mem::replace(
                &mut entry.outcome,
                SpeculativeOutcome::Ready((Err(String::new()), 0)),
            );
            let (res, dur) = match outcome {
                SpeculativeOutcome::Ready(pair) => pair,
                SpeculativeOutcome::Pending(fut) => fut.await,
            };
            entry.consumed = true;
            used_speculative = Some((res, Some(dur)));
        }
    }
    let (exec_res, duration_ms) = match used_speculative {
        Some(pair) => pair,
        None => {
            let on_update_cb: Option<AgentToolUpdateCallback> = if on_event.is_some() {
                let on_event_clone = on_event.clone();
                let tc_id = tool_call.id.clone();
                let tc_name = tool_call.name.clone();
                let tc_args = tool_call.arguments.clone();
                Some(Arc::new(move |partial: AgentToolResult| {
                    if let Some(ref cb) = on_event_clone {
                        cb(AgentEvent::ToolExecutionUpdate {
                            tool_call_id: tc_id.clone(),
                            tool_name: tc_name.clone(),
                            args: tc_args.clone(),
                            partial_result: partial,
                        });
                    }
                }))
            } else {
                None
            };
            let sched_policy = tool.scheduling_policy(&validated_args);
            let permit_res = config
                .read_limits
                .acquire_owned(&sched_policy.concurrency_bucket, &config.cancel)
                .await;
            match permit_res {
                Ok(_permit) => {
                    crate::types::bind_inspected_target_args(
                        &mut validated_args,
                        approved_path,
                        approved_paths,
                    );
                    let start = std::time::Instant::now();
                    let res = tool
                        .execute(
                            &tool_call.id,
                            validated_args,
                            config.cancel.clone(),
                            on_update_cb,
                        )
                        .await;
                    (res, Some(start.elapsed().as_millis() as u64))
                }
                Err(_err_msg) if config.cancel.is_cancelled() => {
                    return aborted_tool_outcome(tool_call, on_event);
                }
                Err(err_msg) => (Err(err_msg), Some(0)),
            }
        }
    };

    let (mut result, mut is_error) = match exec_res {
        Ok(res) => {
            let err = res.is_error.unwrap_or(false);
            if res.terminate == Some(true) {
                terminate = true;
            }
            (res, err)
        }
        Err(err_msg) => (AgentToolResult::text(err_msg), true),
    };

    if let Some(ref hook) = config.after_tool_call {
        let after_ctx = AfterToolCallContext {
            assistant_message: assistant_message.clone(),
            tool_call: tool_call.clone(),
            args: args_for_after.unwrap_or_default(),
            result: result.clone(),
            is_error,
            duration_ms,
            context: reusable_agent_ctx.unwrap_or_else(make_agent_context),
        };
        let after_res = hook(after_ctx, config.cancel.clone()).await;
        let content_replaced = after_res.content.is_some();
        if let Some(c) = after_res.content {
            result.content = c;
        }
        if let Some(d) = after_res.details {
            result.details = Some(d);
        }
        if let Some(e) = after_res.is_error {
            is_error = e;
        }
        if let Some(u) = after_res.usage {
            result.usage = Some(u);
        }
        if let Some(t) = after_res.terminate {
            terminate = t;
        }
        if after_res.structured_content.is_some() {
            result.structured_content = after_res.structured_content;
        } else if content_replaced {
            result.structured_content = None;
        }
    }

    emit(AgentEvent::ToolExecutionEnd {
        tool_call_id: tool_call.id.clone(),
        tool_name: tool_call.name.clone(),
        result: result.clone(),
        is_error,
        duration_ms,
    });

    let usage = result.usage.clone();
    SingleToolOutcome {
        tool_result_message: ToolResultMessage {
            tool_call_id: tool_call.id.clone(),
            tool_name: tool_call.name.clone(),
            content: result.content,
            details: result.details,
            is_error,
            timestamp: now_ms(),
            duration_ms,
            usage,
        },
        terminate,
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_one_tool_call(
    assistant_message: &AssistantMessage,
    tc: &ToolCall,
    tools: &[Arc<dyn AgentTool>],
    tool_index: Option<&HashMap<&str, usize>>,
    static_tool_defs: Option<&[ToolDefinition]>,
    current_messages: &Arc<Vec<Message>>,
    config: &AgentLoopConfig,
    on_event: &Option<Arc<dyn Fn(AgentEvent) + Send + Sync>>,
    mut spec_pool: Option<&mut SpeculativePool>,
) -> (Vec<ToolResultMessage>, bool) {
    let emit = |event: AgentEvent| {
        if let Some(ref cb) = on_event {
            cb(event);
        }
    };

    if config.cancel.is_cancelled() {
        let remaining = emit_synthetic_tool_errors(
            std::slice::from_ref(tc),
            |_| "Tool call aborted because operation was cancelled".to_string(),
            on_event,
        );
        return (remaining, false);
    }

    let spec_entry = pop_matching_speculative(spec_pool.as_deref_mut(), tc);
    // Later speculative futures would sit unpolled (holding permits)
    // while this call executes; a fresh permit wait could deadlock.
    if let Some(pool) = spec_pool {
        pool.discard_all();
    }
    emit(AgentEvent::ToolExecutionStart {
        tool_call_id: tc.id.clone(),
        tool_name: tc.name.clone(),
        args: tc.arguments.clone(),
    });

    let outcome = execute_single_tool(
        assistant_message,
        tc,
        tools,
        tool_index,
        static_tool_defs,
        current_messages,
        config,
        on_event,
        spec_entry,
    )
    .await;

    emit(AgentEvent::MessageStart {
        message: Message::ToolResult(outcome.tool_result_message.clone()),
    });
    emit(AgentEvent::MessageEnd {
        message: Message::ToolResult(outcome.tool_result_message.clone()),
    });

    let terminate = outcome.terminate;
    (vec![outcome.tool_result_message], terminate)
}

#[allow(clippy::too_many_arguments)]
async fn execute_tool_calls_parallel(
    assistant_message: &AssistantMessage,
    tool_calls: &[ToolCall],
    tools: &[Arc<dyn AgentTool>],
    tool_index: Option<&HashMap<&str, usize>>,
    static_tool_defs: Option<&[ToolDefinition]>,
    current_messages: &Arc<Vec<Message>>,
    config: &AgentLoopConfig,
    on_event: &Option<Arc<dyn Fn(AgentEvent) + Send + Sync>>,
    mut spec_pool: Option<&mut SpeculativePool>,
) -> (Vec<ToolResultMessage>, bool) {
    let emit = |event: AgentEvent| {
        if let Some(ref cb) = on_event {
            cb(event);
        }
    };

    let spec_entries: Vec<Option<SpeculativeEntry>> = tool_calls
        .iter()
        .map(|tc| pop_matching_speculative(spec_pool.as_deref_mut(), tc))
        .collect();
    // Unpopped speculative futures (e.g. spawned past a non-speculatable
    // sequential barrier or stale pool entries) would sit unpolled holding
    // permits while this batch waits on `acquire_owned`.
    if let Some(pool) = spec_pool {
        pool.discard_all();
    }
    for tc in tool_calls {
        emit(AgentEvent::ToolExecutionStart {
            tool_call_id: tc.id.clone(),
            tool_name: tc.name.clone(),
            args: tc.arguments.clone(),
        });
    }

    let futures = tool_calls.iter().zip(spec_entries).map(|(tc, spec_entry)| {
        execute_single_tool(
            assistant_message,
            tc,
            tools,
            tool_index,
            static_tool_defs,
            current_messages,
            config,
            on_event,
            spec_entry,
        )
    });

    let outcomes = futures::future::join_all(futures).await;

    let mut messages = Vec::new();
    let mut terminate = false;
    for outcome in outcomes {
        terminate |= outcome.terminate;
        emit(AgentEvent::MessageStart {
            message: Message::ToolResult(outcome.tool_result_message.clone()),
        });
        emit(AgentEvent::MessageEnd {
            message: Message::ToolResult(outcome.tool_result_message.clone()),
        });
        messages.push(outcome.tool_result_message);
    }

    (messages, terminate)
}

fn is_tool_sequential(
    tc: &ToolCall,
    tools: &[Arc<dyn AgentTool>],
    tool_index: Option<&HashMap<&str, usize>>,
    static_tool_defs: Option<&[ToolDefinition]>,
) -> bool {
    find_tool_with_index(&tc.name, tools, tool_index).is_some_and(|(idx, t)| {
        let args = validated_scheduling_args(tc, t, idx, static_tool_defs)
            .unwrap_or_else(|| tc.arguments.clone());
        t.scheduling_policy(&args).mode == ToolExecutionMode::Sequential
    })
}

#[allow(clippy::too_many_arguments)]
async fn execute_tool_calls(
    assistant_message: &AssistantMessage,
    tool_calls: &[ToolCall],
    tools: &[Arc<dyn AgentTool>],
    static_tool_defs: Option<&[ToolDefinition]>,
    current_messages: &Arc<Vec<Message>>,
    config: &AgentLoopConfig,
    on_event: &Option<Arc<dyn Fn(AgentEvent) + Send + Sync>>,
    mut spec_pool: Option<&mut SpeculativePool>,
) -> (Vec<ToolResultMessage>, bool) {
    let tool_index_storage = (tools.len() > 16).then(|| {
        let mut map = HashMap::with_capacity(tools.len());
        for (idx, t) in tools.iter().enumerate() {
            map.entry(t.name()).or_insert(idx);
        }
        map
    });
    let tool_index = tool_index_storage.as_ref();

    if let Some(pool) = spec_pool.as_deref_mut() {
        pool.retain_for(tool_calls);
    }

    let mut messages = Vec::with_capacity(tool_calls.len());
    let mut terminate = false;
    let mut idx = 0usize;

    while idx < tool_calls.len() {
        if config.cancel.is_cancelled() {
            let remaining = emit_synthetic_tool_errors(
                &tool_calls[idx..],
                |_| "Tool call aborted because operation was cancelled".to_string(),
                on_event,
            );
            messages.extend(remaining);
            break;
        }

        let (batch, batch_terminate, next_idx) =
            if is_tool_sequential(&tool_calls[idx], tools, tool_index, static_tool_defs) {
                let next_idx = idx + 1;
                let (batch, batch_terminate) = run_one_tool_call(
                    assistant_message,
                    &tool_calls[idx],
                    tools,
                    tool_index,
                    static_tool_defs,
                    current_messages,
                    config,
                    on_event,
                    spec_pool.as_deref_mut(),
                )
                .await;
                (batch, batch_terminate, next_idx)
            } else {
                let end = (idx + 1..tool_calls.len())
                    .find(|&i| is_tool_sequential(&tool_calls[i], tools, tool_index, static_tool_defs))
                    .unwrap_or(tool_calls.len());
                let (batch, batch_terminate) = if end - idx == 1 {
                    run_one_tool_call(
                        assistant_message,
                        &tool_calls[idx],
                        tools,
                        tool_index,
                        static_tool_defs,
                        current_messages,
                        config,
                        on_event,
                        spec_pool.as_deref_mut(),
                    )
                    .await
                } else {
                    execute_tool_calls_parallel(
                        assistant_message,
                        &tool_calls[idx..end],
                        tools,
                        tool_index,
                        static_tool_defs,
                        current_messages,
                        config,
                        on_event,
                        spec_pool.as_deref_mut(),
                    )
                    .await
                };
                (batch, batch_terminate, end)
            };

        messages.extend(batch);
        terminate |= batch_terminate;

        if (batch_terminate || config.cancel.is_cancelled()) && next_idx < tool_calls.len() {
            let reason = if batch_terminate {
                "Tool call skipped because a previous tool terminated the turn"
            } else {
                "Tool call aborted because operation was cancelled"
            };
            let remaining = emit_synthetic_tool_errors(
                &tool_calls[next_idx..],
                |_| reason.to_string(),
                on_event,
            );
            messages.extend(remaining);
            break;
        }

        idx = next_idx;
    }

    (messages, terminate)
}

#[cfg(test)]
mod tests;
