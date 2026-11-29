use mehh_ai::{resolve_cache_retention, CacheRetention};

struct EnvRestore {
    key: &'static str,
    prev: Option<String>,
}

impl EnvRestore {
    fn set(key: &'static str, val: Option<&str>) -> Self {
        let prev = std::env::var(key).ok();
        match val {
            Some(v) => std::env::set_var(key, v),
            None => std::env::remove_var(key),
        }
        Self { key, prev }
    }
}

impl Drop for EnvRestore {
    fn drop(&mut self) {
        match &self.prev {
            Some(v) => std::env::set_var(self.key, v),
            None => std::env::remove_var(self.key),
        }
    }
}

#[test]
fn resolve_cache_retention_reads_mehh_env_and_ignores_pi_env() {
    {
        let _pi = EnvRestore::set("PI_CACHE_RETENTION", Some("none"));
        let _mehh = EnvRestore::set("MEHH_CACHE_RETENTION", None);
        assert_eq!(
            resolve_cache_retention(None),
            CacheRetention::Short,
            "legacy PI_CACHE_RETENTION must be ignored"
        );
    }

    {
        let _pi = EnvRestore::set("PI_CACHE_RETENTION", Some("none"));
        let _mehh = EnvRestore::set("MEHH_CACHE_RETENTION", Some("long"));
        assert_eq!(resolve_cache_retention(None), CacheRetention::Long);
    }

    {
        let _pi = EnvRestore::set("PI_CACHE_RETENTION", Some("long"));
        let _mehh = EnvRestore::set("MEHH_CACHE_RETENTION", Some("none"));
        assert_eq!(resolve_cache_retention(None), CacheRetention::None);
    }

    {
        let _mehh = EnvRestore::set("MEHH_CACHE_RETENTION", Some("none"));
        assert_eq!(
            resolve_cache_retention(Some(CacheRetention::Long)),
            CacheRetention::Long,
            "explicit StreamOptions must still override MEHH_CACHE_RETENTION"
        );
    }
}
