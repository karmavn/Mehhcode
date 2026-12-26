use std::sync::Arc;

use globset::GlobBuilder;

use crate::tool_inspection::{InspectionVerdict, ToolInspectionContext};

use super::normalize::{
    canonical_rule_paths, canonical_rule_paths_from_resolved, canonical_url_prefix_len,
    contains_shell_operator, expand_rule_glob_for_eval, glob_specificity_len,
    is_non_compound_path_prefix, is_path_bearing_tool, normalize_path_prefix_for_match,
    normalize_shell_whitespace_preserving_quotes, path_matches_prefix, url_matches_prefix,
    RuleSpecificity,
};
use super::{PermissionAction, PermissionRule, PermissionStore};

const MAX_GLOB_CACHE_ENTRIES: usize = 512;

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
}
