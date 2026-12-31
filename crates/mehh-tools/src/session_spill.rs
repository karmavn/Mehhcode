//! Session-isolated, redacted, handle-verified spill storage for truncated shell output.

use std::collections::HashMap;
use std::io::Read;
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use uuid::Uuid;

pub const MAX_SHELL_SPILL_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_SHELL_SPILL_FILES: usize = 16;
pub const MAX_SHELL_SPILL_TOTAL_BYTES: usize = 32 * 1024 * 1024;
pub const SHELL_SPILL_TTL: Duration = Duration::from_secs(24 * 60 * 60);

const HINT_UNSET: u8 = 255;

/// Declares how the active toolset can read back a redacted shell spill file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SpillAccessHint {
    EagerSessionSearch,
    DeferredSessionSearch,
    DirectPathOnly,
    #[default]
    Disabled,
}

impl SpillAccessHint {
    fn to_u8(self) -> u8 {
        match self {
            Self::EagerSessionSearch => 0,
            Self::DeferredSessionSearch => 1,
            Self::DirectPathOnly => 2,
            Self::Disabled => 3,
        }
    }

    fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::EagerSessionSearch),
            1 => Some(Self::DeferredSessionSearch),
            2 => Some(Self::DirectPathOnly),
            3 => Some(Self::Disabled),
            _ => None,
        }
    }
}

#[cfg(any(unix, windows))]
type FileIdentity = (u64, u64);
#[cfg(not(any(unix, windows)))]
type FileIdentity = ();

#[derive(Debug, Clone)]
struct SpillEntry {
    identity: FileIdentity,
    size: u64,
    seq: u64,
    created_at: SystemTime,
    last_read_at: SystemTime,
}

#[derive(Default)]
struct SpillState {
    revoked: bool,
    entries: HashMap<PathBuf, SpillEntry>,
    next_seq: u64,
}

/// Registry owning the redacted shell spill files belonging to a single `(session_id_hash, cwd)`.
pub struct SessionSpillRegistry {
    session_id_hash: String,
    bound_cwd: PathBuf,
    base_spill_dir: PathBuf,
    session_dir: PathBuf,
    clock: Arc<dyn Fn() -> SystemTime + Send + Sync>,
    hint_override: AtomicU8,
    state: Mutex<SpillState>,
}

impl std::fmt::Debug for SessionSpillRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionSpillRegistry")
            .field("session_id_hash", &self.session_id_hash)
            .field("bound_cwd", &self.bound_cwd)
            .field("session_dir", &self.session_dir)
            .finish()
    }
}

pub fn is_valid_session_id_hash(hash: &str) -> bool {
    hash.len() == 64
        && hash
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

pub fn is_valid_shell_spill_filename(name: &str) -> bool {
    let Some(rest) = name.strip_prefix("shell-") else {
        return false;
    };
    let Some(middle) = rest.strip_suffix(".log") else {
        return false;
    };
    let Some((seq, uuid_str)) = middle.split_once('-') else {
        return false;
    };
    !seq.is_empty()
        && seq.bytes().all(|b| b.is_ascii_digit())
        && Uuid::parse_str(uuid_str).is_ok()
}

pub fn looks_like_shell_spill_target(raw: &str) -> bool {
    let trimmed = raw.trim();
    let path = Path::new(trimmed);
    if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
        let lower = name.to_ascii_lowercase();
        if lower.starts_with("shell-") && lower.ends_with(".log") {
            return true;
        }
    }
    let comps: Vec<&std::ffi::OsStr> = path
        .components()
        .filter_map(|c| match c {
            Component::Normal(s) => Some(s),
            _ => None,
        })
        .collect();
    comps.windows(2).any(|w| {
        w[0].eq_ignore_ascii_case("sessions")
            && w[1].to_str().is_some_and(is_valid_session_id_hash)
    })
}

fn default_clock() -> Arc<dyn Fn() -> SystemTime + Send + Sync> {
    Arc::new(SystemTime::now)
}

#[cfg(unix)]
fn current_euid() -> u32 {
    mehh_sandbox::current_euid()
}

#[cfg(unix)]
fn open_file_nofollow_read_unix(path: &Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;

    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    opts.custom_flags(mehh_sandbox::o_nofollow_flag());

    let meta = std::fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "Refusing symlink or non-regular spill file",
        ));
    }
    let file = opts.open(path)?;
    mehh_sandbox::verify_private_file_handle(&file)?;
    Ok(file)
}

#[cfg(unix)]
fn verify_private_dir_unix(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::MetadataExt;

    let meta = std::fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "Refusing symlink or non-directory spill component",
        ));
    }
    if meta.uid() != current_euid() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "Refusing spill directory owned by another user",
        ));
    }
    if (meta.mode() & 0o077) != 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "Refusing spill directory with group/world permissions",
        ));
    }
    Ok(())
}

#[cfg(windows)]
fn strip_windows_verbatim_prefix(p: &Path) -> PathBuf {
    let s = p.to_string_lossy();
    PathBuf::from(mehh_ai::strip_windows_verbatim_prefix(&s).as_ref())
}

#[cfg(windows)]
fn component_eq_ignore_case(a: Component<'_>, b: Component<'_>) -> bool {
    a.as_os_str()
        .to_string_lossy()
        .eq_ignore_ascii_case(&b.as_os_str().to_string_lossy())
}

#[cfg(windows)]
pub(crate) fn matching_profile_root(target: &Path) -> Option<PathBuf> {
    let norm_target = strip_windows_verbatim_prefix(target);
    let target_comps: Vec<Component<'_>> = norm_target.components().collect();
    if target_comps
        .iter()
        .any(|c| matches!(c, Component::ParentDir))
    {
        return None;
    }
    for var in ["LOCALAPPDATA", "USERPROFILE"] {
        let Some(root_os) = std::env::var_os(var).filter(|s| !s.is_empty()) else {
            continue;
        };
        let norm_root = strip_windows_verbatim_prefix(Path::new(&root_os));
        let root_comps: Vec<Component<'_>> = norm_root.components().collect();
        if !root_comps.is_empty()
            && target_comps.len() >= root_comps.len()
            && root_comps
                .iter()
                .zip(target_comps.iter())
                .all(|(r, t)| component_eq_ignore_case(*r, *t))
            && target_comps[root_comps.len()..]
                .iter()
                .all(|c| matches!(c, Component::Normal(_)))
        {
            return Some(norm_root);
        }
    }
    None
}

#[cfg(windows)]
pub(crate) fn verify_no_reparse_from_root(root: &Path, target: &Path) -> std::io::Result<()> {
    use std::os::windows::fs::MetadataExt;

    let norm_root = strip_windows_verbatim_prefix(root);
    let norm_target = strip_windows_verbatim_prefix(target);
    match std::fs::symlink_metadata(&norm_root) {
        Ok(root_meta) => {
            if (root_meta.file_attributes() & 0x400) != 0 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "Refusing reparse point at spill root",
                ));
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    let root_len = norm_root.components().count();
    let target_comps: Vec<Component<'_>> = norm_target.components().collect();
    if target_comps.len() < root_len {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "Refusing spill path shorter than spill root",
        ));
    }
    let mut cur = norm_root;
    for comp in &target_comps[root_len..] {
        if !matches!(comp, Component::Normal(_)) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "Refusing non-normal path component in spill path",
            ));
        }
        cur.push(comp.as_os_str());
        let meta = match std::fs::symlink_metadata(&cur) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => break,
            Err(e) => return Err(e),
        };
        if (meta.file_attributes() & 0x400) != 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "Refusing reparse point in spill path",
            ));
        }
    }
    Ok(())
}

#[cfg(windows)]
fn verify_windows_dir_component(dir: &Path) -> std::io::Result<()> {
    let handle = mehh_sandbox::open_dir_nofollow(dir)?;
    mehh_sandbox::verify_private_dir_handle(&handle)
}

fn verify_and_optionally_create_dir(path: &Path, create: bool) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        if create && !path.exists() {
            match std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(path)
            {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e),
            }
        }
        verify_private_dir_unix(path)
    }
    #[cfg(windows)]
    {
        if create {
            if let Err(e) = std::fs::symlink_metadata(path) {
                if e.kind() == std::io::ErrorKind::NotFound {
                    match crate::web::output::create_restricted_dir_recursive_windows(path) {
                        Ok(()) => {}
                        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                        Err(e) => return Err(e),
                    }
                } else {
                    return Err(e);
                }
            }
        }
        verify_windows_dir_component(path)
    }
    #[cfg(not(any(unix, windows)))]
    {
        if create && !path.exists() {
            std::fs::create_dir(path)?;
        }
        let meta = std::fs::symlink_metadata(path)?;
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "Refusing invalid spill directory",
            ));
        }
        Ok(())
    }
}

fn open_and_verify_file_read(path: &Path) -> std::io::Result<(std::fs::File, FileIdentity)> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let file = open_file_nofollow_read_unix(path)?;
        let meta = file.metadata()?;
        Ok((file, (meta.dev(), meta.ino())))
    }
    #[cfg(windows)]
    {
        let file = mehh_sandbox::open_file_nofollow_read(path)?;
        mehh_sandbox::verify_private_file_handle(&file)?;
        let id = mehh_sandbox::file_handle_identity(&file)?;
        Ok((file, id))
    }
    #[cfg(not(any(unix, windows)))]
    {
        let meta = std::fs::symlink_metadata(path)?;
        if meta.file_type().is_symlink() || !meta.is_file() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "Refusing invalid spill file",
            ));
        }
        Ok((std::fs::File::open(path)?, ()))
    }
}

impl SessionSpillRegistry {
    /// Creates a registry bound to `session_id_hash` (lowercase hex SHA-256) and `cwd`
    /// under the default `web::output::spill_dir()`.
    pub fn new(session_id_hash: String, cwd: &Path) -> std::io::Result<Self> {
        Self::new_with_base_dir(session_id_hash, cwd, crate::web::output::spill_dir())
    }

    /// Creates a registry under an explicit `base_spill_dir`.
    pub fn new_with_base_dir(
        session_id_hash: String,
        cwd: &Path,
        base_spill_dir: PathBuf,
    ) -> std::io::Result<Self> {
        if !is_valid_session_id_hash(&session_id_hash) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "Invalid session_id_hash for shell spill registry",
            ));
        }
        let bound_cwd = std::fs::canonicalize(cwd)?;
        let session_dir = base_spill_dir.join("sessions").join(&session_id_hash);
        Ok(Self {
            session_id_hash,
            bound_cwd,
            base_spill_dir,
            session_dir,
            clock: default_clock(),
            hint_override: AtomicU8::new(HINT_UNSET),
            state: Mutex::new(SpillState::default()),
        })
    }

    /// Replaces the clock source (used by unit tests for deterministic TTL/LRU verification).
    pub fn with_clock(mut self, clock: Arc<dyn Fn() -> SystemTime + Send + Sync>) -> Self {
        self.clock = clock;
        self
    }

    pub fn session_dir(&self) -> &Path {
        &self.session_dir
    }

    pub fn bound_cwd(&self) -> &Path {
        &self.bound_cwd
    }

    pub fn session_id_hash(&self) -> &str {
        &self.session_id_hash
    }

    /// Updates the session-wide access hint observed by shell tools sharing this registry.
    pub fn set_access_hint(&self, hint: Option<SpillAccessHint>) {
        let raw = hint.map_or(HINT_UNSET, SpillAccessHint::to_u8);
        self.hint_override.store(raw, Ordering::Release);
    }

    /// Returns whether `base_spill_dir` is eligible under the active platform's root policy
    /// (prevents buffering/redacting up to 4 MiB in RAM only to fail `store()` with `PermissionDenied`).
    pub fn supports_spill_root(&self) -> bool {
        #[cfg(windows)]
        {
            matching_profile_root(&self.base_spill_dir).is_some()
        }
        #[cfg(not(windows))]
        {
            true
        }
    }

    /// Returns the active session access hint, falling back to `tool_hint` when unset.
    pub fn effective_hint(&self, tool_hint: SpillAccessHint) -> SpillAccessHint {
        SpillAccessHint::from_u8(self.hint_override.load(Ordering::Acquire)).unwrap_or(tool_hint)
    }

    /// Verifies base/sessions/session_dir path safety and handle ACL/ownership.
    fn verify_dir_chain(&self, create: bool) -> std::io::Result<()> {
        let sessions_dir = self.base_spill_dir.join("sessions");

        #[cfg(windows)]
        {
            let profile_root = matching_profile_root(&self.base_spill_dir).ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "Refusing shell spill base directory outside USERPROFILE/LOCALAPPDATA",
                )
            })?;
            verify_no_reparse_from_root(&profile_root, &self.session_dir)?;
        }

        // Verify base_spill_dir FIRST before creating any child directory; never mutate existing ACLs.
        verify_and_optionally_create_dir(&self.base_spill_dir, create)?;
        verify_and_optionally_create_dir(&sessions_dir, create)?;
        verify_and_optionally_create_dir(&self.session_dir, create)?;
        Ok(())
    }

    fn prune_locked(state: &mut SpillState, now: SystemTime) -> Vec<PathBuf> {
        let mut to_delete = Vec::new();
        state.entries.retain(|path, entry| {
            let expired = now
                .duration_since(entry.created_at)
                .is_ok_and(|age| age >= SHELL_SPILL_TTL);
            if expired {
                to_delete.push(path.clone());
                false
            } else {
                true
            }
        });

        loop {
            let total_bytes: u64 = state.entries.values().map(|e| e.size).sum();
            if state.entries.len() <= MAX_SHELL_SPILL_FILES
                && total_bytes <= MAX_SHELL_SPILL_TOTAL_BYTES as u64
            {
                break;
            }
            let oldest = state
                .entries
                .iter()
                .min_by_key(|(_, e)| (e.last_read_at, e.created_at, e.seq))
                .map(|(p, _)| p.clone());
            let Some(victim) = oldest else {
                break;
            };
            state.entries.remove(&victim);
            to_delete.push(victim);
        }

        to_delete
    }

    /// Writes already-redacted bytes to a new private file inside this session's spill directory,
    /// atomically publishes it, verifies handle security & identity, and enforces TTL/LRU limits.
    pub fn store(&self, redacted: &[u8]) -> std::io::Result<PathBuf> {
        if redacted.len() > MAX_SHELL_SPILL_BYTES {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "Redacted shell spill exceeds 4 MiB limit",
            ));
        }

        let seq = {
            let mut st = mehh_ai::lock_recover(&self.state);
            if st.revoked {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "Shell spill registry has been revoked",
                ));
            }
            st.next_seq = st.next_seq.saturating_add(1);
            st.next_seq
        };

        self.verify_dir_chain(true)?;

        let uuid = Uuid::new_v4();
        let tmp_path = self.session_dir.join(format!(".tmp-{seq}-{uuid}"));
        let final_path = self.session_dir.join(format!("shell-{seq}-{uuid}.log"));

        let mut file = mehh_sandbox::create_restricted_file(&tmp_path)?;
        if let Err(err) = file.write_all(redacted).and_then(|()| file.flush()) {
            drop(file);
            let _ = std::fs::remove_file(&tmp_path);
            return Err(err);
        }
        #[cfg(unix)]
        let created_identity: FileIdentity = {
            use std::os::unix::fs::MetadataExt;
            match file.metadata() {
                Ok(meta) => (meta.dev(), meta.ino()),
                Err(err) => {
                    drop(file);
                    let _ = std::fs::remove_file(&tmp_path);
                    return Err(err);
                }
            }
        };
        #[cfg(windows)]
        let created_identity: FileIdentity = match mehh_sandbox::file_handle_identity(&file) {
            Ok(id) => id,
            Err(err) => {
                drop(file);
                let _ = std::fs::remove_file(&tmp_path);
                return Err(err);
            }
        };
        #[cfg(not(any(unix, windows)))]
        let created_identity: FileIdentity = ();
        drop(file);

        if let Err(err) = std::fs::rename(&tmp_path, &final_path) {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(err);
        }

        let (verified_file, identity) = match open_and_verify_file_read(&final_path) {
            Ok(pair) => pair,
            Err(err) => {
                let _ = std::fs::remove_file(&final_path);
                return Err(err);
            }
        };
        drop(verified_file);
        if identity != created_identity {
            // `final_path` lives inside the handle-verified user-private session dir.
            let _ = std::fs::remove_file(&final_path);
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "Shell spill file identity changed during publish",
            ));
        }

        let now = (self.clock)();
        let to_delete = {
            let mut st = mehh_ai::lock_recover(&self.state);
            if st.revoked {
                let _ = std::fs::remove_file(&final_path);
                let _ = std::fs::remove_dir(&self.session_dir);
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "Shell spill registry was revoked during store",
                ));
            }
            st.entries.insert(
                final_path.clone(),
                SpillEntry {
                    identity,
                    size: redacted.len() as u64,
                    seq,
                    created_at: now,
                    last_read_at: now,
                },
            );
            Self::prune_locked(&mut st, now)
        };

        for old in to_delete {
            let _ = std::fs::remove_file(old);
        }
        Ok(final_path)
    }

    /// Reads a registered spill file belonging strictly to this `(session_id_hash, cwd)`.
    pub fn read_owned(&self, path: &Path, cwd: &Path) -> std::io::Result<Vec<u8>> {
        let canon_cwd = std::fs::canonicalize(cwd)?;
        if canon_cwd != self.bound_cwd {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "Shell spill cwd mismatch",
            ));
        }

        let file_name = path
            .file_name()
            .and_then(|s| s.to_str())
            .ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "Invalid shell spill file name",
                )
            })?;
        let parent_matches = path.parent().is_some_and(|p| {
            crate::core::context::normalize_path_for_comparison(p)
                == crate::core::context::normalize_path_for_comparison(&self.session_dir)
        });
        if !is_valid_shell_spill_filename(file_name) || !parent_matches {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "Refusing shell spill outside active session directory",
            ));
        }
        let canonical_key = self.session_dir.join(file_name);

        let now = (self.clock)();
        let expected_identity = {
            let mut st = mehh_ai::lock_recover(&self.state);
            if st.revoked {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "Shell spill registry has been revoked",
                ));
            }
            let Some(entry) = st.entries.get(&canonical_key) else {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "Shell spill file is not registered to this session",
                ));
            };
            if now
                .duration_since(entry.created_at)
                .is_ok_and(|age| age >= SHELL_SPILL_TTL)
            {
                st.entries.remove(&canonical_key);
                None
            } else {
                Some(entry.identity)
            }
        };

        // Verify directory chain outside the lock before any filesystem read or unlink.
        let Some(expected_identity) = expected_identity else {
            if self.verify_dir_chain(false).is_ok() {
                let _ = std::fs::remove_file(path);
            }
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "Shell spill file has expired",
            ));
        };

        self.verify_dir_chain(false)?;

        let (file, actual_identity) = open_and_verify_file_read(path)?;
        if actual_identity != expected_identity {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "Shell spill file identity changed after registration",
            ));
        }

        let mut buf = Vec::new();
        file.take((MAX_SHELL_SPILL_BYTES + 1) as u64)
            .read_to_end(&mut buf)?;
        if buf.len() > MAX_SHELL_SPILL_BYTES {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "Shell spill file exceeds 4 MiB limit",
            ));
        }

        let mut st = mehh_ai::lock_recover(&self.state);
        if st.revoked {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "Shell spill registry has been revoked",
            ));
        }
        if let Some(entry) = st.entries.get_mut(&canonical_key) {
            entry.last_read_at = entry.last_read_at.max(now);
        }
        Ok(buf)
    }

    /// Returns `(count, total_bytes)` of currently registered entries (for tests/diagnostics).
    pub fn stats(&self) -> (usize, u64) {
        let st = mehh_ai::lock_recover(&self.state);
        (st.entries.len(), st.entries.values().map(|e| e.size).sum())
    }

    /// Revokes this registry immediately before best-effort removing its files and directory.
    pub fn revoke(&self) {
        let to_remove: Vec<PathBuf> = {
            let mut st = mehh_ai::lock_recover(&self.state);
            st.revoked = true;
            st.entries.drain().map(|(p, _)| p).collect()
        };
        // Sweep registered files, orphaned `.tmp-*` / `shell-*.log` regular files, and
        // the session directory only when the directory chain passes reparse/ownership checks.
        if self.verify_dir_chain(false).is_ok() {
            for path in to_remove {
                let Ok(meta) = std::fs::symlink_metadata(&path) else {
                    continue;
                };
                if meta.file_type().is_symlink() || !meta.is_file() {
                    continue;
                }
                #[cfg(windows)]
                {
                    use std::os::windows::fs::MetadataExt;
                    if (meta.file_attributes() & 0x400) != 0 {
                        continue;
                    }
                }
                let _ = std::fs::remove_file(path);
            }
            if let Ok(entries) = std::fs::read_dir(&self.session_dir) {
                for entry in entries.flatten() {
                    let name = entry.file_name();
                    let name_str = name.to_string_lossy();
                    if !(name_str.starts_with(".tmp-") || is_valid_shell_spill_filename(&name_str)) {
                        continue;
                    }
                    let path = entry.path();
                    let Ok(meta) = std::fs::symlink_metadata(&path) else {
                        continue;
                    };
                    if meta.file_type().is_symlink() || !meta.is_file() {
                        continue;
                    }
                    #[cfg(windows)]
                    {
                        use std::os::windows::fs::MetadataExt;
                        if (meta.file_attributes() & 0x400) != 0 {
                            continue;
                        }
                    }
                    let _ = std::fs::remove_file(path);
                }
            }
            let _ = std::fs::remove_dir(&self.session_dir);
        }
    }
}

impl Drop for SessionSpillRegistry {
    fn drop(&mut self) {
        self.revoke();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct PrivateSpillBase {
        path: PathBuf,
    }

    impl PrivateSpillBase {
        fn new(label: &str) -> Self {
            #[cfg(windows)]
            let parent = std::env::var_os("LOCALAPPDATA")
                .map(PathBuf::from)
                .expect("LOCALAPPDATA must be set");
            #[cfg(not(windows))]
            let parent = std::env::temp_dir();

            let path = parent.join(format!("mehh-dc-spill-{label}-{}", Uuid::new_v4()));
            #[cfg(windows)]
            mehh_sandbox::create_restricted_dir(&path).expect("create_restricted_dir");
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                std::fs::DirBuilder::new()
                    .mode(0o700)
                    .create(&path)
                    .expect("create unix 0700 dir");
            }
            #[cfg(not(any(unix, windows)))]
            std::fs::create_dir_all(&path).expect("create dir");
            Self { path }
        }
    }

    impl Drop for PrivateSpillBase {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    fn fake_hash(ch: char) -> String {
        std::iter::repeat_n(ch, 64).collect()
    }

    #[test]
    fn dc_spill_isolation() {
        let base = PrivateSpillBase::new("iso");
        let ws = crate::TempTestDir::new("dc_spill_iso_ws");
        let other_ws = crate::TempTestDir::new("dc_spill_iso_other_ws");

        let owner = SessionSpillRegistry::new_with_base_dir(
            fake_hash('a'),
            ws.path(),
            base.path.clone(),
        )
        .unwrap();
        let other = SessionSpillRegistry::new_with_base_dir(
            fake_hash('b'),
            ws.path(),
            base.path.clone(),
        )
        .unwrap();

        let path = owner.store(b"hello MIDDLE_TRACE world").unwrap();
        assert_eq!(
            owner.read_owned(&path, ws.path()).unwrap(),
            b"hello MIDDLE_TRACE world"
        );
        // Same cwd, different session ID
        assert!(other.read_owned(&path, ws.path()).is_err());
        // Same session ID, different cwd
        assert!(owner.read_owned(&path, other_ws.path()).is_err());
        // Sibling file path
        let sibling_path = other
            .session_dir()
            .join(path.file_name().unwrap());
        assert!(owner.read_owned(&sibling_path, ws.path()).is_err());
        // Self-created valid-looking file in owner's session dir
        let forged = owner
            .session_dir()
            .join(format!("shell-999-{}.log", Uuid::new_v4()));
        std::fs::write(&forged, b"forged").unwrap();
        assert!(owner.read_owned(&forged, ws.path()).is_err());

        // Replace registered file with a symlink / swap identity
        let target = ws.path().join("target.txt");
        std::fs::write(&target, b"swapped").unwrap();
        std::fs::remove_file(&path).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&target, &path).unwrap();
        #[cfg(windows)]
        {
            if std::os::windows::fs::symlink_file(&target, &path).is_err() {
                // Fall back to regular file replacement (verifies identity check) when unprivileged
                std::fs::write(&path, b"swapped").unwrap();
            }
        }
        let swapped = owner.read_owned(&path, ws.path());
        assert!(swapped.is_err());
    }

    #[test]
    fn dc_spill_limits() {
        let base = PrivateSpillBase::new("lim");
        let ws = crate::TempTestDir::new("dc_spill_lim_ws");
        let secs = Arc::new(AtomicU64::new(1_000_000));
        let secs_clone = Arc::clone(&secs);
        let clock: Arc<dyn Fn() -> SystemTime + Send + Sync> = Arc::new(move || {
            SystemTime::UNIX_EPOCH + Duration::from_secs(secs_clone.load(Ordering::SeqCst))
        });

        let reg = SessionSpillRegistry::new_with_base_dir(
            fake_hash('c'),
            ws.path(),
            base.path.clone(),
        )
        .unwrap()
        .with_clock(clock);

        // Over 4 MiB rejected at boundary
        assert!(reg.store(&vec![b'x'; MAX_SHELL_SPILL_BYTES + 1]).is_err());

        // 17 small files, touching the first so the second is evicted (LRU by read time)
        let mut paths = Vec::new();
        for i in 0..17u64 {
            secs.store(1_000_000 + i * 10, Ordering::SeqCst);
            let p = reg.store(format!("item-{i}").as_bytes()).unwrap();
            if i == 0 {
                // Later read touches item-0
                paths.push(p);
                continue;
            }
            if i == 15 {
                secs.store(1_000_000 + i * 10 + 5, Ordering::SeqCst);
                let _ = reg.read_owned(&paths[0], ws.path()).unwrap();
            }
            paths.push(p);
        }
        let (count, size) = reg.stats();
        assert!(count <= 16 && size <= 32 * 1024 * 1024, "count={count} size={size}");
        assert!(
            reg.read_owned(&paths[0], ws.path()).is_ok(),
            "touched first file must survive LRU eviction"
        );
        assert!(
            reg.read_owned(&paths[1], ws.path()).is_err(),
            "untouched oldest file must be evicted"
        );

        // 24h TTL expiry
        secs.fetch_add(24 * 60 * 60, Ordering::SeqCst);
        assert!(reg.read_owned(&paths[0], ws.path()).is_err());

        // 9 files of 4 MiB each -> total capped at 32 MiB (8 files)
        let big = vec![b'z'; MAX_SHELL_SPILL_BYTES];
        for i in 0..9u64 {
            secs.fetch_add(10 + i, Ordering::SeqCst);
            let _ = reg.store(&big).unwrap();
        }
        let (count, size) = reg.stats();
        assert!(count <= 16 && size <= 32 * 1024 * 1024, "count={count} size={size}");
    }

    #[cfg(windows)]
    #[test]
    fn dc_spill_windows_acl() {
        use std::process::Command;

        let base = PrivateSpillBase::new("winacl");
        let ws = crate::TempTestDir::new("dc_spill_winacl_ws");

        // 1. Valid private dir under LOCALAPPDATA succeeds and creates user-only protected DACL file
        let reg = SessionSpillRegistry::new_with_base_dir(
            fake_hash('d'),
            ws.path(),
            base.path.clone(),
        )
        .unwrap();
        let valid_path = reg.store(b"safe redacted content").unwrap();
        let sddl = mehh_sandbox::file_dacl_sddl(&valid_path).expect("file_dacl_sddl");
        assert!(
            sddl.starts_with("D:P"),
            "spill file DACL must be protected, got: {sddl}"
        );
        assert!(
            !sddl.contains("WD") && !sddl.contains("BU"),
            "spill file DACL must not grant Everyone/Users access, got: {sddl}"
        );
        assert!(reg.read_owned(&valid_path, ws.path()).is_ok());

        // 2. Grant read access to Everyone (S-1-1-0) on registered file -> read must fail
        let status = Command::new("icacls")
            .arg(&valid_path)
            .args(["/grant", "*S-1-1-0:(R)"])
            .status()
            .expect("icacls grant Everyone");
        assert!(status.success(), "icacls grant Everyone failed");
        assert!(
            reg.read_owned(&valid_path, ws.path()).is_err(),
            "read must fail after granting Everyone read access"
        );

        // 3. Dir inside profile with Users write ACE -> store must fail and create no file
        let users_dir = PrivateSpillBase::new("winacl-users");
        let status = Command::new("icacls")
            .arg(&users_dir.path)
            .args(["/grant", "*S-1-5-32-545:(OI)(CI)(M)"])
            .status()
            .expect("icacls grant Users");
        assert!(status.success(), "icacls grant Users failed");
        let users_reg = SessionSpillRegistry::new_with_base_dir(
            fake_hash('e'),
            ws.path(),
            users_dir.path.clone(),
        )
        .unwrap();
        let res = users_reg.store(b"should not persist");
        assert!(res.is_err(), "store must fail when base dir is writable by Users");
        assert!(
            !users_reg.session_dir().exists(),
            "no session dir/file may be created in insecure dir"
        );

        // 4. Dir with NULL DACL -> store must fail (verified via SetSecurityInfo on DACL only)
        let null_dir = PrivateSpillBase::new("winacl-null");
        let ps_cmd = format!(
            "$ErrorActionPreference = 'Stop'; \
             Add-Type -TypeDefinition @'\n\
             using System; using System.Runtime.InteropServices;\n\
             public class DaclUtil {{\n\
               [DllImport(\"advapi32.dll\", CharSet=CharSet.Unicode)]\n\
               public static extern uint SetNamedSecurityInfoW(string p, int ot, uint si, IntPtr o, IntPtr g, IntPtr d, IntPtr s);\n\
               public static uint SetNullDacl(string p) {{ return SetNamedSecurityInfoW(p, 1, 0x80000004u, IntPtr.Zero, IntPtr.Zero, IntPtr.Zero, IntPtr.Zero); }}\n\
             }}\n\
             '@; \
             $rc = [DaclUtil]::SetNullDacl('{}'); \
             if ($rc -ne 0) {{ exit $rc }}",
            null_dir.path.display().to_string().replace('\'', "''")
        );
        let null_status = Command::new("powershell")
            .args(["-NoProfile", "-Command", &ps_cmd])
            .status()
            .expect("powershell SetNamedSecurityInfo");
        assert!(null_status.success(), "failed setting NULL DACL on test dir");
        let null_reg = SessionSpillRegistry::new_with_base_dir(
            fake_hash('f'),
            ws.path(),
            null_dir.path.clone(),
        )
        .unwrap();
        assert!(
            null_reg.store(b"should fail on null dacl").is_err(),
            "store must fail on NULL DACL directory"
        );
        assert!(
            !null_reg.session_dir().exists(),
            "no session dir/file may be created in NULL DACL dir"
        );

        // 5. ParentDir (`..`) traversal escaping LOCALAPPDATA must fail closed
        let traversal_base = std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .expect("LOCALAPPDATA")
            .join("..")
            .join("mehh-dc-spill-escape");
        let esc_reg = SessionSpillRegistry::new_with_base_dir(
            fake_hash('9'),
            ws.path(),
            traversal_base,
        )
        .unwrap();
        assert!(
            esc_reg.store(b"should fail on parent dir traversal").is_err(),
            "store must reject `..` traversal escaping profile root"
        );
    }

    #[test]
    fn dc_spill_session_id_hash_requires_exact_64_lowercase_hex() {
        assert!(is_valid_session_id_hash(&fake_hash('a')));
        assert!(!is_valid_session_id_hash(""));
        assert!(!is_valid_session_id_hash("deadbeef"));
        assert!(!is_valid_session_id_hash(&"A".repeat(64)));
    }

    #[test]
    fn dc_spill_revoke_sweeps_orphans_and_root_eligibility_is_checked() {
        let base = PrivateSpillBase::new("revoke_orphans");
        let ws = crate::TempTestDir::new("dc_spill_revoke_ws");
        let reg = SessionSpillRegistry::new_with_base_dir(
            fake_hash('c'),
            ws.path(),
            base.path.clone(),
        )
        .unwrap();
        assert!(reg.supports_spill_root());
        let p = reg.store(b"tracked").unwrap();
        let orphan_tmp = reg.session_dir().join(format!(".tmp-99-{}", Uuid::new_v4()));
        let orphan_log = reg
            .session_dir()
            .join(format!("shell-99-{}.log", Uuid::new_v4()));
        std::fs::write(&orphan_tmp, b"partial").unwrap();
        std::fs::write(&orphan_log, b"orphan").unwrap();
        reg.revoke();
        assert!(!p.exists());
        assert!(!orphan_tmp.exists());
        assert!(!orphan_log.exists());
        assert!(!reg.session_dir().exists());

        #[cfg(windows)]
        {
            let outside_base = PathBuf::from(r"C:\__mehh_outside_profile_spill_check__");
            let ineligible = SessionSpillRegistry::new_with_base_dir(
                fake_hash('d'),
                ws.path(),
                outside_base,
            )
            .unwrap();
            assert!(!ineligible.supports_spill_root());
        }
    }

    #[test]
    fn dc_spill_last_read_at_is_monotonic_under_clock_skew() {
        use std::sync::atomic::AtomicU64;
        let base = PrivateSpillBase::new("mono_clock");
        let ws = crate::TempTestDir::new("dc_spill_mono_ws");
        let secs = Arc::new(AtomicU64::new(1000));
        let secs_cb = Arc::clone(&secs);
        let reg = SessionSpillRegistry::new_with_base_dir(
            fake_hash('e'),
            ws.path(),
            base.path.clone(),
        )
        .unwrap()
        .with_clock(Arc::new(move || {
            SystemTime::UNIX_EPOCH + Duration::from_secs(secs_cb.load(Ordering::SeqCst))
        }));

        let p1 = reg.store(b"one").unwrap();
        secs.store(2000, Ordering::SeqCst);
        let _ = reg.read_owned(&p1, ws.path()).unwrap();
        // Jump clock backwards — `last_read_at` must stay at 2000.
        secs.store(1200, Ordering::SeqCst);
        let _ = reg.read_owned(&p1, ws.path()).unwrap();
        // Verify recorded timestamp did not regress below 2000.
        let st = mehh_ai::lock_recover(&reg.state);
        assert_eq!(
            st.entries.get(&p1).unwrap().last_read_at,
            SystemTime::UNIX_EPOCH + Duration::from_secs(2000)
        );
    }

    #[test]
    fn dc_spill_looks_like_shell_spill_target_is_utf8_safe() {
        assert!(!looks_like_shell_spill_target("a中中"));
        assert!(!looks_like_shell_spill_target("é中中"));
        assert!(looks_like_shell_spill_target("SHELL-1.log"));
        assert!(looks_like_shell_spill_target("shell-1.log"));
        assert!(looks_like_shell_spill_target("  shell-99-foo.log"));
    }
}
