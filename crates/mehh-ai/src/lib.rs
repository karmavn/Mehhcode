pub mod catalog;
pub mod faux;
pub mod overflow;
pub mod retry;
pub mod stream;
pub mod streaming_json;
pub mod transform_messages;
pub mod types;
pub mod unicode;
pub mod validation;

pub mod anthropic;
pub mod http_safety;
pub mod model_discovery;
pub mod oauth;
pub mod openai;
pub mod openai_responses;
pub mod sse;
mod sse_driver;

#[cfg(test)]
pub(crate) mod test_env {
    use std::ffi::OsString;
    use std::sync::LazyLock;

    pub(crate) static ENV_MUTEX: LazyLock<tokio::sync::Mutex<()>> =
        LazyLock::new(|| tokio::sync::Mutex::new(()));

    pub(crate) struct EnvVarGuard {
        key: &'static str,
        prev: Option<OsString>,
    }

    impl EnvVarGuard {
        pub(crate) fn set(key: &'static str, val: &str) -> Self {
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
}

pub use catalog::*;
pub use faux::*;
pub use overflow::*;
pub use retry::*;
pub use stream::*;
pub use streaming_json::*;
pub use transform_messages::*;
pub use types::*;
pub use unicode::*;
pub use validation::*;

pub use anthropic::*;
pub use http_safety::*;
pub use model_discovery::*;
pub use oauth::*;
pub use openai::*;
pub use openai_responses::*;
pub use sse::*;

/// Locks a `std::sync::Mutex`, recovering the inner value if a previous holder panicked.
pub fn lock_recover<T>(mutex: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// Acquires a shared `std::sync::RwLock` read guard, recovering from poison.
pub fn read_recover<T>(lock: &std::sync::RwLock<T>) -> std::sync::RwLockReadGuard<'_, T> {
    lock.read().unwrap_or_else(|e| e.into_inner())
}

/// Acquires an exclusive `std::sync::RwLock` write guard, recovering from poison.
pub fn write_recover<T>(lock: &std::sync::RwLock<T>) -> std::sync::RwLockWriteGuard<'_, T> {
    lock.write().unwrap_or_else(|e| e.into_inner())
}

/// Computes the raw 32-byte SHA-256 digest of `data`.
pub fn sha256_bytes(data: &[u8]) -> [u8; 32] {
    use sha2::Digest;
    sha2::Sha256::digest(data).into()
}

/// Computes the lowercase 64-character hexadecimal SHA-256 digest of `data`.
pub fn sha256_hex(data: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let digest = sha256_bytes(data);
    let mut out = String::with_capacity(64);
    for b in digest {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}
