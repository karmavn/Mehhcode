#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
use mehh_ai::{resolve_cache_retention, CacheRetention};

static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

struct EnvRestore<'a> {
    key: &'static str,
    prev: Option<String>,
    _lock: &'a std::sync::MutexGuard<'a, ()>,
}

impl<'a> EnvRestore<'a> {
    fn set(key: &'static str, val: Option<&str>, lock: &'a std::sync::MutexGuard<'a, ()>) -> Self {
        let prev = std::env::var(key).ok();
        match val {
            Some(v) => std::env::set_var(key, v),
            None => std::env::remove_var(key),
        }
        Self {
            key,
            prev,
            _lock: lock,
        }
    }
}

impl Drop for EnvRestore<'_> {
    fn drop(&mut self) {
        match &self.prev {
            Some(v) => std::env::set_var(self.key, v),
            None => std::env::remove_var(self.key),
        }
    }
}

#[test]
fn resolve_cache_retention_reads_mehh_env_and_ignores_pi_env() {
    let env_lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    {
        let _pi = EnvRestore::set("PI_CACHE_RETENTION", Some("none"), &env_lock);
        let _mehh = EnvRestore::set("MEHH_CACHE_RETENTION", None, &env_lock);
        assert_eq!(
            resolve_cache_retention(None),
            CacheRetention::Short,
            "legacy PI_CACHE_RETENTION must be ignored"
        );
    }

    {
        let _pi = EnvRestore::set("PI_CACHE_RETENTION", Some("none"), &env_lock);
        let _mehh = EnvRestore::set("MEHH_CACHE_RETENTION", Some("long"), &env_lock);
        assert_eq!(resolve_cache_retention(None), CacheRetention::Long);
    }

    {
        let _pi = EnvRestore::set("PI_CACHE_RETENTION", Some("long"), &env_lock);
        let _mehh = EnvRestore::set("MEHH_CACHE_RETENTION", Some("none"), &env_lock);
        assert_eq!(resolve_cache_retention(None), CacheRetention::None);
    }

    {
        let _mehh = EnvRestore::set("MEHH_CACHE_RETENTION", Some("none"), &env_lock);
        assert_eq!(
            resolve_cache_retention(Some(CacheRetention::Long)),
            CacheRetention::Long,
            "explicit StreamOptions must still override MEHH_CACHE_RETENTION"
        );
    }
}
