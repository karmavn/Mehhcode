//! Machine-readable lifecycle manifests for subagent runs.
//!
//! Each subagent writes one JSON manifest so that display, diagnostics, and
//! tooling can read structured state instead of parsing free-form text.
//! Timestamps are integer epoch milliseconds with `_ms` field names.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Terminal or in-flight status of a subagent run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubagentStatus {
    Running,
    Completed,
    Failed,
}

/// Kinds of timeline entries recorded in a manifest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubagentEventKind {
    Started,
    ToolStarted,
    ToolFinished,
    Blocked,
    Finished,
    Aborted,
    TimedOut,
}

/// One timeline entry for a subagent run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubagentEvent {
    pub kind: SubagentEventKind,
    /// Epoch milliseconds when the event happened.
    pub at_ms: i64,
    /// Optional human-readable detail such as a tool name or error snippet.
    pub detail: Option<String>,
}

/// Coarse failure bucket for a failed subagent run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubagentFailureClass {
    Transport,
    ToolRuntime,
    Compile,
    Test,
    Mcp,
    Timeout,
    Aborted,
    Infra,
}

impl SubagentFailureClass {
    /// Snake-case name used in manifests and derived state.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Transport => "transport",
            Self::ToolRuntime => "tool_runtime",
            Self::Compile => "compile",
            Self::Test => "test",
            Self::Mcp => "mcp",
            Self::Timeout => "timeout",
            Self::Aborted => "aborted",
            Self::Infra => "infra",
        }
    }
}

/// Persistent record of one subagent run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubagentManifest {
    pub agent_id: String,
    pub mode: String,
    pub model_id: String,
    pub status: SubagentStatus,
    /// Epoch milliseconds when the run was created.
    pub created_at_ms: i64,
    /// Epoch milliseconds when the run reached a terminal state.
    pub completed_at_ms: Option<i64>,
    pub events: Vec<SubagentEvent>,
    pub failure_class: Option<SubagentFailureClass>,
    pub derived_state: String,
    pub result: Option<String>,
    pub error: Option<String>,
}

/// Generates a sortable, collision-free subagent id.
pub fn new_agent_id() -> String {
    format!("sub-{}", uuid::Uuid::now_v7())
}

/// Builds the initial manifest for a subagent that has just started.
pub fn new_manifest(
    agent_id: String,
    mode: String,
    model_id: String,
    now_ms: i64,
) -> SubagentManifest {
    SubagentManifest {
        agent_id,
        mode,
        model_id,
        status: SubagentStatus::Running,
        created_at_ms: now_ms,
        completed_at_ms: None,
        events: vec![SubagentEvent {
            kind: SubagentEventKind::Started,
            at_ms: now_ms,
            detail: None,
        }],
        failure_class: None,
        derived_state: "working".to_string(),
        result: None,
        error: None,
    }
}

/// True when `word` appears as a whole word, not as part of a longer word.
fn contains_word(text: &str, word: &str) -> bool {
    text.match_indices(word).any(|(idx, _)| {
        let before_ok = text[..idx]
            .chars()
            .next_back()
            .is_none_or(|c| !c.is_alphanumeric() && c != '_');
        let after_ok = text[idx + word.len()..]
            .chars()
            .next()
            .is_none_or(|c| !c.is_alphanumeric() && c != '_');
        before_ok && after_ok
    })
}

/// Maps an error string to a coarse failure class.
pub fn classify_failure(error: &str) -> SubagentFailureClass {
    let lower = error.to_lowercase();
    if lower.contains("timed out") {
        SubagentFailureClass::Timeout
    } else if lower.contains("aborted") {
        SubagentFailureClass::Aborted
    } else if lower.contains("compile") || lower.contains("build failed") {
        SubagentFailureClass::Compile
    } else if contains_word(&lower, "test") {
        SubagentFailureClass::Test
    } else if lower.contains("tool runtime") || lower.contains("tool failed") {
        SubagentFailureClass::ToolRuntime
    } else if lower.contains("mcp") {
        SubagentFailureClass::Mcp
    } else if lower.contains("transport") || lower.contains("pipe") || lower.contains("connection")
    {
        SubagentFailureClass::Transport
    } else {
        SubagentFailureClass::Infra
    }
}

/// Derives the manifest's short state label from status and failure class.
pub fn derive_state(
    status: &SubagentStatus,
    failure_class: Option<&SubagentFailureClass>,
) -> &'static str {
    match status {
        SubagentStatus::Running => "working",
        SubagentStatus::Completed => "finished_cleanable",
        // Without a failure_class there is no bucket to name; report the real
        // status instead of masking it behind a guessed "infra".
        SubagentStatus::Failed => failure_class
            .map(|class| class.as_str())
            .unwrap_or("failed"),
    }
}

/// Directory where manifests are stored: `MEHH_AGENT_STORE` or `<cwd>/.mehh-agents`.
///
/// Reads the override as an `OsString` so non-UTF8 paths (legal on Windows)
/// are honored instead of silently falling back to the default directory.
pub fn agent_store_dir(cwd: &Path) -> PathBuf {
    match std::env::var_os("MEHH_AGENT_STORE") {
        Some(dir) if !dir.is_empty() => PathBuf::from(dir),
        _ => cwd.join(".mehh-agents"),
    }
}

/// Maximum number of manifest files retained in the agent store directory.
pub const MAX_RETAINED_MANIFESTS: usize = 200;

/// Validates that `agent_id` is non-empty, bounded, and uses only safe filename
/// characters (`A-Za-z0-9_-`), rejecting path separators, `..`, and control bytes.
pub fn validate_agent_id(agent_id: &str) -> Result<(), String> {
    if agent_id.is_empty() {
        return Err("agent_id must not be empty".to_string());
    }
    if agent_id.len() > 128 {
        return Err(format!(
            "agent_id exceeds maximum length (128): {}",
            agent_id.len()
        ));
    }
    if agent_id.contains("..")
        || agent_id.contains('/')
        || agent_id.contains('\\')
        || !agent_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(format!(
            "invalid agent_id '{agent_id}': must contain only ASCII letters, digits, '-' or '_'"
        ));
    }
    Ok(())
}

fn ensure_safe_store_dir(dir: &Path) -> Result<(), String> {
    match std::fs::symlink_metadata(dir) {
        Ok(meta) => {
            if crate::skills::is_link_metadata(&meta) || !meta.is_dir() {
                return Err(format!(
                    "refusing symlink or non-directory agent store {}",
                    dir.display()
                ));
            }
            Ok(())
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(format!("failed to stat {}: {err}", dir.display())),
    }
}

pub(crate) fn prune_old_manifests_preserving(
    dir: &Path,
    max_keep: usize,
    protected_path: Option<&Path>,
) -> usize {
    let Ok(dir_meta) = std::fs::symlink_metadata(dir) else {
        return 0;
    };
    if crate::skills::is_link_metadata(&dir_meta) || !dir_meta.is_dir() {
        return 0;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };

    let mut manifests: Vec<(std::time::SystemTime, String, PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(file_name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if file_name.starts_with('.') {
            continue;
        }
        let Some(stem) = file_name.strip_suffix(".json") else {
            continue;
        };
        if !stem.starts_with("sub-") || validate_agent_id(stem).is_err() {
            continue;
        }
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if crate::skills::is_link_metadata(&meta) || !meta.is_file() {
            continue;
        }
        let modified = meta.modified().unwrap_or(std::time::UNIX_EPOCH);
        manifests.push((modified, file_name.to_string(), path));
    }

    if manifests.len() <= max_keep {
        return 0;
    }

    // Oldest first so excess entries can be removed from the front.
    manifests.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));

    let to_remove = manifests.len() - max_keep;
    let mut removed = 0usize;
    for (_, _, path) in manifests.into_iter() {
        if removed >= to_remove {
            break;
        }
        if protected_path.is_some_and(|p| p == path.as_path()) {
            continue;
        }
        match std::fs::remove_file(&path) {
            Ok(()) => {
                removed += 1;
                if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                    let artifact_dir = dir.join(stem);
                    if let Ok(dmeta) = std::fs::symlink_metadata(&artifact_dir) {
                        if !crate::skills::is_link_metadata(&dmeta) && dmeta.is_dir() {
                            let _ = std::fs::remove_dir_all(&artifact_dir);
                        }
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => {}
        }
    }
    removed
}

/// Writes a subagent handoff artifact atomically to `<agent_store_dir(cwd)>/<agent_id>/artifact.md`.
pub fn write_subagent_artifact(cwd: &Path, agent_id: &str, content: &str) -> Result<PathBuf, String> {
    validate_agent_id(agent_id)?;
    let store = agent_store_dir(cwd);
    ensure_safe_store_dir(&store)?;
    std::fs::create_dir_all(&store)
        .map_err(|err| format!("failed to create {}: {err}", store.display()))?;
    ensure_safe_store_dir(&store)?;
    let artifact_dir = store.join(agent_id);
    match std::fs::symlink_metadata(&artifact_dir) {
        Ok(meta) => {
            if crate::skills::is_link_metadata(&meta) || !meta.is_dir() {
                return Err(format!(
                    "refusing to write artifact into non-directory or symlink '{}'",
                    artifact_dir.display()
                ));
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            std::fs::create_dir_all(&artifact_dir)
                .map_err(|err| format!("failed to create {}: {err}", artifact_dir.display()))?;
        }
        Err(err) => {
            return Err(format!(
                "failed to inspect artifact directory '{}': {err}",
                artifact_dir.display()
            ));
        }
    }
    let dir_meta = std::fs::symlink_metadata(&artifact_dir)
        .map_err(|err| format!("failed to inspect artifact directory '{}': {err}", artifact_dir.display()))?;
    if crate::skills::is_link_metadata(&dir_meta) || !dir_meta.is_dir() {
        return Err(format!(
            "refusing to write artifact into non-directory or symlink '{}'",
            artifact_dir.display()
        ));
    }
    let canon_store = std::fs::canonicalize(&store)
        .map_err(|err| format!("failed to resolve store directory '{}': {err}", store.display()))?;
    let canon_dir = std::fs::canonicalize(&artifact_dir)
        .map_err(|err| format!("failed to resolve artifact directory '{}': {err}", artifact_dir.display()))?;
    if !mehh_tools::core::context::normalize_path_for_comparison(&canon_dir)
        .starts_with(mehh_tools::core::context::normalize_path_for_comparison(&canon_store))
    {
        return Err(format!(
            "refusing to write artifact outside store directory '{}'",
            artifact_dir.display()
        ));
    }
    let artifact_path = artifact_dir.join("artifact.md");
    match std::fs::symlink_metadata(&artifact_path) {
        Ok(meta) => {
            if crate::skills::is_link_metadata(&meta) {
                return Err(format!(
                    "refusing to overwrite symlink artifact '{}'",
                    artifact_path.display()
                ));
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => {
            return Err(format!(
                "failed to inspect artifact '{}': {err}",
                artifact_path.display()
            ));
        }
    }
    crate::settings::write_file_atomic(&artifact_path, content.as_bytes(), true)
        .map_err(|err| format!("failed to write {}: {err:#}", artifact_path.display()))?;
    Ok(artifact_path)
}

/// Writes a manifest atomically with restricted permissions to `<dir>/<agent_id>.json`.
pub fn write_manifest(dir: &Path, manifest: &SubagentManifest) -> Result<PathBuf, String> {
    validate_agent_id(&manifest.agent_id)?;
    ensure_safe_store_dir(dir)?;
    std::fs::create_dir_all(dir)
        .map_err(|err| format!("failed to create {}: {err}", dir.display()))?;
    ensure_safe_store_dir(dir)?;
    let path = dir.join(format!("{}.json", manifest.agent_id));
    match std::fs::symlink_metadata(&path) {
        Ok(meta) => {
            if crate::skills::is_link_metadata(&meta) {
                return Err(format!(
                    "refusing to write manifest through symlink {}",
                    path.display()
                ));
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => {
            return Err(format!("failed to inspect {}: {err}", path.display()));
        }
    }
    let json = serde_json::to_string_pretty(manifest)
        .map_err(|err| format!("failed to serialize manifest: {err}"))?;
    crate::settings::write_file_atomic(&path, json.as_bytes(), true)
        .map_err(|err| format!("failed to write {}: {err:#}", path.display()))?;
    let _ = prune_old_manifests_preserving(dir, MAX_RETAINED_MANIFESTS, Some(&path));
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_manifest_starts_running_with_started_event() {
        let m = new_manifest("sub-1".into(), "research".into(), "m".into(), 1000);
        assert_eq!(m.status, SubagentStatus::Running);
        assert_eq!(m.derived_state, "working");
        assert_eq!(m.events.len(), 1);
        assert_eq!(m.events[0].kind, SubagentEventKind::Started);
        assert_eq!(m.events[0].at_ms, 1000);
        assert_eq!(m.completed_at_ms, None);
    }

    #[test]
    fn classify_failure_maps_known_signals_and_defaults_to_infra() {
        assert_eq!(
            classify_failure("tool runtime exploded"),
            SubagentFailureClass::ToolRuntime
        );
        assert_eq!(
            classify_failure("compile failed"),
            SubagentFailureClass::Compile
        );
        assert_eq!(
            classify_failure("broken pipe"),
            SubagentFailureClass::Transport
        );
        assert_eq!(
            classify_failure("Subagent timed out after 180s"),
            SubagentFailureClass::Timeout
        );
        assert_eq!(classify_failure("no idea"), SubagentFailureClass::Infra);
    }

    #[test]
    fn classify_failure_does_not_match_test_inside_unrelated_words() {
        // `contains("test")` also matched "latest", "fastest", "contest",
        // "attest", so unrelated infrastructure errors were labeled as Test.
        for error in ["latest artifact", "fastest route", "contest entry", "attest record"] {
            assert_eq!(
                classify_failure(error),
                SubagentFailureClass::Infra,
                "unexpected class for {error}"
            );
        }
        assert_eq!(classify_failure("test failed"), SubagentFailureClass::Test);
    }

    #[test]
    fn derive_state_failed_without_failure_class_reports_failed() {
        // A Failed status with no failure_class must not be relabeled "infra":
        // that hid the real status from consumers reading derived_state.
        assert_eq!(derive_state(&SubagentStatus::Failed, None), "failed");
        assert_eq!(
            derive_state(
                &SubagentStatus::Failed,
                Some(&SubagentFailureClass::Timeout)
            ),
            "timeout"
        );
        assert_eq!(derive_state(&SubagentStatus::Running, None), "working");
        assert_eq!(
            derive_state(&SubagentStatus::Completed, None),
            "finished_cleanable"
        );
    }

    /// Sets `MEHH_AGENT_STORE` and restores the previous value on drop so
    /// sibling tests in this binary never observe a poisoned store path.
    struct StoreEnvGuard {
        prev: Option<std::ffi::OsString>,
        store: std::path::PathBuf,
    }

    impl StoreEnvGuard {
        fn set(store: std::path::PathBuf) -> Self {
            let prev = std::env::var_os("MEHH_AGENT_STORE");
            unsafe { std::env::set_var("MEHH_AGENT_STORE", &store) };
            Self { prev, store }
        }
    }

    impl Drop for StoreEnvGuard {
        fn drop(&mut self) {
            unsafe {
                match &self.prev {
                    Some(v) => std::env::set_var("MEHH_AGENT_STORE", v),
                    None => std::env::remove_var("MEHH_AGENT_STORE"),
                }
            }
            // A concurrent sibling may have written a manifest through the
            // override while this test held it; clean that up too.
            let _ = std::fs::remove_dir_all(&self.store);
        }
    }

    /// Absolute temp path whose file name is not valid UTF-8 on this platform.
    fn non_utf8_store_path() -> std::path::PathBuf {
        #[cfg(windows)]
        let component = {
            use std::os::windows::ffi::OsStringExt;
            // Unpaired surrogate: a valid OsString on Windows that is not
            // valid UTF-8, the case `std::env::var` rejects with NotUnicode.
            std::ffi::OsString::from_wide(&[0x006D, 0xD800, 0x0065])
        };
        #[cfg(not(windows))]
        let component = {
            use std::os::unix::ffi::OsStringExt;
            std::ffi::OsString::from_vec(b"mehh-\xFF-store".to_vec())
        };
        std::env::temp_dir()
            .join(format!("mehh_store_{}", uuid::Uuid::now_v7()))
            .join(component)
    }

    #[test]
    fn agent_store_dir_honors_non_utf8_env_override() {
        let _env_lock = crate::ENV_MUTEX.blocking_lock();
        let cwd = std::path::Path::new("/proj/work");
        let store = non_utf8_store_path();
        let _guard = StoreEnvGuard::set(store.clone());
        assert_eq!(agent_store_dir(cwd), store);

        // An empty override falls back to `<cwd>/.mehh-agents`.
        unsafe { std::env::set_var("MEHH_AGENT_STORE", "") };
        assert_eq!(agent_store_dir(cwd), cwd.join(".mehh-agents"));
    }

    #[test]
    fn write_manifest_persists_terminal_state_with_epoch_ms() {
        let dir = std::env::temp_dir().join(format!("mehh_lc_test_{}", uuid::Uuid::now_v7()));
        let mut m = new_manifest("sub-2".into(), "coding".into(), "m".into(), 1000);
        m.status = SubagentStatus::Failed;
        m.completed_at_ms = Some(2500);
        m.failure_class = Some(SubagentFailureClass::Test);
        m.derived_state = derive_state(&m.status, m.failure_class.as_ref()).to_string();
        m.error = Some("test failed".into());
        let path = write_manifest(&dir, &m).unwrap();
        assert_eq!(path.file_name().unwrap(), "sub-2.json");
        let raw: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        assert_eq!(raw["status"], "failed");
        assert_eq!(raw["created_at_ms"], 1000);
        assert_eq!(raw["completed_at_ms"], 2500);
        assert_eq!(raw["failure_class"], "test");
        assert!(raw.get("iso8601_now").is_none());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn validate_agent_id_rejects_empty_traversal_and_unsafe_chars() {
        assert!(validate_agent_id("sub-123_abc").is_ok());
        for bad in [
            "",
            "..",
            "../evil",
            "sub/../evil",
            "sub/child",
            "sub\\child",
            "sub.json",
            "sub space",
            "sub\0id",
        ] {
            assert!(
                validate_agent_id(bad).is_err(),
                "expected agent_id {bad:?} to be rejected"
            );
        }
        let too_long = "a".repeat(129);
        assert!(validate_agent_id(&too_long).is_err());
    }

    #[test]
    fn write_manifest_rejects_path_traversal_agent_id() {
        let dir = std::env::temp_dir().join(format!("mehh_lc_trav_{}", uuid::Uuid::now_v7()));
        let m = new_manifest("../escape".into(), "research".into(), "m".into(), 1000);
        let err = write_manifest(&dir, &m).unwrap_err();
        assert!(err.contains("invalid agent_id"), "unexpected err: {err}");
        assert!(!dir.exists());
    }

    #[test]
    fn prune_old_manifests_caps_retained_files_and_skips_non_manifests() {
        let dir = std::env::temp_dir().join(format!("mehh_lc_prune_{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&dir).unwrap();

        // Non-manifest files must never be removed by manifest pruning.
        std::fs::write(dir.join("notes.txt"), "keep").unwrap();
        std::fs::write(dir.join(".hidden.json"), "{}").unwrap();

        for i in 0..5u64 {
            let mut m = new_manifest(format!("sub-{i}"), "research".into(), "m".into(), 1000 + i as i64);
            m.completed_at_ms = Some(2000 + i as i64);
            write_manifest(&dir, &m).unwrap();
            let ts = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000 + i);
            std::fs::File::options()
                .write(true)
                .open(dir.join(format!("sub-{i}.json")))
                .unwrap()
                .set_modified(ts)
                .unwrap();
        }

        let removed = prune_old_manifests_preserving(&dir, 2, None);
        assert_eq!(removed, 3);
        assert!(dir.join("notes.txt").exists());
        assert!(dir.join(".hidden.json").exists());
        assert!(dir.join("sub-3.json").exists());
        assert!(dir.join("sub-4.json").exists());
        assert!(!dir.join("sub-0.json").exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn prune_old_manifests_preserves_non_subagent_json_and_write_rejects_symlink_dir() {
        let dir = std::env::temp_dir().join(format!("mehh_lc_non_sub_{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("notes.json"), r#"{"keep":true}"#).unwrap();

        for i in 0..4u64 {
            let m = new_manifest(format!("sub-{i}"), "research".into(), "m".into(), 1000 + i as i64);
            write_manifest(&dir, &m).unwrap();
            let ts = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000 + i);
            std::fs::File::options()
                .write(true)
                .open(dir.join(format!("sub-{i}.json")))
                .unwrap()
                .set_modified(ts)
                .unwrap();
        }

        let removed = prune_old_manifests_preserving(&dir, 2, None);
        assert_eq!(removed, 2);
        assert!(
            dir.join("notes.json").exists(),
            "non-subagent JSON file must never be deleted by manifest pruning"
        );

        let real_target = dir.join("real_target");
        std::fs::create_dir_all(&real_target).unwrap();
        let store_link = dir.join("store_link");
        #[cfg(unix)]
        let linked = std::os::unix::fs::symlink(&real_target, &store_link).is_ok();
        #[cfg(windows)]
        let linked = std::os::windows::fs::symlink_dir(&real_target, &store_link).is_ok();
        if linked {
            let m = new_manifest("sub-symlink".into(), "research".into(), "m".into(), 1000);
            assert!(
                write_manifest(&store_link, &m).is_err(),
                "write_manifest must reject symlinked store directory"
            );
        }

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn audit_manifest_store_rejects_windows_junction() {
        let dir = crate::TempTestDir::new("sub_junction");
        let target = dir.path().join("real_target");
        std::fs::create_dir_all(&target).unwrap();
        std::fs::write(target.join("sub-1.json"), "{}").unwrap();
        std::fs::write(target.join("sub-2.json"), "{}").unwrap();

        let junction = dir.path().join("junction_store");
        let ok = std::process::Command::new("cmd")
            .args([
                "/C",
                "mklink",
                "/J",
                &junction.to_string_lossy(),
                &target.to_string_lossy(),
            ])
            .status()
            .is_ok_and(|s| s.success());
        if ok {
            let m = new_manifest("sub-junc".into(), "research".into(), "m".into(), 1000);
            assert!(write_manifest(&junction, &m).is_err());
            assert_eq!(prune_old_manifests_preserving(&junction, 0, None), 0);
            assert!(target.join("sub-1.json").exists());
        }
    }
}
