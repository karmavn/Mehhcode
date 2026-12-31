//! Closed domain types for Mehhcode's web search, fetch, and research tools.

use std::fmt;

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

/// Failure classification distinguishing cancellation from transport errors
/// on the local fetch path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProviderError {
    VendorUnavailable { detail: String },
    Cancelled,
}

impl fmt::Display for ProviderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::VendorUnavailable { detail } => write!(f, "{detail}"),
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
        let err = ProviderError::VendorUnavailable {
            detail: "connection refused".into(),
        };
        assert_eq!(err.to_string(), "connection refused");
        assert_eq!(ProviderError::Cancelled.to_string(), "Cancelled");
    }
}
