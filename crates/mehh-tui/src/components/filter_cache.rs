use std::fmt;
use std::sync::{Mutex, PoisonError};

#[derive(Default)]
struct ListFilterCacheInner {
    filter: String,
    version: u64,
    items_len: usize,
    indices: Vec<usize>,
}

/// Caches filtered list indices keyed by filter text, item version, and item count.
#[derive(Default)]
pub(crate) struct ListFilterCache(Mutex<Option<ListFilterCacheInner>>);

impl Clone for ListFilterCache {
    fn clone(&self) -> Self {
        Self::default()
    }
}

impl fmt::Debug for ListFilterCache {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ListFilterCache").finish()
    }
}

impl ListFilterCache {
    pub(crate) fn invalidate(&self) {
        let mut guard = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        *guard = None;
    }

    pub(crate) fn with_indices<R>(
        &self,
        filter: &str,
        version: u64,
        items_len: usize,
        compute: impl FnOnce() -> Vec<usize>,
        f: impl FnOnce(&[usize]) -> R,
    ) -> R {
        let mut guard = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let cache_hit = guard.as_ref().is_some_and(|cached| {
            cached.filter == filter && cached.version == version && cached.items_len == items_len
        });
        if !cache_hit {
            let indices = compute();
            *guard = Some(ListFilterCacheInner {
                filter: filter.to_string(),
                version,
                items_len,
                indices,
            });
        }
        let indices = guard
            .as_ref()
            .map_or(&[][..], |cached| cached.indices.as_slice());
        f(indices)
    }
}
