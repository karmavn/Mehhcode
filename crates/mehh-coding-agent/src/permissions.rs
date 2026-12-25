//! Persisted tool permission store and granular rule evaluation.

use crate::tool_inspection::{InspectionVerdict, ToolInspectionContext};
use anyhow::{Context, Result};
use globset::GlobBuilder;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

const MAX_GLOB_CACHE_ENTRIES: usize = 512;

use crate::file_lock::with_file_lock as with_permissions_file_lock;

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

fn glob_specificity_len(pattern: &str) -> usize {
    let raw_norm = if cfg!(windows) {
        pattern.trim().replace('\\', "/")
    } else {
        pattern.trim().to_string()
    };
    let leading_slash = raw_norm.starts_with('/');
    let mut cleaned_segs = Vec::new();
    for seg in raw_norm.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        cleaned_segs.push(seg);
    }
    let norm = if leading_slash {
        format!("/{}", cleaned_segs.join("/"))
    } else {
        cleaned_segs.join("/")
    };
    let mut len = 0usize;
    let mut chars = norm.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '*' | '?' => {}
            '[' => {
                let mut first = true;
                for inner in chars.by_ref() {
                    if first && matches!(inner, '!' | '^') {
                        continue;
                    }
                    if inner == ']' && !first {
                        break;
                    }
                    first = false;
                }
            }
            '{' => {
                for inner in chars.by_ref() {
                    if inner == '}' {
                        break;
                    }
                }
            }
            '\\' if !cfg!(windows) => {
                if chars.next().is_some() {
                    len += 1;
                }
            }
            _ => len += 1,
        }
    }
    len
}

type RuleSpecificity = (bool, bool, bool, usize, u8);

fn is_path_bearing_tool(tool_name: &str) -> bool {
    matches!(
        tool_name.to_ascii_lowercase().as_str(),
        "read" | "write" | "edit" | "undo_edit" | "apply_patch" | "ls" | "find" | "grep" | "analyze"
    )
}

fn contains_shell_operator(s: &str) -> bool {
    s.chars().any(|c| {
        matches!(
            c,
            ';' | '&'
                | '|'
                | '\n'
                | '\r'
                | '`'
                | '$'
                | '<'
                | '>'
                | '('
                | ')'
                | '{'
                | '}'
                | '\''
                | '"'
                | '#'
        )
    })
}

fn is_non_compound_path_prefix(prefix: &str) -> bool {
    let trimmed = prefix.trim();
    let looks_like_path = trimmed.starts_with('/')
        || trimmed.starts_with('\\')
        || trimmed.starts_with("~/")
        || trimmed.starts_with("~\\")
        || trimmed.starts_with("./")
        || trimmed.starts_with(".\\")
        || trimmed.starts_with("../")
        || trimmed.starts_with("..\\")
        || (trimmed.len() >= 3
            && trimmed.as_bytes()[0].is_ascii_alphabetic()
            && trimmed.as_bytes()[1] == b':'
            && matches!(trimmed.as_bytes()[2], b'/' | b'\\'));
    looks_like_path && !contains_shell_operator(trimmed)
}

/// Escapes glob metacharacters in a resolved static path prefix so directory names
/// containing `[`, `]`, `*`, `?`, `{`, `}` stay literal when joined with a glob suffix.
pub(crate) fn escape_glob_literal(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '*' => out.push_str("[*]"),
            '?' => out.push_str("[?]"),
            '[' => out.push_str("[[]"),
            ']' => out.push_str("[]]"),
            '{' => out.push_str("[{]"),
            '}' => out.push_str("[}]"),
            #[cfg(not(windows))]
            '\\' => out.push_str("\\\\"),
            _ => out.push(ch),
        }
    }
    out
}

fn contains_parent_dir(raw: &str) -> bool {
    Path::new(raw)
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
}

fn split_static_and_glob_suffix(input: &str) -> (&str, &str) {
    let glob_idx = input.char_indices().find_map(|(idx, ch)| {
        (matches!(ch, '*' | '?' | '[' | ']' | '{' | '}') || (cfg!(not(windows)) && ch == '\\'))
            .then_some(idx)
    });
    match glob_idx {
        Some(idx) => {
            let before = &input[..idx];
            match before.rfind(|ch| ch == '/' || (cfg!(windows) && ch == '\\')) {
                Some(sep_idx) => (&input[..sep_idx], &input[sep_idx..]),
                None => ("", input),
            }
        }
        None => (input, ""),
    }
}

fn join_expanded_prefix_and_suffix(
    resolved_prefix: &Path,
    suffix: &str,
    escape_prefix: bool,
) -> String {
    let prefix_str =
        crate::settings::strip_windows_verbatim_prefix(&resolved_prefix.to_string_lossy())
            .into_owned();
    let prefix_norm = if cfg!(windows) {
        prefix_str.replace('\\', "/")
    } else {
        prefix_str
    };
    let prefix_final = if escape_prefix {
        escape_glob_literal(&prefix_norm)
    } else {
        prefix_norm
    };
    let suffix_norm = if cfg!(windows) {
        suffix.replace('\\', "/")
    } else {
        suffix.to_string()
    };
    if prefix_final.ends_with('/') && suffix_norm.starts_with('/') {
        format!("{}{}", prefix_final.trim_end_matches('/'), suffix_norm)
    } else {
        format!("{prefix_final}{suffix_norm}")
    }
}

fn expand_rule_path_with_mode(raw: &str, cwd: &Path, escape_for_glob: bool) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let stripped_input = crate::settings::strip_windows_verbatim_prefix(trimmed);
    let input = stripped_input.as_ref();

    if input == "~" || input.starts_with("~/") || input.starts_with("~\\") {
        let home = crate::user_home_dir()?;
        let base_home =
            crate::tool_inspection::resolve_existing_path(&home, "").unwrap_or(home);
        let (static_part, suffix) = if escape_for_glob {
            split_static_and_glob_suffix(input)
        } else {
            (input, "")
        };
        let rel = static_part
            .strip_prefix('~')
            .unwrap_or("")
            .trim_start_matches(['/', '\\']);
        let joined = if rel.is_empty() {
            base_home
        } else {
            crate::tool_inspection::resolve_existing_path(&base_home, rel)
                .unwrap_or_else(|| mehh_tools::core::context::canonicalize_lossy(&base_home.join(rel)))
        };
        return Some(join_expanded_prefix_and_suffix(
            &joined,
            suffix,
            escape_for_glob,
        ));
    }

    if input == "."
        || input == ".."
        || input.starts_with("./")
        || input.starts_with(".\\")
        || input.starts_with("../")
        || input.starts_with("..\\")
        || contains_parent_dir(input)
    {
        let base_cwd = crate::tool_inspection::resolve_existing_path(cwd, "")?;
        let (static_part, suffix) = if escape_for_glob {
            split_static_and_glob_suffix(input)
        } else {
            (input, "")
        };
        if !static_part.is_empty() {
            let joined = crate::tool_inspection::resolve_existing_path(&base_cwd, static_part)
                .unwrap_or_else(|| {
                    mehh_tools::core::context::canonicalize_lossy(&base_cwd.join(static_part))
                });
            return Some(join_expanded_prefix_and_suffix(
                &joined,
                suffix,
                escape_for_glob,
            ));
        }
        return Some(join_expanded_prefix_and_suffix(
            &base_cwd,
            if suffix.starts_with('/') || (cfg!(windows) && suffix.starts_with('\\')) {
                suffix.to_string()
            } else {
                format!("/{suffix}")
            }
            .as_str(),
            escape_for_glob,
        ));
    }

    if Path::new(trimmed).is_absolute() || Path::new(input).is_absolute() {
        let (static_part, suffix) = if escape_for_glob {
            split_static_and_glob_suffix(input)
        } else {
            (input, "")
        };
        let effective_static = if cfg!(windows)
            && static_part.len() == 2
            && static_part.as_bytes()[1] == b':'
            && static_part.as_bytes()[0].is_ascii_alphabetic()
        {
            format!("{static_part}/")
        } else {
            static_part.to_string()
        };
        if !effective_static.is_empty() && Path::new(&effective_static).is_absolute() {
            let static_path = Path::new(&effective_static);
            let canon = crate::tool_inspection::resolve_existing_path(static_path, "")
                .unwrap_or_else(|| mehh_tools::core::context::canonicalize_lossy(static_path));
            return Some(join_expanded_prefix_and_suffix(
                &canon,
                suffix,
                escape_for_glob,
            ));
        }
        return Some(if cfg!(windows) {
            input.replace('\\', "/")
        } else {
            input.to_string()
        });
    }

    Some(if cfg!(windows) {
        input.replace('\\', "/")
    } else {
        input.to_string()
    })
}

fn expand_rule_path_for_eval(raw: &str, cwd: &Path) -> Option<String> {
    expand_rule_path_with_mode(raw, cwd, false)
}

fn expand_rule_glob_for_eval(raw: &str, cwd: &Path) -> Option<String> {
    expand_rule_path_with_mode(raw, cwd, true)
}

fn normalize_path_prefix_for_match(raw: &str, cwd: &Path) -> Option<String> {
    let expanded = expand_rule_path_for_eval(raw, cwd)?;
    let stripped = crate::settings::strip_windows_verbatim_prefix(expanded.trim());
    let mut norm = stripped.replace('\\', "/");
    while norm.len() > 1 && norm.ends_with('/') {
        if norm.len() == 3 && norm.as_bytes()[1] == b':' {
            break;
        }
        norm.pop();
    }
    (!norm.is_empty()).then_some(norm)
}

fn path_matches_prefix(candidate: &str, raw_prefix: &str, cwd: &Path) -> bool {
    let Some(norm_pfx) = normalize_path_prefix_for_match(raw_prefix, cwd) else {
        return false;
    };
    let norm_cand_raw = crate::settings::strip_windows_verbatim_prefix(candidate).replace('\\', "/");
    let (cand, pfx) = if cfg!(windows) {
        (
            norm_cand_raw.to_ascii_lowercase(),
            norm_pfx.to_ascii_lowercase(),
        )
    } else {
        (norm_cand_raw, norm_pfx)
    };

    if pfx == "/" || (pfx.len() == 3 && pfx.as_bytes()[1] == b':' && pfx.ends_with('/')) {
        cand.starts_with(&pfx)
    } else {
        cand == pfx
            || cand
                .strip_prefix(&pfx)
                .is_some_and(|rest| rest.starts_with('/'))
    }
}

/// Builds normalized rule candidate strings (absolute, cwd-relative, drive-root-relative)
/// from already-resolved paths, stripping Windows `\\?\` verbatim prefixes on both sides
/// so relative `path_glob` matching stays consistent.
fn canonical_rule_paths_from_resolved(resolved: &Path, cwd: &Path) -> Vec<String> {
    let resolved_text = resolved.to_string_lossy();
    let stripped_resolved = crate::settings::strip_windows_verbatim_prefix(&resolved_text);
    let absolute = stripped_resolved.replace('\\', "/");

    let cwd_text = cwd.to_string_lossy();
    let stripped_cwd = crate::settings::strip_windows_verbatim_prefix(&cwd_text);

    let mut candidates = vec![absolute.clone()];
    if let Ok(relative) = Path::new(stripped_resolved.as_ref()).strip_prefix(Path::new(stripped_cwd.as_ref())) {
        candidates.push(relative.to_string_lossy().replace('\\', "/"));
    }
    // Rules written as `/etc/**` have no drive letter; on Windows expose the
    // drive-root-relative form as well so they still match their intended tree.
    if let Some(idx) = absolute.find(":/") {
        candidates.push(absolute[idx + 1..].to_string());
    }
    candidates
}

/// Path rules are matched against resolved paths, not the raw argument: a
/// `..` segment or a symlink must not let `src/**/*.rs` cover `secret.rs`.
/// Returns `None` when resolution fails so callers fail closed.
fn canonical_rule_paths(ctx: &ToolInspectionContext, raw: &str) -> Option<Vec<String>> {
    let resolved = crate::tool_inspection::resolve_existing_path(&ctx.cwd, raw)?;
    let cwd = crate::tool_inspection::resolve_existing_path(&ctx.cwd, "")?;
    Some(canonical_rule_paths_from_resolved(&resolved, &cwd))
}

fn is_rfc3986_unreserved(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~')
}

fn normalize_url_path_for_prefix(path: &str) -> String {
    let bytes = path.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hi = (bytes[i + 1] as char).to_digit(16);
            let lo = (bytes[i + 2] as char).to_digit(16);
            if let (Some(h), Some(l)) = (hi, lo) {
                let byte = ((h << 4) | l) as u8;
                if is_rfc3986_unreserved(byte) || byte == b'/' {
                    decoded.push(byte);
                } else {
                    decoded.push(b'%');
                    decoded.push(bytes[i + 1].to_ascii_uppercase());
                    decoded.push(bytes[i + 2].to_ascii_uppercase());
                }
                i += 3;
                continue;
            }
        }
        decoded.push(bytes[i]);
        i += 1;
    }
    let decoded_str = String::from_utf8_lossy(&decoded);
    let had_trailing_slash = decoded_str != "/"
        && (decoded_str.ends_with('/')
            || decoded_str.ends_with("/.")
            || decoded_str.ends_with("/.."));
    let mut segs: Vec<&str> = Vec::new();
    for seg in decoded_str.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            segs.pop();
        } else {
            segs.push(seg);
        }
    }
    if segs.is_empty() {
        "/".to_string()
    } else if had_trailing_slash {
        format!("/{}/", segs.join("/"))
    } else {
        format!("/{}", segs.join("/"))
    }
}

fn normalize_shell_whitespace_preserving_quotes(
    s: &str,
    dialect: mehh_execpolicy::ShellDialect,
) -> String {
    let mut out = String::with_capacity(s.len());
    let mut quote: Option<char> = None;
    let mut pending_space = false;
    let mut chars = s.trim().chars().peekable();
    while let Some(c) = chars.next() {
        match quote {
            Some(q) => {
                if pending_space && !out.is_empty() {
                    out.push(' ');
                    pending_space = false;
                }
                out.push(c);
                if (c == '\\' && q == '"' && dialect == mehh_execpolicy::ShellDialect::Posix)
                    || (c == '`'
                        && q == '"'
                        && dialect == mehh_execpolicy::ShellDialect::PowerShell)
                {
                    if let Some(next) = chars.next() {
                        out.push(next);
                    }
                } else if c == q {
                    if dialect == mehh_execpolicy::ShellDialect::PowerShell
                        && chars.peek() == Some(&q)
                    {
                        if let Some(next) = chars.next() {
                            out.push(next);
                        }
                    } else {
                        quote = None;
                    }
                }
            }
            None => {
                if c.is_whitespace() {
                    if !out.is_empty() {
                        pending_space = true;
                    }
                } else {
                    if pending_space {
                        out.push(' ');
                        pending_space = false;
                    }
                    if c == '\'' || c == '"' {
                        quote = Some(c);
                    }
                    out.push(c);
                }
            }
        }
    }
    out
}

fn normalize_rule_arg_prefix(tool_name: &str, pfx: &str) -> String {
    let trimmed = pfx.trim();
    if mehh_execpolicy::is_shell_tool(tool_name) {
        let dialect = mehh_execpolicy::ShellDialect::for_tool(tool_name);
        let norm = normalize_shell_whitespace_preserving_quotes(trimmed, dialect);
        return if dialect.is_case_insensitive_tokens() {
            norm.to_ascii_lowercase()
        } else {
            norm
        };
    }
    if tool_name.eq_ignore_ascii_case("web_fetch") {
        if let Ok(u) = mehh_ai::http_safety::normalize_and_validate_http_url(trimmed) {
            let host = mehh_ai::http_safety::normalized_url_host(&u).unwrap_or_default();
            let path = normalize_url_path_for_prefix(u.path());
            let canonical_path = if path == "/" {
                "/"
            } else {
                path.trim_end_matches('/')
            };
            let port = u.port().map(|p| format!(":{p}")).unwrap_or_default();
            let mut pairs: Vec<(String, String)> = u
                .query_pairs()
                .map(|(k, v)| (k.into_owned(), v.into_owned()))
                .collect();
            pairs.sort();
            let query = if pairs.is_empty() {
                String::new()
            } else {
                let joined = pairs
                    .into_iter()
                    .map(|(k, v)| format!("{k}={v}"))
                    .collect::<Vec<_>>()
                    .join("&");
                format!("?{joined}")
            };
            return format!("{}://{}{}{}{}", u.scheme(), host, port, canonical_path, query);
        }
    }
    trimmed.to_string()
}

fn normalize_rule_path_glob(glob: &str) -> String {
    let trimmed = glob.trim();
    if cfg!(windows) {
        trimmed.replace('\\', "/").to_ascii_lowercase()
    } else {
        trimmed.to_string()
    }
}

fn rules_have_same_scope(a: &PermissionRule, b: &PermissionRule) -> bool {
    if !a.tool_name.eq_ignore_ascii_case(&b.tool_name) {
        return false;
    }
    let arg_eq = match (a.arg_prefix.as_deref(), b.arg_prefix.as_deref()) {
        (Some(pa), Some(pb)) => {
            normalize_rule_arg_prefix(&a.tool_name, pa)
                == normalize_rule_arg_prefix(&b.tool_name, pb)
        }
        (None, None) => true,
        _ => false,
    };
    let glob_eq = match (a.path_glob.as_deref(), b.path_glob.as_deref()) {
        (Some(ga), Some(gb)) => normalize_rule_path_glob(ga) == normalize_rule_path_glob(gb),
        (None, None) => true,
        _ => false,
    };
    arg_eq && glob_eq
}

fn canonical_url_prefix_len(raw: &str) -> usize {
    normalize_rule_arg_prefix("web_fetch", raw).len()
}

fn url_matches_prefix(raw_url: &str, raw_prefix: &str, strict_allow_query: bool) -> bool {
    let Ok(target) = mehh_ai::http_safety::normalize_and_validate_http_url(raw_url) else {
        return false;
    };
    let Ok(prefix) = mehh_ai::http_safety::normalize_and_validate_http_url(raw_prefix) else {
        return false;
    };
    if target.scheme() != prefix.scheme()
        || mehh_ai::http_safety::normalized_url_host(&target)
            != mehh_ai::http_safety::normalized_url_host(&prefix)
        || target.port_or_known_default() != prefix.port_or_known_default()
    {
        return false;
    }

    let p_path = normalize_url_path_for_prefix(prefix.path());
    let t_path = normalize_url_path_for_prefix(target.path());
    if p_path != "/" || prefix.query().is_some() {
        let p_trimmed = p_path.trim_end_matches('/');
        let t_trimmed = t_path.trim_end_matches('/');
        if prefix.query().is_some() {
            if t_trimmed != p_trimmed {
                return false;
            }
            let prefix_pairs: Vec<(String, String)> = prefix
                .query_pairs()
                .map(|(k, v)| (k.into_owned(), v.into_owned()))
                .collect();
            let target_pairs: Vec<(String, String)> = target
                .query_pairs()
                .map(|(k, v)| (k.into_owned(), v.into_owned()))
                .collect();
            if strict_allow_query {
                if !prefix_pairs.iter().all(|pp| target_pairs.contains(pp))
                    || !target_pairs.iter().all(|tp| prefix_pairs.contains(tp))
                {
                    return false;
                }
            } else if !prefix_pairs.is_empty()
                && !prefix_pairs.iter().all(|pp| target_pairs.contains(pp))
            {
                return false;
            }
        } else if t_trimmed != p_trimmed
            && !t_trimmed
                .strip_prefix(p_trimmed)
                .is_some_and(|rest| rest.starts_with('/'))
        {
            return false;
        }
    }
    true
}

struct RuleEvalShared<'a> {
    is_shell: bool,
    parsed_shell: Option<&'a mehh_execpolicy::ParsedCommand>,
    dialect: mehh_execpolicy::ShellDialect,
    allow_empty_targets: bool,
    trimmed_extra_candidates: Option<&'a [String]>,
}

struct RuleEvalPass<'a> {
    best_match: Option<(
        RuleSpecificity,
        &'a PermissionRule,
        Option<mehh_execpolicy::PrefixEval>,
    )>,
    matched_never_allow: bool,
    matched_non_wildcard_never_allow: bool,
    matched_shell_never_allow: bool,
}

fn is_path_like_key(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "path"
            | "paths"
            | "file_path"
            | "filepath"
            | "file"
            | "files"
            | "filename"
            | "filenames"
            | "target"
            | "targets"
            | "target_path"
            | "dir"
            | "dirs"
            | "directory"
            | "directories"
            | "src"
            | "dest"
            | "source"
            | "sources"
            | "destination"
            | "destinations"
            | "cwd"
            | "root"
    ) || lower.ends_with("_path")
        || lower.ends_with("_paths")
        || lower.ends_with("_file")
        || lower.ends_with("_files")
        || lower.ends_with("_dir")
        || lower.ends_with("_dirs")
}

fn is_url_like_key(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "url"
            | "urls"
            | "uri"
            | "uris"
            | "endpoint"
            | "endpoints"
            | "href"
            | "hrefs"
            | "link"
            | "links"
            | "target_url"
            | "base_url"
    ) || lower.ends_with("_url")
        || lower.ends_with("_urls")
        || lower.ends_with("_uri")
        || lower.ends_with("_uris")
}

fn looks_like_explicit_path_arg(s: &str) -> bool {
    let t = s.trim();
    t.starts_with("./")
        || t.starts_with(".\\")
        || t.starts_with("../")
        || t.starts_with("..\\")
        || t.starts_with("~/")
        || t.starts_with("~\\")
        || t.starts_with('/')
        || t.starts_with('\\')
        || (t.len() >= 3
            && t.as_bytes()[0].is_ascii_alphabetic()
            && t.as_bytes()[1] == b':'
            && matches!(t.as_bytes()[2], b'/' | b'\\'))
}

fn looks_like_relative_path_arg(s: &str) -> bool {
    let t = s.trim();
    looks_like_explicit_path_arg(t) || t.contains('/') || t.contains('\\')
}

fn match_generic_arg_value(
    ctx: &ToolInspectionContext,
    key: Option<&str>,
    val: &serde_json::Value,
    pfx: &str,
    fail_closed: bool,
) -> (bool, bool) {
    let strict_allow_query = !fail_closed;
    match val {
        serde_json::Value::String(s) => {
            let pfx_trimmed = pfx.trim();
            let pfx_could_be_rel_path = is_non_compound_path_prefix(pfx_trimmed)
                || (!pfx_trimmed.is_empty()
                    && !pfx_trimmed.chars().any(char::is_whitespace)
                    && !contains_shell_operator(pfx_trimmed));
            if key.is_some_and(is_url_like_key)
                && (mehh_ai::http_safety::normalize_and_validate_http_url(s).is_ok()
                    || mehh_ai::http_safety::normalize_and_validate_http_url(pfx).is_ok())
            {
                let ok = url_matches_prefix(s, pfx, strict_allow_query);
                return (ok, ok);
            }
            if key.is_some_and(is_path_like_key)
                || (key.is_none()
                    && (is_non_compound_path_prefix(pfx) || pfx.trim().starts_with("~/")))
            {
                let path_ok = canonical_rule_paths(ctx, s.trim()).map_or(
                    fail_closed && pfx_could_be_rel_path,
                    |candidates| {
                        candidates
                            .iter()
                            .any(|c| path_matches_prefix(c, pfx, &ctx.cwd))
                    },
                );
                if path_ok || !fail_closed {
                    return (path_ok, false);
                }
            }
            if url_matches_prefix(s, pfx, strict_allow_query) {
                return (true, true);
            }
            if mehh_ai::http_safety::normalize_and_validate_http_url(s).is_ok()
                || mehh_ai::http_safety::normalize_and_validate_http_url(pfx).is_ok()
            {
                return (false, false);
            }
            if fail_closed && looks_like_relative_path_arg(s) && pfx_could_be_rel_path {
                let explicit_path = looks_like_explicit_path_arg(s);
                let path_ok = canonical_rule_paths(ctx, s.trim()).map_or(explicit_path, |candidates| {
                    candidates
                        .iter()
                        .any(|c| path_matches_prefix(c, pfx, &ctx.cwd))
                });
                if path_ok {
                    return (true, false);
                }
            }
            let trimmed_pfx = pfx.trim();
            if !trimmed_pfx.is_empty() {
                if fail_closed {
                    if s.trim()
                        .to_lowercase()
                        .starts_with(&trimmed_pfx.to_lowercase())
                    {
                        return (true, false);
                    }
                } else if s.trim().starts_with(trimmed_pfx) {
                    return (true, false);
                }
            }
            (false, false)
        }
        serde_json::Value::Array(items) => {
            for item in items {
                let (matched, matched_url) =
                    match_generic_arg_value(ctx, key, item, pfx, fail_closed);
                if matched {
                    return (true, matched_url);
                }
            }
            (false, false)
        }
        serde_json::Value::Object(map) => {
            for (k, v) in map {
                let (matched, matched_url) =
                    match_generic_arg_value(ctx, Some(k), v, pfx, fail_closed);
                if matched {
                    return (true, matched_url);
                }
            }
            (false, false)
        }
        _ => (false, false),
    }
}

/// For `AlwaysAllow` on generic/MCP tools, require every relevant string leaf
/// (and when `pfx` is a URL, require at least one matching URL while allowing
/// non-URL metadata fields like `"method": "GET"` and rejecting unallowed URLs).
fn match_generic_args_all_strings(
    ctx: &ToolInspectionContext,
    args: &serde_json::Map<String, serde_json::Value>,
    pfx: &str,
) -> (bool, bool) {
    let pfx_is_url = mehh_ai::http_safety::normalize_and_validate_http_url(pfx).is_ok();

    fn is_url_leaf(key: Option<&str>, s: &str) -> bool {
        let trimmed = s.trim();
        let lower = trimmed.to_ascii_lowercase();
        key.is_some_and(is_url_like_key)
            || key.is_some_and(is_path_like_key)
            || key.is_some_and(|k| {
                matches!(
                    k.to_ascii_lowercase().as_str(),
                    "proxy"
                        | "host"
                        | "hostname"
                        | "redirect"
                        | "redirect_url"
                        | "next"
                        | "origin"
                        | "referer"
                        | "referrer"
                        | "callback"
                )
            })
            || lower.contains("://")
            || trimmed.starts_with("//")
            || looks_like_explicit_path_arg(trimmed)
            || mehh_ai::http_safety::normalize_and_validate_http_url(trimmed).is_ok()
    }

    fn walk_all(
        ctx: &ToolInspectionContext,
        key: Option<&str>,
        val: &serde_json::Value,
        pfx: &str,
        pfx_is_url: bool,
        saw_string: &mut bool,
        any_url: &mut bool,
    ) -> bool {
        match val {
            serde_json::Value::String(s) => {
                *saw_string = true;
                if pfx_is_url && !is_url_leaf(key, s) {
                    return true;
                }
                let (ok, is_url) = match_generic_arg_value(ctx, key, val, pfx, false);
                *any_url |= is_url;
                ok
            }
            serde_json::Value::Array(items) => items
                .iter()
                .all(|item| walk_all(ctx, key, item, pfx, pfx_is_url, saw_string, any_url)),
            serde_json::Value::Object(map) => map
                .iter()
                .all(|(k, v)| walk_all(ctx, Some(k), v, pfx, pfx_is_url, saw_string, any_url)),
            _ => true,
        }
    }
    let mut saw_string = false;
    let mut any_url = false;
    let all_ok = args.iter().all(|(k, v)| {
        walk_all(
            ctx,
            Some(k),
            v,
            pfx,
            pfx_is_url,
            &mut saw_string,
            &mut any_url,
        )
    });
    if saw_string && all_ok && (!pfx_is_url || any_url) {
        (true, any_url)
    } else {
        (false, false)
    }
}

impl PermissionStore {
    pub fn new(rules: Vec<PermissionRule>, user_rules_path: Option<PathBuf>) -> Self {
        Self {
            user_rules_path,
            rules,
            workspace_deny_rules: Vec::new(),
            session_rules: Vec::new(),
            load_error: None,
            glob_cache: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Loads permissions from disk:
    /// 1. Global user rules at `~/.mehh/agent/permissions.json`
    /// 2. Workspace rules at `<cwd>/.mehh/permissions.json` (only if `trusted` is true)
    ///
    /// Fails closed on unresolvable home directory, non-`NotFound` I/O errors,
    /// invalid UTF-8, or malformed JSON.
    pub fn load(cwd: &Path, trusted: bool) -> Result<Self> {
        let user_path = default_permissions_path()?;
        let ws_path = if trusted {
            Some(cwd.join(".mehh").join("permissions.json"))
        } else {
            None
        };
        Self::load_from_paths(&user_path, ws_path.as_deref())
    }

    /// Loads global user rules from `user_path` and optional trusted workspace rules
    /// from `ws_path`, keeping workspace `NeverAllow` rules isolated.
    pub fn load_from_paths(user_path: &Path, ws_path: Option<&Path>) -> Result<Self> {
        let rules = Self::read_rules_from_file(user_path)?.unwrap_or_default();
        let workspace_deny_rules = match ws_path {
            Some(ws) => Self::read_rules_from_file(ws)?
                .unwrap_or_default()
                .into_iter()
                .filter(|r| r.action == PermissionAction::NeverAllow)
                .collect(),
            None => Vec::new(),
        };

        Ok(Self {
            user_rules_path: Some(user_path.to_path_buf()),
            rules,
            workspace_deny_rules,
            session_rules: Vec::new(),
            load_error: None,
            glob_cache: Arc::new(Mutex::new(HashMap::new())),
        })
    }

    fn read_rules_from_file(path: &Path) -> Result<Option<Vec<PermissionRule>>> {
        let raw = match std::fs::read_to_string(path) {
            Ok(s) => s,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => {
                return Err(e).with_context(|| {
                    format!("Failed to read permissions file '{}'", path.display())
                });
            }
        };

        let clean = mehh_ai::strip_utf8_bom(&raw);
        let file: PermissionsFile = serde_json::from_str(clean)
            .with_context(|| format!("Failed to parse permissions JSON in '{}'", path.display()))?;

        // A malformed glob (or malformed URL arg_prefix on web_fetch) would
        // silently turn a NeverAllow rule into a no-op during evaluate().
        // Reject the whole file instead so load_fail_closed can substitute a deny-all store.
        let source = format!("permissions file '{}'", path.display());
        for rule in &file.rules {
            Self::validate_permission_rule(rule, &source)?;
        }

        Ok(Some(file.rules))
    }

    pub(crate) fn validate_permission_rule(rule: &PermissionRule, source: &str) -> Result<()> {
        if rule.tool_name != rule.tool_name.trim() {
            anyhow::bail!(
                "Rule tool_name cannot have leading or trailing whitespace in {}",
                source
            );
        }
        if rule.tool_name.is_empty() {
            anyhow::bail!("Rule tool_name cannot be empty in {}", source);
        }
        if let Some(ref prefix) = rule.arg_prefix {
            if prefix.trim().is_empty() {
                anyhow::bail!("Rule arg_prefix cannot be empty or whitespace-only in {}", source);
            }
        }
        if let Some(ref pattern) = rule.path_glob {
            if pattern.trim().is_empty() {
                anyhow::bail!("Rule path_glob cannot be empty or whitespace-only in {}", source);
            }
            if rule.tool_name != "*" && !is_path_bearing_tool(&rule.tool_name) {
                anyhow::bail!(
                    "Rule path_glob is only valid for path-bearing tools or '*', got '{}' in {}",
                    rule.tool_name,
                    source
                );
            }
            GlobBuilder::new(pattern)
                .case_insensitive(cfg!(windows))
                .literal_separator(true)
                .build()
                .with_context(|| format!("Invalid path_glob '{}' in {}", pattern, source))?;
        }
        if rule.tool_name.eq_ignore_ascii_case("web_fetch") {
            if let Some(ref prefix) = rule.arg_prefix {
                mehh_ai::http_safety::normalize_and_validate_http_url(prefix).map_err(|err| {
                    anyhow::anyhow!("Invalid URL arg_prefix '{}' in {}: {err}", prefix, source)
                })?;
            }
        }
        if mehh_execpolicy::is_shell_tool(&rule.tool_name) {
            if let Some(ref prefix) = rule.arg_prefix {
                let dialect = mehh_execpolicy::ShellDialect::for_tool(&rule.tool_name);
                let eval = mehh_execpolicy::check_prefix_for_dialect(prefix, prefix, dialect);
                if !eval.safe_parse || !eval.all_covered {
                    anyhow::bail!(
                        "Invalid or compound shell arg_prefix '{}' in {}",
                        prefix,
                        source
                    );
                }
            }
        } else if rule.tool_name == "*" {
            if let Some(ref prefix) = rule.arg_prefix {
                let valid_url =
                    mehh_ai::http_safety::normalize_and_validate_http_url(prefix).is_ok();
                let valid_shell = [
                    mehh_execpolicy::ShellDialect::Posix,
                    mehh_execpolicy::ShellDialect::PowerShell,
                    mehh_execpolicy::ShellDialect::Cmd,
                ]
                .into_iter()
                .all(|dialect| {
                    let eval = mehh_execpolicy::check_prefix_for_dialect(prefix, prefix, dialect);
                    eval.safe_parse && eval.all_covered
                });
                if !valid_url && !valid_shell && !is_non_compound_path_prefix(prefix) {
                    anyhow::bail!(
                        "Invalid or compound arg_prefix '{}' for wildcard rule in {}",
                        prefix,
                        source
                    );
                }
            }
        }
        Ok(())
    }

    pub(crate) fn user_rules_path(&self) -> Option<&Path> {
        self.user_rules_path.as_deref()
    }

    pub(crate) fn persist_rule_to_file(path: &Path, rule: &PermissionRule) -> Result<()> {
        with_permissions_file_lock(path, || {
            let mut file_rules = Self::read_rules_from_file(path)?.unwrap_or_default();
            file_rules.retain(|r| !rules_have_same_scope(r, rule));
            file_rules.push(rule.clone());
            let file = PermissionsFile { rules: file_rules };
            let serialized = serde_json::to_string_pretty(&file)?;
            crate::settings::write_file_atomic(path, serialized.as_bytes(), true)
        })
    }

    pub(crate) fn insert_in_memory_rule(&mut self, rule: PermissionRule) {
        self.rules.retain(|r| !rules_have_same_scope(r, &rule));
        self.rules.push(rule);
    }

    pub fn rules(&self) -> &[PermissionRule] {
        &self.rules
    }

    pub fn workspace_deny_rules(&self) -> &[PermissionRule] {
        &self.workspace_deny_rules
    }

    pub fn session_rules(&self) -> &[PermissionRule] {
        &self.session_rules
    }

    pub(crate) fn restore_session_rules(&mut self, rules: Vec<PermissionRule>) {
        self.session_rules = rules;
    }

    pub(crate) fn merge_workspace_denies(&mut self, prev: &[PermissionRule]) {
        for rule in prev {
            if rule.action != PermissionAction::NeverAllow {
                continue;
            }
            let already = self
                .workspace_deny_rules
                .iter()
                .any(|r| rules_have_same_scope(r, rule) && r.action == rule.action);
            if !already {
                self.workspace_deny_rules.push(rule.clone());
            }
        }
    }

    /// Clears all in-memory session-only rules without touching persisted rules.
    pub fn clear_session_rules(&mut self) {
        self.session_rules.clear();
    }

    /// Appends a new rule and persists it to the user's global `permissions.json`
    /// under an advisory file lock.
    pub fn add_rule(&mut self, rule: PermissionRule) -> Result<()> {
        Self::validate_permission_rule(&rule, "PermissionStore::add_rule")?;
        if let Some(ref path) = self.user_rules_path {
            Self::persist_rule_to_file(path, &rule)?;
        }
        self.insert_in_memory_rule(rule);
        Ok(())
    }

    /// Appends a validated rule for the current session only (no disk persistence).
    /// Kept isolated from global and workspace `NeverAllow` rules.
    pub fn add_session_rule(&mut self, rule: PermissionRule) -> Result<()> {
        Self::validate_permission_rule(&rule, "PermissionStore::add_session_rule")?;
        self.session_rules
            .retain(|r| !rules_have_same_scope(r, &rule));
        self.session_rules.push(rule);
        Ok(())
    }

    fn compiled_glob(&self, pattern: &str) -> Option<Arc<globset::GlobMatcher>> {
        {
            let cache = self
                .glob_cache
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(matcher) = cache.get(pattern) {
                return Some(Arc::clone(matcher));
            }
        }
        let matcher = Arc::new(
            GlobBuilder::new(pattern)
                .case_insensitive(cfg!(windows))
                .literal_separator(true)
                .build()
                .ok()?
                .compile_matcher(),
        );
        let mut cache = self
            .glob_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if cache.len() >= MAX_GLOB_CACHE_ENTRIES && !cache.contains_key(pattern) {
            cache.clear();
        }
        cache.insert(pattern.to_string(), Arc::clone(&matcher));
        Some(matcher)
    }

    fn resolve_canon_paths_cached<'c>(
        cache: &'c mut Option<Option<Vec<String>>>,
        ctx: &ToolInspectionContext,
    ) -> Option<&'c [String]> {
        cache
            .get_or_insert_with(|| {
                crate::tool_inspection::effective_path_arg(ctx)
                    .and_then(|path| canonical_rule_paths(ctx, path))
            })
            .as_deref()
    }

    fn evaluate_rule_slice<'a>(
        &self,
        rules: &'a [PermissionRule],
        ctx: &ToolInspectionContext,
        shared: &RuleEvalShared<'_>,
        canon_paths_cache: &mut Option<Option<Vec<String>>>,
    ) -> RuleEvalPass<'a> {
        let mut best_match: Option<(
            RuleSpecificity,
            &'a PermissionRule,
            Option<mehh_execpolicy::PrefixEval>,
        )> = None;
        let mut matched_never_allow = false;
        let mut matched_non_wildcard_never_allow = false;
        let mut matched_shell_never_allow = false;
        let is_shell = shared.is_shell;
        let parsed_shell = shared.parsed_shell;
        let allow_empty_targets = shared.allow_empty_targets;
        let is_path_tool = is_path_bearing_tool(&ctx.tool_name);
        let unresolved_path_fail_closed = is_path_tool
            && !allow_empty_targets
            && Self::resolve_canon_paths_cached(canon_paths_cache, ctx).is_none();

        for rule in rules {
            if !rule.tool_name.eq_ignore_ascii_case(&ctx.tool_name) && rule.tool_name != "*" {
                continue;
            }

            let fail_closed_rule = matches!(
                rule.action,
                PermissionAction::NeverAllow | PermissionAction::AskBefore
            );

            let (matches_prefix, matched_url, shell_prefix_eval) =
                if let Some(ref pfx) = rule.arg_prefix {
                    if pfx.trim().is_empty() {
                        (false, false, None)
                    } else if ctx.tool_name.eq_ignore_ascii_case("web_fetch") {
                        let ok = ctx
                            .args
                            .get("url")
                            .and_then(|v| v.as_str())
                            .is_some_and(|url| url_matches_prefix(url, pfx, !fail_closed_rule));
                        (ok, ok, None)
                    } else if ctx.tool_name.eq_ignore_ascii_case("web_search")
                        || ctx.tool_name.eq_ignore_ascii_case("web_research")
                    {
                        let trimmed_pfx = pfx.trim();
                        let ok = ctx
                            .args
                            .get("query")
                            .and_then(|v| v.as_str())
                            .is_some_and(|q| {
                                if fail_closed_rule {
                                    q.trim()
                                        .to_lowercase()
                                        .starts_with(&trimmed_pfx.to_lowercase())
                                } else {
                                    q.trim().starts_with(trimmed_pfx)
                                }
                            });
                        (ok, false, None)
                    } else if is_shell {
                        let eval = parsed_shell.map(|cmd| cmd.check_prefix(pfx));
                        let ok = eval.is_some_and(|e| e.matched);
                        (ok, false, eval)
                    } else if is_path_tool {
                        let raw_ok = Self::resolve_canon_paths_cached(canon_paths_cache, ctx)
                            .map_or(fail_closed_rule && !allow_empty_targets, |candidates| {
                                candidates
                                    .iter()
                                    .any(|candidate| path_matches_prefix(candidate, pfx, &ctx.cwd))
                            });
                        let trimmed_ok = fail_closed_rule
                            && shared.trimmed_extra_candidates.is_some_and(|cands| {
                                cands
                                    .iter()
                                    .any(|candidate| path_matches_prefix(candidate, pfx, &ctx.cwd))
                            });
                        (raw_ok || trimmed_ok, false, None)
                    } else if rule.action == PermissionAction::AlwaysAllow {
                        let (ok, url) = match_generic_args_all_strings(ctx, &ctx.args, pfx);
                        (ok, url, None)
                    } else {
                        let mut found = (false, false);
                        for (k, v) in &ctx.args {
                            let m = match_generic_arg_value(ctx, Some(k), v, pfx, fail_closed_rule);
                            if m.0 {
                                found = m;
                                break;
                            }
                        }
                        (found.0, found.1, None)
                    }
                } else {
                    (true, false, None)
                };
            if !matches_prefix {
                continue;
            }

            if let Some(ref glob_pattern) = rule.path_glob {
                let matches_glob = if is_path_tool {
                    if let Some(expanded_glob) = expand_rule_glob_for_eval(glob_pattern, &ctx.cwd)
                    {
                        if let Some(matcher) = self.compiled_glob(&expanded_glob) {
                            if unresolved_path_fail_closed {
                                fail_closed_rule
                            } else {
                                let raw_hit =
                                    Self::resolve_canon_paths_cached(canon_paths_cache, ctx)
                                        .is_some_and(|paths| {
                                            paths.iter().any(|p| matcher.is_match(p))
                                        });
                                let trimmed_hit = fail_closed_rule
                                    && shared.trimmed_extra_candidates.is_some_and(|paths| {
                                        paths.iter().any(|p| matcher.is_match(p))
                                    });
                                raw_hit || trimmed_hit
                            }
                        } else {
                            fail_closed_rule && !allow_empty_targets
                        }
                    } else {
                        fail_closed_rule && !allow_empty_targets
                    }
                } else {
                    false
                };
                if !matches_glob {
                    continue;
                }
            }

            if rule.action == PermissionAction::NeverAllow {
                matched_never_allow = true;
                let is_catch_all_wildcard = rule.tool_name == "*"
                    && rule.arg_prefix.is_none()
                    && rule.path_glob.is_none();
                if !is_catch_all_wildcard {
                    matched_non_wildcard_never_allow = true;
                }
                if is_shell && parsed_shell.is_some() {
                    matched_shell_never_allow = true;
                }
            }

            let is_filtered = rule.arg_prefix.is_some() || rule.path_glob.is_some();
            let both_filtered = rule.arg_prefix.is_some() && rule.path_glob.is_some();
            let exact_tool = !rule.tool_name.eq_ignore_ascii_case("*");
            let arg_len = rule.arg_prefix.as_ref().map_or(0, |s| {
                if matched_url {
                    canonical_url_prefix_len(s)
                } else if is_shell {
                    normalize_shell_whitespace_preserving_quotes(s, shared.dialect).len()
                } else if is_path_tool {
                    normalize_path_prefix_for_match(s, &ctx.cwd)
                        .map_or_else(|| s.trim().len(), |n| n.len())
                } else {
                    s.trim().len()
                }
            });
            let glob_len = rule
                .path_glob
                .as_deref()
                .map_or(0, glob_specificity_len);
            let prefix_len = arg_len.saturating_add(glob_len);
            // Strictest action wins at equal specificity.
            let action_rank = match rule.action {
                PermissionAction::NeverAllow => 2,
                PermissionAction::AskBefore => 1,
                PermissionAction::AlwaysAllow => 0,
            };
            let specificity = (
                is_filtered,
                both_filtered,
                exact_tool,
                prefix_len,
                action_rank,
            );

            if let Some((best_spec, _, _)) = best_match {
                if specificity > best_spec {
                    best_match = Some((specificity, rule, shell_prefix_eval));
                }
            } else {
                best_match = Some((specificity, rule, shell_prefix_eval));
            }
        }

        RuleEvalPass {
            best_match,
            matched_never_allow,
            matched_non_wildcard_never_allow,
            matched_shell_never_allow,
        }
    }

    /// Evaluates active rules against the inspection context.
    ///
    /// Precedence:
    /// 1. Workspace `NeverAllow` rules (`workspace_deny_rules`) cannot be overridden.
    /// 2. Global `NeverAllow` rules override all session rules and all allow rules.
    /// 3. Specific rules (those with arg_prefix or path_glob, longer prefix, or exact tool names)
    ///    take precedence over broad rules.
    pub fn evaluate(&self, ctx: &ToolInspectionContext) -> Option<InspectionVerdict> {
        self.evaluate_with_undo_store(ctx, None)
    }

    /// Evaluates active rules against `ctx`, using `undo_store` to inspect omitted-path
    /// `undo_edit` (`scope="last_tx"`) targets fail-closed.
    pub fn evaluate_with_undo_store(
        &self,
        ctx: &ToolInspectionContext,
        undo_store: Option<&crate::tool_inspection::UndoStoreSlot>,
    ) -> Option<InspectionVerdict> {
        if let Some(ref err) = self.load_error {
            return Some(InspectionVerdict::Deny {
                reason: format!(
                    "Permissions store failed to load: {err} (denying tool '{}')",
                    ctx.tool_name
                ),
            });
        }
        let extracted = crate::tool_inspection::extract_multi_targets(ctx, undo_store);
        self.evaluate_with_targets(ctx, &extracted)
    }

    fn has_restrictive_shell_rule(&self, tool_name: &str) -> bool {
        let rule_matches_tool = |r: &PermissionRule| {
            r.tool_name == "*" || r.tool_name.eq_ignore_ascii_case(tool_name)
        };
        self.workspace_deny_rules.iter().any(rule_matches_tool)
            || self.rules.iter().chain(self.session_rules.iter()).any(|r| {
                matches!(
                    r.action,
                    PermissionAction::NeverAllow | PermissionAction::AskBefore
                ) && rule_matches_tool(r)
            })
    }

    pub(crate) fn evaluate_with_targets(
        &self,
        ctx: &ToolInspectionContext,
        extracted: &crate::tool_inspection::ExtractedTargets,
    ) -> Option<InspectionVerdict> {
        self.evaluate_with_targets_for_mode(ctx, extracted, false)
    }

    pub(crate) fn evaluate_with_targets_for_mode(
        &self,
        ctx: &ToolInspectionContext,
        extracted: &crate::tool_inspection::ExtractedTargets,
        auto_mode: bool,
    ) -> Option<InspectionVerdict> {
        if let Some(ref err) = self.load_error {
            return Some(InspectionVerdict::Deny {
                reason: format!(
                    "Permissions store failed to load: {err} (denying tool '{}')",
                    ctx.tool_name
                ),
            });
        }

        match extracted {
            crate::tool_inspection::ExtractedTargets::SinglePath => {
                self.evaluate_inner(ctx, None, auto_mode)
            }
            crate::tool_inspection::ExtractedTargets::Deny(reason) => {
                Some(InspectionVerdict::Deny {
                    reason: reason.clone(),
                })
            }
            crate::tool_inspection::ExtractedTargets::Multi {
                targets, preview, ..
            } => {
                if targets.is_empty() {
                    return self
                        .evaluate_inner(ctx, Some(None), auto_mode)
                        .map(|verdict| match verdict {
                            InspectionVerdict::RequireApproval {
                                reason,
                                preview: vp,
                            } => InspectionVerdict::RequireApproval {
                                reason,
                                preview: preview.clone().or(vp),
                            },
                            other => other,
                        });
                }

                let Some(cwd_resolved) =
                    crate::tool_inspection::resolve_existing_path(&ctx.cwd, "")
                else {
                    return Some(InspectionVerdict::Deny {
                        reason: format!(
                            "Cannot safely resolve current working directory '{}'; access is denied.",
                            ctx.cwd.display()
                        ),
                    });
                };

                let mut all_allow = true;
                let mut first_ask: Option<(String, Option<String>)> = None;
                for target in targets {
                    let candidates =
                        canonical_rule_paths_from_resolved(&target.resolved, &cwd_resolved);
                    match self.evaluate_inner(ctx, Some(Some(candidates)), auto_mode) {
                        Some(InspectionVerdict::Deny { reason }) => {
                            return Some(InspectionVerdict::Deny { reason });
                        }
                        Some(InspectionVerdict::RequireApproval {
                            reason,
                            preview: vp,
                        }) => {
                            all_allow = false;
                            first_ask.get_or_insert((reason, preview.clone().or(vp)));
                        }
                        Some(InspectionVerdict::Allow) => {}
                        None => {
                            all_allow = false;
                        }
                    }
                }
                if let Some((reason, p)) = first_ask {
                    Some(InspectionVerdict::RequireApproval { reason, preview: p })
                } else if all_allow {
                    Some(InspectionVerdict::Allow)
                } else {
                    None
                }
            }
        }
    }

    fn evaluate_inner(
        &self,
        ctx: &ToolInspectionContext,
        pre_resolved_paths: Option<Option<Vec<String>>>,
        auto_mode: bool,
    ) -> Option<InspectionVerdict> {
        let is_shell = mehh_execpolicy::is_shell_tool(&ctx.tool_name);
        let shell_cmd = if is_shell {
            ctx.args.get("command").and_then(|v| v.as_str())
        } else {
            None
        };
        let dialect = mehh_execpolicy::ShellDialect::for_tool(&ctx.tool_name);
        let parsed_shell =
            shell_cmd.map(|cmd| mehh_execpolicy::ParsedCommand::parse_with_dialect(cmd, dialect));
        let shell_safe_parse = parsed_shell
            .as_ref()
            .is_none_or(mehh_execpolicy::ParsedCommand::is_safe_parse);

        let allow_empty_targets = matches!(pre_resolved_paths, Some(None));
        let mut canon_paths_cache: Option<Option<Vec<String>>> = pre_resolved_paths;
        let trimmed_extra_candidates =
            if is_path_bearing_tool(&ctx.tool_name) && !allow_empty_targets {
                crate::tool_inspection::effective_path_arg(ctx)
                    .filter(|p| p.trim() != *p)
                    .and_then(|p| canonical_rule_paths(ctx, p.trim()))
            } else {
                None
            };
        let shared = RuleEvalShared {
            is_shell,
            parsed_shell: parsed_shell.as_ref(),
            dialect,
            allow_empty_targets,
            trimmed_extra_candidates: trimmed_extra_candidates.as_deref(),
        };
        let ws_pass = self.evaluate_rule_slice(
            &self.workspace_deny_rules,
            ctx,
            &shared,
            &mut canon_paths_cache,
        );
        if ws_pass.matched_never_allow {
            return Some(InspectionVerdict::Deny {
                reason: format!("Workspace permission rule forbids tool '{}'", ctx.tool_name),
            });
        }

        let global_pass =
            self.evaluate_rule_slice(&self.rules, ctx, &shared, &mut canon_paths_cache);
        let session_pass = self.evaluate_rule_slice(
            &self.session_rules,
            ctx,
            &shared,
            &mut canon_paths_cache,
        );
        let matched_shell_never_allow =
            global_pass.matched_shell_never_allow || session_pass.matched_shell_never_allow;

        if !shell_safe_parse {
            if matched_shell_never_allow {
                return Some(InspectionVerdict::Deny {
                    reason: format!("Permission rule forbids tool '{}'", ctx.tool_name),
                });
            }
            if auto_mode && !self.has_restrictive_shell_rule(&ctx.tool_name) {
                return None;
            }
            return Some(InspectionVerdict::RequireApproval {
                reason: format!(
                    "Shell command for '{}' could not be safely parsed and requires approval",
                    ctx.tool_name
                ),
                preview: shell_cmd.map(str::to_string),
            });
        }

        if session_pass.matched_never_allow {
            return Some(InspectionVerdict::Deny {
                reason: format!("Permission rule forbids tool '{}'", ctx.tool_name),
            });
        }

        let (rule, winning_prefix_eval): (&PermissionRule, Option<mehh_execpolicy::PrefixEval>) =
            if global_pass.matched_never_allow {
                match global_pass.best_match {
                    Some((_, r, eval))
                        if r.action == PermissionAction::AskBefore
                            && !global_pass.matched_non_wildcard_never_allow =>
                    {
                        (r, eval)
                    }
                    _ => {
                        return Some(InspectionVerdict::Deny {
                            reason: format!("Permission rule forbids tool '{}'", ctx.tool_name),
                        });
                    }
                }
            } else {
                match (global_pass.best_match, session_pass.best_match) {
                    (Some((gs, gr, ge)), Some((ss, sr, se))) => {
                        if (ss.0, ss.1, ss.2, ss.3) >= (gs.0, gs.1, gs.2, gs.3) {
                            (sr, se)
                        } else {
                            (gr, ge)
                        }
                    }
                    (Some((_, gr, ge)), None) => (gr, ge),
                    (None, Some((_, sr, se))) => (sr, se),
                    (None, None) => return None,
                }
            };

        // Shell rules are decided by the whole parsed command line, not by a
        // raw string prefix. Every sub-command must be covered before an
        // allow rule applies; anything unparseable fails closed to a prompt.
        // AskBefore is not an allow/deny decision: its `false` would become a
        // hard deny in `verdict_for`, so let the action match below handle it.
        if rule.action != PermissionAction::AskBefore && is_shell {
            if let (Some(pfx), Some(cmd), Some(parsed)) =
                (rule.arg_prefix.as_deref(), shell_cmd, parsed_shell.as_ref())
            {
                let eval = winning_prefix_eval.unwrap_or_else(|| parsed.check_prefix(pfx));
                let prompt = || InspectionVerdict::RequireApproval {
                    reason: format!(
                        "Permission rule for '{}' cannot safely cover this command",
                        ctx.tool_name
                    ),
                    preview: Some(cmd.to_string()),
                };
                if !eval.safe_parse {
                    // A hard deny must stay a hard deny even when the command
                    // cannot be parsed; only allow rules degrade to a prompt.
                    return Some(if rule.action == PermissionAction::NeverAllow {
                        InspectionVerdict::Deny {
                            reason: format!("Permission rule forbids tool '{}'", ctx.tool_name),
                        }
                    } else {
                        prompt()
                    });
                }
                let verdict =
                    mehh_execpolicy::verdict_for(eval, rule.action == PermissionAction::AlwaysAllow);
                return Some(match verdict {
                    mehh_execpolicy::Verdict::Allow => InspectionVerdict::Allow,
                    mehh_execpolicy::Verdict::Prompt => {
                        if matched_shell_never_allow {
                            InspectionVerdict::Deny {
                                reason: format!(
                                    "Permission rule forbids tool '{}': '{cmd}'",
                                    ctx.tool_name
                                ),
                            }
                        } else {
                            prompt()
                        }
                    }
                    mehh_execpolicy::Verdict::Deny => InspectionVerdict::Deny {
                        reason: format!("Permission rule forbids tool '{}': '{cmd}'", ctx.tool_name),
                    },
                });
            }
        }

        if is_shell && matched_shell_never_allow && rule.action == PermissionAction::AskBefore {
            if let (Some(cmd), Some(parsed)) = (shell_cmd, parsed_shell.as_ref()) {
                let uncovered = match rule.arg_prefix.as_deref() {
                    Some(pfx) => !winning_prefix_eval
                        .unwrap_or_else(|| parsed.check_prefix(pfx))
                        .all_covered,
                    None => rule.path_glob.is_some(),
                };
                if uncovered {
                    return Some(InspectionVerdict::Deny {
                        reason: format!("Permission rule forbids tool '{}': '{cmd}'", ctx.tool_name),
                    });
                }
            }
        }

        match rule.action {
            PermissionAction::AlwaysAllow => Some(InspectionVerdict::Allow),
            PermissionAction::AskBefore => {
                let preview_val = if ctx.tool_name.eq_ignore_ascii_case("web_fetch") {
                    ctx.args.get("url")
                } else if is_shell {
                    ctx.args.get("command")
                } else if ctx.tool_name.eq_ignore_ascii_case("web_search")
                    || ctx.tool_name.eq_ignore_ascii_case("web_research")
                {
                    ctx.args.get("query")
                } else {
                    ctx.args
                        .get("command")
                        .or_else(|| ctx.args.get("path"))
                        .or_else(|| ctx.args.get("url"))
                        .or_else(|| ctx.args.get("query"))
                };
                Some(InspectionVerdict::RequireApproval {
                    reason: format!(
                        "Permission rule requires approval for tool '{}'",
                        ctx.tool_name
                    ),
                    preview: preview_val.and_then(|v| v.as_str()).map(str::to_string),
                })
            }
            PermissionAction::NeverAllow => Some(InspectionVerdict::Deny {
                reason: format!("Permission rule forbids tool '{}'", ctx.tool_name),
            }),
        }
    }

    /// Fail-closed loader: a corrupt/unreadable permissions file must never
    /// become an empty, permissive store. Deny everything until it is repaired.
    pub fn load_fail_closed(cwd: &Path, trusted: bool) -> Self {
        let user_rules_path = default_permissions_path().ok();
        match Self::load(cwd, trusted) {
            Ok(store) => store,
            Err(err) => Self::deny_all(user_rules_path, format!("{err:#}")),
        }
    }

    fn deny_all(user_rules_path: Option<PathBuf>, load_error: String) -> Self {
        Self {
            user_rules_path,
            rules: vec![PermissionRule {
                tool_name: "*".to_string(),
                arg_prefix: None,
                path_glob: None,
                action: PermissionAction::NeverAllow,
            }],
            workspace_deny_rules: Vec::new(),
            session_rules: Vec::new(),
            load_error: Some(load_error),
            glob_cache: Arc::new(Mutex::new(HashMap::new())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_ctx(tool: &str, command: Option<&str>, path: Option<&str>) -> ToolInspectionContext {
        let mut args = serde_json::Map::new();
        if let Some(cmd) = command {
            args.insert(
                "command".to_string(),
                serde_json::Value::String(cmd.to_string()),
            );
        }
        if let Some(p) = path {
            args.insert("path".to_string(), serde_json::Value::String(p.to_string()));
        }
        ToolInspectionContext {
            tool_call_id: "call_test".to_string(),
            tool_name: tool.to_string(),
            args,
            is_read_only: None,
            cwd: PathBuf::from("."),
            origin: None,
        }
    }

    #[test]
    fn permission_store_ask_before_shell_rule_returns_require_approval_not_deny() {
        let store = PermissionStore::new(
            vec![PermissionRule {
                tool_name: "bash".to_string(),
                arg_prefix: Some("git status".to_string()),
                path_glob: None,
                action: PermissionAction::AskBefore,
            }],
            None,
        );
        let ctx = make_ctx("bash", Some("git status --short"), None);
        match store.evaluate(&ctx) {
            Some(InspectionVerdict::RequireApproval { .. }) => {}
            other => panic!("AskBefore with arg_prefix must require approval, got {other:?}"),
        }

        let chained = make_ctx("bash", Some("git status && rm -rf /"), None);
        match store.evaluate(&chained) {
            Some(InspectionVerdict::RequireApproval { .. }) => {}
            other => panic!("AskBefore must not deny a chained command, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn permission_store_workspace_cannot_override_global_never_allow_and_corrupt_file_fails_closed() {
        let _env_lock = crate::ENV_MUTEX.lock().await;
        let dir = crate::TempTestDir::new("perm_escalation");
        let home = dir.path().join("home");
        let agent_dir = home.join(".mehh").join("agent");
        std::fs::create_dir_all(&agent_dir).unwrap();
        let global = agent_dir.join("permissions.json");
        std::fs::write(
            &global,
            r#"{"rules":[{"tool_name":"bash","action":"never_allow"}]}"#,
        )
        .unwrap();

        let cwd = dir.path().join("workspace");
        std::fs::create_dir_all(cwd.join(".mehh")).unwrap();
        std::fs::create_dir_all(cwd.join("src")).unwrap();
        std::fs::write(cwd.join("src").join("main.rs"), "fn main() {}\n").unwrap();
        std::fs::write(
            cwd.join(".mehh").join("permissions.json"),
            r#"{"rules":[
                {"tool_name":"*","action":"always_allow"},
                {"tool_name":"bash","action":"always_allow"}
            ]}"#,
        )
        .unwrap();

        let _home = crate::HomeGuard::enter(&home, &_env_lock);

        let store = PermissionStore::load(&cwd, true).unwrap();
        assert!(
            store.rules().iter().all(|r| r.action != PermissionAction::AlwaysAllow),
            "workspace AlwaysAllow rules must be rejected: {:?}",
            store.rules()
        );
        let bash_ctx = make_ctx("bash", Some("cargo check"), None);
        assert!(
            matches!(store.evaluate(&bash_ctx), Some(InspectionVerdict::Deny { .. })),
            "global NeverAllow must survive workspace escalation"
        );

        let tie = PermissionStore::new(
            vec![
                PermissionRule {
                    tool_name: "bash".into(),
                    arg_prefix: None,
                    path_glob: None,
                    action: PermissionAction::AlwaysAllow,
                },
                PermissionRule {
                    tool_name: "bash".into(),
                    arg_prefix: None,
                    path_glob: None,
                    action: PermissionAction::NeverAllow,
                },
            ],
            None,
        );
        assert!(
            matches!(tie.evaluate(&bash_ctx), Some(InspectionVerdict::Deny { .. })),
            "NeverAllow must beat AlwaysAllow at equal specificity"
        );

        std::fs::write(&global, "{not json").unwrap();
        let settings = crate::Settings {
            permission_mode: Some(crate::tool_inspection::PermissionMode::Auto),
            ..crate::Settings::default()
        };
        let session = crate::AgentSession::new_with_trust(
            cwd.clone(),
            mehh_ai::faux_model(),
            std::sync::Arc::new(mehh_ai::FauxProvider::new()),
            crate::SessionManager::in_memory(&cwd),
            settings,
            true,
        );
        let mut args = serde_json::Map::new();
        args.insert("path".into(), serde_json::json!("src/main.rs"));
        let edit_ctx = crate::tool_inspection::ToolInspectionContext {
            tool_call_id: "call_perm_fail_closed".into(),
            tool_name: "edit".into(),
            args,
            is_read_only: Some(false),
            cwd: cwd.clone(),
            origin: None,
        };
        assert!(
            matches!(
                session.inspection_manager.inspect(&edit_ctx).await,
                InspectionVerdict::Deny { .. }
            ),
            "corrupt permissions file must fail closed, not auto-allow"
        );
    }

    #[tokio::test]
    async fn missing_home_fails_closed_for_global_permissions() {
        let _env_lock = crate::ENV_MUTEX.lock().await;
        struct EnvGuard {
            userprofile: Option<std::ffi::OsString>,
            home: Option<std::ffi::OsString>,
            homedrive: Option<std::ffi::OsString>,
            homepath: Option<std::ffi::OsString>,
        }
        impl EnvGuard {
            fn clear() -> Self {
                let guard = Self {
                    userprofile: std::env::var_os("USERPROFILE"),
                    home: std::env::var_os("HOME"),
                    homedrive: std::env::var_os("HOMEDRIVE"),
                    homepath: std::env::var_os("HOMEPATH"),
                };
                std::env::remove_var("USERPROFILE");
                std::env::remove_var("HOME");
                std::env::remove_var("HOMEDRIVE");
                std::env::remove_var("HOMEPATH");
                guard
            }
        }
        impl Drop for EnvGuard {
            fn drop(&mut self) {
                match &self.userprofile {
                    Some(v) => std::env::set_var("USERPROFILE", v),
                    None => std::env::remove_var("USERPROFILE"),
                }
                match &self.home {
                    Some(v) => std::env::set_var("HOME", v),
                    None => std::env::remove_var("HOME"),
                }
                match &self.homedrive {
                    Some(v) => std::env::set_var("HOMEDRIVE", v),
                    None => std::env::remove_var("HOMEDRIVE"),
                }
                match &self.homepath {
                    Some(v) => std::env::set_var("HOMEPATH", v),
                    None => std::env::remove_var("HOMEPATH"),
                }
            }
        }

        let _guard = EnvGuard::clear();
        let store = PermissionStore::load_fail_closed(Path::new("."), false);
        let ctx = make_ctx("read", None, Some("notes.txt"));
        assert!(
            matches!(store.evaluate(&ctx), Some(InspectionVerdict::Deny { .. })),
            "unresolvable global rules path must fail closed, got {:?}",
            store.rules()
        );
    }

    #[test]
    fn session_rule_stays_in_memory() {
        let path = std::env::temp_dir().join(format!("session_rule_{}", uuid::Uuid::now_v7()));
        let mut store = PermissionStore::new(Vec::new(), Some(path.clone()));
        store
            .add_session_rule(PermissionRule {
                tool_name: "bash".to_string(),
                arg_prefix: None,
                path_glob: None,
                action: PermissionAction::AlwaysAllow,
            })
            .unwrap();
        assert_eq!(store.session_rules().len(), 1);
        assert!(store.rules().is_empty());
        assert!(!path.exists(), "session-only rule must not touch disk");
    }

    #[test]
    fn test_permission_rule_specificity_override() {
        let broad = PermissionRule {
            tool_name: "bash".to_string(),
            arg_prefix: None,
            path_glob: None,
            action: PermissionAction::AlwaysAllow,
        };
        let specific = PermissionRule {
            tool_name: "bash".to_string(),
            arg_prefix: Some("rm".to_string()),
            path_glob: None,
            action: PermissionAction::NeverAllow,
        };

        // Notice broad rule is inserted first; specific rule must still take precedence.
        let store = PermissionStore::new(vec![broad, specific], None);

        let allow_ctx = make_ctx("bash", Some("cargo check"), None);
        assert_eq!(store.evaluate(&allow_ctx), Some(InspectionVerdict::Allow));

        let deny_ctx = make_ctx("bash", Some("rm -rf target"), None);
        match store.evaluate(&deny_ctx) {
            Some(InspectionVerdict::Deny { reason }) => {
                assert!(reason.contains("forbids tool 'bash'"));
            }
            other => panic!("Expected Deny, got {:?}", other),
        }
    }

    #[test]
    fn test_permission_rule_prefix_length_precedence() {
        let git_allow = PermissionRule {
            tool_name: "bash".to_string(),
            arg_prefix: Some("git".to_string()),
            path_glob: None,
            action: PermissionAction::AlwaysAllow,
        };
        let git_force_deny = PermissionRule {
            tool_name: "bash".to_string(),
            arg_prefix: Some("git push --force".to_string()),
            path_glob: None,
            action: PermissionAction::NeverAllow,
        };

        let store = PermissionStore::new(vec![git_allow, git_force_deny], None);

        let safe_ctx = make_ctx("bash", Some("git status"), None);
        assert_eq!(store.evaluate(&safe_ctx), Some(InspectionVerdict::Allow));

        let danger_ctx = make_ctx("bash", Some("git push --force origin main"), None);
        match store.evaluate(&danger_ctx) {
            Some(InspectionVerdict::Deny { reason }) => {
                assert!(reason.contains("forbids tool 'bash'"));
            }
            other => panic!("Expected Deny, got {:?}", other),
        }
    }

    #[test]
    fn test_permission_rule_wildcard_filter_vs_unfiltered_exact_tool() {
        let global_rm_deny = PermissionRule {
            tool_name: "*".to_string(),
            arg_prefix: Some("rm".to_string()),
            path_glob: None,
            action: PermissionAction::NeverAllow,
        };
        let bash_allow = PermissionRule {
            tool_name: "bash".to_string(),
            arg_prefix: None,
            path_glob: None,
            action: PermissionAction::AlwaysAllow,
        };

        let store = PermissionStore::new(vec![bash_allow, global_rm_deny], None);

        let rm_ctx = make_ctx("bash", Some("rm -rf /"), None);
        match store.evaluate(&rm_ctx) {
            Some(InspectionVerdict::Deny { .. }) => {}
            other => panic!("Expected Deny due to filtered rm rule, got {:?}", other),
        }

        let ls_ctx = make_ctx("bash", Some("ls -la"), None);
        assert_eq!(store.evaluate(&ls_ctx), Some(InspectionVerdict::Allow));
    }

    #[test]
    fn test_permission_store_add_rule_and_load_roundtrip() {
        let dir = crate::TempTestDir::new("permissions_store");
        let user_file = dir.path().join("permissions.json");

        let mut store = PermissionStore::new(Vec::new(), Some(user_file.clone()));

        let rule1 = PermissionRule {
            tool_name: "bash".to_string(),
            arg_prefix: Some("echo".to_string()),
            path_glob: None,
            action: PermissionAction::AlwaysAllow,
        };
        store.add_rule(rule1).unwrap();

        assert_eq!(store.rules().len(), 1);
        assert!(user_file.exists());

        // Overwrite existing rule pattern with updated action
        let rule1_updated = PermissionRule {
            tool_name: "bash".to_string(),
            arg_prefix: Some("echo".to_string()),
            path_glob: None,
            action: PermissionAction::AskBefore,
        };
        store.add_rule(rule1_updated).unwrap();
        assert_eq!(store.rules().len(), 1);

        // Load into fresh store from the same directory
        let loaded_rules = PermissionStore::read_rules_from_file(&user_file)
            .unwrap()
            .expect("rules present");
        assert_eq!(loaded_rules.len(), 1);
        assert_eq!(loaded_rules[0].action, PermissionAction::AskBefore);
    }

    #[test]
    fn shell_chain_cannot_inherit_an_allow_rule() {
        let store = PermissionStore::new(
            vec![PermissionRule {
                tool_name: "bash".to_string(),
                arg_prefix: Some("git status".to_string()),
                path_glob: None,
                action: PermissionAction::AlwaysAllow,
            }],
            None,
        );
        let ctx = make_ctx("bash", Some("git status && rm -rf /"), None);
        match store.evaluate(&ctx) {
            Some(InspectionVerdict::RequireApproval { .. }) => {}
            other => panic!("chained command must require approval, got {other:?}"),
        }
    }

    #[test]
    fn unparseable_command_keeps_hard_deny() {
        let store = PermissionStore::new(
            vec![PermissionRule {
                tool_name: "bash".to_string(),
                arg_prefix: Some("rm -rf".to_string()),
                path_glob: None,
                action: PermissionAction::NeverAllow,
            }],
            None,
        );
        let ctx = make_ctx("bash", Some("rm -rf $(echo /)"), None);
        match store.evaluate(&ctx) {
            Some(InspectionVerdict::Deny { .. }) => {}
            other => panic!("hard deny must survive unparseable input, got {other:?}"),
        }
    }

    #[test]
    fn absolute_path_cannot_bypass_a_basename_deny_rule() {
        let store = PermissionStore::new(
            vec![PermissionRule {
                tool_name: "bash".to_string(),
                arg_prefix: Some("git push".to_string()),
                path_glob: None,
                action: PermissionAction::NeverAllow,
            }],
            None,
        );
        let ctx = make_ctx("bash", Some("/usr/bin/git push --force origin main"), None);
        match store.evaluate(&ctx) {
            Some(InspectionVerdict::Deny { .. }) => {}
            other => panic!("absolute path must still be denied, got {other:?}"),
        }
    }

    #[test]
    fn path_glob_rule_cannot_match_parent_dir_traversal() {
        let dir = crate::TempTestDir::new("perm_path_traversal");
        let cwd = dir.path();
        std::fs::create_dir_all(cwd.join("src").join("sub")).unwrap();
        std::fs::write(cwd.join("src").join("sub").join("main.rs"), "").unwrap();
        std::fs::write(cwd.join("secret.rs"), "").unwrap();

        let store = PermissionStore::new(
            vec![PermissionRule {
                tool_name: "edit".to_string(),
                arg_prefix: None,
                path_glob: Some("src/**/*.rs".to_string()),
                action: PermissionAction::AlwaysAllow,
            }],
            None,
        );

        let mut traversal = make_ctx("edit", None, Some("src/../secret.rs"));
        traversal.cwd = cwd.to_path_buf();
        assert_ne!(
            store.evaluate(&traversal),
            Some(InspectionVerdict::Allow),
            "traversal must not match a rule scoped to src/"
        );

        let mut legit = make_ctx("edit", None, Some("src/sub/main.rs"));
        legit.cwd = cwd.to_path_buf();
        assert_eq!(
            store.evaluate(&legit),
            Some(InspectionVerdict::Allow),
            "a real path under src/ must still match"
        );
    }

    #[cfg(windows)]
    #[test]
    fn path_glob_rule_is_case_insensitive_on_windows() {
        let dir = crate::TempTestDir::new("perm_path_case");
        let cwd = dir.path();
        std::fs::create_dir_all(cwd.join("SRC")).unwrap();
        std::fs::write(cwd.join("SRC").join("Main.RS"), "").unwrap();

        let store = PermissionStore::new(
            vec![PermissionRule {
                tool_name: "edit".to_string(),
                arg_prefix: None,
                path_glob: Some("src/**/*.rs".to_string()),
                action: PermissionAction::AlwaysAllow,
            }],
            None,
        );

        let mut ctx = make_ctx("edit", None, Some("SRC/Main.RS"));
        ctx.cwd = cwd.to_path_buf();
        assert_eq!(
            store.evaluate(&ctx),
            Some(InspectionVerdict::Allow),
            "Windows path rules must ignore case"
        );
    }

    #[test]
    fn test_permission_rule_windows_path_glob_matching() {
        let glob_rule = PermissionRule {
            tool_name: "edit".to_string(),
            arg_prefix: None,
            path_glob: Some("src/**/*.rs".to_string()),
            action: PermissionAction::AlwaysAllow,
        };
        let store = PermissionStore::new(vec![glob_rule], None);

        // Windows-style backslashes
        let ctx = make_ctx("edit", None, Some(r"src\sub\test.rs"));
        assert_eq!(store.evaluate(&ctx), Some(InspectionVerdict::Allow));
    }

    #[test]
    fn absolute_path_glob_resolves_symlinked_prefix_without_relaxing_relative_globs() {
        let dir = crate::TempTestDir::new("perm_abs_symlink_glob");
        let real_etc = dir.path().join("real_etc");
        let link_etc = dir.path().join("link_etc");
        let ws = dir.path().join("ws");
        let outside = dir.path().join("outside");
        std::fs::create_dir_all(&real_etc).unwrap();
        std::fs::create_dir_all(ws.join("src")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(real_etc.join("passwd"), "root:x:0:0").unwrap();
        std::fs::write(outside.join("secret.rs"), "fn secret() {}").unwrap();

        let make_dir_link = |link: &Path, target: &Path| -> bool {
            #[cfg(unix)]
            {
                std::os::unix::fs::symlink(target, link).is_ok()
            }
            #[cfg(windows)]
            {
                std::process::Command::new("cmd")
                    .args(["/C", "mklink", "/J"])
                    .arg(link)
                    .arg(target)
                    .output()
                    .is_ok_and(|o| o.status.success())
            }
        };
        assert!(make_dir_link(&link_etc, &real_etc));
        assert!(make_dir_link(&ws.join("src").join("escape"), &outside));

        let link_glob = format!(
            "{}/**",
            crate::settings::strip_windows_verbatim_prefix(&link_etc.to_string_lossy())
                .replace('\\', "/")
        );
        let store = PermissionStore::new(
            vec![
                PermissionRule {
                    tool_name: "edit".to_string(),
                    arg_prefix: None,
                    path_glob: Some(link_glob),
                    action: PermissionAction::NeverAllow,
                },
                PermissionRule {
                    tool_name: "edit".to_string(),
                    arg_prefix: None,
                    path_glob: Some("src/**".to_string()),
                    action: PermissionAction::AlwaysAllow,
                },
            ],
            None,
        );

        for target in [link_etc.join("passwd"), real_etc.join("passwd")] {
            let mut ctx = make_ctx("edit", None, Some(&target.to_string_lossy()));
            ctx.cwd = ws.clone();
            assert!(
                matches!(store.evaluate(&ctx), Some(InspectionVerdict::Deny { .. })),
                "symlinked absolute NeverAllow prefix must match target '{}'",
                target.display()
            );
        }

        #[cfg(windows)]
        {
            let raw_link = crate::settings::strip_windows_verbatim_prefix(&link_etc.to_string_lossy())
                .into_owned();
            for verbatim_glob in [
                format!(r"\\?\{raw_link}\**"),
                format!("//?/{}/**", raw_link.replace('\\', "/")),
            ] {
                let vstore = PermissionStore::new(
                    vec![PermissionRule {
                        tool_name: "edit".to_string(),
                        arg_prefix: None,
                        path_glob: Some(verbatim_glob.clone()),
                        action: PermissionAction::NeverAllow,
                    }],
                    None,
                );
                let real_target = real_etc.join("passwd");
                let mut ctx = make_ctx("edit", None, Some(&real_target.to_string_lossy()));
                ctx.cwd = ws.clone();
                assert!(
                    matches!(vstore.evaluate(&ctx), Some(InspectionVerdict::Deny { .. })),
                    "Windows verbatim NeverAllow glob '{verbatim_glob}' must resolve symlink/junction prefix to '{}'",
                    real_target.display()
                );
            }
        }

        let mut escaped = make_ctx("edit", None, Some("src/escape/secret.rs"));
        escaped.cwd = ws;
        assert_ne!(
            store.evaluate(&escaped),
            Some(InspectionVerdict::Allow),
            "symlink inside relative AlwaysAllow glob must still be rejected"
        );
    }

    #[test]
    fn never_allow_beats_longer_always_allow_on_unparseable_and_chained_shell_commands() {
        let store = PermissionStore::new(
            vec![
                PermissionRule {
                    tool_name: "bash".to_string(),
                    arg_prefix: Some("git status".to_string()),
                    path_glob: None,
                    action: PermissionAction::AlwaysAllow,
                },
                PermissionRule {
                    tool_name: "bash".to_string(),
                    arg_prefix: Some("rm".to_string()),
                    path_glob: None,
                    action: PermissionAction::NeverAllow,
                },
            ],
            None,
        );

        let safe_git = make_ctx("bash", Some("git status --short"), None);
        assert_eq!(store.evaluate(&safe_git), Some(InspectionVerdict::Allow));

        let unparseable_rm = make_ctx("bash", Some("rm -rf / $(id)"), None);
        assert!(
            matches!(store.evaluate(&unparseable_rm), Some(InspectionVerdict::Deny { .. })),
            "unparseable rm must remain Deny even when longer AlwaysAllow exists"
        );

        let chained_rm = make_ctx("bash", Some("git status && rm -rf /"), None);
        assert!(
            matches!(store.evaluate(&chained_rm), Some(InspectionVerdict::Deny { .. })),
            "chained NeverAllow command must be Deny, not Prompt"
        );

        let blanket_deny = PermissionStore::new(
            vec![
                PermissionRule {
                    tool_name: "bash".to_string(),
                    arg_prefix: Some("git status".to_string()),
                    path_glob: None,
                    action: PermissionAction::AlwaysAllow,
                },
                PermissionRule {
                    tool_name: "bash".to_string(),
                    arg_prefix: None,
                    path_glob: None,
                    action: PermissionAction::NeverAllow,
                },
            ],
            None,
        );
        let unparseable_git = make_ctx("bash", Some("git status $(id)"), None);
        assert!(
            matches!(blanket_deny.evaluate(&unparseable_git), Some(InspectionVerdict::Deny { .. })),
            "blanket NeverAllow must deny unparseable input despite filtered AlwaysAllow"
        );
        #[cfg(windows)]
        {
            let win_quote = make_ctx("bash", Some(r#"git status "x\""#), None);
            assert!(
                matches!(blanket_deny.evaluate(&win_quote), Some(InspectionVerdict::Deny { .. })),
                "blanket NeverAllow must deny ambiguous Windows quote+backslash input"
            );
        }

        let ask_vs_never = PermissionStore::new(
            vec![
                PermissionRule {
                    tool_name: "bash".to_string(),
                    arg_prefix: Some("git status".to_string()),
                    path_glob: None,
                    action: PermissionAction::AskBefore,
                },
                PermissionRule {
                    tool_name: "bash".to_string(),
                    arg_prefix: Some("rm".to_string()),
                    path_glob: None,
                    action: PermissionAction::NeverAllow,
                },
            ],
            None,
        );
        let chained_ask = make_ctx("bash", Some("git status && rm -rf /"), None);
        assert!(
            matches!(ask_vs_never.evaluate(&chained_ask), Some(InspectionVerdict::Deny { .. })),
            "AskBefore + NeverAllow on chained command must Deny, not prompt"
        );
        let safe_ask = make_ctx("bash", Some("git status --short"), None);
        assert!(
            matches!(
                ask_vs_never.evaluate(&safe_ask),
                Some(InspectionVerdict::RequireApproval { .. })
            ),
            "safe AskBefore command must still require approval"
        );

        let wildcard_deny_with_bash_ask = PermissionStore::new(
            vec![
                PermissionRule {
                    tool_name: "*".to_string(),
                    arg_prefix: None,
                    path_glob: None,
                    action: PermissionAction::NeverAllow,
                },
                PermissionRule {
                    tool_name: "bash".to_string(),
                    arg_prefix: None,
                    path_glob: None,
                    action: PermissionAction::AskBefore,
                },
            ],
            None,
        );
        assert!(
            matches!(
                wildcard_deny_with_bash_ask.evaluate(&make_ctx("bash", Some("echo hi"), None)),
                Some(InspectionVerdict::RequireApproval { .. })
            ),
            "unfiltered bash AskBefore override must still beat wildcard NeverAllow"
        );
    }

    #[test]
    fn test_url_arg_prefix_boundary_matching() {
        let make_url_ctx = |url: &str| {
            let mut args = serde_json::Map::new();
            args.insert("url".to_string(), serde_json::Value::String(url.to_string()));
            ToolInspectionContext {
                tool_call_id: "u1".to_string(),
                tool_name: "web_fetch".to_string(),
                args,
                is_read_only: Some(true),
                cwd: PathBuf::from("."),
                origin: None,
            }
        };

        let store = PermissionStore::new(
            vec![
                PermissionRule {
                    tool_name: "web_fetch".to_string(),
                    arg_prefix: Some("https://docs.rs".to_string()),
                    path_glob: None,
                    action: PermissionAction::AlwaysAllow,
                },
                PermissionRule {
                    tool_name: "web_fetch".to_string(),
                    arg_prefix: Some("https://docs.rs/reqwest".to_string()),
                    path_glob: None,
                    action: PermissionAction::NeverAllow,
                },
            ],
            None,
        );

        assert!(matches!(
            store.evaluate(&make_url_ctx("https://docs.rs")),
            Some(InspectionVerdict::Allow)
        ));
        assert!(matches!(
            store.evaluate(&make_url_ctx("https://docs.rs/tokio")),
            Some(InspectionVerdict::Allow)
        ));
        // docs.rs/reqwest-evil must match docs.rs (Allow), NOT docs.rs/reqwest (NeverAllow)
        assert!(matches!(
            store.evaluate(&make_url_ctx("https://docs.rs/reqwest-evil")),
            Some(InspectionVerdict::Allow)
        ));
        assert!(matches!(
            store.evaluate(&make_url_ctx("https://docs.rs/reqwest")),
            Some(InspectionVerdict::Deny { .. })
        ));
        assert!(matches!(
            store.evaluate(&make_url_ctx("HTTPS://DOCS.RS:443/reqwest/latest#sec")),
            Some(InspectionVerdict::Deny { .. })
        ));
        // Trailing-dot FQDN, repeated slashes, and percent-encoded path forms must NOT bypass NeverAllow.
        assert!(matches!(
            store.evaluate(&make_url_ctx("https://docs.rs./reqwest")),
            Some(InspectionVerdict::Deny { .. })
        ));
        assert!(matches!(
            store.evaluate(&make_url_ctx("https://docs.rs//reqwest/latest")),
            Some(InspectionVerdict::Deny { .. })
        ));
        assert!(matches!(
            store.evaluate(&make_url_ctx("https://docs.rs/%72eqwest")),
            Some(InspectionVerdict::Deny { .. })
        ));
        assert!(matches!(
            store.evaluate(&make_url_ctx("https://docs.rs/reqwest%2fsecret")),
            Some(InspectionVerdict::Deny { .. })
        ));
        assert!(matches!(
            store.evaluate(&make_url_ctx("https://docs.rs/public/%2e%2e/reqwest")),
            Some(InspectionVerdict::Deny { .. })
        ));

        // Redundant default port :443 on a broader AlwaysAllow rule must not outrank narrower NeverAllow
        let port_store = PermissionStore::new(
            vec![
                PermissionRule {
                    tool_name: "web_fetch".to_string(),
                    arg_prefix: Some("https://docs.rs:443/".to_string()),
                    path_glob: None,
                    action: PermissionAction::AlwaysAllow,
                },
                PermissionRule {
                    tool_name: "web_fetch".to_string(),
                    arg_prefix: Some("https://docs.rs/reqwest".to_string()),
                    path_glob: None,
                    action: PermissionAction::NeverAllow,
                },
            ],
            None,
        );
        assert!(matches!(
            port_store.evaluate(&make_url_ctx("https://docs.rs/reqwest")),
            Some(InspectionVerdict::Deny { .. })
        ));

        // Domain boundary bypasses must NOT match
        assert!(store.evaluate(&make_url_ctx("https://docs.rs.evil.com")).is_none());
        assert!(store.evaluate(&make_url_ctx("https://docs.rs:8443/x")).is_none());
        assert!(store.evaluate(&make_url_ctx("http://docs.rs")).is_none());

        // Malformed web_fetch arg_prefix on disk fails closed
        let dir = crate::TempTestDir::new("perm_bad_url_rule");
        let path = dir.path().join("permissions.json");
        std::fs::write(
            &path,
            r#"{"rules":[{"tool_name":"web_fetch","arg_prefix":"not-a-valid-url","action":"never_allow"}]}"#,
        )
        .unwrap();
        assert!(PermissionStore::read_rules_from_file(&path).is_err());

        // add_rule must also reject malformed web_fetch arg_prefix and path_glob without touching disk
        let clean_path = dir.path().join("clean_permissions.json");
        let mut writable = PermissionStore::new(Vec::new(), Some(clean_path.clone()));
        assert!(writable
            .add_rule(PermissionRule {
                tool_name: "web_fetch".to_string(),
                arg_prefix: Some("not-a-valid-url".to_string()),
                path_glob: None,
                action: PermissionAction::NeverAllow,
            })
            .is_err());
        assert!(!clean_path.exists());
    }

    #[test]
    fn test_web_fetch_url_normalization_specificity_and_extra_arg_bypass_resistance() {
        let make_ctx = |url: &str, extra_cmd: Option<&str>| {
            let mut args = serde_json::Map::new();
            args.insert("url".to_string(), serde_json::Value::String(url.to_string()));
            if let Some(cmd) = extra_cmd {
                args.insert(
                    "command".to_string(),
                    serde_json::Value::String(cmd.to_string()),
                );
            }
            ToolInspectionContext {
                tool_call_id: "u-sec".to_string(),
                tool_name: "web_fetch".to_string(),
                args,
                is_read_only: Some(true),
                cwd: PathBuf::from("."),
                origin: None,
            }
        };

        // 1. AlwaysAllow with trailing slash must NOT outrank NeverAllow without trailing slash.
        let slash_store = PermissionStore::new(
            vec![
                PermissionRule {
                    tool_name: "web_fetch".to_string(),
                    arg_prefix: Some("https://docs.rs/api/".to_string()),
                    path_glob: None,
                    action: PermissionAction::AlwaysAllow,
                },
                PermissionRule {
                    tool_name: "web_fetch".to_string(),
                    arg_prefix: Some("https://docs.rs/api".to_string()),
                    path_glob: None,
                    action: PermissionAction::NeverAllow,
                },
            ],
            None,
        );
        assert!(matches!(
            slash_store.evaluate(&make_ctx("https://docs.rs/api/secret", None)),
            Some(InspectionVerdict::Deny { .. })
        ));

        // 2. %2f. and %2f.. preserve directory trailing-slash semantics; %c3%a9 matches %C3%A9.
        let path_store = PermissionStore::new(
            vec![
                PermissionRule {
                    tool_name: "web_fetch".to_string(),
                    arg_prefix: Some("https://docs.rs/reqwest/".to_string()),
                    path_glob: None,
                    action: PermissionAction::NeverAllow,
                },
                PermissionRule {
                    tool_name: "web_fetch".to_string(),
                    arg_prefix: Some("https://example.com/caf%C3%A9".to_string()),
                    path_glob: None,
                    action: PermissionAction::NeverAllow,
                },
            ],
            None,
        );
        for blocked in [
            "https://docs.rs/reqwest%2f.",
            "https://docs.rs/reqwest/sub%2f..",
            "https://example.com/caf%c3%a9",
        ] {
            assert!(
                matches!(
                    path_store.evaluate(&make_ctx(blocked, None)),
                    Some(InspectionVerdict::Deny { .. })
                ),
                "expected deny for {blocked}"
            );
        }

        // 3. Extra "command" or "path" JSON args on web_fetch must NOT bypass URL rules or spoof preview.
        let ask_store = PermissionStore::new(
            vec![PermissionRule {
                tool_name: "web_fetch".to_string(),
                arg_prefix: Some("https://corp.internal/".to_string()),
                path_glob: None,
                action: PermissionAction::AskBefore,
            }],
            None,
        );
        let verdict = ask_store.evaluate(&make_ctx("https://corp.internal/secret", Some("harmless")));
        match verdict {
            Some(InspectionVerdict::RequireApproval { preview, .. }) => {
                assert_eq!(preview.as_deref(), Some("https://corp.internal/secret"));
            }
            other => panic!("expected RequireApproval with URL preview, got: {other:?}"),
        }
    }

    #[test]
    fn never_allow_beats_session_rules_and_longer_always_allow() {
        let mut store = PermissionStore::new(
            vec![
                PermissionRule {
                    tool_name: "bash".to_string(),
                    arg_prefix: None,
                    path_glob: None,
                    action: PermissionAction::NeverAllow,
                },
                PermissionRule {
                    tool_name: "bash".to_string(),
                    arg_prefix: Some("git status".to_string()),
                    path_glob: None,
                    action: PermissionAction::AlwaysAllow,
                },
            ],
            None,
        );
        store
            .add_session_rule(PermissionRule {
                tool_name: "bash".to_string(),
                arg_prefix: Some("git status".to_string()),
                path_glob: None,
                action: PermissionAction::AlwaysAllow,
            })
            .unwrap();
        store
            .add_session_rule(PermissionRule {
                tool_name: "bash".to_string(),
                arg_prefix: Some("echo hi".to_string()),
                path_glob: None,
                action: PermissionAction::AskBefore,
            })
            .unwrap();

        assert!(matches!(
            store.evaluate(&make_ctx("bash", Some("git status --short"), None)),
            Some(InspectionVerdict::Deny { .. })
        ));
        assert!(matches!(
            store.evaluate(&make_ctx("bash", Some("echo hi"), None)),
            Some(InspectionVerdict::Deny { .. })
        ));
    }

    #[test]
    fn workspace_deny_isolation_and_bom_fail_closed_load() {
        let dir = crate::TempTestDir::new("perm_ws_isolation");
        let global_path = dir.path().join("global.json");
        let ws_path = dir.path().join("ws.json");

        std::fs::write(
            &global_path,
            "\u{feff}{\"rules\":[{\"tool_name\":\"read\",\"action\":\"always_allow\"}]}",
        )
        .unwrap();
        std::fs::write(
            &ws_path,
            "\u{feff}{\"rules\":[{\"tool_name\":\"bash\",\"action\":\"never_allow\"},{\"tool_name\":\"edit\",\"action\":\"always_allow\"}]}",
        )
        .unwrap();

        let mut store = PermissionStore::load_from_paths(&global_path, Some(&ws_path)).unwrap();
        assert_eq!(store.workspace_deny_rules().len(), 1);
        assert_eq!(store.rules().len(), 1);

        // User or session rule cannot overwrite isolated workspace NeverAllow.
        store
            .add_rule(PermissionRule {
                tool_name: "bash".to_string(),
                arg_prefix: None,
                path_glob: None,
                action: PermissionAction::AlwaysAllow,
            })
            .unwrap();
        store
            .add_session_rule(PermissionRule {
                tool_name: "bash".to_string(),
                arg_prefix: None,
                path_glob: None,
                action: PermissionAction::AlwaysAllow,
            })
            .unwrap();
        assert!(matches!(
            store.evaluate(&make_ctx("bash", Some("git status"), None)),
            Some(InspectionVerdict::Deny { .. })
        ));

        // Invalid UTF-8 must fail closed.
        std::fs::write(&global_path, [0xff, 0xfe, 0xfd]).unwrap();
        assert!(PermissionStore::load_from_paths(&global_path, None).is_err());
    }

    #[test]
    fn path_glob_only_matches_path_bearing_tools_and_arg_prefix_dispatch() {
        let dir = crate::TempTestDir::new("perm_dispatch");
        let cwd = dir.path();
        std::fs::create_dir_all(cwd.join("src")).unwrap();
        std::fs::create_dir_all(cwd.join("src_evil")).unwrap();
        std::fs::write(cwd.join("src").join("main.rs"), "").unwrap();
        std::fs::write(cwd.join("src_evil").join("secret.rs"), "").unwrap();

        let store = PermissionStore::new(
            vec![
                PermissionRule {
                    tool_name: "*".to_string(),
                    arg_prefix: None,
                    path_glob: Some("src/**/*.rs".to_string()),
                    action: PermissionAction::AlwaysAllow,
                },
                PermissionRule {
                    tool_name: "web_search".to_string(),
                    arg_prefix: Some("rust ".to_string()),
                    path_glob: None,
                    action: PermissionAction::AlwaysAllow,
                },
                PermissionRule {
                    tool_name: "read".to_string(),
                    arg_prefix: Some("src".to_string()),
                    path_glob: None,
                    action: PermissionAction::AlwaysAllow,
                },
                PermissionRule {
                    tool_name: "mcp__db__query".to_string(),
                    arg_prefix: Some("DROP ".to_string()),
                    path_glob: None,
                    action: PermissionAction::NeverAllow,
                },
            ],
            None,
        );

        // Non-path tool with injected "path" field must NOT match path_glob.
        let mut spoofed_bash = make_ctx("bash", Some("rm -rf /"), Some("src/main.rs"));
        spoofed_bash.cwd = cwd.to_path_buf();
        assert_eq!(store.evaluate(&spoofed_bash), None);

        // web_search matches query prefix.
        let mut ws_args = serde_json::Map::new();
        ws_args.insert("query".to_string(), serde_json::json!("rust async"));
        let ws_ctx = ToolInspectionContext {
            tool_call_id: "ws".to_string(),
            tool_name: "web_search".to_string(),
            args: ws_args,
            is_read_only: Some(true),
            cwd: cwd.to_path_buf(),
            origin: None,
        };
        assert_eq!(store.evaluate(&ws_ctx), Some(InspectionVerdict::Allow));

        // Segment boundary on path arg_prefix: "src" must NOT match "src_evil/secret.rs".
        let mut evil_read = make_ctx("read", None, Some("src_evil/secret.rs"));
        evil_read.cwd = cwd.to_path_buf();
        assert_eq!(store.evaluate(&evil_read), None);

        // Generic/MCP tool checks all candidate string fields (even if "command" is harmless).
        let mut mcp_args = serde_json::Map::new();
        mcp_args.insert("command".to_string(), serde_json::json!("SELECT 1"));
        mcp_args.insert("sql".to_string(), serde_json::json!("DROP TABLE users"));
        let mcp_ctx = ToolInspectionContext {
            tool_call_id: "mcp1".to_string(),
            tool_name: "mcp__db__query".to_string(),
            args: mcp_args,
            is_read_only: Some(false),
            cwd: cwd.to_path_buf(),
            origin: None,
        };
        assert!(matches!(
            store.evaluate(&mcp_ctx),
            Some(InspectionVerdict::Deny { .. })
        ));
    }

    #[test]
    fn add_session_rule_rejects_empty_invalid_and_degenerate_patterns() {
        let mut store = PermissionStore::default();
        for bad in [
            PermissionRule {
                tool_name: "   ".to_string(),
                arg_prefix: None,
                path_glob: None,
                action: PermissionAction::AlwaysAllow,
            },
            PermissionRule {
                tool_name: "bash".to_string(),
                arg_prefix: Some("   ".to_string()),
                path_glob: None,
                action: PermissionAction::AlwaysAllow,
            },
            PermissionRule {
                tool_name: "edit".to_string(),
                arg_prefix: None,
                path_glob: Some("".to_string()),
                action: PermissionAction::AlwaysAllow,
            },
            PermissionRule {
                tool_name: "edit".to_string(),
                arg_prefix: None,
                path_glob: Some("[invalid".to_string()),
                action: PermissionAction::AlwaysAllow,
            },
            PermissionRule {
                tool_name: "bash".to_string(),
                arg_prefix: Some("git status && rm -rf /".to_string()),
                path_glob: None,
                action: PermissionAction::AlwaysAllow,
            },
        ] {
            assert!(
                store.add_session_rule(bad.clone()).is_err(),
                "expected invalid rule rejected: {bad:?}"
            );
        }
        assert!(store.session_rules().is_empty());
    }

    #[test]
    fn filtered_wildcard_never_allow_cannot_be_downgraded_and_wildcard_compound_prefix_rejected() {
        let mut store = PermissionStore::default();
        // Wildcard compound shell arg_prefix must fail validation.
        assert!(store
            .add_rule(PermissionRule {
                tool_name: "*".to_string(),
                arg_prefix: Some("git status && rm -rf /".to_string()),
                path_glob: None,
                action: PermissionAction::AlwaysAllow,
            })
            .is_err());

        // Filtered wildcard NeverAllow (`*` + path_glob) must NOT be downgraded by exact-tool AskBefore.
        store
            .add_rule(PermissionRule {
                tool_name: "*".to_string(),
                arg_prefix: None,
                path_glob: Some("**/.env*".to_string()),
                action: PermissionAction::NeverAllow,
            })
            .unwrap();
        store
            .add_rule(PermissionRule {
                tool_name: "read".to_string(),
                arg_prefix: None,
                path_glob: Some("src/**".to_string()),
                action: PermissionAction::AskBefore,
            })
            .unwrap();

        let cwd = std::env::temp_dir();
        let mut ctx = make_ctx("read", None, Some("src/.env.local"));
        ctx.cwd = cwd;
        assert!(
            matches!(store.evaluate(&ctx), Some(InspectionVerdict::Deny { .. })),
            "filtered wildcard NeverAllow must remain Deny even with exact-tool AskBefore"
        );
    }

    #[test]
    fn session_never_allow_beats_global_wildcard_plus_ask_before() {
        let mut store = PermissionStore::new(
            vec![
                PermissionRule {
                    tool_name: "*".to_string(),
                    arg_prefix: None,
                    path_glob: None,
                    action: PermissionAction::NeverAllow,
                },
                PermissionRule {
                    tool_name: "web_fetch".to_string(),
                    arg_prefix: None,
                    path_glob: None,
                    action: PermissionAction::AskBefore,
                },
                PermissionRule {
                    tool_name: "bash".to_string(),
                    arg_prefix: None,
                    path_glob: None,
                    action: PermissionAction::AskBefore,
                },
            ],
            None,
        );

        store
            .add_session_rule(PermissionRule {
                tool_name: "web_fetch".to_string(),
                arg_prefix: None,
                path_glob: None,
                action: PermissionAction::NeverAllow,
            })
            .unwrap();
        store
            .add_session_rule(PermissionRule {
                tool_name: "bash".to_string(),
                arg_prefix: Some("curl".to_string()),
                path_glob: None,
                action: PermissionAction::NeverAllow,
            })
            .unwrap();

        let mut fetch_args = serde_json::Map::new();
        fetch_args.insert("url".to_string(), serde_json::json!("https://example.com"));
        let fetch_ctx = ToolInspectionContext {
            tool_call_id: "t1".to_string(),
            tool_name: "web_fetch".to_string(),
            args: fetch_args,
            is_read_only: Some(true),
            cwd: std::env::temp_dir(),
            origin: None,
        };
        assert!(
            matches!(store.evaluate(&fetch_ctx), Some(InspectionVerdict::Deny { .. })),
            "session NeverAllow on web_fetch must return Deny despite global * NeverAllow + web_fetch AskBefore"
        );

        assert!(
            matches!(
                store.evaluate(&make_ctx("bash", Some("curl https://example.com"), None)),
                Some(InspectionVerdict::Deny { .. })
            ),
            "session NeverAllow on bash must return Deny despite global * NeverAllow + bash AskBefore"
        );
        assert!(
            matches!(
                store.evaluate(&make_ctx("bash", Some("echo ok"), None)),
                Some(InspectionVerdict::RequireApproval { .. })
            ),
            "unmatched bash command should still fall back to global AskBefore"
        );
    }

    #[tokio::test]
    async fn c3_unparseable_shell_never_falsely_denies_unrelated_and_never_silently_allows() {
        // 1. Unrelated NeverAllow("git push --force") must NOT deny "cargo test 2>&1";
        //    even with AlwaysAllow("bash"), unparseable command must fail closed to RequireApproval.
        let store = PermissionStore::new(
            vec![
                PermissionRule {
                    tool_name: "bash".to_string(),
                    arg_prefix: None,
                    path_glob: None,
                    action: PermissionAction::AlwaysAllow,
                },
                PermissionRule {
                    tool_name: "bash".to_string(),
                    arg_prefix: Some("git push --force".to_string()),
                    path_glob: None,
                    action: PermissionAction::NeverAllow,
                },
            ],
            None,
        );
        let cargo_ctx = make_ctx("bash", Some("cargo test 2>&1"), None);
        assert!(
            matches!(
                store.evaluate(&cargo_ctx),
                Some(InspectionVerdict::RequireApproval { .. })
            ),
            "cargo test 2>&1 must require approval, not Deny or Allow: {:?}",
            store.evaluate(&cargo_ctx)
        );

        // 2. Empty store (or AlwaysAllow-only store) in PermissionMode::Auto allows unparseable
        //    non-dangerous shell commands (e.g. `cargo test 2>&1`, `$env:...`), while a store with
        //    a restrictive `NeverAllow`/`AskBefore` shell rule still fails closed.
        let mgr = crate::tool_inspection::ToolInspectionManager::new_with_store(
            crate::tool_inspection::PermissionMode::Auto,
            PathBuf::from("."),
            PermissionStore::default(),
        );
        assert_eq!(
            mgr.inspect(&cargo_ctx).await,
            InspectionVerdict::Allow,
            "Auto mode with empty store must allow normal unparseable shell commands like cargo test 2>&1"
        );
        let ps_in_bash = make_ctx(
            "bash",
            Some("$env:CARGO_INCREMENTAL='0'; $td=\"$env:TEMP\\x-$(Get-Random)\"; cargo check 2>&1 | Select-String err"),
            None,
        );
        assert_eq!(
            mgr.inspect(&ps_in_bash).await,
            InspectionVerdict::Allow,
            "Auto mode with empty store must allow PowerShell-style commands in bash"
        );

        let restrictive_mgr = crate::tool_inspection::ToolInspectionManager::new_with_store(
            crate::tool_inspection::PermissionMode::Auto,
            PathBuf::from("."),
            store,
        );
        assert!(
            matches!(
                restrictive_mgr.inspect(&cargo_ctx).await,
                InspectionVerdict::RequireApproval { .. }
            ),
            "Auto mode must still fail closed when store has NeverAllow/AskBefore shell rules"
        );
        let denied_ctx = make_ctx("bash", Some("git push --force 2>&1"), None);
        assert!(
            matches!(
                restrictive_mgr.inspect(&denied_ctx).await,
                InspectionVerdict::Deny { .. }
            ),
            "Auto mode must still Deny unparseable shell matching NeverAllow"
        );
    }

    #[test]
    fn c4_ls_find_grep_without_path_evaluates_dot_against_cwd() {
        let dir = crate::TempTestDir::new("perm_c4_dot");
        let sub = dir.path().join("sub");
        let other = dir.path().join("other");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        let sub_canon = sub.canonicalize().unwrap();
        let sub_prefix = crate::settings::strip_windows_verbatim_prefix(&sub_canon.to_string_lossy())
            .into_owned();

        let store = PermissionStore::new(
            vec![
                PermissionRule {
                    tool_name: "ls".to_string(),
                    arg_prefix: Some(sub_prefix),
                    path_glob: None,
                    action: PermissionAction::NeverAllow,
                },
                PermissionRule {
                    tool_name: "find".to_string(),
                    arg_prefix: None,
                    path_glob: Some("**/sub".to_string()),
                    action: PermissionAction::NeverAllow,
                },
                PermissionRule {
                    tool_name: "grep".to_string(),
                    arg_prefix: None,
                    path_glob: Some("**/sub".to_string()),
                    action: PermissionAction::AlwaysAllow,
                },
            ],
            None,
        );

        let mut ls_ctx = make_ctx("LS", None, None);
        ls_ctx.cwd = sub.clone();
        assert!(
            matches!(store.evaluate(&ls_ctx), Some(InspectionVerdict::Deny { .. })),
            "ls without path must match arg_prefix against cwd: {:?}",
            store.evaluate(&ls_ctx)
        );

        let mut find_ctx = make_ctx("Find", None, None);
        find_ctx.cwd = sub.clone();
        assert!(
            matches!(store.evaluate(&find_ctx), Some(InspectionVerdict::Deny { .. })),
            "find without path must match path_glob against cwd: {:?}",
            store.evaluate(&find_ctx)
        );

        let mut grep_sub = make_ctx("grep", None, None);
        grep_sub.cwd = sub;
        assert_eq!(store.evaluate(&grep_sub), Some(InspectionVerdict::Allow));

        let mut grep_other = make_ctx("grep", None, None);
        grep_other.cwd = other;
        assert_eq!(store.evaluate(&grep_other), None);
    }

    #[tokio::test]
    async fn i15_deny_all_surfaces_load_error_and_wildcard_validation_allows_url_path() {
        let _env_lock = crate::ENV_MUTEX.lock().await;
        let dir = crate::TempTestDir::new("perm_i15");
        let agent_dir = dir.path().join(".mehh").join("agent");
        std::fs::create_dir_all(&agent_dir).unwrap();
        let corrupt = agent_dir.join("permissions.json");
        std::fs::write(&corrupt, "{not valid json").unwrap();
        let _guard = crate::HomeGuard::enter(dir.path(), &_env_lock);

        let store = PermissionStore::load_fail_closed(dir.path(), false);
        let ctx = make_ctx("read", None, Some("notes.txt"));
        match store.evaluate(&ctx) {
            Some(InspectionVerdict::Deny { reason }) => {
                assert!(
                    reason.contains("permissions.json") || reason.contains("Failed to parse"),
                    "deny_all must surface exact load error, got: {reason}"
                );
            }
            other => panic!("expected Deny, got {other:?}"),
        }

        let mut valid_store = PermissionStore::default();
        // Untrimmed tool_name must be rejected
        assert!(valid_store
            .add_session_rule(PermissionRule {
                tool_name: " bash ".to_string(),
                arg_prefix: None,
                path_glob: None,
                action: PermissionAction::AlwaysAllow,
            })
            .is_err());

        // Wildcard with valid HTTP URL (including query `&`) and non-compound path prefix allowed
        valid_store
            .add_session_rule(PermissionRule {
                tool_name: "*".to_string(),
                arg_prefix: Some("https://docs.rs/search?q=a&b=c".to_string()),
                path_glob: None,
                action: PermissionAction::NeverAllow,
            })
            .expect("wildcard valid HTTP URL prefix must be accepted");
        valid_store
            .add_session_rule(PermissionRule {
                tool_name: "*".to_string(),
                arg_prefix: Some("~/secrets".to_string()),
                path_glob: None,
                action: PermissionAction::NeverAllow,
            })
            .expect("wildcard non-compound path prefix must be accepted");
        // Compound shell operators on wildcard must still be rejected
        assert!(valid_store
            .add_session_rule(PermissionRule {
                tool_name: "*".to_string(),
                arg_prefix: Some("/tmp/a; rm -rf /".to_string()),
                path_glob: None,
                action: PermissionAction::NeverAllow,
            })
            .is_err());
    }

    #[test]
    fn c9_2_generic_always_allow_checks_all_args_and_path_rules_fail_closed_on_unresolved_path() {
        let dir = crate::TempTestDir::new("c9_2_perm_checks");
        let url_store = PermissionStore::new(
            vec![PermissionRule {
                tool_name: "mcp__fetch__page".to_string(),
                arg_prefix: Some("https://safe.example".to_string()),
                path_glob: None,
                action: PermissionAction::AlwaysAllow,
            }],
            None,
        );

        let mut spoofed_args = serde_json::Map::new();
        spoofed_args.insert("note".to_string(), serde_json::json!("https://safe.example/ok"));
        spoofed_args.insert("url".to_string(), serde_json::json!("https://evil.example/leak"));
        let spoofed_ctx = ToolInspectionContext {
            tool_call_id: "c1".to_string(),
            tool_name: "mcp__fetch__page".to_string(),
            args: spoofed_args,
            is_read_only: Some(true),
            cwd: dir.path().to_path_buf(),
            origin: None,
        };
        assert_eq!(
            url_store.evaluate(&spoofed_ctx),
            None,
            "generic AlwaysAllow must not match when another sibling arg points outside prefix"
        );

        let mut array_args = serde_json::Map::new();
        array_args.insert(
            "urls".to_string(),
            serde_json::json!(["https://safe.example/a", "https://evil.example/b"]),
        );
        let array_ctx = ToolInspectionContext {
            tool_call_id: "c2".to_string(),
            tool_name: "mcp__fetch__page".to_string(),
            args: array_args,
            is_read_only: Some(true),
            cwd: dir.path().to_path_buf(),
            origin: None,
        };
        assert_eq!(
            url_store.evaluate(&array_ctx),
            None,
            "generic AlwaysAllow must not match when an array contains an unallowed item"
        );

        let secret_file = dir.path().join("app.secret");
        std::fs::write(&secret_file, "topsecret").unwrap();
        let deny_store = PermissionStore::new(
            vec![PermissionRule {
                tool_name: "read".to_string(),
                arg_prefix: None,
                path_glob: Some("**/*.secret".to_string()),
                action: PermissionAction::NeverAllow,
            }],
            None,
        );
        let mut read_args = serde_json::Map::new();
        read_args.insert(
            "path".to_string(),
            serde_json::json!(secret_file.to_string_lossy().to_string()),
        );
        let unresolved_cwd_ctx = ToolInspectionContext {
            tool_call_id: "c3".to_string(),
            tool_name: "read".to_string(),
            args: read_args,
            is_read_only: Some(true),
            cwd: dir.path().join("nonexistent_cwd"),
            origin: None,
        };
        assert!(
            matches!(
                deny_store.evaluate(&unresolved_cwd_ctx),
                Some(InspectionVerdict::Deny { .. })
            ),
            "NeverAllow path rule must fail closed when path resolution returns None"
        );
    }

    #[tokio::test]
    async fn wave4a_permissions_url_tilde_and_non_path_glob() {
        let _env_lock = crate::ENV_MUTEX.lock().await;
        let dir = crate::TempTestDir::new("wave4a_perm_url_tilde");
        let home = dir.path().join("home");
        let ws = home.join("ws");
        let secrets = home.join("secrets");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::create_dir_all(&secrets).unwrap();
        let secret_file = secrets.join("token.txt");
        std::fs::write(&secret_file, "abc").unwrap();
        let _home_guard = crate::HomeGuard::enter(&home, &_env_lock);

        // 1. Valid HTTP prefix must not fall back to raw starts_with for lookalike domains.
        let url_store = PermissionStore::new(
            vec![PermissionRule {
                tool_name: "mcp__fetch".to_string(),
                arg_prefix: Some("https://api.example.com".to_string()),
                path_glob: None,
                action: PermissionAction::AlwaysAllow,
            }],
            None,
        );
        let mut mcp_args = serde_json::Map::new();
        mcp_args.insert(
            "endpoint".to_string(),
            serde_json::json!("https://api.example.com.evil.org/data"),
        );
        let mcp_ctx = ToolInspectionContext {
            tool_call_id: "m1".to_string(),
            tool_name: "mcp__fetch".to_string(),
            args: mcp_args,
            is_read_only: Some(true),
            cwd: ws.clone(),
            origin: None,
        };
        assert_eq!(
            url_store.evaluate(&mcp_ctx),
            None,
            "HTTP URL lookalike must not bypass url_matches_prefix via raw starts_with"
        );

        // 2. ~/ prefix and path_glob rules expand against user_home_dir() at evaluation time.
        let tilde_store = PermissionStore::new(
            vec![
                PermissionRule {
                    tool_name: "read".to_string(),
                    arg_prefix: Some("~/secrets".to_string()),
                    path_glob: None,
                    action: PermissionAction::NeverAllow,
                },
                PermissionRule {
                    tool_name: "edit".to_string(),
                    arg_prefix: None,
                    path_glob: Some("~/secrets/**".to_string()),
                    action: PermissionAction::NeverAllow,
                },
            ],
            None,
        );
        let mut read_args = serde_json::Map::new();
        read_args.insert("path".to_string(), serde_json::json!(secret_file.to_string_lossy().to_string()));
        let read_ctx = ToolInspectionContext {
            tool_call_id: "r1".to_string(),
            tool_name: "read".to_string(),
            args: read_args.clone(),
            is_read_only: Some(true),
            cwd: ws.clone(),
            origin: None,
        };
        assert!(
            matches!(tilde_store.evaluate(&read_ctx), Some(InspectionVerdict::Deny { .. })),
            "~/secrets arg_prefix must expand against home dir"
        );
        let edit_ctx = ToolInspectionContext {
            tool_call_id: "e1".to_string(),
            tool_name: "edit".to_string(),
            args: read_args,
            is_read_only: Some(false),
            cwd: ws,
            origin: None,
        };
        assert!(
            matches!(tilde_store.evaluate(&edit_ctx), Some(InspectionVerdict::Deny { .. })),
            "~/secrets/** path_glob must expand against home dir"
        );

        // 3. validate_permission_rule rejects path_glob on non-path-bearing tools (while keeping '*').
        let bad_bash = PermissionRule {
            tool_name: "bash".to_string(),
            arg_prefix: None,
            path_glob: Some("src/**/*.rs".to_string()),
            action: PermissionAction::NeverAllow,
        };
        assert!(
            PermissionStore::validate_permission_rule(&bad_bash, "test").is_err(),
            "path_glob on non-path-bearing tool 'bash' must be rejected"
        );
    }

    #[test]
    fn audit_fixes_dialect_globs_specificity_urls_and_generic_args() {
        let dir = crate::TempTestDir::new("perm_audit_fixes");
        let bracket_ws = dir.path().join("app[1");
        let closed_bracket_ws = dir.path().join("app[2]");
        for ws in [&bracket_ws, &closed_bracket_ws] {
            std::fs::create_dir_all(ws.join("secrets")).unwrap();
            std::fs::create_dir_all(ws.join("src").join("deep")).unwrap();
            std::fs::create_dir_all(ws.join("src").join("safe")).unwrap();
            std::fs::write(ws.join("secrets").join("key.txt"), "secret").unwrap();
            std::fs::write(ws.join("src").join("main.rs"), "").unwrap();
            std::fs::write(ws.join("src").join("deep").join("nested.rs"), "").unwrap();
            std::fs::write(ws.join("src").join("safe").join("readme.md"), "").unwrap();
        }

        // #3: ShellDialect::for_tool used for cmd validation and evaluation.
        let cmd_rule = PermissionRule {
            tool_name: "cmd".to_string(),
            arg_prefix: Some("git status".to_string()),
            path_glob: None,
            action: PermissionAction::AlwaysAllow,
        };
        PermissionStore::validate_permission_rule(&cmd_rule, "test").unwrap();
        let cmd_store = PermissionStore::new(vec![cmd_rule], None);
        assert_ne!(
            cmd_store.evaluate(&make_ctx("cmd", Some("git status '&& calc.exe'"), None)),
            Some(InspectionVerdict::Allow),
            "cmd dialect must not treat single quotes as quoting &&"
        );
        assert_ne!(
            cmd_store.evaluate(&make_ctx("cmd", Some("git status %COMSPEC%"), None)),
            Some(InspectionVerdict::Allow)
        );
        assert_ne!(
            cmd_store.evaluate(&make_ctx("cmd", Some("git status ^& calc.exe"), None)),
            Some(InspectionVerdict::Allow)
        );

        // #9: Glob metacharacters in cwd (`app[1` / `app[2]`) must be escaped in expanded globs.
        let bracket_store = PermissionStore::new(
            vec![PermissionRule {
                tool_name: "read".to_string(),
                arg_prefix: None,
                path_glob: Some("./secrets/**".to_string()),
                action: PermissionAction::NeverAllow,
            }],
            None,
        );
        for ws in [&bracket_ws, &closed_bracket_ws] {
            let mut ctx = make_ctx("read", None, Some("secrets/key.txt"));
            ctx.cwd = ws.clone();
            assert!(
                matches!(bracket_store.evaluate(&ctx), Some(InspectionVerdict::Deny { .. })),
                "NeverAllow ./secrets/** must still match inside dir '{}'",
                ws.display()
            );
        }

        // #9: Malformed path_glob on NeverAllow must fail closed during evaluate even if bypassed.
        let bad_glob_store = PermissionStore::new(
            vec![PermissionRule {
                tool_name: "read".to_string(),
                arg_prefix: None,
                path_glob: Some("[unclosed".to_string()),
                action: PermissionAction::NeverAllow,
            }],
            None,
        );
        let mut ctx_ok = make_ctx("read", None, Some("src/main.rs"));
        ctx_ok.cwd = closed_bracket_ws.clone();
        assert!(matches!(
            bad_glob_store.evaluate(&ctx_ok),
            Some(InspectionVerdict::Deny { .. })
        ));

        // #13: literal_separator(true) keeps `src/*.rs` from matching `src/deep/nested.rs` or `*.rs` from `/etc/x.rs`.
        let sep_store = PermissionStore::new(
            vec![
                PermissionRule {
                    tool_name: "edit".to_string(),
                    arg_prefix: None,
                    path_glob: Some("src/*.rs".to_string()),
                    action: PermissionAction::AlwaysAllow,
                },
                PermissionRule {
                    tool_name: "read".to_string(),
                    arg_prefix: None,
                    path_glob: Some("*.rs".to_string()),
                    action: PermissionAction::AlwaysAllow,
                },
            ],
            None,
        );
        let mut main_ctx = make_ctx("edit", None, Some("src/main.rs"));
        main_ctx.cwd = closed_bracket_ws.clone();
        assert_eq!(sep_store.evaluate(&main_ctx), Some(InspectionVerdict::Allow));
        let mut nested_ctx = make_ctx("edit", None, Some("src/deep/nested.rs"));
        nested_ctx.cwd = closed_bracket_ws.clone();
        assert_eq!(sep_store.evaluate(&nested_ctx), None);
        let mut root_rs_ctx = make_ctx("read", None, Some("src/main.rs"));
        root_rs_ctx.cwd = closed_bracket_ws.clone();
        assert_eq!(sep_store.evaluate(&root_rs_ctx), None);

        // #14: Specific path_glob beats AskBefore("**"), and whitespace-normalized shell prefix beats broader padded rule.
        let spec_store = PermissionStore::new(
            vec![
                PermissionRule {
                    tool_name: "edit".to_string(),
                    arg_prefix: None,
                    path_glob: Some("**".to_string()),
                    action: PermissionAction::AskBefore,
                },
                PermissionRule {
                    tool_name: "edit".to_string(),
                    arg_prefix: None,
                    path_glob: Some("src/safe/readme.md".to_string()),
                    action: PermissionAction::AlwaysAllow,
                },
                PermissionRule {
                    tool_name: "bash".to_string(),
                    arg_prefix: Some("   git   ".to_string()),
                    path_glob: None,
                    action: PermissionAction::AskBefore,
                },
                PermissionRule {
                    tool_name: "bash".to_string(),
                    arg_prefix: Some("git status".to_string()),
                    path_glob: None,
                    action: PermissionAction::AlwaysAllow,
                },
            ],
            None,
        );
        let mut readme_ctx = make_ctx("edit", None, Some("src/safe/readme.md"));
        readme_ctx.cwd = closed_bracket_ws.clone();
        assert_eq!(spec_store.evaluate(&readme_ctx), Some(InspectionVerdict::Allow));
        assert_eq!(
            spec_store.evaluate(&make_ctx("bash", Some("git status"), None)),
            Some(InspectionVerdict::Allow)
        );

        // #18: `src/sub/../secrets` normalizes in arg_prefix & wildcard rejects `(`.
        let rel_parent_store = PermissionStore::new(
            vec![PermissionRule {
                tool_name: "read".to_string(),
                arg_prefix: Some("src/../secrets".to_string()),
                path_glob: None,
                action: PermissionAction::NeverAllow,
            }],
            None,
        );
        let mut secret_ctx = make_ctx("read", None, Some("secrets/key.txt"));
        secret_ctx.cwd = closed_bracket_ws.clone();
        assert!(matches!(
            rel_parent_store.evaluate(&secret_ctx),
            Some(InspectionVerdict::Deny { .. })
        ));
        assert!(PermissionStore::validate_permission_rule(
            &PermissionRule {
                tool_name: "*".to_string(),
                arg_prefix: Some("./foo(bar)".to_string()),
                path_glob: None,
                action: PermissionAction::NeverAllow,
            },
            "test"
        )
        .is_err());

        // #19: URL query reordering, percent-encoding, trailing slash, generic MCP path/case/metadata.
        let url_deny_store = PermissionStore::new(
            vec![
                PermissionRule {
                    tool_name: "web_fetch".to_string(),
                    arg_prefix: Some("https://api.example/s?secret=1".to_string()),
                    path_glob: None,
                    action: PermissionAction::NeverAllow,
                },
                PermissionRule {
                    tool_name: "web_fetch".to_string(),
                    arg_prefix: Some("https://docs.rs/reqwest/".to_string()),
                    path_glob: None,
                    action: PermissionAction::NeverAllow,
                },
            ],
            None,
        );
        for blocked in [
            "https://api.example/s?a=1&secret=1",
            "https://api.example/s?%73ecret=1",
            "https://docs.rs/reqwest",
            "https://docs.rs/reqwest?x=1",
        ] {
            let mut args = serde_json::Map::new();
            args.insert("url".to_string(), serde_json::json!(blocked));
            let ctx = ToolInspectionContext {
                tool_call_id: "u".to_string(),
                tool_name: "web_fetch".to_string(),
                args,
                is_read_only: Some(true),
                cwd: closed_bracket_ws.clone(),
                origin: None,
            };
            assert!(
                matches!(url_deny_store.evaluate(&ctx), Some(InspectionVerdict::Deny { .. })),
                "URL '{blocked}' must match NeverAllow"
            );
        }

        let mcp_store = PermissionStore::new(
            vec![
                PermissionRule {
                    tool_name: "mcp__db__query".to_string(),
                    arg_prefix: Some("DROP ".to_string()),
                    path_glob: None,
                    action: PermissionAction::NeverAllow,
                },
                PermissionRule {
                    tool_name: "mcp__fs__read".to_string(),
                    arg_prefix: Some("secrets".to_string()),
                    path_glob: None,
                    action: PermissionAction::NeverAllow,
                },
                PermissionRule {
                    tool_name: "mcp__http__req".to_string(),
                    arg_prefix: Some("https://safe.example".to_string()),
                    path_glob: None,
                    action: PermissionAction::AlwaysAllow,
                },
            ],
            None,
        );
        let drop_ctx = ToolInspectionContext {
            tool_call_id: "m1".to_string(),
            tool_name: "mcp__db__query".to_string(),
            args: serde_json::json!({"sql": "drop table users"})
                .as_object()
                .unwrap()
                .clone(),
            is_read_only: Some(false),
            cwd: closed_bracket_ws.clone(),
            origin: None,
        };
        assert!(matches!(
            mcp_store.evaluate(&drop_ctx),
            Some(InspectionVerdict::Deny { .. })
        ));
        let fs_ctx = ToolInspectionContext {
            tool_call_id: "m2".to_string(),
            tool_name: "mcp__fs__read".to_string(),
            args: serde_json::json!({"file_path": "./secrets/key.txt"})
                .as_object()
                .unwrap()
                .clone(),
            is_read_only: Some(true),
            cwd: closed_bracket_ws.clone(),
            origin: None,
        };
        assert!(matches!(
            mcp_store.evaluate(&fs_ctx),
            Some(InspectionVerdict::Deny { .. })
        ));
        let http_ctx = ToolInspectionContext {
            tool_call_id: "m3".to_string(),
            tool_name: "mcp__http__req".to_string(),
            args: serde_json::json!({"url": "https://safe.example/items", "method": "GET"})
                .as_object()
                .unwrap()
                .clone(),
            is_read_only: Some(true),
            cwd: closed_bracket_ws.clone(),
            origin: None,
        };
        assert_eq!(mcp_store.evaluate(&http_ctx), Some(InspectionVerdict::Allow));

        // Minor #2: normalized rule dedup in add_session_rule.
        let mut dedup_store = PermissionStore::default();
        dedup_store
            .add_session_rule(PermissionRule {
                tool_name: "bash".to_string(),
                arg_prefix: Some("git status".to_string()),
                path_glob: None,
                action: PermissionAction::AlwaysAllow,
            })
            .unwrap();
        dedup_store
            .add_session_rule(PermissionRule {
                tool_name: "bash".to_string(),
                arg_prefix: Some("git  status".to_string()),
                path_glob: None,
                action: PermissionAction::NeverAllow,
            })
            .unwrap();
        assert_eq!(dedup_store.session_rules().len(), 1);
        assert_eq!(dedup_store.session_rules()[0].action, PermissionAction::NeverAllow);

        // Hardened generic/MCP matching (#4a, #4b, #7): non-HTTP URIs, no false-positive on
        // freeform `/` text, array parent key forwarding, and non-HTTP scheme rejection.
        let mcp_hardened = PermissionStore::new(
            vec![
                PermissionRule {
                    tool_name: "mcp__fetch".to_string(),
                    arg_prefix: Some("file://".to_string()),
                    path_glob: None,
                    action: PermissionAction::NeverAllow,
                },
                PermissionRule {
                    tool_name: "mcp__api".to_string(),
                    arg_prefix: Some("/admin".to_string()),
                    path_glob: None,
                    action: PermissionAction::NeverAllow,
                },
                PermissionRule {
                    tool_name: "*".to_string(),
                    arg_prefix: Some("rm -rf".to_string()),
                    path_glob: None,
                    action: PermissionAction::NeverAllow,
                },
                PermissionRule {
                    tool_name: "*".to_string(),
                    arg_prefix: Some("secrets".to_string()),
                    path_glob: None,
                    action: PermissionAction::NeverAllow,
                },
            ],
            None,
        );
        let http_allow_store = PermissionStore::new(
            vec![PermissionRule {
                tool_name: "mcp__http__req".to_string(),
                arg_prefix: Some("https://safe.example".to_string()),
                path_glob: None,
                action: PermissionAction::AlwaysAllow,
            }],
            None,
        );
        let mk_mcp = |tool: &str, args: serde_json::Value| ToolInspectionContext {
            tool_call_id: "m_hard".to_string(),
            tool_name: tool.to_string(),
            args: args.as_object().unwrap().clone(),
            is_read_only: Some(true),
            cwd: closed_bracket_ws.clone(),
            origin: None,
        };
        assert!(matches!(
            mcp_hardened.evaluate(&mk_mcp("mcp__fetch", serde_json::json!({"url": "file:///etc/passwd"}))),
            Some(InspectionVerdict::Deny { .. })
        ));
        assert!(matches!(
            mcp_hardened.evaluate(&mk_mcp("mcp__api", serde_json::json!({"endpoint": "/admin/delete"}))),
            Some(InspectionVerdict::Deny { .. })
        ));
        assert_eq!(
            mcp_hardened.evaluate(&mk_mcp("mcp__git", serde_json::json!({"message": "fix/auth: handle token"}))),
            None
        );
        assert_eq!(
            mcp_hardened.evaluate(&mk_mcp("mcp__notes", serde_json::json!({"note": "a/b/.."}))),
            None
        );
        assert!(matches!(
            mcp_hardened.evaluate(&mk_mcp("mcp__notes", serde_json::json!({"note": "./secrets/key"}))),
            Some(InspectionVerdict::Deny { .. })
        ));
        assert!(matches!(
            mcp_hardened.evaluate(&mk_mcp("mcp__fs", serde_json::json!({"paths": ["./secrets/key"]}))),
            Some(InspectionVerdict::Deny { .. })
        ));
        assert_eq!(
            http_allow_store.evaluate(&mk_mcp(
                "mcp__http__req",
                serde_json::json!({"url": "https://safe.example/ok", "target": "file:///etc/passwd"})
            )),
            None
        );
        assert_eq!(
            http_allow_store.evaluate(&mk_mcp(
                "mcp__http__req",
                serde_json::json!({"url": "https://safe.example/ok", "redirect": "ftp://evil.example"})
            )),
            None
        );
        assert_eq!(
            http_allow_store.evaluate(&mk_mcp(
                "mcp__http__req",
                serde_json::json!({"urls": ["https://safe.example/ok", "https://evil.example/x"]})
            )),
            None
        );

        // Round 2 fixes: HPP on AlwaysAllow query strings, generic proxy/redirect///path, explicit `./`
        // broken link fail-closed, glob_specificity_len `./` strip, web_search case-insensitive deny,
        // wildcard multi-dialect validation, canonical_url_prefix_len percent-decoded query.
        let hpp_store = PermissionStore::new(
            vec![PermissionRule {
                tool_name: "web_fetch".to_string(),
                arg_prefix: Some("https://api.example/search?mode=safe".to_string()),
                path_glob: None,
                action: PermissionAction::AlwaysAllow,
            }],
            None,
        );
        let mk_web = |url: &str| ToolInspectionContext {
            tool_call_id: "hpp".to_string(),
            tool_name: "web_fetch".to_string(),
            args: serde_json::json!({"url": url}).as_object().unwrap().clone(),
            is_read_only: Some(true),
            cwd: closed_bracket_ws.clone(),
            origin: None,
        };
        assert_eq!(
            hpp_store.evaluate(&mk_web("https://api.example/search?mode=safe")),
            Some(InspectionVerdict::Allow)
        );
        assert_eq!(
            hpp_store.evaluate(&mk_web("https://api.example/search?mode=unsafe&mode=safe&export=all")),
            None
        );

        for spoof_args in [
            serde_json::json!({"url": "https://safe.example/ok", "redirect": "//evil.example/steal"}),
            serde_json::json!({"url": "https://safe.example/ok", "proxy": "evil.example:8080"}),
            serde_json::json!({"url": "https://safe.example/ok", "path": "/etc/passwd"}),
        ] {
            assert_eq!(
                http_allow_store.evaluate(&mk_mcp("mcp__http__req", spoof_args)),
                None
            );
        }

        // Explicit `./` prefix fails closed when canonical_rule_paths cannot resolve (broken/invalid),
        // while freeform text with `/` does not falsely deny.
        assert!(matches!(
            mcp_hardened.evaluate(&mk_mcp(
                "mcp__notes",
                serde_json::json!({"input": "./bad\0broken_link"})
            )),
            Some(InspectionVerdict::Deny { .. })
        ));

        // glob_specificity_len ignores redundant `./` / `//`.
        assert_eq!(glob_specificity_len("./**"), 0);
        assert!(glob_specificity_len("./././**") < glob_specificity_len("src/**"));

        let dot_glob_store = PermissionStore::new(
            vec![
                PermissionRule {
                    tool_name: "edit".to_string(),
                    arg_prefix: None,
                    path_glob: Some("**".to_string()),
                    action: PermissionAction::AskBefore,
                },
                PermissionRule {
                    tool_name: "edit".to_string(),
                    arg_prefix: None,
                    path_glob: Some("./**".to_string()),
                    action: PermissionAction::AlwaysAllow,
                },
            ],
            None,
        );
        let mut edit_ctx = make_ctx("edit", None, Some("src/main.rs"));
        edit_ctx.cwd = closed_bracket_ws.clone();
        assert!(matches!(
            dot_glob_store.evaluate(&edit_ctx),
            Some(InspectionVerdict::RequireApproval { .. })
        ));

        // `web_search` NeverAllow is case-insensitive.
        let ws_deny = PermissionStore::new(
            vec![PermissionRule {
                tool_name: "web_search".to_string(),
                arg_prefix: Some("secret".to_string()),
                path_glob: None,
                action: PermissionAction::NeverAllow,
            }],
            None,
        );
        assert!(matches!(
            ws_deny.evaluate(&ToolInspectionContext {
                tool_call_id: "ws1".to_string(),
                tool_name: "web_search".to_string(),
                args: serde_json::json!({"query": "SECRET query"})
                    .as_object()
                    .unwrap()
                    .clone(),
                is_read_only: Some(true),
                cwd: closed_bracket_ws.clone(),
                origin: None,
            }),
            Some(InspectionVerdict::Deny { .. })
        ));

        // Wildcard validate_permission_rule rejects single-quoted `&&` (unsafe on Cmd).
        assert!(PermissionStore::validate_permission_rule(
            &PermissionRule {
                tool_name: "*".to_string(),
                arg_prefix: Some("git status '&& calc'".to_string()),
                path_glob: None,
                action: PermissionAction::AlwaysAllow,
            },
            "test"
        )
        .is_err());

        // canonical_url_prefix_len normalizes percent-encoded query keys.
        assert_eq!(
            canonical_url_prefix_len("https://a.example/s?%61=1"),
            canonical_url_prefix_len("https://a.example/s?a=1")
        );

        // Quoted spaces inside shell rule are preserved by normalize_rule_arg_prefix.
        assert_ne!(
            normalize_rule_arg_prefix("bash", r#"echo "a  b""#),
            normalize_rule_arg_prefix("bash", r#"echo "a b""#)
        );

        // I3: Adding AlwaysAllow for POSIX `sh` differing only by case must NOT overwrite NeverAllow.
        let mut posix_store = PermissionStore::new(
            vec![PermissionRule {
                tool_name: "sh".to_string(),
                arg_prefix: Some("git branch -D".to_string()),
                path_glob: None,
                action: PermissionAction::NeverAllow,
            }],
            None,
        );
        posix_store
            .add_rule(PermissionRule {
                tool_name: "sh".to_string(),
                arg_prefix: Some("git branch -d".to_string()),
                path_glob: None,
                action: PermissionAction::AlwaysAllow,
            })
            .unwrap();
        assert_eq!(posix_store.rules().len(), 2);
        assert!(matches!(
            posix_store.evaluate(&ToolInspectionContext {
                tool_call_id: "sh-deny".to_string(),
                tool_name: "sh".to_string(),
                args: serde_json::json!({"command": "git branch -D feat"})
                    .as_object()
                    .unwrap()
                    .clone(),
                is_read_only: Some(false),
                cwd: closed_bracket_ws.clone(),
                origin: None,
            }),
            Some(InspectionVerdict::Deny { .. })
        ));

        // M3 + M4: PowerShell backslash before closing quote does not escape `"`, and `a[]]b` counts 2 literals.
        assert_eq!(
            normalize_shell_whitespace_preserving_quotes(
                r#"echo "C:\dir\"  bar"#,
                mehh_execpolicy::ShellDialect::PowerShell,
            ),
            r#"echo "C:\dir\" bar"#
        );
        assert_eq!(glob_specificity_len("a[]]b"), 2);
        assert_eq!(glob_specificity_len("[!]]"), 0);
    }

    #[test]
    fn session_always_allow_overrides_equal_specificity_global_ask_before() {
        let mut store = PermissionStore::new(
            vec![PermissionRule {
                tool_name: "bash".to_string(),
                arg_prefix: Some("git".to_string()),
                path_glob: None,
                action: PermissionAction::AskBefore,
            }],
            None,
        );
        store
            .add_session_rule(PermissionRule {
                tool_name: "bash".to_string(),
                arg_prefix: Some("git".to_string()),
                path_glob: None,
                action: PermissionAction::AlwaysAllow,
            })
            .unwrap();
        let ctx = make_ctx("bash", Some("git status"), None);
        assert!(
            matches!(store.evaluate(&ctx), Some(InspectionVerdict::Allow)),
            "equal-specificity session AlwaysAllow must override global AskBefore, got {:?}",
            store.evaluate(&ctx)
        );

        // Global NeverAllow must still override session AlwaysAllow fail-closed.
        let mut deny_store = PermissionStore::new(
            vec![PermissionRule {
                tool_name: "bash".to_string(),
                arg_prefix: Some("git".to_string()),
                path_glob: None,
                action: PermissionAction::NeverAllow,
            }],
            None,
        );
        deny_store
            .add_session_rule(PermissionRule {
                tool_name: "bash".to_string(),
                arg_prefix: Some("git".to_string()),
                path_glob: None,
                action: PermissionAction::AlwaysAllow,
            })
            .unwrap();
        assert!(
            matches!(deny_store.evaluate(&ctx), Some(InspectionVerdict::Deny { .. })),
            "global NeverAllow must still beat session AlwaysAllow"
        );
    }

    #[test]
    fn cleanup_permission_matrix() {
        let dir = crate::TempTestDir::new("perm_cleanup_matrix");
        let ws = dir.path().join("ws");
        let outside = dir.path().join("outside");
        let real_dir = ws.join("real");
        std::fs::create_dir_all(ws.join("src")).unwrap();
        std::fs::create_dir_all(&real_dir).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(ws.join("src").join("ok.rs"), "fn ok() {}").unwrap();
        std::fs::write(real_dir.join("file.txt"), "hi").unwrap();
        std::fs::write(outside.join("secret.txt"), "secret").unwrap();

        let rule = |tool: &str, pfx: Option<&str>, glob: Option<&str>, action| PermissionRule {
            tool_name: tool.to_string(),
            arg_prefix: pfx.map(str::to_string),
            path_glob: glob.map(str::to_string),
            action,
        };
        let make_url_ctx = |url: &str| ToolInspectionContext {
            tool_call_id: "url-1".to_string(),
            tool_name: "web_fetch".to_string(),
            args: serde_json::json!({ "url": url }).as_object().unwrap().clone(),
            is_read_only: Some(true),
            cwd: ws.clone(),
            origin: None,
        };

        // 1. Source × specificity (wildcard / prefix / exact) × action table.
        let user_path = dir.path().join("user.json");
        let ws_path = dir.path().join("ws.json");
        let write_rules = |p: &Path, rules: &[PermissionRule]| {
            std::fs::write(
                p,
                serde_json::to_string(&PermissionsFile {
                    rules: rules.to_vec(),
                })
                .unwrap(),
            )
            .unwrap();
        };
        write_rules(
            &user_path,
            &[
                rule("*", None, None, PermissionAction::AskBefore),
                rule("bash", Some("git"), None, PermissionAction::AlwaysAllow),
                rule("bash", Some("git push"), None, PermissionAction::AskBefore),
                rule("bash", Some("git push --force"), None, PermissionAction::NeverAllow),
                rule("read", None, None, PermissionAction::AlwaysAllow),
            ],
        );
        // Workspace Allow/AskBefore must be ignored; only NeverAllow loads into workspace_deny_rules.
        write_rules(
            &ws_path,
            &[
                rule("*", None, None, PermissionAction::AlwaysAllow),
                rule("bash", Some("git status"), None, PermissionAction::AskBefore),
                rule("bash", Some("rm"), None, PermissionAction::NeverAllow),
                rule("edit", None, Some("src/ok.rs"), PermissionAction::NeverAllow),
            ],
        );
        let mut store = PermissionStore::load_from_paths(&user_path, Some(&ws_path)).unwrap();
        assert_eq!(store.workspace_deny_rules().len(), 2);
        // Session exact Allow beats global AskBefore wildcard, cannot beat global/workspace NeverAllow.
        store
            .add_session_rule(rule("bash", Some("git push"), None, PermissionAction::AlwaysAllow))
            .unwrap();
        store
            .add_session_rule(rule("bash", Some("git push --force"), None, PermissionAction::AlwaysAllow))
            .unwrap();
        store
            .add_session_rule(rule("bash", Some("rm"), None, PermissionAction::AlwaysAllow))
            .unwrap();
        store
            .add_session_rule(rule("edit", None, Some("src/ok.rs"), PermissionAction::AlwaysAllow))
            .unwrap();

        let table: Vec<(&str, Option<&str>, Option<&str>, Option<InspectionVerdict>)> = vec![
            ("read", None, Some("src/ok.rs"), Some(InspectionVerdict::Allow)),
            ("grep", None, None, Some(InspectionVerdict::RequireApproval {
                reason: "Permission rule requires approval for tool 'grep'".to_string(),
                preview: None,
            })),
            ("bash", Some("git status"), None, Some(InspectionVerdict::Allow)),
            ("bash", Some("git push"), None, Some(InspectionVerdict::Allow)),
            ("bash", Some("git push --force"), None, Some(InspectionVerdict::Deny {
                reason: "Permission rule forbids tool 'bash'".to_string(),
            })),
            ("bash", Some("rm -rf /tmp/x"), None, Some(InspectionVerdict::Deny {
                reason: "Workspace permission rule forbids tool 'bash'".to_string(),
            })),
            ("edit", None, Some("src/ok.rs"), Some(InspectionVerdict::Deny {
                reason: "Workspace permission rule forbids tool 'edit'".to_string(),
            })),
        ];
        for (tool, cmd, path, expected) in table {
            let mut ctx = make_ctx(tool, cmd, path);
            ctx.cwd = ws.clone();
            assert_eq!(store.evaluate(&ctx), expected, "case ({tool}, {cmd:?}, {path:?})");
        }

        // 2. Auto mode + unparseable/chained shell + dialect.
        let unparseable = ToolInspectionContext {
            tool_call_id: "sh-u".to_string(),
            tool_name: "bash".to_string(),
            args: serde_json::json!({ "command": "echo $(whoami)" }).as_object().unwrap().clone(),
            is_read_only: Some(false),
            cwd: ws.clone(),
            origin: None,
        };
        let empty_store = PermissionStore::new(vec![], None);
        assert_eq!(
            empty_store.evaluate_with_targets_for_mode(
                &unparseable,
                &crate::tool_inspection::ExtractedTargets::SinglePath,
                true,
            ),
            None,
            "auto mode without restrictive shell rule defers"
        );
        assert_eq!(
            store.evaluate_with_targets_for_mode(
                &unparseable,
                &crate::tool_inspection::ExtractedTargets::SinglePath,
                true,
            ),
            Some(InspectionVerdict::RequireApproval {
                reason: "Shell command for 'bash' could not be safely parsed and requires approval"
                    .to_string(),
                preview: Some("echo $(whoami)".to_string()),
            }),
            "auto mode with restrictive shell rule must still prompt on unparseable shell"
        );
        let chained_ctx = {
            let mut c = make_ctx("bash", Some("git status && rm -rf /tmp/x"), None);
            c.cwd = ws.clone();
            c
        };
        assert_eq!(
            store.evaluate(&chained_ctx),
            Some(InspectionVerdict::Deny {
                reason: "Workspace permission rule forbids tool 'bash'".to_string(),
            })
        );
        let ps_store = PermissionStore::new(
            vec![rule("powershell", Some("Get-ChildItem"), None, PermissionAction::AlwaysAllow)],
            None,
        );
        let mut ps_ctx = make_ctx("powershell", Some("get-childitem -Force"), None);
        ps_ctx.cwd = ws.clone();
        assert_eq!(ps_store.evaluate(&ps_ctx), Some(InspectionVerdict::Allow));

        // 3. URL boundary & query matching (strict Allow vs permissive Deny).
        let url_store = PermissionStore::new(
            vec![
                rule("web_fetch", Some("https://example.com/api"), None, PermissionAction::AlwaysAllow),
                rule("web_fetch", Some("https://example.com/search?q=ok"), None, PermissionAction::AlwaysAllow),
                rule("web_fetch", Some("https://example.com/deny?k=1"), None, PermissionAction::NeverAllow),
            ],
            None,
        );
        assert_eq!(url_store.evaluate(&make_url_ctx("https://example.com/api/v1")), Some(InspectionVerdict::Allow));
        assert_eq!(url_store.evaluate(&make_url_ctx("https://example.com/api2")), None);
        assert_eq!(url_store.evaluate(&make_url_ctx("https://example.com/search?q=ok")), Some(InspectionVerdict::Allow));
        assert_eq!(url_store.evaluate(&make_url_ctx("https://example.com/search?q=ok&extra=1")), None);
        assert_eq!(
            url_store.evaluate(&make_url_ctx("https://example.com/deny?k=1&extra=2")),
            Some(InspectionVerdict::Deny {
                reason: "Permission rule forbids tool 'web_fetch'".to_string(),
            })
        );

        // 4. Unresolvable path/glob + junction/symlink escape.
        let make_link = |link: &Path, target: &Path| -> bool {
            #[cfg(unix)]
            {
                std::os::unix::fs::symlink(target, link).is_ok()
            }
            #[cfg(windows)]
            {
                std::process::Command::new("cmd")
                    .args(["/C", "mklink", "/J"])
                    .arg(link)
                    .arg(target)
                    .output()
                    .is_ok_and(|o| o.status.success())
            }
        };
        let esc_link = ws.join("src").join("esc");
        assert!(make_link(&esc_link, &outside));
        let outside_glob = format!(
            "{}/**",
            crate::settings::strip_windows_verbatim_prefix(&outside.to_string_lossy())
                .replace('\\', "/")
        );
        let path_store = PermissionStore::new(
            vec![
                rule("edit", None, Some("src/**"), PermissionAction::AlwaysAllow),
                rule("edit", None, Some(&outside_glob), PermissionAction::NeverAllow),
            ],
            None,
        );
        let mut missing_ctx = make_ctx("edit", None, Some("src/no_such_dir/new.rs"));
        missing_ctx.cwd = ws.clone();
        assert_eq!(
            path_store.evaluate(&missing_ctx),
            Some(InspectionVerdict::Allow),
            "non-existent child under resolvable src/ matches src/** Allow"
        );
        let mut unresolvable_ctx = make_ctx("edit", None, Some("src/esc/secret.txt"));
        unresolvable_ctx.cwd = ws.clone();
        assert_eq!(
            path_store.evaluate(&unresolvable_ctx),
            Some(InspectionVerdict::Deny {
                reason: "Permission rule forbids tool 'edit'".to_string(),
            }),
            "junction escape outside src/ must match target NeverAllow, not src/** Allow"
        );
        let ask_path_store = PermissionStore::new(
            vec![rule("edit", None, Some("src/**"), PermissionAction::AskBefore)],
            None,
        );
        let mut bad_ctx = make_ctx("edit", None, Some("Z:/__nonexistent_drive_path__/x.rs"));
        bad_ctx.cwd = ws.clone();
        assert!(matches!(
            ask_path_store.evaluate(&bad_ctx),
            Some(InspectionVerdict::RequireApproval { .. })
        ));

        // 5. Multi-target evaluation: Deny wins, AskBefore preserves preview, empty targets preserve preview.
        let multi_store = PermissionStore::new(
            vec![
                rule("edit", None, Some("src/**"), PermissionAction::AlwaysAllow),
                rule("edit", None, Some("real/**"), PermissionAction::AskBefore),
            ],
            None,
        );
        let base_edit = {
            let mut c = make_ctx("edit", None, Some("src/ok.rs"));
            c.cwd = ws.clone();
            c
        };
        let multi_ask = crate::tool_inspection::ExtractedTargets::Multi {
            targets: vec![
                crate::tool_inspection::ResolvedToolTarget {
                    binding_key: None,
                    display_label: "src/ok.rs".to_string(),
                    resolved: ws.join("src").join("ok.rs"),
                    resolved_utf8: ws.join("src").join("ok.rs").to_string_lossy().into_owned(),
                },
                crate::tool_inspection::ResolvedToolTarget {
                    binding_key: None,
                    display_label: "real/file.txt".to_string(),
                    resolved: real_dir.join("file.txt"),
                    resolved_utf8: real_dir.join("file.txt").to_string_lossy().into_owned(),
                },
            ],
            preview: Some("batch preview".to_string()),
            tx_id: None,
            single_approved_path: None,
        };
        assert_eq!(
            multi_store.evaluate_with_targets_for_mode(&base_edit, &multi_ask, false),
            Some(InspectionVerdict::RequireApproval {
                reason: "Permission rule requires approval for tool 'edit'".to_string(),
                preview: Some("batch preview".to_string()),
            })
        );
        let multi_deny = crate::tool_inspection::ExtractedTargets::Multi {
            targets: vec![
                crate::tool_inspection::ResolvedToolTarget {
                    binding_key: None,
                    display_label: "src/ok.rs".to_string(),
                    resolved: ws.join("src").join("ok.rs"),
                    resolved_utf8: ws.join("src").join("ok.rs").to_string_lossy().into_owned(),
                },
                crate::tool_inspection::ResolvedToolTarget {
                    binding_key: None,
                    display_label: "outside/secret.txt".to_string(),
                    resolved: outside.join("secret.txt"),
                    resolved_utf8: outside.join("secret.txt").to_string_lossy().into_owned(),
                },
            ],
            preview: Some("deny preview".to_string()),
            tx_id: None,
            single_approved_path: None,
        };
        assert_eq!(
            path_store.evaluate_with_targets_for_mode(&base_edit, &multi_deny, false),
            Some(InspectionVerdict::Deny {
                reason: "Permission rule forbids tool 'edit'".to_string(),
            })
        );
        let multi_empty = crate::tool_inspection::ExtractedTargets::Multi {
            targets: vec![],
            preview: Some("empty preview".to_string()),
            tx_id: None,
            single_approved_path: None,
        };
        let ask_all = PermissionStore::new(vec![rule("edit", None, None, PermissionAction::AskBefore)], None);
        assert_eq!(
            ask_all.evaluate_with_targets_for_mode(&base_edit, &multi_empty, false),
            Some(InspectionVerdict::RequireApproval {
                reason: "Permission rule requires approval for tool 'edit'".to_string(),
                preview: Some("empty preview".to_string()),
            })
        );

        // 6. Corrupt store fails closed with Deny.
        let bad_user = dir.path().join("corrupt.json");
        std::fs::write(&bad_user, "{not valid json").unwrap();
        let load_err = PermissionStore::load_from_paths(&bad_user, None).unwrap_err();
        let corrupt = PermissionStore::deny_all(Some(bad_user), format!("{load_err:#}"));
        match corrupt.evaluate(&base_edit) {
            Some(InspectionVerdict::Deny { reason }) => {
                assert!(reason.contains("Permissions store failed to load:"));
            }
            other => panic!("corrupt store must Deny, got {other:?}"),
        }
    }
}
