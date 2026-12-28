//! Unified concurrency limiter shared across normal and speculative read tool executions.

use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::task::{Context, Poll, Waker};

use futures::future::{select, Either};
use tokio_util::sync::CancellationToken;

use crate::types::ConcurrencyBucket;

struct SemaphoreState {
    available: usize,
    next_id: u64,
    waiters: VecDeque<(u64, Waker)>,
    granted: VecDeque<u64>,
}

struct Semaphore {
    state: Mutex<SemaphoreState>,
}

struct OwnedSemaphorePermit {
    sem: Arc<Semaphore>,
}

impl Drop for OwnedSemaphorePermit {
    fn drop(&mut self) {
        let waker = {
            let mut st = mehh_ai::lock_recover(&self.sem.state);
            release_locked(&mut st)
        };
        if let Some(w) = waker {
            w.wake();
        }
    }
}

fn release_locked(st: &mut SemaphoreState) -> Option<Waker> {
    if let Some((id, waker)) = st.waiters.pop_front() {
        st.granted.push_back(id);
        Some(waker)
    } else {
        st.available = st.available.saturating_add(1);
        None
    }
}

struct AcquireFut {
    sem: Arc<Semaphore>,
    waiter_id: Option<u64>,
    acquired: bool,
}

impl Future for AcquireFut {
    type Output = OwnedSemaphorePermit;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        let mut st = mehh_ai::lock_recover(&this.sem.state);
        if let Some(id) = this.waiter_id {
            if let Some(pos) = st.granted.iter().position(|&g| g == id) {
                st.granted.remove(pos);
                this.waiter_id = None;
                this.acquired = true;
                return Poll::Ready(OwnedSemaphorePermit {
                    sem: Arc::clone(&this.sem),
                });
            }
            if let Some((_, waker)) = st.waiters.iter_mut().find(|(wid, _)| *wid == id) {
                if !waker.will_wake(cx.waker()) {
                    *waker = cx.waker().clone();
                }
            }
            return Poll::Pending;
        }
        if st.available > 0 && st.waiters.is_empty() {
            st.available -= 1;
            this.acquired = true;
            Poll::Ready(OwnedSemaphorePermit {
                sem: Arc::clone(&this.sem),
            })
        } else {
            let id = st.next_id;
            st.next_id = st.next_id.wrapping_add(1);
            st.waiters.push_back((id, cx.waker().clone()));
            this.waiter_id = Some(id);
            Poll::Pending
        }
    }
}

impl Drop for AcquireFut {
    fn drop(&mut self) {
        if self.acquired {
            return;
        }
        let Some(id) = self.waiter_id.take() else {
            return;
        };
        let waker = {
            let mut st = mehh_ai::lock_recover(&self.sem.state);
            if let Some(pos) = st.waiters.iter().position(|(wid, _)| *wid == id) {
                st.waiters.remove(pos);
                None
            } else if let Some(pos) = st.granted.iter().position(|&g| g == id) {
                st.granted.remove(pos);
                release_locked(&mut st)
            } else {
                None
            }
        };
        if let Some(w) = waker {
            w.wake();
        }
    }
}

impl Semaphore {
    fn new(permits: usize) -> Self {
        Self {
            state: Mutex::new(SemaphoreState {
                available: permits,
                next_id: 1,
                waiters: VecDeque::new(),
                granted: VecDeque::new(),
            }),
        }
    }

    fn available_permits(&self) -> usize {
        mehh_ai::lock_recover(&self.state).available
    }

    fn try_acquire_owned(self: Arc<Self>) -> Result<OwnedSemaphorePermit, ()> {
        let ok = {
            let mut st = mehh_ai::lock_recover(&self.state);
            if st.available > 0 && st.waiters.is_empty() {
                st.available -= 1;
                true
            } else {
                false
            }
        };
        if ok {
            Ok(OwnedSemaphorePermit { sem: self })
        } else {
            Err(())
        }
    }

    fn acquire_owned(self: Arc<Self>) -> AcquireFut {
        AcquireFut {
            sem: self,
            waiter_id: None,
            acquired: false,
        }
    }
}

const MAX_READ_CONCURRENCY: usize = 8;
const MAX_SCAN_CONCURRENCY: usize = 4;
const MAX_WEB_TOTAL_CONCURRENCY: usize = 4;
const MAX_WEB_PER_HOST_CONCURRENCY: usize = 2;
const MAX_WAITING_NODES: usize = 128;

/// Extracts and normalizes an ASCII lowercase hostname (without trailing dot or IPv6 brackets)
/// from a URL string without pulling in external URL parsing dependencies.
pub fn normalize_web_host(url_str: Option<&str>) -> Option<String> {
    let raw = url_str?.trim();
    if raw.is_empty() {
        return None;
    }
    let after_scheme = match raw.split_once("://") {
        Some((_, rest)) => rest,
        None => raw,
    };
    let authority_end = after_scheme
        .find(['/', '?', '#', '\\'])
        .unwrap_or(after_scheme.len());
    let authority = &after_scheme[..authority_end];
    let host_port = match authority.rsplit_once('@') {
        Some((_, hp)) => hp,
        None => authority,
    };
    let host = if let Some(rest) = host_port.strip_prefix('[') {
        rest.split_once(']')?.0
    } else if host_port.matches(':').count() >= 2 {
        // Bare IPv6 literal (e.g. normalized output re-fed as input): the
        // whole value is the host, never a host:port split. Without this,
        // "::1" re-normalizes to ":" and the host bucket key changes.
        host_port
    } else {
        match host_port.rsplit_once(':') {
            Some((h, port)) if !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) => h,
            _ => host_port,
        }
    };
    let trimmed = host.trim_end_matches('.');
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_ascii_lowercase())
    }
}

type WebHostSemMap = Arc<Mutex<HashMap<Option<String>, Arc<Semaphore>>>>;

/// Error returned by [`ReadLimits::try_acquire_owned`] when capacity is currently exhausted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TryAcquireError;

/// Permit guard returned by [`ReadLimits`]; releases all permits and prunes idle host buckets on drop.
pub struct ReadPermit {
    _host: Option<OwnedSemaphorePermit>,
    _bucket: Option<OwnedSemaphorePermit>,
    _global: OwnedSemaphorePermit,
    host_key: Option<Option<String>>,
    web_hosts: Option<WebHostSemMap>,
}

fn prune_idle_host(map: &mut HashMap<Option<String>, Arc<Semaphore>>, key: &Option<String>) {
    if let Some(sem) = map.get(key) {
        if Arc::strong_count(sem) == 1
            && sem.available_permits() == MAX_WEB_PER_HOST_CONCURRENCY
        {
            map.remove(key);
        }
    }
}

impl Drop for ReadPermit {
    fn drop(&mut self) {
        // Release host permit first so `available_permits()` reflects release before pruning.
        let _ = self._host.take();
        if let (Some(key), Some(hosts)) = (self.host_key.take(), self.web_hosts.take()) {
            let mut map = mehh_ai::lock_recover(&hosts);
            prune_idle_host(&mut map, &key);
        }
    }
}

struct WaitingGuard(Arc<AtomicUsize>);

impl Drop for WaitingGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Release);
    }
}

/// Shared concurrency limiter bounding normal and speculative read/scan/web tool calls together.
///
/// Permits are always acquired in strict `host -> web_total -> global` (and `read`/`scan -> global`)
/// order, with no mutex held across `.await`, guaranteeing deadlock freedom and immediate release on
/// completion, cancel, or drop.
pub struct ReadLimits {
    global_limit: usize,
    global: Arc<Semaphore>,
    read: Arc<Semaphore>,
    scan: Arc<Semaphore>,
    web_total: Arc<Semaphore>,
    web_hosts: WebHostSemMap,
    waiting: Arc<AtomicUsize>,
    max_waiting: usize,
}

impl ReadLimits {
    pub fn new(cpus: usize) -> Self {
        let cpus = cpus.max(1);
        let global_limit = MAX_READ_CONCURRENCY.min(cpus);
        let scan_limit = MAX_SCAN_CONCURRENCY.min(cpus);
        Self {
            global_limit,
            global: Arc::new(Semaphore::new(global_limit)),
            read: Arc::new(Semaphore::new(MAX_READ_CONCURRENCY)),
            scan: Arc::new(Semaphore::new(scan_limit)),
            web_total: Arc::new(Semaphore::new(MAX_WEB_TOTAL_CONCURRENCY)),
            web_hosts: Arc::new(Mutex::new(HashMap::new())),
            waiting: Arc::new(AtomicUsize::new(0)),
            max_waiting: MAX_WAITING_NODES,
        }
    }

    pub fn global_limit(&self) -> usize {
        self.global_limit
    }

    pub fn available_global(&self) -> usize {
        self.global.available_permits()
    }

    pub fn tracked_web_hosts(&self) -> usize {
        mehh_ai::lock_recover(&self.web_hosts).len()
    }

    fn cleanup_host(&self, host_key: &Option<String>) {
        // No per-host bucket was created for host-less Web calls.
        if host_key.is_none() {
            return;
        }
        let mut map = mehh_ai::lock_recover(&self.web_hosts);
        prune_idle_host(&mut map, host_key);
    }

    fn get_or_insert_host_sem(&self, host_key: Option<String>) -> Arc<Semaphore> {
        let mut map = mehh_ai::lock_recover(&self.web_hosts);
        map.retain(|k, sem| {
            k == &host_key
                || !(Arc::strong_count(sem) == 1
                    && sem.available_permits() == MAX_WEB_PER_HOST_CONCURRENCY)
        });
        Arc::clone(
            map.entry(host_key)
                .or_insert_with(|| Arc::new(Semaphore::new(MAX_WEB_PER_HOST_CONCURRENCY))),
        )
    }

    fn try_enter_waiter(&self) -> Result<WaitingGuard, String> {
        loop {
            let cur = self.waiting.load(Ordering::Acquire);
            if cur >= self.max_waiting {
                return Err("Read concurrency queue is full".to_string());
            }
            if self
                .waiting
                .compare_exchange_weak(cur, cur + 1, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                return Ok(WaitingGuard(Arc::clone(&self.waiting)));
            }
        }
    }

    /// Non-blocking permit acquisition for speculative tool execution before spawning.
    /// Returns `Ok(None)` for `ConcurrencyBucket::Other` (no read-pool permit needed),
    /// `Ok(Some(permit))` when acquired, or `Err(TryAcquireError)` when capacity is currently unavailable.
    pub fn try_acquire_owned(
        &self,
        bucket: &ConcurrencyBucket,
    ) -> Result<Option<ReadPermit>, TryAcquireError> {
        if matches!(bucket, ConcurrencyBucket::Other) {
            return Ok(None);
        }
        match bucket {
            ConcurrencyBucket::Read => {
                let read = self
                    .read
                    .clone()
                    .try_acquire_owned()
                    .map_err(|_| TryAcquireError)?;
                let global = self
                    .global
                    .clone()
                    .try_acquire_owned()
                    .map_err(|_| TryAcquireError)?;
                Ok(Some(ReadPermit {
                    _host: None,
                    _bucket: Some(read),
                    _global: global,
                    host_key: None,
                    web_hosts: None,
                }))
            }
            ConcurrencyBucket::Scan => {
                let scan = self
                    .scan
                    .clone()
                    .try_acquire_owned()
                    .map_err(|_| TryAcquireError)?;
                let global = self
                    .global
                    .clone()
                    .try_acquire_owned()
                    .map_err(|_| TryAcquireError)?;
                Ok(Some(ReadPermit {
                    _host: None,
                    _bucket: Some(scan),
                    _global: global,
                    host_key: None,
                    web_hosts: None,
                }))
            }
            ConcurrencyBucket::Web(raw_host) => {
                // Acquire host -> web_total -> global to stay in lockstep with acquire_owned.
                // Host-less Web calls skip the per-host semaphore entirely; otherwise
                // they would all share the single `None` bucket capped at 2,
                // silently lowering the web-total cap of 4.
                let host_key = raw_host
                    .as_deref()
                    .and_then(|h| normalize_web_host(Some(h)));
                let host_permit = if let Some(key) = &host_key {
                    let host_sem = self.get_or_insert_host_sem(Some(key.clone()));
                    match host_sem.try_acquire_owned() {
                        Ok(p) => Some(p),
                        Err(_) => {
                            self.cleanup_host(&host_key);
                            return Err(TryAcquireError);
                        }
                    }
                } else {
                    None
                };
                let web_total = match self.web_total.clone().try_acquire_owned() {
                    Ok(p) => p,
                    Err(_) => {
                        drop(host_permit);
                        self.cleanup_host(&host_key);
                        return Err(TryAcquireError);
                    }
                };
                let global = match self.global.clone().try_acquire_owned() {
                    Ok(p) => p,
                    Err(_) => {
                        drop(web_total);
                        drop(host_permit);
                        self.cleanup_host(&host_key);
                        return Err(TryAcquireError);
                    }
                };
                let has_host = host_key.is_some();
                Ok(Some(ReadPermit {
                    _host: host_permit,
                    _bucket: Some(web_total),
                    _global: global,
                    host_key: has_host.then_some(host_key),
                    web_hosts: has_host.then(|| Arc::clone(&self.web_hosts)),
                }))
            }
            ConcurrencyBucket::Other => unreachable!(),
        }
    }

    /// Acquires permits in strict host -> bucket -> global order without holding
    /// any mutex across `.await`, preventing a single slow host from holding
    /// shared `web_total` or `global` permits while blocked.
    pub async fn acquire_owned(
        &self,
        bucket: &ConcurrencyBucket,
        cancel: &CancellationToken,
    ) -> Result<Option<ReadPermit>, String> {
        if matches!(bucket, ConcurrencyBucket::Other) {
            return Ok(None);
        }
        if cancel.is_cancelled() {
            return Err("Tool call aborted because operation was cancelled".to_string());
        }
        let _waiter = self.try_enter_waiter()?;

        match bucket {
            ConcurrencyBucket::Read => {
                let read = acquire_or_cancel(Arc::clone(&self.read), cancel).await?;
                let global = acquire_or_cancel(Arc::clone(&self.global), cancel).await?;
                Ok(Some(ReadPermit {
                    _host: None,
                    _bucket: Some(read),
                    _global: global,
                    host_key: None,
                    web_hosts: None,
                }))
            }
            ConcurrencyBucket::Scan => {
                let scan = acquire_or_cancel(Arc::clone(&self.scan), cancel).await?;
                let global = acquire_or_cancel(Arc::clone(&self.global), cancel).await?;
                Ok(Some(ReadPermit {
                    _host: None,
                    _bucket: Some(scan),
                    _global: global,
                    host_key: None,
                    web_hosts: None,
                }))
            }
            ConcurrencyBucket::Web(raw_host) => {
                // Host-less Web calls skip the per-host semaphore (see try_acquire_owned).
                let host_key = raw_host
                    .as_deref()
                    .and_then(|h| normalize_web_host(Some(h)));
                let host_permit = if let Some(key) = &host_key {
                    let host_sem = self.get_or_insert_host_sem(Some(key.clone()));
                    match acquire_or_cancel(host_sem, cancel).await {
                        Ok(p) => Some(p),
                        Err(e) => {
                            self.cleanup_host(&host_key);
                            return Err(e);
                        }
                    }
                } else {
                    None
                };
                let web_total = match acquire_or_cancel(Arc::clone(&self.web_total), cancel).await {
                    Ok(p) => p,
                    Err(e) => {
                        drop(host_permit);
                        self.cleanup_host(&host_key);
                        return Err(e);
                    }
                };
                let global = match acquire_or_cancel(Arc::clone(&self.global), cancel).await {
                    Ok(p) => p,
                    Err(e) => {
                        drop(web_total);
                        drop(host_permit);
                        self.cleanup_host(&host_key);
                        return Err(e);
                    }
                };
                let has_host = host_key.is_some();
                Ok(Some(ReadPermit {
                    _host: host_permit,
                    _bucket: Some(web_total),
                    _global: global,
                    host_key: has_host.then_some(host_key),
                    web_hosts: has_host.then(|| Arc::clone(&self.web_hosts)),
                }))
            }
            ConcurrencyBucket::Other => unreachable!(),
        }
    }
}

async fn acquire_or_cancel(
    sem: Arc<Semaphore>,
    cancel: &CancellationToken,
) -> Result<OwnedSemaphorePermit, String> {
    let cancel_fut = std::pin::pin!(cancel.cancelled());
    let acq_fut = std::pin::pin!(sem.acquire_owned());
    match select(cancel_fut, acq_fut).await {
        Either::Left(_) => Err("Tool call aborted because operation was cancelled".to_string()),
        Either::Right((permit, _)) => Ok(permit),
    }
}

/// Returns the process-wide shared [`ReadLimits`] sized to available CPU parallelism.
pub fn shared_read_limits() -> Arc<ReadLimits> {
    static SHARED: OnceLock<Arc<ReadLimits>> = OnceLock::new();
    Arc::clone(SHARED.get_or_init(|| {
        let cpus = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1);
        Arc::new(ReadLimits::new(cpus))
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_web_host_handles_case_port_trailing_dot_and_ipv6() {
        assert_eq!(
            normalize_web_host(Some("https://Example.COM:443/path?q=1")),
            Some("example.com".to_string())
        );
        assert_eq!(
            normalize_web_host(Some("http://user:pw@sub.domain.org./x")),
            Some("sub.domain.org".to_string())
        );
        assert_eq!(
            normalize_web_host(Some("http://[::1]:8080/api")),
            Some("::1".to_string())
        );
        // Idempotent: normalized output re-fed as input must be a fixed point
        // (callers re-normalize the returned host key).
        for url in [
            "http://[::1]:8080/api",
            "http://[2001:DB8::1]:443/api",
            "https://Example.COM:443/path",
            "::1",
            "2001:db8::1",
        ] {
            let once = normalize_web_host(Some(url)).expect("host");
            let twice = normalize_web_host(Some(&once)).expect("host");
            assert_eq!(twice, once, "normalize must be idempotent for {url}");
        }
        assert_eq!(normalize_web_host(None), None);
        assert_eq!(normalize_web_host(Some("")), None);
    }

    #[tokio::test]
    async fn dc_limits_host_cleanup_and_cancel_release() {
        let limits = Arc::new(ReadLimits::new(16));
        let cancel = CancellationToken::new();

        let p1 = limits
            .acquire_owned(&ConcurrencyBucket::Web(Some("Example.COM.".into())), &cancel)
            .await
            .unwrap()
            .unwrap();
        let p2 = limits
            .acquire_owned(&ConcurrencyBucket::Web(Some("example.com".into())), &cancel)
            .await
            .unwrap()
            .unwrap();
        assert!(limits
            .try_acquire_owned(&ConcurrencyBucket::Web(Some("example.com".into())))
            .is_err());

        let waiter_limits = Arc::clone(&limits);
        let waiter_cancel = CancellationToken::new();
        let cancel_trigger = waiter_cancel.clone();
        let waiter = tokio::spawn(async move {
            waiter_limits
                .acquire_owned(&ConcurrencyBucket::Web(Some("example.com".into())), &waiter_cancel)
                .await
        });
        tokio::task::yield_now().await;
        cancel_trigger.cancel();
        assert!(waiter.await.unwrap().is_err());

        drop(p1);
        drop(p2);
        assert_eq!(limits.available_global(), 8);
        assert_eq!(limits.tracked_web_hosts(), 0);
    }

    #[test]
    fn web_without_host_uses_web_total_not_per_host_cap() {
        let limits = ReadLimits::new(16);
        let mut held = Vec::new();
        for _ in 0..MAX_WEB_TOTAL_CONCURRENCY {
            held.push(
                limits
                    .try_acquire_owned(&ConcurrencyBucket::Web(None))
                    .unwrap()
                    .unwrap(),
            );
        }
        assert!(
            limits
                .try_acquire_owned(&ConcurrencyBucket::Web(None))
                .is_err(),
            "5th host-less web call must hit MAX_WEB_TOTAL_CONCURRENCY"
        );
        assert_eq!(limits.tracked_web_hosts(), 0, "no per-host bucket for None");
        drop(held);
    }

    #[test]
    fn dc_read_limits_try_acquire_evicts_unused_host_on_err() {
        let limits = ReadLimits::new(8);
        let mut held = Vec::new();
        for i in 0..MAX_WEB_TOTAL_CONCURRENCY {
            let host = format!("busy-{i}.example");
            held.push(
                limits
                    .try_acquire_owned(&ConcurrencyBucket::Web(Some(host)))
                    .unwrap()
                    .unwrap(),
            );
        }
        let hosts_before = limits.tracked_web_hosts();
        assert!(limits
            .try_acquire_owned(&ConcurrencyBucket::Web(Some("evict-me.example".into())))
            .is_err());
        assert_eq!(
            limits.tracked_web_hosts(),
            hosts_before,
            "failed try_acquire_owned must evict the newly inserted unused host semaphore"
        );
        drop(held);
    }
}
