//! Shared test-only helpers for the mehh workspace.
//!
//! This crate is only ever used as a dev-dependency. It unifies the
//! process-global-environment test scaffolding (mutex, home-directory
//! guard, single-var guard, temp dirs) that each crate previously copied
//! into its own lib.rs. Statics here remain singletons within each test
//! binary, so sharing the definition is semantics-preserving.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

/// Serializes tests that mutate process-global environment variables.
pub static ENV_MUTEX: LazyLock<tokio::sync::Mutex<()>> =
    LazyLock::new(|| tokio::sync::Mutex::new(()));

/// A temporary directory for tests, removed on drop.
pub struct TempTestDir(PathBuf);

impl TempTestDir {
    pub fn new(prefix: &str) -> Self {
        static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let id = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "mehh_test_{prefix}_{}_{}",
            std::process::id(),
            id
        ));
        let _ = std::fs::create_dir_all(&path);
        Self(path)
    }

    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempTestDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// RAII guard redirecting `USERPROFILE` and `HOME` (and clearing `HOMEDRIVE`/`HOMEPATH`)
/// for tests holding [`ENV_MUTEX`].
pub struct HomeGuard {
    prev_userprofile: Option<OsString>,
    prev_home: Option<OsString>,
    prev_homedrive: Option<OsString>,
    prev_homepath: Option<OsString>,
}

impl HomeGuard {
    /// Redirects `USERPROFILE` and `HOME` to `path` while holding [`ENV_MUTEX`].
    pub fn enter(path: &Path, _lock: &tokio::sync::MutexGuard<'_, ()>) -> Self {
        let prev_userprofile = std::env::var_os("USERPROFILE");
        let prev_home = std::env::var_os("HOME");
        let prev_homedrive = std::env::var_os("HOMEDRIVE");
        let prev_homepath = std::env::var_os("HOMEPATH");
        std::env::set_var("USERPROFILE", path);
        std::env::set_var("HOME", path);
        std::env::remove_var("HOMEDRIVE");
        std::env::remove_var("HOMEPATH");
        Self {
            prev_userprofile,
            prev_home,
            prev_homedrive,
            prev_homepath,
        }
    }
}

impl Drop for HomeGuard {
    fn drop(&mut self) {
        match self.prev_userprofile.take() {
            Some(v) => std::env::set_var("USERPROFILE", v),
            None => std::env::remove_var("USERPROFILE"),
        }
        match self.prev_home.take() {
            Some(v) => std::env::set_var("HOME", v),
            None => std::env::remove_var("HOME"),
        }
        match self.prev_homedrive.take() {
            Some(v) => std::env::set_var("HOMEDRIVE", v),
            None => std::env::remove_var("HOMEDRIVE"),
        }
        match self.prev_homepath.take() {
            Some(v) => std::env::set_var("HOMEPATH", v),
            None => std::env::remove_var("HOMEPATH"),
        }
    }
}

/// RAII guard for a single environment variable: sets it on creation and
/// restores the previous value (or removes it) on drop.
pub struct EnvVarGuard {
    key: &'static str,
    prev: Option<OsString>,
}

impl EnvVarGuard {
    pub fn set(key: &'static str, val: &str) -> Self {
        let prev = std::env::var_os(key);
        std::env::set_var(key, val);
        Self { key, prev }
    }
}

impl Drop for EnvVarGuard {
    fn drop(&mut self) {
        match &self.prev {
            Some(v) => std::env::set_var(self.key, v),
            None => std::env::remove_var(self.key),
        }
    }
}

/// RAII guard clearing every known provider API-key env var (plus common
/// extras) for the guard's lifetime, restoring previous values on drop.
/// Callers must hold [`ENV_MUTEX`].
pub struct ProviderEnvClearGuard(Vec<(&'static str, Option<OsString>)>);

impl ProviderEnvClearGuard {
    pub fn clear_all() -> Self {
        let mut saved = Vec::new();
        for spec in mehh_ai::KNOWN_PROVIDERS {
            saved.push((spec.env_var, std::env::var_os(spec.env_var)));
            std::env::remove_var(spec.env_var);
        }
        for extra in ["GOOGLE_API_KEY", "AWS_BEARER_TOKEN_BEDROCK", "API_KEY"] {
            saved.push((extra, std::env::var_os(extra)));
            std::env::remove_var(extra);
        }
        Self(saved)
    }
}

impl Drop for ProviderEnvClearGuard {
    fn drop(&mut self) {
        for (k, v) in self.0.drain(..) {
            match v {
                Some(val) => std::env::set_var(k, val),
                None => std::env::remove_var(k),
            }
        }
    }
}

/// Reproducible byte-level fuzz cases for parsers. Include invalid UTF-8,
/// cuts at arbitrary offsets, inserted delimiters and single-bit changes.
pub fn mutated_inputs(seed: &[u8]) -> impl Iterator<Item = Vec<u8>> + '_ {
    assert!(!seed.is_empty());
    let mut state = 0x5a17_90c3_u32;
    (0..512).map(move |i| {
        state ^= state << 13;
        state ^= state >> 17;
        state ^= state << 5;
        let mut data = seed.to_vec();
        match i % 4 {
            0 => data.truncate(state as usize % (seed.len() + 1)),
            1 => {
                let pos = state as usize % seed.len();
                data[pos] ^= 1 << (i / 4 % 8);
            }
            2 => {
                let pos = state as usize % (seed.len() + 1);
                data.insert(pos, [0, b'\r', b'\n', b'"', b'\\', 255][i / 4 % 6]);
            }
            _ => {
                let pos = state as usize % seed.len();
                data[pos] = (state >> 24) as u8;
            }
        }
        data
    })
}
