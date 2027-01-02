#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
use mehh_ai::{resolve_cache_retention, CacheRetention};
use mehh_test_support::{EnvVarGuard, ENV_MUTEX};

#[tokio::test]
async fn resolve_cache_retention_reads_mehh_env_and_ignores_pi_env() {
    let _env_lock = ENV_MUTEX.lock().await;
    {
        let _pi = EnvVarGuard::set("PI_CACHE_RETENTION", "none");
        let _mehh = EnvVarGuard::set("MEHH_CACHE_RETENTION", "");
        std::env::remove_var("MEHH_CACHE_RETENTION");
        assert_eq!(
            resolve_cache_retention(None),
            CacheRetention::Short,
            "legacy PI_CACHE_RETENTION must be ignored"
        );
    }

    {
        let _pi = EnvVarGuard::set("PI_CACHE_RETENTION", "none");
        let _mehh = EnvVarGuard::set("MEHH_CACHE_RETENTION", "long");
        assert_eq!(resolve_cache_retention(None), CacheRetention::Long);
    }

    {
        let _pi = EnvVarGuard::set("PI_CACHE_RETENTION", "long");
        let _mehh = EnvVarGuard::set("MEHH_CACHE_RETENTION", "none");
        assert_eq!(resolve_cache_retention(None), CacheRetention::None);
    }

    {
        let _mehh = EnvVarGuard::set("MEHH_CACHE_RETENTION", "none");
        assert_eq!(
            resolve_cache_retention(Some(CacheRetention::Long)),
            CacheRetention::Long,
            "explicit StreamOptions must still override MEHH_CACHE_RETENTION"
        );
    }
}
