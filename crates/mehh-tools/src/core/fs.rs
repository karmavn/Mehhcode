use std::path::{Path, PathBuf};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// Shared cap (4 MiB) on per-file text inputs passed into `similar::TextDiff`.
/// Above this size, mutation and undo tools omit full line-by-line diffs to keep
/// latency and memory bounded.
pub(crate) const MAX_DIFF_INPUT_BYTES: usize = 4 * 1024 * 1024;

/// Read up to `max_bytes` from `path`. Returns `Ok(None)` if the file exceeds `max_bytes`.
pub async fn read_file_bounded(path: &Path, max_bytes: u64) -> std::io::Result<Option<Vec<u8>>> {
    let file = tokio::fs::File::open(path).await?;
    let mut buf = Vec::new();
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut buf)
        .await?;
    if buf.len() as u64 > max_bytes {
        return Ok(None);
    }
    Ok(Some(buf))
}

/// Resolve a symlink target relative to the link's own directory.
fn resolve_link_target(link_path: &Path, target: &Path) -> PathBuf {
    if target.is_absolute() {
        target.to_path_buf()
    } else {
        link_path.parent().unwrap_or_else(|| Path::new(".")).join(target)
    }
}

fn normalize_trailing_curdir_and_sep(path: &Path) -> PathBuf {
    if path.as_os_str().is_empty() {
        return path.to_path_buf();
    }
    let collected: PathBuf = path.components().collect();
    if collected.as_os_str().is_empty() {
        path.to_path_buf()
    } else {
        collected
    }
}

/// Resolve the final component of `path` so writing through a symlink updates
/// its target instead of replacing the link. Errors if resolution exceeds 40 hops
/// (e.g., symlink cycle).
pub async fn resolve_write_target_checked(path: &Path) -> Result<PathBuf, String> {
    let mut current = path.to_path_buf();
    for _ in 0..40 {
        current = normalize_trailing_curdir_and_sep(&current);
        let is_symlink = tokio::fs::symlink_metadata(&current)
            .await
            .map(|meta| meta.file_type().is_symlink())
            .unwrap_or(false);
        if !is_symlink {
            return Ok(current);
        }
        match tokio::fs::canonicalize(&current).await {
            Ok(target) => return Ok(target),
            Err(_) => match tokio::fs::read_link(&current).await {
                Ok(target) => current = resolve_link_target(&current, &target),
                Err(_) => return Ok(current),
            },
        }
    }
    Err(format!(
        "Too many levels of symbolic links resolving {}",
        path.display()
    ))
}

/// Resolve the final component of `path` so writing through a symlink updates
/// its target instead of replacing the link.
pub async fn resolve_write_target(path: &Path) -> PathBuf {
    resolve_write_target_checked(path)
        .await
        .unwrap_or_else(|_| path.to_path_buf())
}

/// Target approved by the security inspector for this tool call, or the
/// freshly resolved target when the tool was invoked without inspection.
/// Falls back to `resolve_write_target` so dangling symlinks use the same
/// resolution rule on both sides of the comparison.
pub async fn inspected_target(
    params: &serde_json::Map<String, serde_json::Value>,
    path: &Path,
) -> PathBuf {
    match params
        .get(mehh_agent::INSPECTED_TARGET_ARG)
        .and_then(|v| v.as_str())
    {
        Some(raw) => PathBuf::from(raw),
        None => resolve_write_target(path).await,
    }
}

/// Parses inspector-bound multi-target paths (`INSPECTED_TARGETS_ARG`) fail-closed.
/// Absent -> `Ok(None)`; valid JSON object of non-empty strings (including `{}`) -> `Ok(Some(map))`;
/// any malformed structure or empty/non-string value -> `Err(...)`.
pub(crate) fn parse_inspected_targets(
    params: &serde_json::Map<String, serde_json::Value>,
) -> Result<Option<std::collections::HashMap<String, PathBuf>>, String> {
    let Some(val) = params.get(mehh_agent::INSPECTED_TARGETS_ARG) else {
        return Ok(None);
    };
    let obj = val
        .as_object()
        .ok_or_else(|| "Malformed internal inspected targets metadata".to_string())?;
    let mut targets = std::collections::HashMap::with_capacity(obj.len());
    for (k, v) in obj {
        if k.trim().is_empty() {
            return Err("Malformed inspected target entry: empty key".to_string());
        }
        let s = v
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| format!("Malformed inspected target entry for '{k}'"))?;
        targets.insert(k.clone(), PathBuf::from(s));
    }
    Ok(Some(targets))
}

/// Write `bytes` only if `path` still resolves to `expected_target`, which the
/// caller captured when it inspected the path.
pub async fn atomic_write_checked(
    path: &Path,
    expected_target: &Path,
    bytes: &[u8],
) -> Result<(), String> {
    atomic_write_inner(path, Some(expected_target), bytes, None).await
}

/// Same as [`atomic_write_checked`], optionally applying explicit file permissions
/// (e.g. preserving source permissions on cross-path moves or rollbacks).
pub(crate) async fn atomic_write_checked_with_permissions(
    path: &Path,
    expected_target: &Path,
    bytes: &[u8],
    explicit_permissions: Option<std::fs::Permissions>,
) -> Result<(), String> {
    atomic_write_inner(path, Some(expected_target), bytes, explicit_permissions).await
}

fn canonical_target_key(path: &Path) -> PathBuf {
    crate::core::context::normalize_path_for_comparison(
        &crate::core::context::canonicalize_lossy(path),
    )
}

pub(crate) fn targets_match(current: &Path, expected: &Path) -> bool {
    canonical_target_key(current) == canonical_target_key(expected)
}

async fn write_temp_exclusive(temp_path: &Path, bytes: &[u8]) -> Result<(), String> {
    let mut file = tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(temp_path)
        .await
        .map_err(|e| format!("Failed to create temporary file: {e}"))?;
    file.write_all(bytes)
        .await
        .map_err(|e| format!("Failed to write temporary file: {e}"))?;
    file.flush()
        .await
        .map_err(|e| format!("Failed to flush temporary file: {e}"))?;
    file.sync_all()
        .await
        .map_err(|e| format!("Failed to sync temporary file: {e}"))?;
    Ok(())
}

fn temp_artifact_path(target: &Path, kind: &str) -> Result<PathBuf, String> {
    let parent = target
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let _file_name = target
        .file_name()
        .ok_or_else(|| format!("Invalid file path: {}", target.display()))?;
    Ok(parent.join(format!(
        ".{}-{}-{}",
        kind,
        std::process::id(),
        uuid::Uuid::new_v4().simple()
    )))
}

fn clear_readonly_and_remove_sync(path: &Path) {
    #[cfg(windows)]
    if let Ok(meta) = std::fs::metadata(path) {
        let mut perms = meta.permissions();
        if perms.readonly() {
            // Windows-only cleanup of DOS readonly bit on temporary/hop files during Drop.
            #[allow(clippy::permissions_set_readonly_false)]
            perms.set_readonly(false);
            let _ = std::fs::set_permissions(path, perms);
        }
    }
    let _ = std::fs::remove_file(path);
}

struct TempFileCleanupGuard {
    path: Option<PathBuf>,
}

impl TempFileCleanupGuard {
    fn new(path: PathBuf) -> Self {
        Self { path: Some(path) }
    }

    fn disarm(&mut self) {
        self.path = None;
    }
}

impl Drop for TempFileCleanupGuard {
    fn drop(&mut self) {
        if let Some(path) = self.path.take() {
            clear_readonly_and_remove_sync(&path);
        }
    }
}

enum HopRollbackState {
    Inactive,
    Staged,
    Committed,
}

struct HopRollbackGuard {
    hop_path: PathBuf,
    restore_to: PathBuf,
    state: HopRollbackState,
}

impl HopRollbackGuard {
    fn new(hop_path: PathBuf, restore_to: PathBuf) -> Self {
        Self {
            hop_path,
            restore_to,
            state: HopRollbackState::Inactive,
        }
    }

    fn mark_staged(&mut self) {
        self.state = HopRollbackState::Staged;
    }

    fn mark_committed(&mut self) {
        self.state = HopRollbackState::Committed;
    }

    fn mark_inactive(&mut self) {
        self.state = HopRollbackState::Inactive;
    }
}

impl Drop for HopRollbackGuard {
    fn drop(&mut self) {
        match self.state {
            HopRollbackState::Inactive => {}
            HopRollbackState::Staged => {
                let _ = std::fs::rename(&self.hop_path, &self.restore_to);
            }
            HopRollbackState::Committed => {
                clear_readonly_and_remove_sync(&self.hop_path);
            }
        }
    }
}

pub(crate) async fn remove_file_clearing_readonly_checked(path: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    if let Ok(meta) = tokio::fs::metadata(path).await {
        let mut perms = meta.permissions();
        if perms.readonly() {
            // Windows-only cleanup of DOS readonly bit on temporary/hop/rollback files.
            #[allow(clippy::permissions_set_readonly_false)]
            perms.set_readonly(false);
            let _ = tokio::fs::set_permissions(path, perms).await;
        }
    }
    tokio::fs::remove_file(path).await
}

async fn atomic_write_inner(
    requested: &Path,
    expected_target: Option<&Path>,
    bytes: &[u8],
    explicit_permissions: Option<std::fs::Permissions>,
) -> Result<(), String> {
    let resolved = resolve_write_target_checked(requested).await?;
    let expected_key = expected_target.map(canonical_target_key);
    if let Some(ref ek) = expected_key {
        if canonical_target_key(&resolved) != *ek {
            return Err(format!(
                "Refusing to write {}: target changed since it was inspected",
                requested.display()
            ));
        }
    }
    let path = resolved.as_path();
    let temp_path = temp_artifact_path(path, "mehh-tmp")?;
    let mut temp_guard = TempFileCleanupGuard::new(temp_path.clone());

    let permissions = match explicit_permissions {
        Some(perms) => Some(perms),
        None => match tokio::fs::metadata(path).await {
            Ok(meta) => Some(meta.permissions()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(format!("Failed to stat {}: {}", path.display(), e)),
        },
    };

    write_temp_exclusive(&temp_path, bytes).await?;
    if let Some(perms) = permissions {
        tokio::fs::set_permissions(&temp_path, perms)
            .await
            .map_err(|e| format!("Failed to copy permissions: {e}"))?;
    }
    if let Some(ref ek) = expected_key {
        let current = resolve_write_target_checked(requested).await?;
        if canonical_target_key(&current) != *ek {
            return Err(format!(
                "Refusing to write {}: target changed since it was inspected",
                requested.display()
            ));
        }
    }
    tokio::fs::rename(&temp_path, path)
        .await
        .map_err(|e| format!("Failed to replace {}: {e}", path.display()))?;
    temp_guard.disarm();
    Ok(())
}

async fn validate_case_rename_endpoints(
    from_req: &Path,
    from_expected: &Path,
    to_req: &Path,
    to_expected: &Path,
) -> Result<std::fs::Permissions, String> {
    let from_meta = tokio::fs::symlink_metadata(from_req)
        .await
        .map_err(|e| format!("Failed to stat {}: {e}", from_req.display()))?;
    if !from_meta.file_type().is_file() {
        return Err(format!(
            "Refusing to rename {}: source must be a regular file",
            from_req.display()
        ));
    }

    match tokio::fs::symlink_metadata(to_req).await {
        Ok(to_meta) if !to_meta.file_type().is_file() => {
            return Err(format!(
                "Refusing to rename to {}: destination is a non-regular file or symlink",
                to_req.display()
            ));
        }
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(format!("Failed to stat {}: {e}", to_req.display())),
    }

    if !targets_match(from_req, from_expected) {
        return Err(format!(
            "Refusing to rename {}: target changed since it was inspected",
            from_req.display()
        ));
    }
    if !targets_match(to_req, to_expected) {
        return Err(format!(
            "Refusing to rename to {}: target changed since it was inspected",
            to_req.display()
        ));
    }

    Ok(from_meta.permissions())
}

/// Replaces `from_req` with `to_req` carrying `bytes` via an intermediate hop so
/// Windows NTFS updates directory-entry casing on case-only renames (`foo.rs` -> `Foo.rs`).
pub async fn atomic_case_rename_with_bytes(
    from_req: &Path,
    from_expected: &Path,
    to_req: &Path,
    to_expected: &Path,
    bytes: &[u8],
) -> Result<(), String> {
    let permissions =
        validate_case_rename_endpoints(from_req, from_expected, to_req, to_expected).await?;

    let temp_path = temp_artifact_path(to_req, "mehh-tmp")?;
    let hop_path = temp_artifact_path(from_req, "mehh-case-hop")?;
    let mut temp_guard = TempFileCleanupGuard::new(temp_path.clone());
    let mut hop_guard = HopRollbackGuard::new(hop_path.clone(), from_req.to_path_buf());

    write_temp_exclusive(&temp_path, bytes).await?;
    tokio::fs::set_permissions(&temp_path, permissions)
        .await
        .map_err(|e| format!("Failed to copy permissions: {e}"))?;
    validate_case_rename_endpoints(from_req, from_expected, to_req, to_expected).await?;

    if let Err(e) = tokio::fs::rename(from_req, &hop_path).await {
        return Err(format!(
            "Failed to stage case-only rename from {}: {e}",
            from_req.display()
        ));
    }
    hop_guard.mark_staged();

    if let Err(e) = tokio::fs::rename(&temp_path, to_req).await {
        if let Err(rb_err) = tokio::fs::rename(&hop_path, from_req).await {
            return Err(format!(
                "Failed to finalize case-only rename to {}: {e}; rollback from {} to {} also failed: {rb_err}",
                to_req.display(),
                hop_path.display(),
                from_req.display()
            ));
        }
        hop_guard.mark_inactive();
        return Err(format!(
            "Failed to finalize case-only rename to {}: {e}",
            to_req.display()
        ));
    }

    temp_guard.disarm();
    hop_guard.mark_committed();
    match remove_file_clearing_readonly_checked(&hop_path).await {
        Ok(()) => hop_guard.mark_inactive(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => hop_guard.mark_inactive(),
        Err(_) => {
            // Post-commit hop cleanup is best-effort: keep `hop_guard` Committed so Drop
            // attempts one final sync removal, and still return Ok(()) so callers record
            // RollbackStep::CaseRenameBack instead of rolling back earlier steps while
            // leaving this committed rename on disk.
        }
    }
    Ok(())
}

pub(crate) enum RollbackStep {
    RestoreFile {
        req: PathBuf,
        expected_target: PathBuf,
        bytes: std::sync::Arc<[u8]>,
        permissions: Option<std::fs::Permissions>,
    },
    RemoveCreatedFile {
        req: PathBuf,
        expected_target: PathBuf,
    },
    CaseRenameBack {
        from_req: PathBuf,
        from_expected: PathBuf,
        to_req: PathBuf,
        to_expected: PathBuf,
        bytes: std::sync::Arc<[u8]>,
    },
    RemoveEmptyDir(PathBuf),
    UnrestorableOversized(PathBuf),
}

async fn create_parent_dirs_tracked(
    target: &Path,
    created_dirs: &mut Vec<PathBuf>,
) -> Result<(), String> {
    let Some(parent) = target.parent().filter(|p| !p.as_os_str().is_empty()) else {
        return Ok(());
    };
    let mut missing = Vec::new();
    let mut cur = parent;
    while !cur.as_os_str().is_empty() {
        match tokio::fs::metadata(cur).await {
            Ok(meta) if meta.is_dir() => break,
            Ok(_) => {
                return Err(format!(
                    "Cannot create parent directory {}: non-directory exists at {}",
                    parent.display(),
                    cur.display()
                ));
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                missing.push(cur.to_path_buf());
                match cur.parent() {
                    Some(p) => cur = p,
                    None => break,
                }
            }
            Err(e) => {
                return Err(format!(
                    "Failed to stat parent directory {}: {e}",
                    cur.display()
                ));
            }
        }
    }
    for dir in missing.into_iter().rev() {
        match tokio::fs::create_dir(&dir).await {
            Ok(()) => created_dirs.push(dir),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                if !tokio::fs::metadata(&dir)
                    .await
                    .is_ok_and(|m| m.is_dir())
                {
                    return Err(format!(
                        "Cannot create parent directory {}: non-directory exists at {}",
                        parent.display(),
                        dir.display()
                    ));
                }
            }
            Err(e) => {
                return Err(format!(
                    "Failed to create parent directory {}: {e}",
                    dir.display()
                ));
            }
        }
    }
    Ok(())
}

pub(crate) async fn create_parent_dirs_with_rollback(
    target: &Path,
    rollback_log: &mut Vec<RollbackStep>,
) -> Result<(), String> {
    let mut created_dirs = Vec::new();
    let res = create_parent_dirs_tracked(target, &mut created_dirs).await;
    for dir in created_dirs {
        rollback_log.push(RollbackStep::RemoveEmptyDir(dir));
    }
    res
}

pub(crate) async fn run_rollback(steps: Vec<RollbackStep>) -> Option<String> {
    let mut errs = Vec::new();
    for step in steps.into_iter().rev() {
        let res = match step {
            RollbackStep::RestoreFile {
                req,
                expected_target,
                bytes,
                permissions,
            } => {
                atomic_write_checked_with_permissions(&req, &expected_target, &bytes, permissions)
                    .await
            }
            RollbackStep::RemoveCreatedFile {
                req,
                expected_target,
            } => {
                match resolve_write_target_checked(&req).await {
                    Ok(current) if targets_match(&current, &expected_target) => {
                        match remove_file_clearing_readonly_checked(&current).await {
                            Ok(()) => Ok(()),
                            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                            Err(e) => Err(format!("Failed to remove {}: {e}", current.display())),
                        }
                    }
                    Ok(_) => Err(format!(
                        "Refusing to remove {} during rollback: target changed",
                        req.display()
                    )),
                    Err(e) => Err(e),
                }
            }
            RollbackStep::CaseRenameBack {
                from_req,
                from_expected,
                to_req,
                to_expected,
                bytes,
            } => {
                atomic_case_rename_with_bytes(
                    &from_req,
                    &from_expected,
                    &to_req,
                    &to_expected,
                    &bytes,
                )
                .await
            }
            RollbackStep::RemoveEmptyDir(dir) => tokio::fs::remove_dir(&dir)
                .await
                .map_err(|e| format!("Failed to remove directory {}: {e}", dir.display())),
            RollbackStep::UnrestorableOversized(path) => Err(format!(
                "Cannot restore oversized file {}",
                path.display()
            )),
        };
        if let Err(e) = res {
            errs.push(e);
        }
    }
    if errs.is_empty() {
        None
    } else {
        Some(errs.join("; "))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relative_link_target_is_relative_to_the_link_directory() {
        let link = Path::new("/work/config/link");
        assert_eq!(
            resolve_link_target(link, Path::new("target.cfg")),
            PathBuf::from("/work/config/target.cfg")
        );
        assert_eq!(
            resolve_link_target(link, Path::new("../shared/target.cfg")),
            PathBuf::from("/work/config/../shared/target.cfg")
        );
        assert_eq!(
            resolve_link_target(link, Path::new("/etc/app.cfg")),
            PathBuf::from("/etc/app.cfg")
        );
    }

    fn create_file_symlink(target: &Path, link: &Path) -> std::io::Result<()> {
        #[cfg(windows)]
        {
            std::os::windows::fs::symlink_file(target, link)
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(target, link)
        }
        #[cfg(not(any(windows, unix)))]
        {
            let _ = (target, link);
            Err(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "symlinks are not supported on this platform",
            ))
        }
    }

    #[tokio::test]
    async fn checked_write_rejects_a_target_that_no_longer_matches() {
        let dir = crate::TempTestDir::new("fs_checked_mismatch");
        let intended = dir.path().join("intended.txt");
        let other = dir.path().join("other.txt");
        std::fs::write(&intended, b"intended").unwrap();
        std::fs::write(&other, b"other").unwrap();

        let expected = crate::core::context::canonicalize_lossy(&other);
        let err = atomic_write_checked(&intended, &expected, b"new")
            .await
            .unwrap_err();
        assert!(
            err.contains("changed since it was inspected"),
            "unexpected error: {err}"
        );
        assert_eq!(std::fs::read(&intended).unwrap(), b"intended");
    }

    #[tokio::test]
    async fn checked_write_rejects_symlink_swapped_after_inspection() {
        let dir = crate::TempTestDir::new("fs_checked_symlink");
        let first = dir.path().join("first.txt");
        let second = dir.path().join("second.txt");
        let link = dir.path().join("link.txt");
        std::fs::write(&first, b"first").unwrap();
        std::fs::write(&second, b"second").unwrap();

        if let Err(e) = create_file_symlink(&first, &link) {
            eprintln!("skipping symlink swap test: cannot create symlinks ({e})");
            return;
        }
        let expected = resolve_write_target(&link).await;

        std::fs::remove_file(&link).unwrap();
        if let Err(e) = create_file_symlink(&second, &link) {
            eprintln!("skipping symlink swap test: cannot recreate symlink ({e})");
            return;
        }

        let err = atomic_write_checked(&link, &expected, b"new")
            .await
            .unwrap_err();
        assert!(
            err.contains("changed since it was inspected"),
            "unexpected error: {err}"
        );
        assert_eq!(std::fs::read(&first).unwrap(), b"first");
        assert_eq!(std::fs::read(&second).unwrap(), b"second");
    }

    #[tokio::test]
    async fn checked_write_follows_a_dangling_symlink_target() {
        let dir = crate::TempTestDir::new("fs_checked_dangling");
        let target = dir.path().join("new.txt");
        let link = dir.path().join("link.txt");

        if let Err(e) = create_file_symlink(&target, &link) {
            eprintln!("skipping dangling symlink test: cannot create symlinks ({e})");
            return;
        }
        let expected = resolve_write_target(&link).await;

        atomic_write_checked(&link, &expected, b"data").await.unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"data");
        assert!(std::fs::symlink_metadata(&link).unwrap().file_type().is_symlink());
    }

    #[tokio::test]
    async fn write_temp_exclusive_refuses_preexisting_file_or_symlink() {
        let dir = crate::TempTestDir::new("fs_exclusive_tmp");
        let existing = dir.path().join("already.tmp");
        std::fs::write(&existing, b"original").unwrap();

        let err = write_temp_exclusive(&existing, b"overwrite")
            .await
            .unwrap_err();
        assert!(err.contains("Failed to create temporary file"), "got: {err}");
        assert_eq!(std::fs::read(&existing).unwrap(), b"original");

        let victim = dir.path().join("victim.txt");
        let link = dir.path().join("precreated_link.tmp");
        std::fs::write(&victim, b"sensitive").unwrap();
        if create_file_symlink(&victim, &link).is_ok() {
            assert!(write_temp_exclusive(&link, b"clobber").await.is_err());
            assert_eq!(std::fs::read(&victim).unwrap(), b"sensitive");
        }
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn checked_write_failure_cleans_up_readonly_temp_file() {
        let dir = crate::TempTestDir::new("fs_win_readonly_tmp_cleanup");
        let target = dir.path().join("readonly.txt");
        std::fs::write(&target, b"original").unwrap();
        let mut perms = std::fs::metadata(&target).unwrap().permissions();
        perms.set_readonly(true);
        std::fs::set_permissions(&target, perms).unwrap();

        let expected = resolve_write_target(&target).await;
        // On Windows, replacing a readonly file fails at rename after copying
        // the readonly attribute onto temp_path.
        let res = atomic_write_checked(&target, &expected, b"new").await;
        assert!(res.is_err(), "expected rename over readonly target to fail");

        let leftovers: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|name| name.contains(".mehh-tmp-"))
            .collect();
        assert!(
            leftovers.is_empty(),
            "readonly temp file must be cleaned up on failure: {leftovers:?}"
        );

        // Clean up readonly attribute so TempTestDir drop can remove the file.
        let mut perms = std::fs::metadata(&target).unwrap().permissions();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            perms.set_mode(0o644);
        }
        #[cfg(not(unix))]
        {
            #[allow(clippy::permissions_set_readonly_false)]
            perms.set_readonly(false);
        }
        std::fs::set_permissions(&target, perms).unwrap();
    }

    #[tokio::test]
    async fn atomic_case_rename_with_bytes_updates_actual_directory_entry_casing() {
        let dir = crate::TempTestDir::new("fs_case_rename");
        let from = dir.path().join("foo.rs");
        let to = dir.path().join("Foo.rs");
        std::fs::write(&from, b"old").unwrap();

        let from_expected = resolve_write_target(&from).await;
        let to_expected = resolve_write_target(&to).await;
        atomic_case_rename_with_bytes(&from, &from_expected, &to, &to_expected, b"new")
            .await
            .unwrap();

        let entries: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            entries,
            vec!["Foo.rs".to_string()],
            "actual directory entry casing must be Foo.rs with zero leftover .mehh- files"
        );
        assert_eq!(std::fs::read(&to).unwrap(), b"new");

        // TOCTTOU mismatch rejects without mutating Foo.rs or leaving temp/hop artifacts.
        let other = dir.path().join("other.rs");
        std::fs::write(&other, b"other").unwrap();
        let bad_expected = resolve_write_target(&other).await;
        let to_cur_expected = resolve_write_target(&to).await;
        let err = atomic_case_rename_with_bytes(&to, &bad_expected, &from, &to_cur_expected, b"bad")
            .await
            .unwrap_err();
        assert!(err.contains("changed since it was inspected"), "got: {err}");
        assert_eq!(std::fs::read(&to).unwrap(), b"new");
        let leftovers: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.contains(".mehh-"))
            .collect();
        assert!(leftovers.is_empty(), "leftover artifacts: {leftovers:?}");
    }

    #[tokio::test]
    async fn atomic_case_rename_rejects_missing_dir_symlink_and_dest_mismatch() {
        let assert_no_leftovers = |root: &Path| {
            let leftovers: Vec<String> = std::fs::read_dir(root)
                .unwrap()
                .filter_map(|e| e.ok())
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .filter(|n| n.contains(".mehh-"))
                .collect();
            assert!(leftovers.is_empty(), "leftover artifacts: {leftovers:?}");
        };

        // 1. Missing source fails before writing any temp file.
        let dir = crate::TempTestDir::new("fs_case_rejects");
        let missing = dir.path().join("missing.rs");
        let target = dir.path().join("Missing.rs");
        let exp_m = resolve_write_target(&missing).await;
        let exp_t = resolve_write_target(&target).await;
        assert!(
            atomic_case_rename_with_bytes(&missing, &exp_m, &target, &exp_t, b"x")
                .await
                .is_err()
        );
        assert_no_leftovers(dir.path());

        // 2. Directory source is rejected and kept intact.
        let sub = dir.path().join("sub");
        let sub_cap = dir.path().join("Sub");
        std::fs::create_dir(&sub).unwrap();
        std::fs::write(sub.join("inside.txt"), b"keep").unwrap();
        let err_dir = atomic_case_rename_with_bytes(&sub, &sub, &sub_cap, &sub_cap, b"notdir")
            .await
            .unwrap_err();
        assert!(err_dir.contains("regular file"), "got: {err_dir}");
        assert!(sub.join("inside.txt").exists());
        assert_no_leftovers(dir.path());

        // 3. Symlink source (when OS allows symlinks) is rejected and target untouched.
        let real = dir.path().join("real.rs");
        let link = dir.path().join("link.rs");
        let link_cap = dir.path().join("Link.rs");
        std::fs::write(&real, b"real").unwrap();
        if create_file_symlink(&real, &link).is_ok() {
            let err_link = atomic_case_rename_with_bytes(&link, &link, &link_cap, &link_cap, b"new")
                .await
                .unwrap_err();
            assert!(err_link.contains("regular file"), "got: {err_link}");
            assert_eq!(std::fs::read(&real).unwrap(), b"real");
            assert_no_leftovers(dir.path());
        }

        // 4. Destination expected target mismatch rejects safely.
        let src = dir.path().join("src.rs");
        let dst = dir.path().join("Src.rs");
        let wrong_dst = dir.path().join("wrong.rs");
        std::fs::write(&src, b"src").unwrap();
        std::fs::write(&wrong_dst, b"wrong").unwrap();
        let src_exp = resolve_write_target(&src).await;
        let wrong_exp = resolve_write_target(&wrong_dst).await;
        let err_dst = atomic_case_rename_with_bytes(&src, &src_exp, &dst, &wrong_exp, b"new")
            .await
            .unwrap_err();
        assert!(err_dst.contains("changed since it was inspected"), "got: {err_dst}");
        assert_eq!(std::fs::read(&src).unwrap(), b"src");
        assert_no_leftovers(dir.path());
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn atomic_case_rename_preserves_readonly_on_windows_without_hop_leftovers() {
        let dir = crate::TempTestDir::new("fs_win_case_readonly");
        let from = dir.path().join("ro.rs");
        let to = dir.path().join("Ro.rs");
        std::fs::write(&from, b"old").unwrap();
        let mut perms = std::fs::metadata(&from).unwrap().permissions();
        perms.set_readonly(true);
        std::fs::set_permissions(&from, perms).unwrap();

        let from_exp = resolve_write_target(&from).await;
        let to_exp = resolve_write_target(&to).await;
        atomic_case_rename_with_bytes(&from, &from_exp, &to, &to_exp, b"new")
            .await
            .unwrap();

        let entries: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec!["Ro.rs".to_string()]);
        assert_eq!(std::fs::read(&to).unwrap(), b"new");
        let new_perms = std::fs::metadata(&to).unwrap().permissions();
        assert!(new_perms.readonly(), "readonly attribute must be preserved");

        #[allow(clippy::permissions_set_readonly_false)]
        {
            let mut clear = new_perms;
            clear.set_readonly(false);
            std::fs::set_permissions(&to, clear).unwrap();
        }
    }

    #[tokio::test]
    async fn resolve_write_target_checked_rejects_symlink_loops() {
        let dir = crate::TempTestDir::new("fs_symlink_loop");
        let a = dir.path().join("a");
        let b = dir.path().join("b");
        #[cfg(unix)]
        let r = std::os::unix::fs::symlink(&b, &a).and_then(|_| std::os::unix::fs::symlink(&a, &b));
        #[cfg(windows)]
        let r = std::os::windows::fs::symlink_file(&b, &a)
            .and_then(|_| std::os::windows::fs::symlink_file(&a, &b));
        #[cfg(not(any(unix, windows)))]
        let r: std::io::Result<()> = Err(std::io::Error::new(std::io::ErrorKind::Unsupported, "u"));
        if r.is_err() {
            return;
        }
        let err = resolve_write_target_checked(&a).await.unwrap_err();
        assert!(err.to_lowercase().contains("symlink") || err.to_lowercase().contains("symbolic link"), "got: {err}");
    }

    #[tokio::test]
    async fn atomic_write_checked_with_permissions_and_rollback_preserve_readonly() {
        let dir = crate::TempTestDir::new("fs_perms_rollback");
        let target = dir.path().join("dst.txt");
        let ro_seed = dir.path().join("seed.txt");
        std::fs::write(&ro_seed, b"seed").unwrap();
        let mut ro_perms = std::fs::metadata(&ro_seed).unwrap().permissions();
        ro_perms.set_readonly(true);

        let expected = resolve_write_target_checked(&target).await.unwrap();
        atomic_write_checked_with_permissions(&target, &expected, b"moved", Some(ro_perms.clone()))
            .await
            .unwrap();
        assert!(std::fs::metadata(&target).unwrap().permissions().readonly());

        let rb_file = dir.path().join("rb.txt");
        let rb_exp = resolve_write_target_checked(&rb_file).await.unwrap();
        assert!(run_rollback(vec![RollbackStep::RestoreFile {
            req: rb_file.clone(),
            expected_target: rb_exp,
            bytes: std::sync::Arc::from(&b"restored"[..]),
            permissions: Some(ro_perms),
        }])
        .await
        .is_none());
        assert_eq!(std::fs::read(&rb_file).unwrap(), b"restored");
        assert!(std::fs::metadata(&rb_file).unwrap().permissions().readonly());

        #[allow(clippy::permissions_set_readonly_false)]
        for p in [&target, &rb_file] {
            let mut clear = std::fs::metadata(p).unwrap().permissions();
            clear.set_readonly(false);
            std::fs::set_permissions(p, clear).unwrap();
        }
    }

    #[tokio::test]
    async fn resolve_write_target_checked_follows_dangling_symlink_with_trailing_dot_or_slash() {
        let dir = crate::TempTestDir::new("fs_dangling_dot");
        let target = dir.path().join("nonexistent_secret.txt");
        let link = dir.path().join("notes");
        #[cfg(unix)]
        let r = std::os::unix::fs::symlink(&target, &link);
        #[cfg(windows)]
        let r = std::os::windows::fs::symlink_file(&target, &link);
        #[cfg(not(any(unix, windows)))]
        let r: std::io::Result<()> = Err(std::io::Error::new(std::io::ErrorKind::Unsupported, "u"));
        if r.is_err() {
            return;
        }
        let via_dot = resolve_write_target_checked(&link.join(".")).await.unwrap();
        assert_eq!(via_dot, target);
        let with_slash = PathBuf::from(format!("{}/", link.display()));
        let via_slash = resolve_write_target_checked(&with_slash).await.unwrap();
        assert_eq!(via_slash, target);
    }

    #[test]
    fn temp_artifact_path_stays_under_name_max_for_long_filenames() {
        let dir = PathBuf::from("/tmp/work");
        let long_name = "a".repeat(240);
        let tmp = temp_artifact_path(&dir.join(&long_name), "mehh-case-hop").unwrap();
        let component_len = tmp.file_name().unwrap().to_string_lossy().len();
        assert!(
            component_len <= 255,
            "temp filename exceeded NAME_MAX: {component_len}"
        );
        assert!(tmp.file_name().unwrap().to_string_lossy().starts_with(".mehh-case-hop-"));
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn run_rollback_removes_readonly_created_file_on_windows() {
        let dir = crate::TempTestDir::new("fs_win_rollback_ro");
        let created = dir.path().join("readonly_created.txt");
        let expected = resolve_write_target_checked(&created).await.unwrap();
        let mut ro_perms = std::fs::metadata(dir.path()).unwrap().permissions();
        ro_perms.set_readonly(true);
        atomic_write_checked_with_permissions(&created, &expected, b"created", Some(ro_perms))
            .await
            .unwrap();
        assert!(std::fs::metadata(&created).unwrap().permissions().readonly());

        let err = run_rollback(vec![RollbackStep::RemoveCreatedFile {
            req: created.clone(),
            expected_target: expected,
        }])
        .await;
        assert!(err.is_none(), "expected rollback to succeed, got: {err:?}");
        assert!(!created.exists(), "readonly created file should be removed");
    }

    #[tokio::test]
    async fn atomic_write_and_case_rename_clean_temp_files_when_future_dropped() {
        use std::future::Future;
        let dir = crate::TempTestDir::new("fs_raii_guards");

        // 1. TempFileCleanupGuard removes even readonly temp files on Drop when armed,
        //    and preserves the file when disarmed.
        let tmp_ro = dir.path().join(".mehh-tmp-armed");
        std::fs::write(&tmp_ro, b"temp").unwrap();
        let mut perms = std::fs::metadata(&tmp_ro).unwrap().permissions();
        perms.set_readonly(true);
        std::fs::set_permissions(&tmp_ro, perms).unwrap();
        {
            let _guard = TempFileCleanupGuard::new(tmp_ro.clone());
        }
        assert!(
            !tmp_ro.exists(),
            "armed TempFileCleanupGuard must remove readonly temp file on drop"
        );

        let tmp_keep = dir.path().join("disarmed-keep.txt");
        std::fs::write(&tmp_keep, b"keep").unwrap();
        {
            let mut guard = TempFileCleanupGuard::new(tmp_keep.clone());
            guard.disarm();
        }
        assert!(tmp_keep.exists(), "disarmed guard must keep file");

        // 2. HopRollbackGuard restores source when dropped while Staged,
        //    and removes hop when dropped while Committed.
        let src = dir.path().join("foo.rs");
        let hop = dir.path().join(".mehh-case-hop-test");
        std::fs::write(&hop, b"original-content").unwrap();
        {
            let mut hop_guard = HopRollbackGuard::new(hop.clone(), src.clone());
            hop_guard.mark_staged();
        }
        assert_eq!(std::fs::read(&src).unwrap(), b"original-content");
        assert!(!hop.exists(), "Staged drop must rename hop back to source");

        let dst = dir.path().join("Foo.rs");
        std::fs::write(&hop, b"old").unwrap();
        std::fs::write(&dst, b"new").unwrap();
        {
            let mut hop_guard = HopRollbackGuard::new(hop.clone(), src.clone());
            hop_guard.mark_staged();
            hop_guard.mark_committed();
        }
        assert!(!hop.exists(), "Committed drop must remove hop file");
        assert_eq!(std::fs::read(&dst).unwrap(), b"new");

        // 3. Dropping in-flight async atomic write/rename futures leaves zero temp/hop artifacts.
        let drop_target = dir.path().join("drop_target.txt");
        let exp = resolve_write_target_checked(&drop_target).await.unwrap();
        {
            let mut fut = std::pin::pin!(atomic_write_checked_with_permissions(
                &drop_target,
                &exp,
                b"partial",
                None,
            ));
            let waker = std::task::Waker::noop();
            let mut cx = std::task::Context::from_waker(waker);
            let _ = fut.as_mut().poll(&mut cx);
        }
        tokio::task::yield_now().await;
        for entry in std::fs::read_dir(dir.path()).unwrap() {
            let name = entry.unwrap().file_name().to_string_lossy().into_owned();
            assert!(
                !name.starts_with(".mehh-tmp") && !name.starts_with(".mehh-case-hop"),
                "leaked temp artifact after dropped future: {name}"
            );
        }
    }
}
