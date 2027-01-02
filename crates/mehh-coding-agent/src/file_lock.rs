//! Unified bounded synchronous file-lock helper shared by agent config, trust, permission,
//! credential, and session stores.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::Context;

const MAX_SYNC_LOCKS: usize = 128;
const DEFAULT_LOCK_TIMEOUT: Duration = Duration::from_secs(30);
const LOCK_POLL_INTERVAL: Duration = Duration::from_millis(15);

static FILE_LOCKS: OnceLock<Mutex<HashMap<PathBuf, Arc<SlotLock>>>> = OnceLock::new();

struct SlotLock {
    held: Mutex<bool>,
    cv: Condvar,
}

impl SlotLock {
    fn new() -> Self {
        Self {
            held: Mutex::new(false),
            cv: Condvar::new(),
        }
    }
}

struct InProcessLockGuard {
    slot: Arc<SlotLock>,
}

impl Drop for InProcessLockGuard {
    fn drop(&mut self) {
        let mut held = self
            .slot
            .held
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *held = false;
        self.slot.cv.notify_one();
    }
}

/// RAII advisory lock guard holding an OS file lock alongside an in-process serialization slot.
///
/// Field declaration order is significant: `file` is declared before `_in_proc_guard` so `Drop`
/// releases the OS lock before waking the next in-process waiter.
pub(crate) struct SyncFileLockGuard {
    file: Option<std::fs::File>,
    _in_proc_guard: InProcessLockGuard,
}

impl Drop for SyncFileLockGuard {
    fn drop(&mut self) {
        if let Some(file) = self.file.take() {
            let _ = file.unlock();
        }
    }
}

fn lock_path_for(path: &Path) -> PathBuf {
    let mut lock_os = path.as_os_str().to_os_string();
    lock_os.push(".lock");
    PathBuf::from(lock_os)
}

fn lock_slot_for(lock_path: &Path) -> Arc<SlotLock> {
    let locks = FILE_LOCKS.get_or_init(|| Mutex::new(HashMap::new()));
    let key = mehh_ai::normalize_lock_path(lock_path);
    let mut guard = locks
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if guard.len() >= MAX_SYNC_LOCKS && !guard.contains_key(&key) {
        guard.retain(|_, slot| Arc::strong_count(slot) > 1);
    }
    guard
        .entry(key)
        .or_insert_with(|| Arc::new(SlotLock::new()))
        .clone()
}

fn acquire_in_proc_until(lock_path: &Path, deadline: Instant) -> anyhow::Result<InProcessLockGuard> {
    let slot = lock_slot_for(lock_path);
    let mut held = slot
        .held
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    while *held {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            anyhow::bail!(
                "Timed out waiting for in-process file lock on '{}'",
                lock_path.display()
            );
        }
        let (guard, wait_res) = slot
            .cv
            .wait_timeout(held, remaining)
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        held = guard;
        if *held && wait_res.timed_out() && Instant::now() >= deadline {
            anyhow::bail!(
                "Timed out waiting for in-process file lock on '{}'",
                lock_path.display()
            );
        }
    }
    *held = true;
    Ok(InProcessLockGuard {
        slot: Arc::clone(&slot),
    })
}

/// Acquires an advisory lock on `<path>.lock` using private parent directories (`0o700` on Unix)
/// and bounded polling (`try_lock` every 15ms, failing after `timeout`).
pub(crate) fn acquire_file_lock_with_timeout(
    path: &Path,
    timeout: Duration,
) -> anyhow::Result<SyncFileLockGuard> {
    let deadline = Instant::now() + timeout;
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        mehh_ai::oauth::create_private_dir_all(parent).with_context(|| {
            format!("Failed to create lock directory for '{}'", path.display())
        })?;
    }
    let lock_path = lock_path_for(path);
    let in_proc_guard = acquire_in_proc_until(&lock_path, deadline)?;

    let mut opts = std::fs::OpenOptions::new();
    opts.create(true).read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let file = opts
        .open(&lock_path)
        .with_context(|| format!("Failed to open lock file '{}'", lock_path.display()))?;

    loop {
        match file.try_lock() {
            Ok(()) => break,
            Err(std::fs::TryLockError::WouldBlock) => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    anyhow::bail!(
                        "Timed out waiting for OS file lock on '{}'",
                        lock_path.display()
                    );
                }
                std::thread::sleep(LOCK_POLL_INTERVAL.min(remaining));
            }
            Err(std::fs::TryLockError::Error(e)) => {
                return Err(e).with_context(|| {
                    format!("Failed to acquire OS file lock on '{}'", lock_path.display())
                });
            }
        }
    }

    Ok(SyncFileLockGuard {
        file: Some(file),
        _in_proc_guard: in_proc_guard,
    })
}

/// Acquires an advisory lock on `<path>.lock` with the default 30-second timeout.
pub(crate) fn acquire_file_lock(path: &Path) -> anyhow::Result<SyncFileLockGuard> {
    acquire_file_lock_with_timeout(path, DEFAULT_LOCK_TIMEOUT)
}

/// Runs `f` while holding an exclusive in-process + OS file lock on `<path>.lock`.
pub fn with_file_lock<T>(
    path: &Path,
    f: impl FnOnce() -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    let _guard = acquire_file_lock(path)?;
    f()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounded_lock_wait_evicts_idle_entries_past_128_cap_and_private_dir_0o700() {
        let dir = crate::TempTestDir::new("file_lock_cap_priv");
        for i in 0..160 {
            let p = dir.path().join(format!("store_{i}.json.lock"));
            let _ = lock_slot_for(&p);
        }
        let guard = FILE_LOCKS
            .get()
            .unwrap()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert!(
            guard.len() <= MAX_SYNC_LOCKS,
            "FILE_LOCKS must evict idle entries past cap, got {}",
            guard.len()
        );
        drop(guard);

        let priv_parent = dir.path().join("private_parent");
        let target = priv_parent.join("store.json");
        with_file_lock(&target, || Ok(())).expect("with_file_lock creates private parent");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&priv_parent).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o700, "lock parent dir must use 0o700 on Unix");
        }

        // Verify bounded in-process timeout fails rather than hanging when held.
        let held = acquire_file_lock(&target).expect("initial lock succeeds");
        let err = acquire_file_lock_with_timeout(&target, Duration::from_millis(30))
            .err()
            .expect("contended lock should time out quickly");
        assert!(
            err.to_string().contains("Timed out waiting"),
            "unexpected timeout message: {err}"
        );
        drop(held);

        // Verify OS file-lock polling also times out cleanly without touching the in-proc slot.
        let os_target = dir.path().join("os_contended.json");
        let os_lock_path = lock_path_for(&os_target);
        let external = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&os_lock_path)
            .unwrap();
        external.lock().unwrap();
        let os_err = acquire_file_lock_with_timeout(&os_target, Duration::from_millis(30))
            .err()
            .expect("OS-contended lock should time out cleanly");
        assert!(
            os_err.to_string().contains("Timed out waiting for OS file lock"),
            "unexpected OS timeout message: {os_err}"
        );
        let _ = external.unlock();
    }
}
