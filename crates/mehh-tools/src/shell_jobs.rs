use mehh_ai::lock_recover;
use std::collections::{HashMap, VecDeque};
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc, Mutex,
};
use tokio_util::sync::CancellationToken;

const LIMIT: usize = 16 * 1024;

#[derive(Default, Debug)]
pub struct ShellJobs {
    finished: Mutex<VecDeque<CompletedShell>>,
    changed: tokio::sync::Notify,
    next: AtomicU64,
    entries: Mutex<HashMap<u64, Entry>>,
}

#[derive(Debug)]
struct Entry {
    revoked: bool,
    promoted: Option<CancellationToken>,
    eligible: bool,
    started: std::time::Instant,
    call: String,
    cancel: CancellationToken,
    tail: Arc<Mutex<VecDeque<u8>>>,
}

#[derive(Debug, Clone)]
pub struct CompletedShell {
    pub id: u64,
    pub elapsed_ms: u64,
    pub status: &'static str,
    tail: Arc<Mutex<VecDeque<u8>>>,
}

pub struct ActiveShell {
    pub background: bool,
    pub elapsed_ms: u64,
    pub id: u64,
    pub call: String,
    pub stopping: bool,
}

impl ShellJobs {
    pub fn completed(&self) -> Vec<CompletedShell> {
        lock_recover(&self.finished).iter().cloned().collect()
    }

    pub fn active(&self) -> Vec<ActiveShell> {
        lock_recover(&self.entries)
            .iter()
            .map(|(&id, entry)| ActiveShell {
                background: entry
                    .promoted
                    .as_ref()
                    .is_some_and(CancellationToken::is_cancelled),
                elapsed_ms: entry.started.elapsed().as_millis() as u64,
                id,
                call: entry.call.clone(),
                stopping: entry.cancel.is_cancelled(),
            })
            .collect()
    }

    pub fn promote(&self, id: u64) -> Result<(), &'static str> {
        let entries = lock_recover(&self.entries);
        if entries
            .values()
            .filter(|e| {
                e.promoted
                    .as_ref()
                    .is_some_and(CancellationToken::is_cancelled)
            })
            .count()
            >= 2
        {
            return Err("Two background jobs are already running.");
        }
        let entry = entries.get(&id).ok_or("Shell already finished.")?;
        let signal = entry
            .promoted
            .as_ref()
            .filter(|_| entry.eligible)
            .ok_or("Foreground only. This process has no verified Active read-only sandbox.")?;
        if entry.cancel.is_cancelled() || signal.is_cancelled() {
            return Err("Shell already stopping or running in background.");
        }
        signal.cancel();
        Ok(())
    }

    pub fn revoke_background(&self) {
        for entry in lock_recover(&self.entries).values_mut() {
            entry.revoked = true;
            entry.eligible = false;
            if entry
                .promoted
                .as_ref()
                .is_some_and(CancellationToken::is_cancelled)
            {
                entry.cancel.cancel();
            }
        }
    }

    pub fn cancel_all(&self) {
        for entry in lock_recover(&self.entries).values_mut() {
            entry.revoked = true;
            entry.eligible = false;
            entry.cancel.cancel();
        }
    }

    pub async fn shutdown(&self) {
        loop {
            let done = self.changed.notified();
            tokio::pin!(done);
            done.as_mut().enable();
            {
                let mut entries = lock_recover(&self.entries);
                if entries.is_empty() {
                    lock_recover(&self.finished).clear();
                    return;
                }
                for entry in entries.values_mut() {
                    entry.revoked = true;
                    entry.eligible = false;
                    entry.cancel.cancel();
                }
            }
            done.await;
        }
    }

    pub fn stop(&self, id: u64) -> bool {
        let entries = lock_recover(&self.entries);
        let Some(entry) = entries.get(&id) else {
            return false;
        };
        if entry.cancel.is_cancelled() {
            return false;
        }
        entry.cancel.cancel();
        true
    }

    pub fn tail(&self, id: u64) -> Option<String> {
        let tail = lock_recover(&self.entries)
            .get(&id)
            .map(|e| e.tail.clone())
            .or_else(|| {
                lock_recover(&self.finished)
                    .iter()
                    .find(|e| e.id == id)
                    .map(|e| e.tail.clone())
            })?;
        let mut buf = lock_recover(&tail);
        String::from_utf8(buf.make_contiguous().to_vec()).ok()
    }

    pub(crate) fn register<'a>(&'a self, call: &str, parent: &CancellationToken) -> Job<'a> {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let cancel = parent.child_token();
        let tail = Arc::new(Mutex::new(VecDeque::new()));
        lock_recover(&self.entries).insert(
            id,
            Entry {
                revoked: false,
                eligible: false,
                promoted: None,
                started: std::time::Instant::now(),
                call: call.into(),
                cancel: cancel.clone(),
                tail: tail.clone(),
            },
        );
        Job {
            status: "failed",
            cancelled: None,
            jobs: self,
            id,
            cancel,
            tail,
            streams: Default::default(),
        }
    }
}

pub(crate) struct Job<'a> {
    pub(crate) status: &'static str,
    pub(crate) cancelled: Option<bool>,
    jobs: &'a ShellJobs,
    id: u64,
    pub(crate) cancel: CancellationToken,
    tail: Arc<Mutex<VecDeque<u8>>>,
    streams: [Stream; 2],
}

impl Job<'_> {
    pub(crate) fn set_owner(&self, signal: CancellationToken) {
        if let Some(e) = lock_recover(&self.jobs.entries).get_mut(&self.id) {
            e.promoted = Some(signal);
        }
    }

    pub(crate) fn set_active(&self, active: bool) {
        if let Some(e) = lock_recover(&self.jobs.entries).get_mut(&self.id) {
            e.eligible = active && !e.revoked;
        }
    }
}

impl Drop for Job<'_> {
    fn drop(&mut self) {
        let mut entries = lock_recover(&self.jobs.entries);
        if let Some(entry) = entries.remove(&self.id) {
            if entry.promoted.is_some_and(|p| p.is_cancelled()) {
                let mut history = lock_recover(&self.jobs.finished);
                history.push_front(CompletedShell {
                    id: self.id,
                    elapsed_ms: entry.started.elapsed().as_millis() as u64,
                    status: if self.cancelled.unwrap_or_else(|| self.cancel.is_cancelled()) {
                        "cancelled"
                    } else {
                        self.status
                    },
                    tail: entry.tail,
                });
                history.truncate(10);
            }
        }
        drop(entries);
        self.jobs.changed.notify_waiters();
    }
}

#[derive(Default)]
struct Stream {
    pending: Vec<u8>,
    in_pem: bool,
    hidden: bool,
    escape: Escape,
}

#[derive(Default)]
enum Escape {
    #[default]
    Plain,
    Start,
    Csi,
    String,
    StringEnd,
}

impl Stream {
    fn finish_line(&mut self, publish_to: Option<&Mutex<VecDeque<u8>>>) {
        if self.pending.windows(11).any(|w| w == b"-----BEGIN ") {
            self.in_pem = true;
        }
        if let Some(tail) = publish_to {
            if !self.hidden && !self.in_pem {
                if let Ok(line) = std::str::from_utf8(&self.pending) {
                    let line = line.trim_end_matches('\r');
                    if !line.contains(|c: char| c.is_control() && c != '\t') {
                        let (clean, _) = mehh_sandbox::redact_secrets(line);
                        let mut buf = lock_recover(tail);
                        buf.extend(clean.bytes());
                        buf.push_back(b'\n');
                        let excess = buf.len().saturating_sub(LIMIT);
                        buf.drain(..excess);
                        while buf.front().is_some_and(|b| b & 0xc0 == 0x80) {
                            buf.pop_front();
                        }
                    }
                }
            }
        }
        if self.in_pem && self.pending.windows(9).any(|w| w == b"-----END ") {
            self.in_pem = false;
        }
        self.hidden = false;
        self.pending.clear();
    }
}

impl Job<'_> {
    // Only publish complete, bounded records. Suppress control strings even
    // across newlines, and never feed a truncated credential to the redactor.
    pub(crate) fn push(&mut self, stderr: bool, bytes: &[u8]) {
        use Escape::*;
        let stream = &mut self.streams[stderr as usize];
        for &b in bytes {
            stream.escape = match (&stream.escape, b) {
                (Plain, 0x1b) => Start,
                (Start, b'[') => Csi,
                (Csi, 0x40..=0x7e) => Plain,
                (Csi, _) => Csi,
                (Start, b']' | b'P' | b'_' | b'^' | b'X') => {
                    stream.hidden = true;
                    String
                }
                (Start, b'\n') => {
                    stream.finish_line(None);
                    Plain
                }
                (Start, _) => {
                    stream.hidden = true;
                    Plain
                }
                (StringEnd, b'\\') | (String | StringEnd, 7) => Plain,
                (String | StringEnd, 0x1b) => StringEnd,
                (String | StringEnd, _) => String,
                (Plain, b'\n') => {
                    stream.finish_line(Some(&self.tail));
                    Plain
                }
                (Plain, _) => {
                    if stream.pending.len() < LIMIT {
                        stream.pending.push(b);
                    } else {
                        stream.hidden = true;
                    }
                    Plain
                }
            };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_job_revocation_survives_spawn_and_retains_completion() {
        let jobs = ShellJobs::default();
        let parent = CancellationToken::new();
        let old = jobs.register("old", &parent);
        old.set_owner(CancellationToken::new());
        jobs.revoke_background();
        old.set_active(true);
        assert!(jobs.promote(old.id).is_err());
        for _ in 0..12 {
            let current = jobs.register("new", &parent);
            current.set_owner(CancellationToken::new());
            current.set_active(true);
            jobs.promote(current.id).unwrap();
        }
        assert_eq!(jobs.completed().len(), 10);
    }

    #[tokio::test]
    async fn shell_job_promote_is_bounded_and_session_owned() {
        let jobs = ShellJobs::default();
        let parent = CancellationToken::new();
        let job = jobs.register("unverified", &parent);
        assert!(jobs.promote(job.id).is_err());
        assert!(!job.cancel.is_cancelled());
        assert!(jobs.promote(u64::MAX).is_err());
        drop(job);
        let running = ["one", "two", "three"].map(|name| {
            let job = jobs.register(name, &parent);
            job.set_owner(CancellationToken::new());
            job.set_active(true);
            job
        });
        jobs.promote(running[0].id).unwrap();
        assert!(jobs.promote(running[0].id).is_err());
        jobs.promote(running[1].id).unwrap();
        assert!(jobs.promote(running[2].id).is_err());
        jobs.revoke_background();
        assert!(running[0].cancel.is_cancelled() && running[1].cancel.is_cancelled());
        assert!(!running[2].cancel.is_cancelled());
        assert!(!parent.is_cancelled());
        drop(running);
        jobs.shutdown().await;
        assert!(jobs.active().is_empty());
    }

    #[tokio::test]
    async fn shell_job_stop_is_local_and_terminal_once() {
        let jobs = ShellJobs::default();
        let parent = CancellationToken::new();
        let mut first = jobs.register("first", &parent);
        let other = jobs.register("second", &parent);
        first.push(false, b"running\n");
        let id = first.id;
        let (terminal, mut events) = tokio::sync::mpsc::unbounded_channel();
        let worker = |cancel: CancellationToken, id| {
            let terminal = terminal.clone();
            tokio::spawn(async move {
                cancel.cancelled().await;
                terminal.send(id).unwrap();
            })
        };
        let stopped = worker(first.cancel.clone(), id);
        let running = worker(other.cancel.clone(), other.id);
        assert!(!jobs.stop(999));
        assert!(jobs.stop(id));
        assert!(!jobs.stop(id));
        assert!(first.cancel.is_cancelled());
        assert!(!parent.is_cancelled());
        let other_running = !other.cancel.is_cancelled();
        assert!(other_running);
        assert!(jobs.active().iter().any(|j| j.id == id && j.stopping));
        stopped.await.unwrap();
        drop(first);
        assert!(jobs.tail(id).is_none());
        parent.cancel();
        assert!(other.cancel.is_cancelled());
        running.await.unwrap();
        drop(terminal);
        let mut terminal_events_for_stopped = 0;
        while let Some(finished) = events.recv().await {
            terminal_events_for_stopped += usize::from(finished == id);
        }
        assert_eq!(terminal_events_for_stopped, 1);
    }

    #[test]
    fn shell_job_tail_is_bounded_and_sanitized() {
        let jobs = ShellJobs::default();
        let mut job = jobs.register("test", &CancellationToken::new());
        job.push(false, "測試\n".repeat(4000).as_bytes());
        job.push(false, b"\x1b]5");
        job.push(
            false,
            b"2;c;clipboard\x07\nAPI_KEY=sk-1234567890123456789012345678901234567890\n",
        );
        job.push(false, b"\xc3");
        job.push(false, b"\xa9\n");
        let tail = jobs.tail(job.id).unwrap();
        assert!(tail.len() <= 16384);
        assert!(tail.ends_with("é\n"));
        assert!(!tail.contains("clipboard"));
        assert!(!tail.contains("123456"));
        assert!(!tail.contains('\x1b'));
    }

    #[test]
    fn shell_job_tail_preserves_tabs_and_drops_other_controls() {
        let jobs = ShellJobs::default();
        let mut job = jobs.register("tabs", &CancellationToken::new());
        job.push(false, b"col1\tcol2\tcol3\n");
        job.push(false, b"bell\x07line\n");
        job.push(false, b"nul\x00line\n");
        let tail = jobs.tail(job.id).unwrap();
        assert!(tail.contains("col1\tcol2\tcol3\n"), "got: {tail:?}");
        assert!(!tail.contains("bell"), "got: {tail:?}");
        assert!(!tail.contains("nul"), "got: {tail:?}");
    }

    #[test]
    fn shell_job_cancel_all_revokes_eligibility_and_cancels_all_entries() {
        let jobs = ShellJobs::default();
        let parent = CancellationToken::new();
        let promoted = jobs.register("promoted", &parent);
        promoted.set_owner(CancellationToken::new());
        promoted.set_active(true);
        jobs.promote(promoted.id).unwrap();
        let foreground = jobs.register("foreground", &parent);
        foreground.set_owner(CancellationToken::new());
        foreground.set_active(true);

        jobs.cancel_all();

        assert!(promoted.cancel.is_cancelled());
        assert!(foreground.cancel.is_cancelled());
        assert!(!parent.is_cancelled());
        // Revocation must survive a late set_active(true) call.
        foreground.set_active(true);
        assert!(jobs.promote(foreground.id).is_err());
    }

    #[test]
    fn shell_job_shutdown_does_not_deadlock_on_concurrent_drop() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_time()
            .build()
            .unwrap();
        for _ in 0..200 {
            let jobs = ShellJobs::default();
            let parent = CancellationToken::new();
            let job = jobs.register("race", &parent);
            let barrier = std::sync::Barrier::new(2);
            std::thread::scope(|s| {
                s.spawn(|| {
                    barrier.wait();
                    drop(job);
                });
                let result = rt.block_on(async {
                    barrier.wait();
                    tokio::time::timeout(std::time::Duration::from_secs(2), jobs.shutdown()).await
                });
                assert!(result.is_ok(), "shutdown() missed concurrent Job::drop wakeup");
            });
            assert!(jobs.active().is_empty());
        }
    }

    #[test]
    fn shell_job_tail_resets_after_esc_newline_and_preserves_pem_state() {
        let jobs = ShellJobs::default();
        let mut job = jobs.register("esc_nl", &CancellationToken::new());
        job.push(false, b"dropme\x1b\nafter\n");
        job.push(false, b"-----BEGIN PRIVATE KEY-----\x1b\nSECRET_LINE\n");
        job.push(false, b"-----END PRIVATE KEY-----\x1b\nrecovered\n");
        let tail = jobs.tail(job.id).unwrap();
        assert_eq!(tail, "after\nrecovered\n");
    }

    #[tokio::test]
    async fn shell_job_shutdown_sets_revoked_flag() {
        use std::future::Future;
        let jobs = ShellJobs::default();
        let parent = CancellationToken::new();
        let job = jobs.register("shutting_down", &parent);
        job.set_owner(CancellationToken::new());
        let mut shut = std::pin::pin!(jobs.shutdown());
        let waker = futures::task::noop_waker();
        let mut cx = std::task::Context::from_waker(&waker);
        assert!(shut.as_mut().poll(&mut cx).is_pending());
        assert!(job.cancel.is_cancelled());
        assert!(lock_recover(&jobs.entries)[&job.id].revoked);
        job.set_active(true);
        assert!(!lock_recover(&jobs.entries)[&job.id].eligible);
        assert!(jobs.promote(job.id).is_err());
        drop(job);
        assert!(shut.as_mut().poll(&mut cx).is_ready());
    }

    #[test]
    fn shell_job_finalized_cancellation_overrides_post_exit_cancel_token() {
        let jobs = ShellJobs::default();
        let parent = CancellationToken::new();

        let mut exited = jobs.register("post_exit_stop", &parent);
        let exited_id = exited.id;
        exited.set_owner(CancellationToken::new());
        exited.set_active(true);
        jobs.promote(exited_id).unwrap();
        exited.cancel.cancel();
        exited.status = "exited";
        exited.cancelled = Some(false);
        drop(exited);

        let early = jobs.register("early_drop", &parent);
        let early_id = early.id;
        early.set_owner(CancellationToken::new());
        early.set_active(true);
        jobs.promote(early_id).unwrap();
        early.cancel.cancel();
        assert_eq!(early.cancelled, None);
        drop(early);

        let completed = jobs.completed();
        let exited_entry = completed.iter().find(|c| c.id == exited_id).unwrap();
        assert_eq!(exited_entry.status, "exited");
        let early_entry = completed.iter().find(|c| c.id == early_id).unwrap();
        assert_eq!(early_entry.status, "cancelled");
    }
}
