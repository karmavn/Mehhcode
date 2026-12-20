//! Page fetching shared by the search and research layers.
//!
//! [`direct`] owns the direct fetcher and the generic destination checks.
//! The optional external backend was trimmed from the embedded fork:
//! `from_settings` always selects the direct fetcher.
// trimmed for Mehhcode embedded use

pub mod cache;
mod direct;
mod language;
pub mod pdf;
mod render;

pub use cache::{PageCache, ServedPage, ServedPageBody};
#[doc(hidden)]
pub use direct::test_public_client;
pub use direct::{
    ConditionalHeaders, MAX_BODY_BYTES, PageContent, PageReader, ServedBody, classify_fetch_error,
    is_fetchable, is_global, public_blocking_client,
};
pub(crate) use direct::{public_client, validated_resolver};
pub use language::AcceptLanguage;

use std::sync::Arc;

use futures::future::BoxFuture;

use crate::settings::{FetchSettings, Outgoing};

/// Convert an HTML document to markdown using [`crate::content::main_markdown`],
/// resolving relative links against `base` and bounding output to `max` chars.
pub fn markdown_from_html(html: &str, base: Option<&reqwest::Url>, max: usize) -> String {
    let doc = scraper::Html::parse_document(html);
    crate::content::main_markdown(&doc, base, max)
}

/// Extract readable plain text from an HTML document using [`crate::content::main_text_limited`].
pub fn text_from_html(html: &str, max: usize) -> String {
    let doc = scraper::Html::parse_document(html);
    crate::content::main_text_limited(&doc, max)
}

/// A page returned by an external fetching backend.
#[derive(Clone, Debug, Default)]
pub struct FetchedPage {
    pub text: Arc<str>,
    pub source_truncated: bool,
    /// Optional status behind a degraded answer, e.g. a static fallback after
    /// a failed page rendering. `None` means the page read went plainly right.
    pub status: Option<String>,
    /// Optional short reader message behind [`FetchedPage::status`].
    pub error: Option<String>,
    /// When the page left its origin or was last revalidated (RFC 3339 UTC).
    /// [`PageReader`] fills it in for sources that leave it empty.
    pub fetched_at: Option<String>,
}

/// An object-safe page source. The direct fetcher lives in [`direct`].
pub trait PageSource: Send + Sync {
    fn fetch<'a>(
        &'a self,
        url: &'a reqwest::Url,
        max_chars: usize,
    ) -> BoxFuture<'a, Result<FetchedPage, String>>;
}

/// Build the external backend requested by `[fetch]`. The external backend
/// is trimmed from the embedded fork, so this always keeps the direct
/// fetcher (`None`), whatever provider the settings name.
// trimmed for Mehhcode embedded use
pub fn from_settings(
    _settings: &FetchSettings,
    _outgoing: &Outgoing,
) -> Result<Option<Arc<dyn PageSource>>, String> {
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn direct_is_the_default_backend() {
        let settings = FetchSettings::default();
        assert!(
            from_settings(&settings, &Outgoing::default())
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn fetch_errors_are_classified_for_raw_content_status() {
        assert_eq!(
            classify_fetch_error("page exceeds the 4 MiB decoded body limit"),
            "too_large"
        );
        assert_eq!(
            classify_fetch_error(
                "the site's robots.txt asks automated tools not to read this page"
            ),
            "robots_blocked"
        );
        assert_eq!(
            classify_fetch_error("page rendering exceeded 15 seconds"),
            "render_failed"
        );
        assert_eq!(
            classify_fetch_error("the page has no readable text"),
            "extract_failed"
        );
        assert_eq!(
            classify_fetch_error("the page answered 403 Forbidden"),
            "fetch_failed"
        );
        assert_eq!(
            classify_fetch_error("the page took too long to load"),
            "fetch_failed"
        );
        assert_eq!(
            classify_fetch_error("only public http(s) pages can be read"),
            "fetch_failed"
        );
        assert_eq!(classify_fetch_error("something else entirely"), "unknown");
    }
}
