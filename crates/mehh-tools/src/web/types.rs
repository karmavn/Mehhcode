//! Closed domain types for Mehhcode's web search, fetch, and research tools.

use std::fmt;
use std::time::Duration;

/// Progress callback for long-running web operations: receives coarse
/// human-readable status lines. Callers without an event sink pass a no-op.
pub type ProgressFn = dyn Fn(&str) + Send + Sync;

/// Configured web backend mode from settings. Legacy provider spellings
/// deserialize to [`WebProviderChoice::Mehhsearch`] via serde aliases.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum WebProviderChoice {
    #[default]
    Mehhsearch,
    Disabled,
}

/// One normalized search hit returned by the web search backend.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchHit {
    pub url: String,
    pub title: Option<String>,
    pub published: Option<String>,
    pub content: Option<String>,
}

/// Failure classification distinguishing transient transport issues from
/// terminal/origin errors on the local fetch path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProviderError {
    RateLimited {
        retry_after: Option<Duration>,
        detail: String,
    },
    VendorUnavailable {
        status: Option<u16>,
        detail: String,
    },
    OriginBlocked {
        status: u16,
        detail: String,
    },
    PolicyBlocked(String),
    BadRequest(String),
    Cancelled,
}

impl fmt::Display for ProviderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::RateLimited { detail, .. } => write!(f, "Rate limited: {detail}"),
            Self::VendorUnavailable { detail, .. } => write!(f, "{detail}"),
            Self::OriginBlocked { status, detail } => {
                write!(f, "HTTP {status} from target site: {detail}")
            }
            Self::PolicyBlocked(msg) => write!(f, "{msg}"),
            Self::BadRequest(msg) => write!(f, "Bad request: {msg}"),
            Self::Cancelled => f.write_str("Cancelled"),
        }
    }
}

impl std::error::Error for ProviderError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_provider_error_display() {
        let rl = ProviderError::RateLimited {
            retry_after: None,
            detail: "429".into(),
        };
        assert_eq!(rl.to_string(), "Rate limited: 429");

        let origin = ProviderError::OriginBlocked {
            status: 429,
            detail: "origin rate limited".into(),
        };
        assert_eq!(origin.to_string(), "HTTP 429 from target site: origin rate limited");
        assert_eq!(ProviderError::BadRequest("bad".into()).to_string(), "Bad request: bad");
        assert_eq!(ProviderError::Cancelled.to_string(), "Cancelled");
    }
}
