//! In-memory HTTP response cache, ported from `searx/cache.py`.
//!
//! Upstream configuration equivalents are `cache.ttl` (default 300 s) and
//! `cache.max_bytes` (default 8 MB); the cache is a bounded LRU with a TTL.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

/// Cached response payload (a clone of the parts engines look at).
#[derive(Debug, Clone)]
pub struct CachedResponse {
    pub status: u16,
    pub final_url: String,
    pub headers: std::collections::BTreeMap<String, String>,
    pub body: std::sync::Arc<Vec<u8>>,
    /// `ETag` validator from the origin, kept for conditional revalidation.
    pub etag: Option<String>,
    /// `Last-Modified` validator from the origin, kept for revalidation.
    pub last_modified: Option<String>,
    /// Every URL the request chain visited, initial URL first. Served
    /// cache hits re-run destination policy over this chain, so a hop
    /// that became denied after the fetch fails the hit instead of
    /// serving the body.
    pub redirect_chain: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CacheStats {
    pub hit: u64,
    pub miss: u64,
    pub entries: usize,
    pub bytes: usize,
    pub error: u64,
}

struct Entry {
    stored: Instant,
    response: CachedResponse,
    size: usize,
}

#[derive(Default)]
struct Inner {
    entries: HashMap<String, Entry>,
    order: VecDeque<String>,
    bytes: usize,
}

/// A TTL + LRU cache for engine responses.
pub struct ResponseCache {
    inner: Mutex<Inner>,
    ttl: Duration,
    max_bytes: usize,
    hit: AtomicU64,
    miss: AtomicU64,
    error: AtomicU64,
}

impl Default for ResponseCache {
    fn default() -> Self {
        Self::new(Duration::from_secs(300), 8 * 1024 * 1024)
    }
}

impl ResponseCache {
    pub fn new(ttl: Duration, max_bytes: usize) -> Self {
        Self {
            inner: Mutex::new(Inner::default()),
            ttl,
            max_bytes,
            hit: AtomicU64::new(0),
            miss: AtomicU64::new(0),
            error: AtomicU64::new(0),
        }
    }

    /// The cache key of a request: method + URL + body.
    pub fn key(method: &str, url: &str, body: &str) -> String {
        format!("{method} {url} {body}")
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Return a fresh entry. An expired entry counts as a miss but stays
    /// stored so `get_with_stale` can revalidate it with the origin.
    pub fn get(&self, key: &str) -> Option<CachedResponse> {
        let inner = self.lock();
        match inner.entries.get(key) {
            Some(entry) if entry.stored.elapsed() <= self.ttl => {
                self.hit.fetch_add(1, Ordering::Relaxed);
                Some(entry.response.clone())
            }
            _ => {
                self.miss.fetch_add(1, Ordering::Relaxed);
                None
            }
        }
    }

    /// Return the entry even when its TTL elapsed, for conditional
    /// revalidation. Counters stay untouched; callers decide how a stale
    /// lookup is counted.
    pub fn get_with_stale(&self, key: &str) -> Option<CachedResponse> {
        let inner = self.lock();
        inner.entries.get(key).map(|entry| entry.response.clone())
    }

    /// Extend the TTL of an existing entry after a 304 revalidation.
    /// Returns whether the entry was still stored.
    pub fn refresh(&self, key: &str) -> bool {
        let mut inner = self.lock();
        match inner.entries.get_mut(key) {
            Some(entry) => {
                entry.stored = Instant::now();
                true
            }
            None => false,
        }
    }

    pub fn set(&self, key: &str, response: CachedResponse) {
        let size = response.body.len() + key.len() + 128;
        if size > self.max_bytes {
            self.error.fetch_add(1, Ordering::Relaxed);
            return;
        }
        let mut inner = self.lock();
        self.remove_locked(&mut inner, key);
        inner.bytes += size;
        inner.entries.insert(
            key.to_string(),
            Entry {
                stored: Instant::now(),
                response,
                size,
            },
        );
        inner.order.push_back(key.to_string());
        self.evict_locked(&mut inner);
    }

    fn remove_locked(&self, inner: &mut Inner, key: &str) {
        if let Some(entry) = inner.entries.remove(key) {
            inner.bytes = inner.bytes.saturating_sub(entry.size);
            if let Some(position) = inner.order.iter().position(|candidate| candidate == key) {
                inner.order.remove(position);
            }
        }
    }

    fn evict_locked(&self, inner: &mut Inner) {
        while inner.bytes > self.max_bytes {
            let Some(key) = inner.order.pop_front() else {
                break;
            };
            if let Some(entry) = inner.entries.remove(&key) {
                inner.bytes = inner.bytes.saturating_sub(entry.size);
            }
        }
    }

    /// Drop every entry (used by tests and `/stats`).
    pub fn clear(&self) {
        let mut inner = self.lock();
        inner.entries.clear();
        inner.order.clear();
        inner.bytes = 0;
    }

    pub fn stats(&self) -> CacheStats {
        let inner = self.lock();
        CacheStats {
            hit: self.hit.load(Ordering::Relaxed),
            miss: self.miss.load(Ordering::Relaxed),
            entries: inner.entries.len(),
            bytes: inner.bytes,
            error: self.error.load(Ordering::Relaxed),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn response(body: &str) -> CachedResponse {
        CachedResponse {
            status: 200,
            final_url: "https://example.com/".into(),
            headers: Default::default(),
            body: std::sync::Arc::new(body.as_bytes().to_vec()),
            etag: None,
            last_modified: None,
            redirect_chain: Vec::new(),
        }
    }

    #[test]
    fn stored_responses_are_returned() {
        let cache = ResponseCache::default();
        cache.set("GET https://example.com/ ", response("hello"));
        let cached = cache.get("GET https://example.com/ ").expect("cached");
        assert_eq!(cached.body.len(), 5);
        assert_eq!(cache.stats().hit, 1);
    }

    #[test]
    fn missing_keys_count_as_misses() {
        let cache = ResponseCache::default();
        assert!(cache.get("nope").is_none());
        assert_eq!(cache.stats().miss, 1);
    }

    #[test]
    fn entries_expire_after_the_ttl() {
        let cache = ResponseCache::new(Duration::from_millis(0), 1024);
        cache.set("key", response("x"));
        std::thread::sleep(Duration::from_millis(2));
        assert!(cache.get("key").is_none());
    }

    #[test]
    fn the_cache_stays_within_its_size_budget() {
        let cache = ResponseCache::new(Duration::from_secs(60), 200);
        for index in 0..50 {
            cache.set(&format!("key-{index}"), response(&"x".repeat(64)));
        }
        assert!(cache.stats().bytes <= 200);
    }

    #[test]
    fn oversized_responses_are_not_cached() {
        let cache = ResponseCache::new(Duration::from_secs(60), 16);
        cache.set("key", response(&"x".repeat(100)));
        assert!(cache.get("key").is_none());
    }

    #[test]
    fn expired_entries_are_kept_for_revalidation() {
        let cache = ResponseCache::new(Duration::from_millis(0), 1024);
        cache.set("key", response("x"));
        std::thread::sleep(Duration::from_millis(2));
        assert!(cache.get("key").is_none());
        let stale = cache.get_with_stale("key").expect("stale entry");
        assert_eq!(stale.body.as_slice(), b"x");
    }

    #[test]
    fn refresh_extends_the_ttl_of_an_entry() {
        let cache = ResponseCache::new(Duration::from_millis(200), 1024);
        cache.set("key", response("x"));
        std::thread::sleep(Duration::from_millis(250));
        assert!(cache.get("key").is_none());
        assert!(cache.refresh("key"));
        assert!(cache.get("key").is_some());
        assert!(!cache.refresh("missing"));
    }
}

/// Cache backend (in-process memory).
pub enum CacheBackend {
    Memory(ResponseCache),
}

/// Cache facade used by the network layer and the HTTP handlers.
pub struct Cache {
    backend: CacheBackend,
    requests: Mutex<HashMap<String, Weak<tokio::sync::Mutex<()>>>>,
}

impl Default for Cache {
    fn default() -> Self {
        Self {
            backend: CacheBackend::Memory(ResponseCache::default()),
            requests: Mutex::default(),
        }
    }
}

impl Cache {
    pub fn memory(ttl: Duration, max_bytes: usize) -> Self {
        Self {
            backend: CacheBackend::Memory(ResponseCache::new(ttl, max_bytes)),
            requests: Mutex::default(),
        }
    }

    /// Coordinate cache misses without serializing unrelated requests. Weak
    /// entries do not keep completed requests alive; prune them on the next miss.
    /// Dropping a cancelled fetch also releases its lock for the next caller.
    pub(crate) fn request_lock(&self, key: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut requests = self
            .requests
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        requests.retain(|_, lock| lock.strong_count() > 0);
        if let Some(lock) = requests.get(key).and_then(Weak::upgrade) {
            return lock;
        }
        let lock = Arc::new(tokio::sync::Mutex::new(()));
        requests.insert(key.to_owned(), Arc::downgrade(&lock));
        lock
    }

    pub fn key(method: &str, url: &str, body: &str) -> String {
        ResponseCache::key(method, url, body)
    }

    pub async fn get(&self, key: &str) -> Option<CachedResponse> {
        match &self.backend {
            CacheBackend::Memory(cache) => cache.get(key),
        }
    }

    pub async fn set(&self, key: &str, response: CachedResponse) {
        match &self.backend {
            CacheBackend::Memory(cache) => cache.set(key, response),
        }
    }

    /// Like `get`, but an expired entry is also returned so its validators
    /// can be revalidated with a conditional request.
    pub async fn get_with_stale(&self, key: &str) -> Option<CachedResponse> {
        match &self.backend {
            CacheBackend::Memory(cache) => cache.get_with_stale(key),
        }
    }

    /// Extend the TTL of an existing entry after a 304 revalidation.
    /// Returns whether the entry was still stored.
    pub async fn refresh(&self, key: &str) -> bool {
        match &self.backend {
            CacheBackend::Memory(cache) => cache.refresh(key),
        }
    }

    pub async fn clear(&self) {
        match &self.backend {
            CacheBackend::Memory(cache) => cache.clear(),
        }
    }

    pub fn stats(&self) -> CacheStats {
        match &self.backend {
            CacheBackend::Memory(cache) => cache.stats(),
        }
    }
}
