use std::collections::VecDeque;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::super::cache::{CacheMetadata, CachePolicy, ServedPage, ServedPageBody};
use super::{PageBody, PageContent};

pub(super) fn cache_policy(headers: &reqwest::header::HeaderMap) -> Option<CachePolicy> {
    let mut policy = CachePolicy::default();
    let mut values = headers
        .get_all(reqwest::header::CACHE_CONTROL)
        .iter()
        .peekable();
    values.peek()?;
    for directive in values
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
    {
        let (name, value) = directive.split_once('=').unwrap_or((directive, ""));
        match name.trim().to_ascii_lowercase().as_str() {
            "no-store" | "private" | "no-cache" => policy.prohibited = true,
            "max-age" => {
                let age = Duration::from_secs(value.trim().trim_matches('"').parse().unwrap_or(0));
                policy.max_age = Some(policy.max_age.map_or(age, |previous| age.min(previous)));
            }
            _ => {}
        }
    }
    Some(policy)
}

pub(super) fn served_page_from_body(body: &PageBody, fetched_at: String) -> Option<ServedPage> {
    match body {
        PageBody::Text {
            url,
            content,
            media_type,
            x_robots_tag,
            last_modified,
            etag,
            link_header,
            ..
        } => Some(ServedPage {
            body: ServedPageBody::Text(content.clone()),
            etag: etag.clone(),
            last_modified: last_modified.clone(),
            media_type: media_type.clone(),
            final_url: url.to_string(),
            fetched_at,
            x_robots_tag: x_robots_tag.clone(),
            link_header: link_header.clone(),
            redirect_hops: 0,
        }),
        PageBody::Pdf {
            bytes,
            url,
            last_modified,
            etag,
            ..
        } => Some(ServedPage {
            body: ServedPageBody::Pdf(bytes.clone()),
            etag: etag.clone(),
            last_modified: last_modified.clone(),
            media_type: "application/pdf".into(),
            final_url: url.to_string(),
            fetched_at,
            x_robots_tag: None,
            link_header: None,
            redirect_hops: 0,
        }),
        PageBody::NotModified { .. } => None,
    }
}

pub(super) fn page_body_from_served(page: &ServedPage, metadata: &CacheMetadata) -> PageBody {
    let html_media_type = match page.media_type.as_str() {
        "text/html" => Some("text/html"),
        "application/xhtml+xml" => Some("application/xhtml+xml"),
        _ => None,
    };
    match &page.body {
        ServedPageBody::Text(content) => PageBody::Text {
            url: reqwest::Url::parse(&page.final_url).expect("cache stores valid final URLs"),
            content: content.clone(),
            html_media_type,
            media_type: page.media_type.clone(),
            x_robots_tag: page.x_robots_tag.clone(),
            last_modified: page.last_modified.clone(),
            etag: page.etag.clone(),
            link_header: page.link_header.clone(),
            cache_policy: metadata.policy,
            body_bytes: metadata.body_bytes,
        },
        ServedPageBody::Pdf(bytes) => PageBody::Pdf {
            bytes: bytes.clone(),
            url: reqwest::Url::parse(&page.final_url).expect("cache stores valid final URLs"),
            last_modified: page.last_modified.clone(),
            etag: page.etag.clone(),
            cache_policy: metadata.policy,
            body_bytes: metadata.body_bytes,
        },
    }
}

pub(super) const MAX_EXTRACTED_PAGES: usize = 8;
pub(super) const MAX_EXTRACTED_ENTRY_BYTES: usize = 1024 * 1024;

pub(super) struct ExtractedPage {
    pub(super) key: String,
    pub(super) max_chars: usize,
    pub(super) content: PageContent,
    pub(super) validity: Validity,
}

/// What a session-cached extraction depends on.
pub(super) enum Validity {
    /// Lives as long as the page-cache entry it was extracted from.
    Generation(Arc<()>),
    /// The page cache holds no redirected page: every requested URL must
    /// still be permitted whenever the text is reused.
    Redirected {
        chain: Vec<reqwest::Url>,
        expires_at: Instant,
        /// Storing needs the key's epoch to be unchanged since the fetch.
        epoch: u64,
    },
    External {
        expires_at: Instant,
    },
}

/// One answered page request, straight from its origin or the page cache.
pub(super) struct Fetched {
    pub(super) body: PageBody,
    pub(super) hops: u16,
    /// Every requested URL in order; empty when the page cache has the body.
    pub(super) chain: Vec<reqwest::Url>,
    /// Earliest end of freshness over all hops, from each response's receipt.
    pub(super) expires_at: Instant,
    /// When the body left its origin or was last revalidated.
    pub(super) fetched_at: String,
    /// Set when the page cache holds this body for reuse.
    pub(super) generation: Option<Arc<()>>,
    /// The key's epoch before the first request, plus this fetch's own bump.
    pub(super) epoch: u64,
}

/// A page read before extraction, or the session's earlier extraction of it.
pub(super) enum ReadOutcome {
    Extracted(PageContent),
    Fetched(Box<Fetched>),
}

/// Keys sharing a slot only cost each other a skipped store.
const EPOCH_SLOTS: usize = 32;

/// The session's extractions, least recently used first.
#[derive(Default)]
pub(super) struct ExtractedPages {
    pub(super) entries: VecDeque<ExtractedPage>,
    /// Invalidations per key slot, so that a read overtaken by one cannot
    /// restore the entry it removed.
    pub(super) epochs: [u64; EPOCH_SLOTS],
}

impl ExtractedPages {
    pub(super) fn epoch(&mut self, key: &str) -> &mut u64 {
        let mut hasher = DefaultHasher::new();
        key.hash(&mut hasher);
        &mut self.epochs[hasher.finish() as usize % EPOCH_SLOTS]
    }
}

pub(super) type ExtractedCache = Arc<Mutex<ExtractedPages>>;
