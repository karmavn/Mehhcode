//! Shared child registry, global concurrency budget, and per-child control.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use mehh_ai::{now_ms, Message, UserContent, UserMessage};
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

/// Default cap on concurrently running subagents (kept at 4 for `AgentSession`).
pub const DEFAULT_MAX_CONCURRENT_SUBAGENTS: usize = 4;

/// Cap for the process-wide [`global_control`]. Higher than the per-session
/// default so parallel callers sharing this single budget (across tests or
/// sessions) do not serialize behind a small limit.
pub const GLOBAL_DEFAULT_MAX_CONCURRENT_SUBAGENTS: usize = 16;

/// Handle for one registered subagent child.
pub struct SubagentHandle {
    model: Option<String>,
    usage: mehh_ai::Usage,
    pub agent_id: String,
    pub mode: String,
    pub started_ms: i64,
    pub cancel: CancellationToken,
    pub steering_queue: Arc<Mutex<mehh_agent::MessageQueue>>,
}

/// Summary of a registered subagent child.
pub struct SubagentSummary {
    pub model: Option<String>,
    pub usage: mehh_ai::Usage,
    pub agent_id: String,
    pub mode: String,
    pub elapsed_ms: i64,
}

/// Shared registry of live subagent children plus a global concurrency budget.
pub struct SubagentControl {
    permits: Arc<Semaphore>,
    children: Arc<Mutex<HashMap<String, SubagentHandle>>>,
}

impl SubagentControl {
    /// Creates a control allowing at most `max_concurrent` simultaneous children.
    pub fn new(max_concurrent: usize) -> Self {
        Self {
            permits: Arc::new(Semaphore::new(max_concurrent)),
            children: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Acquires one global concurrency permit.
    pub async fn acquire(
        &self,
    ) -> Result<tokio::sync::OwnedSemaphorePermit, tokio::sync::AcquireError> {
        Arc::clone(&self.permits).acquire_owned().await
    }

    /// Registers a child and returns its handle (handle cancel kills the child).
    pub fn register(
        &self,
        agent_id: String,
        mode: String,
        cancel: CancellationToken,
    ) -> SubagentHandle {
        let started_ms = now_ms();
        let steering_queue = Arc::new(Mutex::new(mehh_agent::MessageQueue::default()));
        self.children.lock().unwrap_or_else(PoisonError::into_inner).insert(
            agent_id.clone(),
            SubagentHandle {
                model: None,
                usage: Default::default(),
                agent_id: agent_id.clone(),
                mode: mode.clone(),
                started_ms,
                cancel: cancel.clone(),
                steering_queue: steering_queue.clone(),
            },
        );
        SubagentHandle {
            model: None,
            usage: Default::default(),
            agent_id,
            mode,
            started_ms,
            cancel,
            steering_queue,
        }
    }

    /// Expose reported usage while the job is alive. Never store the answer text.
    pub fn record_answer(&self, id: &str, answer: &mehh_ai::AssistantMessage) {
        if let Some(child) = mehh_ai::lock_recover(&self.children).get_mut(id) {
            child.model = Some(answer.model.clone());
            child.usage.saturating_add_assign(&answer.usage);
        }
    }

    /// Removes a child from the registry (called on every exit path).
    pub fn unregister(&self, agent_id: &str) {
        self.children.lock().unwrap_or_else(PoisonError::into_inner).remove(agent_id);
    }

    /// Returns summaries for all registered children.
    pub fn list(&self) -> Vec<SubagentSummary> {
        let children = self.children.lock().unwrap_or_else(PoisonError::into_inner);
        let now = now_ms();
        children
            .values()
            .map(|h| SubagentSummary {
                model: h.model.clone(),
                usage: h.usage.clone(),
                agent_id: h.agent_id.clone(),
                mode: h.mode.clone(),
                elapsed_ms: now.saturating_sub(h.started_ms).max(0),
            })
            .collect()
    }

    /// Queues a steering user message for a child; false for unknown ids.
    pub fn steer(&self, agent_id: &str, text: &str) -> bool {
        let mut children = self.children.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(handle) = children.get_mut(agent_id) {
            mehh_ai::lock_recover(&handle.steering_queue)
                .push_back(Message::User(UserMessage {
                    content: UserContent::Text(text.to_string()),
                    timestamp: now_ms(),
                }));
            true
        } else {
            false
        }
    }

    /// Cancels only the given child's token and removes the handle; false for unknown ids.
    pub fn kill(&self, agent_id: &str) -> bool {
        let mut children = self.children.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(handle) = children.remove(agent_id) {
            handle.cancel.cancel();
            true
        } else {
            false
        }
    }
}

static GLOBAL_CONTROL: OnceLock<Arc<SubagentControl>> = OnceLock::new();

/// Process-wide default control used when a `SubagentTool` was built without
/// an explicit control (`SubagentTool::new`), so standalone tools share one
/// budget instead of each getting a fresh per-call registry.
///
/// Named `global_control` rather than `global` because `lib.rs` glob-re-exports
/// this module at the crate root.
///
/// The cap is [`GLOBAL_DEFAULT_MAX_CONCURRENT_SUBAGENTS`] (16), deliberately
/// above [`DEFAULT_MAX_CONCURRENT_SUBAGENTS`] to avoid cross-test/cross-session
/// serialization when many callers share this one budget.
pub fn global_control() -> &'static Arc<SubagentControl> {
    GLOBAL_CONTROL.get_or_init(|| {
        Arc::new(SubagentControl::new(
            GLOBAL_DEFAULT_MAX_CONCURRENT_SUBAGENTS,
        ))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registry_recovers_from_a_poisoned_child_lock() {
        let control = SubagentControl::new(2);
        let victim = Arc::clone(&control.children);
        let _ = std::thread::spawn(move || {
            let _guard = victim.lock().unwrap_or_else(PoisonError::into_inner);
            panic!("poison the registry");
        })
        .join();

        let handle = control.register("sub-p".into(), "coding".into(), CancellationToken::new());
        assert_eq!(handle.agent_id, "sub-p");
        assert_eq!(control.list().len(), 1);
        assert!(control.steer("sub-p", "hello"));
        assert!(control.kill("sub-p"));
        assert!(control.list().is_empty());
    }

    #[test]
    fn list_clamps_negative_elapsed_on_backward_clock_jump() {
        let control = SubagentControl::new(1);
        let mut handle = control.register("sub-clock".into(), "research".into(), CancellationToken::new());
        handle.started_ms = now_ms().saturating_add(60_000);
        control
            .children
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get_mut("sub-clock")
            .unwrap()
            .started_ms = handle.started_ms;
        let summaries = control.list();
        assert_eq!(summaries.len(), 1);
        assert_eq!(summaries[0].elapsed_ms, 0);
    }
}
