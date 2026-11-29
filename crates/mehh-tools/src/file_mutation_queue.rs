use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use tokio::sync::Mutex as TokioMutex;

type QueueMap = HashMap<String, Weak<TokioMutex<()>>>;

static QUEUES: std::sync::LazyLock<Mutex<QueueMap>> =
    std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));

/// A poisoned queue map must not abort the process during cleanup; the data
/// inside is only a lock registry, so recovering the inner value is safe.
fn lock_queues() -> MutexGuard<'static, QueueMap> {
    QUEUES.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

pub fn get_mutation_queue_key(file_path: &Path) -> String {
    let canonical = crate::core::context::canonicalize_lossy(file_path);
    let normalized = crate::core::context::normalize_path_for_comparison(&canonical);
    normalized.to_string_lossy().replace('\\', "/")
}

struct QueueCleanupGuard {
    key: String,
}

impl Drop for QueueCleanupGuard {
    fn drop(&mut self) {
        let mut map = lock_queues();
        if map
            .get(&self.key)
            .is_some_and(|weak| weak.strong_count() == 0)
        {
            map.remove(&self.key);
        }
    }
}

fn get_or_insert_lock(map: &mut QueueMap, key: &str) -> Arc<TokioMutex<()>> {
    match map.get(key).and_then(Weak::upgrade) {
        Some(existing) => existing,
        None => {
            let created = Arc::new(TokioMutex::new(()));
            map.insert(key.to_string(), Arc::downgrade(&created));
            created
        }
    }
}

pub async fn with_file_mutation_queue_key<F, Fut, T>(file_path: &Path, f: F) -> T
where
    F: FnOnce(String) -> Fut,
    Fut: std::future::Future<Output = T>,
{
    // canonicalize() hits the filesystem; keep it off the Tokio worker.
    let key = {
        let path = file_path.to_path_buf();
        match tokio::task::spawn_blocking(move || get_mutation_queue_key(&path)).await {
            Ok(key) => key,
            Err(_) => get_mutation_queue_key(file_path),
        }
    };

    // Declared before `lock` so unwinding drops lock (and its guard) first.
    let cleanup = QueueCleanupGuard { key: key.clone() };
    let lock = {
        let mut map = lock_queues();
        get_or_insert_lock(&mut map, &key)
    };

    let guard = lock.lock().await;
    let result = f(key).await;
    drop(guard);
    drop(lock);
    drop(cleanup);
    result
}

pub async fn with_file_mutation_queue_keys<F, Fut, T>(file_paths: &[PathBuf], f: F) -> T
where
    F: FnOnce(Vec<String>) -> Fut,
    Fut: std::future::Future<Output = T>,
{
    if file_paths.is_empty() {
        return f(Vec::new()).await;
    }

    let positional_keys: Vec<String> = {
        let paths = file_paths.to_vec();
        match tokio::task::spawn_blocking(move || {
            paths
                .iter()
                .map(|p| get_mutation_queue_key(p))
                .collect::<Vec<_>>()
        })
        .await
        {
            Ok(keys) => keys,
            Err(_) => file_paths
                .iter()
                .map(|p| get_mutation_queue_key(p))
                .collect(),
        }
    };

    let unique_keys: BTreeSet<String> = positional_keys.iter().cloned().collect();
    // Declared before `locks` and `guards` so drop/cancel unwinds guards -> locks -> cleanups.
    let cleanups: Vec<QueueCleanupGuard> = unique_keys
        .iter()
        .map(|k| QueueCleanupGuard { key: k.clone() })
        .collect();
    let locks: Vec<Arc<TokioMutex<()>>> = {
        let mut map = lock_queues();
        unique_keys
            .iter()
            .map(|k| get_or_insert_lock(&mut map, k))
            .collect()
    };

    let mut guards = Vec::with_capacity(locks.len());
    for lock in &locks {
        guards.push(lock.lock().await);
    }
    let result = f(positional_keys).await;
    drop(guards);
    drop(locks);
    drop(cleanups);
    result
}

pub async fn with_file_mutation_queue<Fut, T>(file_path: &Path, future: Fut) -> T
where
    Fut: std::future::Future<Output = T>,
{
    with_file_mutation_queue_key(file_path, |_| future).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use tokio::time::{sleep, Duration};

    #[tokio::test]
    async fn same_file_writes_serialize_different_files_parallel() {
        let temp_dir = crate::TempTestDir::new("mutation_queue");
        let file_a = temp_dir.path().join("foo.txt");
        let file_b = temp_dir.path().join("bar.txt");
        std::fs::write(&file_a, "initial a\n").unwrap();
        std::fs::write(&file_b, "initial b\n").unwrap();

        // 1. Same file with canonical path vs relative/non-canonical path
        let active_concurrent = Arc::new(AtomicUsize::new(0));
        let max_concurrent_same_file = Arc::new(AtomicUsize::new(0));

        let f_a1 = file_a.clone();
        let act1 = active_concurrent.clone();
        let max1 = max_concurrent_same_file.clone();
        let task1 = tokio::spawn(async move {
            with_file_mutation_queue(&f_a1, async {
                let cur = act1.fetch_add(1, Ordering::SeqCst) + 1;
                max1.fetch_max(cur, Ordering::SeqCst);
                sleep(Duration::from_millis(50)).await;
                act1.fetch_sub(1, Ordering::SeqCst);
            })
            .await;
        });

        // Use a non-canonical path representation for the same file
        let f_a2 = temp_dir.path().join("./foo.txt");
        let act2 = active_concurrent.clone();
        let max2 = max_concurrent_same_file.clone();
        let task2 = tokio::spawn(async move {
            with_file_mutation_queue(&f_a2, async {
                let cur = act2.fetch_add(1, Ordering::SeqCst) + 1;
                max2.fetch_max(cur, Ordering::SeqCst);
                sleep(Duration::from_millis(50)).await;
                act2.fetch_sub(1, Ordering::SeqCst);
            })
            .await;
        });

        let _ = tokio::join!(task1, task2);
        assert_eq!(
            max_concurrent_same_file.load(Ordering::SeqCst),
            1,
            "two tasks on the same file must be strictly serialized"
        );

        // 2. Different files run concurrently
        let active_diff = Arc::new(AtomicUsize::new(0));
        let max_concurrent_diff = Arc::new(AtomicUsize::new(0));
        let barrier = Arc::new(tokio::sync::Barrier::new(2));

        let act_a = active_diff.clone();
        let max_diff_a = max_concurrent_diff.clone();
        let barrier_a = barrier.clone();
        let t_a = tokio::spawn(async move {
            with_file_mutation_queue(&file_a, async {
                let cur = act_a.fetch_add(1, Ordering::SeqCst) + 1;
                max_diff_a.fetch_max(cur, Ordering::SeqCst);
                tokio::time::timeout(Duration::from_secs(2), barrier_a.wait())
                    .await
                    .expect("task A timed out waiting for concurrent task B");
                act_a.fetch_sub(1, Ordering::SeqCst);
            })
            .await;
        });

        let act_b = active_diff.clone();
        let max_diff_b = max_concurrent_diff.clone();
        let barrier_b = barrier;
        let t_b = tokio::spawn(async move {
            with_file_mutation_queue(&file_b, async {
                let cur = act_b.fetch_add(1, Ordering::SeqCst) + 1;
                max_diff_b.fetch_max(cur, Ordering::SeqCst);
                tokio::time::timeout(Duration::from_secs(2), barrier_b.wait())
                    .await
                    .expect("task B timed out waiting for concurrent task A");
                act_b.fetch_sub(1, Ordering::SeqCst);
            })
            .await;
        });

        let (res_a, res_b) = tokio::join!(t_a, t_b);
        res_a.unwrap();
        res_b.unwrap();
        assert_eq!(
            max_concurrent_diff.load(Ordering::SeqCst),
            2,
            "two tasks on distinct files must run in parallel"
        );
    }

    #[test]
    fn test_mutation_queue_key_identical_before_and_after_creation() {
        let temp_dir = crate::TempTestDir::new("key_norm");
        let non_existent = temp_dir.path().join("does_not_exist_yet.txt");

        let key_before = get_mutation_queue_key(&non_existent);
        std::fs::write(&non_existent, "hello").unwrap();
        let key_after = get_mutation_queue_key(&non_existent);

        assert_eq!(
            key_before, key_after,
            "Queue key must be identical before and after file creation"
        );
    }

    #[test]
    fn test_mutation_queue_key_multilevel_nonexistent() {
        let temp_dir = crate::TempTestDir::new("key_multilevel");
        let non_existent = temp_dir.path().join("sub1").join("sub2").join("deep_file.txt");

        let key_before = get_mutation_queue_key(&non_existent);
        std::fs::create_dir_all(non_existent.parent().unwrap()).unwrap();
        std::fs::write(&non_existent, "hello deep").unwrap();
        let key_after = get_mutation_queue_key(&non_existent);

        assert_eq!(
            key_before, key_after,
            "Queue key must be identical before and after multilevel directory/file creation"
        );
    }

    #[tokio::test]
    async fn test_mutation_queue_cleanup_on_cancellation() {
        let temp_dir = crate::TempTestDir::new("queue_cleanup");
        let file = temp_dir.path().join("cancel.txt");

        let f1 = file.clone();
        let hold_task = tokio::spawn(async move {
            with_file_mutation_queue(&f1, async {
                sleep(Duration::from_millis(100)).await;
            })
            .await;
        });

        sleep(Duration::from_millis(20)).await;

        let f2 = file.clone();
        let _ = tokio::time::timeout(Duration::from_millis(20), async {
            with_file_mutation_queue(&f2, async {
                panic!("should not run");
            })
            .await;
        })
        .await;

        hold_task.await.unwrap();

        let key = get_mutation_queue_key(&file);
        let map = QUEUES.lock().unwrap();
        assert!(
            !map.contains_key(&key),
            "Queue entry must be removed after hold_task and cancelled task finish"
        );
    }

    #[test]
    fn test_mutation_queue_key_resolves_symlinks_before_folding_parent_dir() {
        let ws = crate::TempTestDir::new("queue_symlink_ws");
        let outside = crate::TempTestDir::new("queue_symlink_outside");
        let outside_sub = outside.path().join("sub");
        std::fs::create_dir_all(&outside_sub).unwrap();
        let link = ws.path().join("symlink");

        #[cfg(unix)]
        let link_res = std::os::unix::fs::symlink(&outside_sub, &link);
        #[cfg(windows)]
        let link_res = std::os::windows::fs::symlink_dir(&outside_sub, &link);
        #[cfg(not(any(unix, windows)))]
        let link_res: std::io::Result<()> = Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "unsupported",
        ));

        if let Err(e) = link_res {
            eprintln!("skipping symlink queue key test: {e}");
            return;
        }

        let via_symlink = link.join("..").join("new.txt");
        let direct_outside = outside.path().join("new.txt");
        let direct_ws = ws.path().join("new.txt");
        assert_eq!(
            get_mutation_queue_key(&via_symlink),
            get_mutation_queue_key(&direct_outside)
        );
        assert_ne!(
            get_mutation_queue_key(&via_symlink),
            get_mutation_queue_key(&direct_ws)
        );
    }

    #[tokio::test]
    async fn multi_key_lock_acquires_sorted_deduplicated_order_without_deadlock() {
        let dir = crate::TempTestDir::new("multi_key_lock");
        let a = dir.path().join("a.txt");
        let b = dir.path().join("b.txt");
        std::fs::write(&a, b"a").unwrap();
        std::fs::write(&b, b"b").unwrap();

        let active = Arc::new(AtomicUsize::new(0));
        let max_active = Arc::new(AtomicUsize::new(0));

        let a1 = a.clone();
        let b1 = b.clone();
        let act1 = active.clone();
        let max1 = max_active.clone();
        let t1 = tokio::spawn(async move {
            with_file_mutation_queue_keys(&[a1, b1], |keys| async move {
                let cur = act1.fetch_add(1, Ordering::SeqCst) + 1;
                max1.fetch_max(cur, Ordering::SeqCst);
                sleep(Duration::from_millis(60)).await;
                act1.fetch_sub(1, Ordering::SeqCst);
                keys
            })
            .await
        });

        let a2 = a.clone();
        let b2 = b.clone();
        let act2 = active.clone();
        let max2 = max_active.clone();
        let t2 = tokio::spawn(async move {
            with_file_mutation_queue_keys(&[b2, a2.clone(), a2], |keys| async move {
                let cur = act2.fetch_add(1, Ordering::SeqCst) + 1;
                max2.fetch_max(cur, Ordering::SeqCst);
                sleep(Duration::from_millis(60)).await;
                act2.fetch_sub(1, Ordering::SeqCst);
                keys
            })
            .await
        });

        let (r1, r2) = tokio::time::timeout(Duration::from_secs(3), async {
            let (x, y) = tokio::join!(t1, t2);
            (x.unwrap(), y.unwrap())
        })
        .await
        .expect("sorted multi-key lock must not deadlock");

        assert_eq!(r1.len(), 2);
        assert_eq!(r2.len(), 3);
        assert_eq!(r2[0], get_mutation_queue_key(&b));
        assert_eq!(r2[1], get_mutation_queue_key(&a));
        assert_eq!(r2[2], r2[1]);
        assert_eq!(max_active.load(Ordering::SeqCst), 1);

        // Empty path list invokes callback cleanly without touching QUEUES.
        let empty = with_file_mutation_queue_keys(&[], |k| async move { k }).await;
        assert!(empty.is_empty());

        // Cancellation while waiting cleans up QUEUES map entries once holder finishes.
        let (locked_tx, locked_rx) = tokio::sync::oneshot::channel::<()>();
        let a3 = a.clone();
        let b3 = b.clone();
        let hold = tokio::spawn(async move {
            with_file_mutation_queue_keys(&[a3, b3], |_| async {
                let _ = locked_tx.send(());
                sleep(Duration::from_millis(80)).await;
            })
            .await;
        });
        locked_rx.await.unwrap();

        let a4 = a.clone();
        let b4 = b.clone();
        let _ = tokio::time::timeout(Duration::from_millis(20), async move {
            with_file_mutation_queue_keys(&[b4, a4], |_| async {
                panic!("cancelled waiter must not execute");
            })
            .await;
        })
        .await;
        hold.await.unwrap();

        let key_a = get_mutation_queue_key(&a);
        let key_b = get_mutation_queue_key(&b);
        let map = lock_queues();
        assert!(!map.contains_key(&key_a), "key_a leaked: {key_a}");
        assert!(!map.contains_key(&key_b), "key_b leaked: {key_b}");
    }
}
