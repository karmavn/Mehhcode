//! `@file` path completion helpers for the interactive editor.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use ignore::WalkBuilder;

const MAX_WALKED_FILES: usize = 5_000;
const WALK_CACHE_TTL: Duration = Duration::from_secs(15);

#[derive(Clone)]
struct CachedWalkEntry {
    rel_str: String,
    rel_lower: String,
    file_name_start: usize,
}

struct CachedWalk {
    built_at: Instant,
    entries: Arc<Vec<CachedWalkEntry>>,
}

fn walk_cache() -> &'static Mutex<HashMap<PathBuf, CachedWalk>> {
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, CachedWalk>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn raw_key_cache() -> &'static Mutex<HashMap<PathBuf, PathBuf>> {
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, PathBuf>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

type InFlightCallback = Box<dyn FnOnce() + Send>;

fn in_flight_walks() -> &'static Mutex<HashMap<PathBuf, Vec<InFlightCallback>>> {
    static MAP: OnceLock<Mutex<HashMap<PathBuf, Vec<InFlightCallback>>>> = OnceLock::new();
    MAP.get_or_init(|| Mutex::new(HashMap::new()))
}

struct InFlightWalkGuard {
    key: PathBuf,
    armed: bool,
}

impl InFlightWalkGuard {
    fn take_callbacks(&mut self) -> Vec<InFlightCallback> {
        self.armed = false;
        in_flight_walks()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.key)
            .unwrap_or_default()
    }
}

impl Drop for InFlightWalkGuard {
    fn drop(&mut self) {
        if self.armed {
            in_flight_walks()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&self.key);
        }
    }
}

fn raw_path_key(cwd: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        PathBuf::from(
            cwd.to_string_lossy()
                .trim_end_matches(['\\', '/'])
                .to_ascii_lowercase(),
        )
    }
    #[cfg(not(windows))]
    {
        cwd.to_path_buf()
    }
}

fn normalize_cwd_key(cwd: &Path) -> PathBuf {
    let resolved = std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    #[cfg(windows)]
    {
        PathBuf::from(resolved.to_string_lossy().to_ascii_lowercase())
    }
    #[cfg(not(windows))]
    {
        resolved
    }
}

/// Returns the matching closer if `prev_ch` is an opening paired delimiter before `@`.
pub(crate) fn paired_at_closer(prev_ch: Option<char>) -> Option<char> {
    match prev_ch {
        Some('(') => Some(')'),
        Some('[') => Some(']'),
        Some('"') => Some('"'),
        Some('\'') => Some('\''),
        _ => None,
    }
}

/// Returns `true` when `@` preceded by `prev_ch` begins an `@file` reference rather than
/// an inline symbol such as an email address.
pub(crate) fn is_at_token_boundary(prev_ch: Option<char>) -> bool {
    prev_ch.is_none_or(|c| c.is_whitespace() || paired_at_closer(Some(c)).is_some())
}

fn build_walk_entries(cwd: &Path) -> Vec<CachedWalkEntry> {
    let walker = WalkBuilder::new(cwd)
        .hidden(false)
        .git_ignore(true)
        .git_global(false)
        .git_exclude(true)
        .filter_entry(|entry| entry.file_name().to_str() != Some(".git"))
        .build();

    let mut entries = Vec::new();
    let mut seen = 0usize;

    for entry in walker.flatten() {
        seen += 1;
        if seen > MAX_WALKED_FILES {
            break;
        }
        if !entry.file_type().is_some_and(|ft| ft.is_file()) {
            continue;
        }
        let Ok(rel) = entry.path().strip_prefix(cwd) else {
            continue;
        };
        let rel_str = rel.to_string_lossy().replace('\\', "/");
        if rel_str.is_empty() {
            continue;
        }
        let rel_lower = rel_str.to_ascii_lowercase();
        let file_name_start = rel_lower.rfind('/').map_or(0, |i| i + 1);
        entries.push(CachedWalkEntry {
            rel_str,
            rel_lower,
            file_name_start,
        });
    }

    entries.sort_by(|a, b| a.rel_str.cmp(&b.rel_str));
    entries
}

/// Extracted `@<prefix>` query anchored at a char index on the active editor line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AtFileQuery {
    /// Character index of the `@` sigil on the active line.
    pub replace_start: usize,
    /// Query substring typed after `@` up to the cursor.
    pub query: String,
}

struct AtScanState {
    at_idx: usize,
    query_start_byte: usize,
    boundary_ok: bool,
    outer_closer: Option<char>,
    quote: Option<char>,
    quote_closed: bool,
}

/// Extracts an active `@file` completion query ending at `cursor_col` (char index) on `line`.
/// Returns `None` when `@` is mid-word (e.g. an email address `user@example.com`).
pub fn extract_at_query(line: &str, cursor_col: usize) -> Option<AtFileQuery> {
    if cursor_col == 0 || !line.contains('@') {
        return None;
    }

    let mut prev_ch: Option<char> = None;
    let mut active: Option<AtScanState> = None;
    let mut cursor_byte_end = 0usize;

    for (char_idx, (byte_idx, ch)) in line.char_indices().take(cursor_col).enumerate() {
        cursor_byte_end = byte_idx + ch.len_utf8();
        let in_open_quote = active
            .as_ref()
            .is_some_and(|st| st.boundary_ok && st.quote.is_some() && !st.quote_closed);
        if ch == '@' && !in_open_quote {
            active = Some(AtScanState {
                at_idx: char_idx,
                query_start_byte: cursor_byte_end,
                boundary_ok: is_at_token_boundary(prev_ch),
                outer_closer: paired_at_closer(prev_ch),
                quote: None,
                quote_closed: false,
            });
        } else if let Some(st) = active.as_mut() {
            if !st.boundary_ok {
                if ch.is_whitespace() {
                    active = None;
                }
            } else if byte_idx == st.query_start_byte && matches!(ch, '"' | '\'') {
                st.quote = Some(ch);
            } else if let Some(q) = st.quote {
                if !st.quote_closed {
                    if ch == q {
                        st.quote_closed = true;
                    } else if matches!(ch, '\n' | '\r') {
                        active = None;
                    }
                } else {
                    active = None;
                }
            } else if ch.is_whitespace() || st.outer_closer == Some(ch) {
                active = None;
            }
        }
        prev_ch = Some(ch);
    }

    let st = active?;
    if !st.boundary_ok || st.quote_closed {
        return None;
    }
    let query = line.get(st.query_start_byte..cursor_byte_end)?.to_string();
    Some(AtFileQuery {
        replace_start: st.at_idx,
        query,
    })
}

fn filter_walk_entries(entries: &[CachedWalkEntry], prefix: &str, limit: usize) -> Vec<String> {
    let trimmed_prefix = prefix
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .or_else(|| prefix.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')))
        .or_else(|| prefix.strip_prefix(['"', '\'']))
        .unwrap_or(prefix);
    let query_lower = trimmed_prefix.replace('\\', "/").to_ascii_lowercase();
    let mut prefix_matches = Vec::with_capacity(limit);
    let mut substring_matches = Vec::with_capacity(limit);

    if query_lower.is_empty() {
        for entry in entries.iter().take(limit) {
            prefix_matches.push(entry.rel_str.clone());
        }
        return prefix_matches;
    }

    for entry in entries.iter() {
        if entry.rel_lower.starts_with(&query_lower)
            || entry.rel_lower[entry.file_name_start..].starts_with(&query_lower)
        {
            prefix_matches.push(entry.rel_str.clone());
            if prefix_matches.len() >= limit {
                break;
            }
        } else if substring_matches.len() < limit && entry.rel_lower.contains(&query_lower) {
            substring_matches.push(entry.rel_str.clone());
        }
    }

    if prefix_matches.len() < limit {
        let need = limit - prefix_matches.len();
        prefix_matches.extend(substring_matches.into_iter().take(need));
    }
    prefix_matches
}

fn populate_walk_cache(cwd: &Path) -> Arc<Vec<CachedWalkEntry>> {
    const MAX_WALK_CACHE_ENTRIES: usize = 64;
    let raw_key = raw_path_key(cwd);
    let cache_key = normalize_cwd_key(cwd);
    let built = Arc::new(build_walk_entries(cwd));
    let now = Instant::now();
    {
        let mut cache = walk_cache().lock().unwrap_or_else(|e| e.into_inner());
        if cache.len() > 32 {
            cache.retain(|_, v| now.saturating_duration_since(v.built_at) < WALK_CACHE_TTL);
        }
        while cache.len() >= MAX_WALK_CACHE_ENTRIES {
            let Some(oldest_key) = cache
                .iter()
                .min_by_key(|(_, v)| v.built_at)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            cache.remove(&oldest_key);
        }
        cache.insert(
            cache_key.clone(),
            CachedWalk {
                built_at: now,
                entries: Arc::clone(&built),
            },
        );
    }
    {
        let mut raw_map = raw_key_cache().lock().unwrap_or_else(|e| e.into_inner());
        if raw_map.len() > 64 {
            raw_map.clear();
        }
        raw_map.insert(raw_key, cache_key);
    }
    built
}

/// Non-blocking `@file` completion lookup from the in-memory cache.
/// Returns `(Some(matches), is_stale)` when cached, or `(None, true)` on a cold cache
/// without touching the filesystem so callers on the UI loop never block.
pub(crate) fn complete_file_paths_cached_only(
    cwd: &Path,
    prefix: &str,
    limit: usize,
) -> (Option<Vec<String>>, bool) {
    if limit == 0 {
        return (Some(Vec::new()), false);
    }
    let raw_key = raw_path_key(cwd);
    let canon_key = {
        let map = raw_key_cache().lock().unwrap_or_else(|e| e.into_inner());
        map.get(&raw_key).cloned()
    };
    let Some(cache_key) = canon_key else {
        return (None, true);
    };

    let now = Instant::now();
    let cached = {
        let cache = walk_cache().lock().unwrap_or_else(|e| e.into_inner());
        cache.get(&cache_key).map(|entry| {
            let stale = now.saturating_duration_since(entry.built_at) >= WALK_CACHE_TTL;
            (Arc::clone(&entry.entries), stale)
        })
    };
    match cached {
        Some((entries, stale)) => (Some(filter_walk_entries(&entries, prefix, limit)), stale),
        None => (None, true),
    }
}

/// Spawns a deduplicated `spawn_blocking` workspace walk to warm `complete_file_paths` caches.
pub(crate) fn spawn_warm_file_paths_cache<F>(cwd: PathBuf, on_done: F)
where
    F: FnOnce() + Send + 'static,
{
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        return;
    };
    let raw_key = raw_path_key(&cwd);
    {
        let mut in_flight = in_flight_walks().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(waiters) = in_flight.get_mut(&raw_key) {
            waiters.push(Box::new(on_done));
            return;
        }
        in_flight.insert(raw_key.clone(), vec![Box::new(on_done)]);
    }
    handle.spawn_blocking(move || {
        let mut guard = InFlightWalkGuard {
            key: raw_key,
            armed: true,
        };
        if cwd.is_dir() {
            let _ = populate_walk_cache(&cwd);
        }
        let callbacks = guard.take_callbacks();
        for cb in callbacks {
            cb();
        }
    });
}

/// Completes workspace-relative file paths matching `prefix`, honoring `.gitignore` and skipping `.git`.
pub fn complete_file_paths(cwd: &Path, prefix: &str, limit: usize) -> Vec<String> {
    if limit == 0 || !cwd.is_dir() {
        return Vec::new();
    }

    let raw_key = raw_path_key(cwd);
    let cache_key = normalize_cwd_key(cwd);
    let now = Instant::now();

    let cached_entries = {
        let cache = walk_cache().lock().unwrap_or_else(|e| e.into_inner());
        cache
            .get(&cache_key)
            .filter(|entry| now.saturating_duration_since(entry.built_at) < WALK_CACHE_TTL)
            .map(|entry| Arc::clone(&entry.entries))
    };

    let entries = match cached_entries {
        Some(entries) => {
            raw_key_cache()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(raw_key, cache_key);
            entries
        }
        None => populate_walk_cache(cwd),
    };

    filter_walk_entries(&entries, prefix, limit)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_extract_at_query_basics_and_multibyte() {
        assert_eq!(
            extract_at_query("inspect @src/ma", 15),
            Some(AtFileQuery {
                replace_start: 8,
                query: "src/ma".to_string(),
            })
        );
        assert_eq!(
            extract_at_query("@", 1),
            Some(AtFileQuery {
                replace_start: 0,
                query: String::new(),
            })
        );
        // Email address mid-token must not trigger file completion
        assert_eq!(extract_at_query("mail user@host.com", 18), None);
        // Multibyte prefix before '@'
        assert_eq!(
            extract_at_query("xem @tệp", 8),
            Some(AtFileQuery {
                replace_start: 4,
                query: "tệp".to_string(),
            })
        );
        // No '@' fast path, trailing whitespace, mid-token double '@'
        assert_eq!(extract_at_query("plain code line", 10), None);
        assert_eq!(extract_at_query("@src ", 5), None);
        assert_eq!(extract_at_query("@foo@bar", 8), None);
        assert_eq!(
            extract_at_query("mail user@host.com @src", 23),
            Some(AtFileQuery {
                replace_start: 19,
                query: "src".to_string(),
            })
        );
    }

    #[test]
    fn test_complete_file_paths_filters_git_and_matches_prefix() {
        let dir = std::env::temp_dir().join(format!("mehh_file_comp_{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(dir.join(".git")).unwrap();
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(dir.join(".git").join("config"), "[core]").unwrap();
        std::fs::write(dir.join("src").join("main.rs"), "fn main() {}").unwrap();
        std::fs::write(dir.join("src").join("lib.rs"), "pub fn x() {}").unwrap();
        std::fs::write(dir.join("Cargo.toml"), "[package]").unwrap();

        let matches = complete_file_paths(&dir, "src/", 10);
        assert_eq!(
            matches,
            vec!["src/lib.rs".to_string(), "src/main.rs".to_string()]
        );
        assert!(!matches.iter().any(|p| p.contains(".git")));

        let by_name = complete_file_paths(&dir, "main", 10);
        assert_eq!(by_name, vec!["src/main.rs".to_string()]);

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn i8_2_extract_at_query_supports_quoted_spaces_and_paired_delimiters() {
        assert_eq!(
            extract_at_query("check @\"notes with sp", 21),
            Some(AtFileQuery {
                replace_start: 6,
                query: "\"notes with sp".to_string(),
            })
        );
        assert_eq!(
            extract_at_query("check @'my dir/fi", 17),
            Some(AtFileQuery {
                replace_start: 6,
                query: "'my dir/fi".to_string(),
            })
        );
        // Trailing space outside open quote clears active query
        assert_eq!(extract_at_query("check @\"my file.txt\" ", 21), None);
        // Paired closer after unquoted delimiter token closes the token
        assert_eq!(extract_at_query("(@notes.txt)", 12), None);
        assert_eq!(
            extract_at_query("(@no", 4),
            Some(AtFileQuery {
                replace_start: 1,
                query: "no".to_string(),
            })
        );
    }

    #[tokio::test]
    async fn i8_3_nonblocking_lookup_returns_none_when_cold_until_background_warmed() {
        let dir = std::env::temp_dir().join(format!("mehh_i8_3_nb_{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(dir.join("src").join("alpha.rs"), "pub fn a() {}").unwrap();

        let (cold_matches, needs_refresh) = complete_file_paths_cached_only(&dir, "alpha", 10);
        assert_eq!(cold_matches, None, "cold cache must return None immediately without disk walk");
        assert!(needs_refresh);

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        spawn_warm_file_paths_cache(dir.clone(), move || {
            let _ = tx.send(());
        });
        rx.recv().await.expect("background walk notification");

        let (warm_matches, still_needs) = complete_file_paths_cached_only(&dir, "alpha", 10);
        assert_eq!(warm_matches, Some(vec!["src/alpha.rs".to_string()]));
        assert!(!still_needs);

        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn wave4a_file_complete_closed_quote_callbacks_and_cache_cap() {
        // Closing quote immediately ends active @file query.
        assert_eq!(extract_at_query("check @\"my file.txt\"", 20), None);
        assert_eq!(extract_at_query("check @'my file.txt'", 20), None);

        // Concurrent spawn_warm_file_paths_cache callers all get notified.
        let dir = std::env::temp_dir().join(format!("mehh_w4_warm_{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(dir.join("src").join("alpha.rs"), "pub fn a() {}").unwrap();

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<usize>();
        let tx1 = tx.clone();
        let tx2 = tx.clone();
        spawn_warm_file_paths_cache(dir.clone(), move || {
            let _ = tx1.send(1);
        });
        spawn_warm_file_paths_cache(dir.clone(), move || {
            let _ = tx2.send(2);
        });
        let a = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("first warm callback must fire")
            .unwrap();
        let b = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("second coalesced warm callback must also fire")
            .unwrap();
        assert_ne!(a, b);

        // Quoted prefix still matches cleanly in filter_walk_entries.
        let quoted_matches = complete_file_paths(&dir, "\"src/alpha\"", 5);
        assert_eq!(quoted_matches, vec!["src/alpha.rs".to_string()]);
        let _ = std::fs::remove_dir_all(&dir);

        // Cache hard cap stays bounded <= 64 even for fresh entries.
        let root = std::env::temp_dir().join(format!("mehh_w4_cap_{}", uuid::Uuid::now_v7()));
        for i in 0..70 {
            let d = root.join(format!("d{i}"));
            std::fs::create_dir_all(&d).unwrap();
            populate_walk_cache(&d);
        }
        let len = walk_cache().lock().unwrap_or_else(|e| e.into_inner()).len();
        assert!(len <= 64, "walk_cache must be capped at 64 entries, got {len}");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn cached_walk_entry_file_name_slice_matches_nested_and_root_paths() {
        let dir = std::env::temp_dir().join(format!("mehh_fc_slice_{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(dir.join("src").join("nested")).unwrap();
        std::fs::write(dir.join("Cargo.toml"), "[package]").unwrap();
        std::fs::write(dir.join("src").join("nested").join("Mod.rs"), "pub fn m() {}").unwrap();

        let entries = build_walk_entries(&dir);
        assert_eq!(entries.len(), 2);

        let root_entry = entries.iter().find(|e| e.rel_str == "Cargo.toml").unwrap();
        assert_eq!(root_entry.file_name_start, 0);
        assert_eq!(
            &root_entry.rel_lower[root_entry.file_name_start..],
            "cargo.toml"
        );

        let nested_entry = entries
            .iter()
            .find(|e| e.rel_str == "src/nested/Mod.rs")
            .unwrap();
        assert_eq!(nested_entry.file_name_start, "src/nested/".len());
        assert_eq!(
            &nested_entry.rel_lower[nested_entry.file_name_start..],
            "mod.rs"
        );

        assert_eq!(
            complete_file_paths(&dir, "cargo", 10),
            vec!["Cargo.toml".to_string()]
        );
        assert_eq!(
            complete_file_paths(&dir, "Cargo", 10),
            vec!["Cargo.toml".to_string()]
        );
        assert_eq!(
            complete_file_paths(&dir, "mod", 10),
            vec!["src/nested/Mod.rs".to_string()]
        );
        assert_eq!(
            complete_file_paths(&dir, "Mod", 10),
            vec!["src/nested/Mod.rs".to_string()]
        );
        assert_eq!(
            complete_file_paths(&dir, "src/nested/mod", 10),
            vec!["src/nested/Mod.rs".to_string()]
        );

        let _ = std::fs::remove_dir_all(dir);
    }
}
