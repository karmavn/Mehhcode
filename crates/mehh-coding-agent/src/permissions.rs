//! Persisted tool permission store and granular rule evaluation.

use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionAction {
    AlwaysAllow,
    AskBefore,
    NeverAllow,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionRule {
    pub tool_name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub arg_prefix: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path_glob: Option<String>,
    pub action: PermissionAction,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct PermissionsFile {
    #[serde(default)]
    pub rules: Vec<PermissionRule>,
}

#[derive(Debug, Clone, Default)]
pub struct PermissionStore {
    user_rules_path: Option<PathBuf>,
    rules: Vec<PermissionRule>,
    /// Workspace `NeverAllow` rules kept strictly isolated from user/session rules
    /// so workspace config can never weaken global rules and session/user additions
    /// cannot overwrite workspace denies.
    workspace_deny_rules: Vec<PermissionRule>,
    /// In-memory session-only rules kept separate so they cannot overwrite global `NeverAllow`s.
    session_rules: Vec<PermissionRule>,
    /// Exact load/parse failure when `load_fail_closed` fell back to `deny_all`.
    load_error: Option<String>,
    /// Precompiled glob matchers keyed by rule `path_glob`.
    glob_cache: Arc<Mutex<HashMap<String, Arc<globset::GlobMatcher>>>>,
}

/// Returns default user permissions path `~/.mehh/agent/permissions.json`.
pub fn default_permissions_path() -> Result<PathBuf> {
    let home = crate::user_home_dir().ok_or_else(|| {
        anyhow::anyhow!(
            "Cannot determine default permissions path: neither USERPROFILE nor HOME is set"
        )
    })?;
    Ok(home.join(".mehh").join("agent").join("permissions.json"))
}

mod evaluate;
mod normalize;
mod store;
pub(crate) use normalize::escape_glob_literal;

#[cfg(test)]
mod tests;
