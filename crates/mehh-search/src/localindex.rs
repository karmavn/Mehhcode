//! Local-index stub.
//!
//! The embedded Mehhsearch fork ships without a real local index: handles are
//! always `None` (`open_index_at` in `aggregator` returns `Ok(None)`), so the
//! index search paths never run. The `Hit`/`Page` types and
//! `MAX_SEARCH_WINDOW` remain because `aggregator` references them.
// trimmed for Mehhcode embedded use

use std::ops::Range;
use std::path::Path;

/// One page ready to be indexed (type retained for the aggregator's API shape).
#[derive(Debug, Clone, Copy)]
pub struct Page<'a> {
    pub url: &'a str,
    pub title: &'a str,
    pub body: &'a str,
    pub lang: &'a str,
    /// Short excerpt shown in result lists. Empty falls back to the start of
    /// the body.
    pub snippet: &'a str,
}

/// One search hit.
#[derive(Debug, Clone, PartialEq)]
pub struct Hit {
    pub url: String,
    pub title: String,
    pub snippet: String,
    /// BM25 score, optionally blended with the semantic score by the caller.
    pub score: f32,
    /// Cosine similarity between the query and this page, set by the caller
    /// that holds an embeddings endpoint. None when the hit was ranked by
    /// BM25 alone.
    pub semantic: Option<f32>,
}

pub(crate) const MAX_SEARCH_WINDOW: usize = 10_000;

/// A local index handle that never opens: opening always fails, and the
/// aggregator treats every index path as "not built".
pub struct LocalIndex;

impl LocalIndex {
    pub fn open(_path: &Path) -> Result<Self, String> {
        Err("local index is trimmed from the Mehhsearch embedded fork".to_string())
    }

    pub fn search_range(
        &self,
        _query: &str,
        _range: Range<usize>,
        _include_domains: &[String],
        _exclude_domains: &[String],
        _loose: bool,
    ) -> Result<Vec<Hit>, String> {
        Ok(Vec::new())
    }

    pub fn document_count(&self) -> usize {
        0
    }
}
