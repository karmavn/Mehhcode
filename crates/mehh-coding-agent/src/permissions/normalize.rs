use std::path::Path;

use crate::tool_inspection::ToolInspectionContext;

use super::PermissionRule;

pub(super) fn glob_specificity_len(pattern: &str) -> usize {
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

pub(super) type RuleSpecificity = (bool, bool, bool, usize, u8);

pub(super) fn is_path_bearing_tool(tool_name: &str) -> bool {
    matches!(
        tool_name.to_ascii_lowercase().as_str(),
        "read" | "write" | "edit" | "undo_edit" | "apply_patch" | "ls" | "find" | "grep" | "analyze"
    )
}

pub(super) fn contains_shell_operator(s: &str) -> bool {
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

pub(super) fn has_explicit_path_prefix(trimmed: &str) -> bool {
    trimmed.starts_with('/')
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
            && matches!(trimmed.as_bytes()[2], b'/' | b'\\'))
}

pub(super) fn is_non_compound_path_prefix(prefix: &str) -> bool {
    let trimmed = prefix.trim();
    has_explicit_path_prefix(trimmed) && !contains_shell_operator(trimmed)
}

/// `\` is a path separator only on Windows; on Unix it is a valid filename
/// character and must not be conflated with `/`.
fn slashify(s: &str) -> String {
    if cfg!(windows) {
        s.replace('\\', "/")
    } else {
        s.to_string()
    }
}

/// Escapes glob metacharacters in a resolved static path prefix so directory names
/// containing `[`, `]`, `*`, `?`, `{`, `}` stay literal when joined with a glob suffix.
pub fn escape_glob_literal(s: &str) -> String {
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

fn split_static_for_mode(input: &str, escape_for_glob: bool) -> (&str, &str) {
    if escape_for_glob {
        split_static_and_glob_suffix(input)
    } else {
        (input, "")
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
        let (static_part, suffix) = split_static_for_mode(input, escape_for_glob);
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
        let (static_part, suffix) = split_static_for_mode(input, escape_for_glob);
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
        let (static_part, suffix) = split_static_for_mode(input, escape_for_glob);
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

pub(super) fn expand_rule_glob_for_eval(raw: &str, cwd: &Path) -> Option<String> {
    expand_rule_path_with_mode(raw, cwd, true)
}

pub(super) fn normalize_path_prefix_for_match(raw: &str, cwd: &Path) -> Option<String> {
    let expanded = expand_rule_path_for_eval(raw, cwd)?;
    let stripped = crate::settings::strip_windows_verbatim_prefix(expanded.trim());
    let mut norm = slashify(&stripped);
    while norm.len() > 1 && norm.ends_with('/') {
        if norm.len() == 3 && norm.as_bytes()[1] == b':' {
            break;
        }
        norm.pop();
    }
    (!norm.is_empty()).then_some(norm)
}

/// Specificity length for a path `arg_prefix`, measured in cwd-relative terms
/// when the expanded prefix lies under `cwd`. Without this, `"./src"` (expanded
/// to an absolute path) would outrank the narrower bare-relative `"src/secrets"`
/// purely because the cwd prefix inflates its length.
pub(super) fn path_prefix_specificity_len(raw: &str, cwd: &Path) -> usize {
    let Some(norm) = normalize_path_prefix_for_match(raw, cwd) else {
        return raw.trim().len();
    };
    if let Some(cwd_path) = crate::tool_inspection::resolve_existing_path(cwd, "") {
        let cwd_norm = slashify(
            &crate::settings::strip_windows_verbatim_prefix(&cwd_path.to_string_lossy()),
        );
        let cwd_norm = cwd_norm.trim_end_matches('/');
        let (n, c) = if cfg!(windows) {
            (norm.to_ascii_lowercase(), cwd_norm.to_ascii_lowercase())
        } else {
            (norm.clone(), cwd_norm.to_string())
        };
        if n == c {
            return 0;
        }
        if let Some(rel) = n.strip_prefix(&c).and_then(|rest| rest.strip_prefix('/')) {
            return rel.len();
        }
    }
    norm.len()
}

pub(super) fn path_matches_prefix(candidate: &str, raw_prefix: &str, cwd: &Path) -> bool {
    let Some(norm_pfx) = normalize_path_prefix_for_match(raw_prefix, cwd) else {
        return false;
    };
    let norm_cand_raw = slashify(&crate::settings::strip_windows_verbatim_prefix(candidate));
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
pub(super) fn canonical_rule_paths_from_resolved(resolved: &Path, cwd: &Path) -> Vec<String> {
    let resolved_text = resolved.to_string_lossy();
    let stripped_resolved = crate::settings::strip_windows_verbatim_prefix(&resolved_text);
    let absolute = slashify(&stripped_resolved);

    let cwd_text = cwd.to_string_lossy();
    let stripped_cwd = crate::settings::strip_windows_verbatim_prefix(&cwd_text);

    let mut candidates = vec![absolute.clone()];
    if let Ok(relative) =
        Path::new(stripped_resolved.as_ref()).strip_prefix(Path::new(stripped_cwd.as_ref()))
    {
        candidates.push(slashify(&relative.to_string_lossy()));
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
pub(super) fn canonical_rule_paths(ctx: &ToolInspectionContext, raw: &str) -> Option<Vec<String>> {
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

pub(super) fn normalize_shell_whitespace_preserving_quotes(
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
                    if c == '"' || (c == '\'' && dialect != mehh_execpolicy::ShellDialect::Cmd) {
                        quote = Some(c);
                    }
                    out.push(c);
                }
            }
        }
    }
    out
}

/// Lexically normalizes a path `arg_prefix` for scope comparison: `./src`,
/// `src/` and `src` all become `src`, and interior `.`/`..` segments resolve
/// without touching the filesystem.
fn normalize_path_prefix_lexical(pfx: &str) -> String {
    let slash = slashify(pfx);
    let is_abs = slash.starts_with('/');
    let mut segs: Vec<&str> = Vec::new();
    for seg in slash.split('/') {
        match seg {
            "" | "." => continue,
            ".." => match segs.last().copied() {
                Some("..") | None if !is_abs => segs.push(seg),
                Some(_) => {
                    segs.pop();
                }
                None => {}
            },
            _ => segs.push(seg),
        }
    }
    let joined = segs.join("/");
    let out = if is_abs {
        format!("/{joined}")
    } else if joined.is_empty() {
        ".".to_string()
    } else {
        joined
    };
    if cfg!(windows) {
        out.to_ascii_lowercase()
    } else {
        out
    }
}

pub(super) fn normalize_rule_arg_prefix(tool_name: &str, pfx: &str) -> String {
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
                    .map(|(k, v)| {
                        format!(
                            "{}={}",
                            mehh_ai::http_safety::percent_encode(&k),
                            mehh_ai::http_safety::percent_encode(&v)
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("&");
                format!("?{joined}")
            };
            return format!("{}://{}{}{}{}", u.scheme(), host, port, canonical_path, query);
        }
    }
    if is_path_bearing_tool(tool_name) {
        return normalize_path_prefix_lexical(trimmed);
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

pub(super) fn rules_have_same_scope(a: &PermissionRule, b: &PermissionRule) -> bool {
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

pub(super) fn canonical_url_prefix_len(raw: &str) -> usize {
    normalize_rule_arg_prefix("web_fetch", raw).len()
}

pub(super) fn url_matches_prefix(
    raw_url: &str,
    raw_prefix: &str,
    strict_allow_query: bool,
) -> bool {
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
