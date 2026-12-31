//! Shared bounded workspace file index (TTL 15s, max 20,000 entries) reused across
//! `find`, `analyze(mode="repo_map")`, and `@file` completion.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use ignore::WalkBuilder;
use tokio_util::sync::CancellationToken;

use crate::core::context;

pub const WORKSPACE_INDEX_TTL: Duration = Duration::from_secs(15);
pub const WORKSPACE_INDEX_MAX_FILES: usize = 20_000;
const MAX_CACHED_ROOTS: usize = 64;

#[derive(Debug, Clone)]
pub struct WorkspaceFileEntry {
    pub rel_path: String,
    pub rel_lower: String,
    pub file_name_start: usize,
    pub abs_path: PathBuf,
}

#[derive(Debug, Clone)]
pub struct WorkspaceFileIndexSnapshot {
    pub root: PathBuf,
    pub entries: Arc<Vec<WorkspaceFileEntry>>,
    pub truncated: bool,
}

struct CachedWorkspaceIndex {
    built_at: Instant,
    root: PathBuf,
    entries: Arc<Vec<WorkspaceFileEntry>>,
    truncated: bool,
}

struct IndexCacheState {
    map: HashMap<(PathBuf, bool), CachedWorkspaceIndex>,
    generation: u64,
}

fn index_cache() -> &'static Mutex<IndexCacheState> {
    static CACHE: OnceLock<Mutex<IndexCacheState>> = OnceLock::new();
    CACHE.get_or_init(|| {
        Mutex::new(IndexCacheState {
            map: HashMap::new(),
            generation: 0,
        })
    })
}

fn normalize_root_key(path: &Path) -> PathBuf {
    context::normalize_path_for_comparison(&context::canonicalize_lossy(path))
}

/// Builds a sorted workspace `WalkBuilder` that includes dotfiles (except `.git`),
/// honors repo-local `.gitignore`/`.git/info/exclude`, and excludes protected
/// credential files unless `include_protected` is `true`.
pub(crate) fn build_workspace_walker(root: &Path, include_protected: bool) -> WalkBuilder {
    let mut walker = WalkBuilder::new(root);
    walker
        .hidden(false)
        .git_ignore(true)
        .git_global(false)
        .git_exclude(true)
        .require_git(false)
        .sort_by_file_name(|a, b| a.cmp(b))
        .filter_entry(move |e| {
            if e.depth() == 0 {
                return true;
            }
            let Some(name) = e.file_name().to_str() else {
                return true;
            };
            if name == ".git" {
                return false;
            }
            include_protected || !context::is_protected_credential_name(name)
        });
    walker
}

/// Returns a cached (or freshly walked) bounded workspace file index rooted at `root`.
/// Skips `.git` always, respects `.gitignore` (even without `.git`), and filters out
/// protected credential files unless `include_protected` is true.
pub fn get_or_build_workspace_index(
    root: &Path,
    include_protected: bool,
    cancel: Option<&CancellationToken>,
) -> Result<WorkspaceFileIndexSnapshot, String> {
    if cancel.is_some_and(CancellationToken::is_cancelled) {
        return Err("Tool execution cancelled".to_string());
    }

    let key_path = normalize_root_key(root);
    let cache_key = (key_path.clone(), include_protected);
    let now = Instant::now();

    let gen_before = {
        let mut state = mehh_ai::lock_recover(index_cache());
        if let Some(cached) = state.map.get(&cache_key) {
            if now.saturating_duration_since(cached.built_at) < WORKSPACE_INDEX_TTL {
                return Ok(WorkspaceFileIndexSnapshot {
                    root: cached.root.clone(),
                    entries: Arc::clone(&cached.entries),
                    truncated: cached.truncated,
                });
            }
            state.map.remove(&cache_key);
        }
        state.generation
    };

    let walker = build_workspace_walker(root, include_protected);

    let mut built = Vec::new();
    let mut truncated = false;
    for entry_res in walker.build() {
        if cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err("Tool execution cancelled".to_string());
        }
        let Ok(entry) = entry_res else {
            continue;
        };
        if entry.depth() == 0 || !entry.file_type().is_some_and(|ft| ft.is_file()) {
            continue;
        }
        let abs_path = entry.into_path();
        let rel = abs_path.strip_prefix(root).unwrap_or(&abs_path);
        let rel_path = rel.to_string_lossy().replace('\\', "/");
        if rel_path.is_empty() {
            continue;
        }
        if built.len() >= WORKSPACE_INDEX_MAX_FILES {
            truncated = true;
            break;
        }
        let rel_lower = rel_path.to_ascii_lowercase();
        let file_name_start = rel_lower.rfind('/').map_or(0, |pos| pos + 1);
        built.push(WorkspaceFileEntry {
            rel_path,
            rel_lower,
            file_name_start,
            abs_path,
        });
    }

    let entries = Arc::new(built);
    let snapshot_root = root.to_path_buf();
    let finish_now = Instant::now();
    {
        let mut state = mehh_ai::lock_recover(index_cache());
        if state.generation == gen_before {
            state
                .map
                .retain(|_, v| finish_now.saturating_duration_since(v.built_at) < WORKSPACE_INDEX_TTL);
            while state.map.len() >= MAX_CACHED_ROOTS {
                let Some(oldest) = state
                    .map
                    .iter()
                    .min_by_key(|(_, v)| v.built_at)
                    .map(|(k, _)| k.clone())
                else {
                    break;
                };
                state.map.remove(&oldest);
            }
            state.map.insert(
                cache_key,
                CachedWorkspaceIndex {
                    built_at: finish_now,
                    root: snapshot_root.clone(),
                    entries: Arc::clone(&entries),
                    truncated,
                },
            );
        }
    }

    Ok(WorkspaceFileIndexSnapshot {
        root: snapshot_root,
        entries,
        truncated,
    })
}

/// Invalidates cached workspace file indexes whose root contains (or lies within) `path`.
pub fn invalidate_workspace_index_for_path(path: &Path) {
    let key = normalize_root_key(path);
    let mut state = mehh_ai::lock_recover(index_cache());
    state.generation = state.generation.wrapping_add(1);
    state
        .map
        .retain(|(root_key, _), _| !(key.starts_with(root_key) || root_key.starts_with(&key)));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn index_caches_isolates_protected_excludes_git_and_invalidates_on_write() {
        let dir = crate::TempTestDir::new("ws_index_test");
        std::fs::create_dir_all(dir.path().join(".git")).unwrap();
        std::fs::write(dir.path().join(".git").join("HEAD"), "ref: refs/heads/main").unwrap();
        std::fs::write(dir.path().join(".env"), "SECRET=1").unwrap();
        std::fs::write(dir.path().join("main.rs"), "fn main() {}").unwrap();

        let snap_safe = get_or_build_workspace_index(dir.path(), false, None).unwrap();
        let safe_paths: Vec<&str> = snap_safe.entries.iter().map(|e| e.rel_path.as_str()).collect();
        assert_eq!(safe_paths, vec!["main.rs"]);
        assert!(!snap_safe.truncated);

        let snap_prot = get_or_build_workspace_index(dir.path(), true, None).unwrap();
        let prot_paths: Vec<&str> = snap_prot.entries.iter().map(|e| e.rel_path.as_str()).collect();
        assert!(prot_paths.contains(&".env"), "{prot_paths:?}");
        assert!(prot_paths.contains(&"main.rs"), "{prot_paths:?}");
        assert!(!prot_paths.iter().any(|p| p.contains(".git")));

        // Reuse returns the cached Arc pointer before invalidation.
        let snap_cached = get_or_build_workspace_index(dir.path(), false, None).unwrap();
        assert!(Arc::ptr_eq(&snap_safe.entries, &snap_cached.entries));

        // Add a new file; before invalidation cached snapshot is served, after invalidation it sees it.
        let added = dir.path().join("lib.rs");
        std::fs::write(&added, "pub fn x() {}").unwrap();
        let before_inv = get_or_build_workspace_index(dir.path(), false, None).unwrap();
        assert_eq!(before_inv.entries.len(), 1);

        invalidate_workspace_index_for_path(&added);
        let after_inv = get_or_build_workspace_index(dir.path(), false, None).unwrap();
        let after_paths: Vec<&str> = after_inv.entries.iter().map(|e| e.rel_path.as_str()).collect();
        assert_eq!(after_paths, vec!["lib.rs", "main.rs"]);
    }
}
