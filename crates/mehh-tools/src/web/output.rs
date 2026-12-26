//! Result formatting, head+tail truncation, and temp-file spill for web tools.

use std::fmt::Write as _;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

pub(crate) type FetchSpillSlot = Arc<Mutex<Option<PathBuf>>>;

use uuid::Uuid;

use super::types::SearchHit;

pub const FETCH_INLINE_MAX_CHARS: usize = 20_000;
pub const FETCH_HEAD_CHARS: usize = 15_000;
pub const FETCH_TAIL_CHARS: usize = 5_000;
pub const SEARCH_INLINE_MAX_CHARS: usize = 16_000;
pub const NO_SEARCH_RESULTS: &str = "No search results found. Please try a different query.";
const SPILL_MAX_AGE: std::time::Duration = std::time::Duration::from_secs(24 * 60 * 60);
const SPILL_MAX_FILES: usize = 200;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FormattedOutput {
    pub text: String,
    pub truncated: bool,
    pub spilled_path: Option<PathBuf>,
}

const UNRESPONSIVE_NOTE_MAX_NAMES: usize = 5;
const UNRESPONSIVE_NAME_MAX_CHARS: usize = 64;

/// Formats search hits into OpenCode-style Markdown blocks, capping inline length on UTF-8 char boundaries.
pub fn format_search_results(hits: &[SearchHit]) -> FormattedOutput {
    format_search_outcome(hits, &[], &[], &[])
}

/// Formats a full search outcome (answers, corrections, hits, and a capped
/// degraded-source note) under the shared [`SEARCH_INLINE_MAX_CHARS`] budget.
pub fn format_search_outcome(
    hits: &[SearchHit],
    answers: &[String],
    corrections: &[String],
    unresponsive: &[String],
) -> FormattedOutput {
    let clean_answers: Vec<&str> = answers
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect();
    let clean_corrections: Vec<&str> = corrections
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect();

    if hits.is_empty()
        && clean_answers.is_empty()
        && clean_corrections.is_empty()
        && unresponsive.is_empty()
    {
        return FormattedOutput {
            text: NO_SEARCH_RESULTS.to_string(),
            truncated: false,
            spilled_path: None,
        };
    }

    let degraded_note = if unresponsive.is_empty() {
        None
    } else {
        let shown: Vec<String> = unresponsive
            .iter()
            .take(UNRESPONSIVE_NOTE_MAX_NAMES)
            .map(|name| {
                let trimmed = name.trim();
                let mut clipped: String = trimmed.chars().take(UNRESPONSIVE_NAME_MAX_CHARS).collect();
                if trimmed.chars().count() > UNRESPONSIVE_NAME_MAX_CHARS {
                    clipped.push('…');
                }
                clipped
            })
            .collect();
        let extra = unresponsive.len().saturating_sub(shown.len());
        if extra > 0 {
            Some(format!(
                "Some sources unavailable: {} (+{extra} more)",
                shown.join(", ")
            ))
        } else {
            Some(format!("Some sources unavailable: {}", shown.join(", ")))
        }
    };

    let estimated_bytes: usize = hits
        .iter()
        .map(|h| {
            h.url.len()
                + h.title.as_deref().map_or(h.url.len(), str::len)
                + h.published.as_deref().map_or(0, |p| p.len() + 12)
                + h.content.as_deref().map_or(0, |c| c.len() + 4)
                + 16
        })
        .sum();
    let mut body = String::with_capacity(estimated_bytes + 128);
    if !clean_answers.is_empty() {
        body.push_str("## Answer\n\n");
        body.push_str(&clean_answers.join("\n\n"));
    }
    if !clean_corrections.is_empty() {
        if !body.is_empty() {
            body.push_str("\n\n");
        }
        body.push_str("Correction: ");
        body.push_str(&clean_corrections.join("; "));
    }
    if hits.is_empty() {
        if clean_answers.is_empty() {
            if !body.is_empty() {
                body.push_str("\n\n");
            }
            body.push_str(NO_SEARCH_RESULTS);
        }
    } else {
        for hit in hits {
            if !body.is_empty() {
                body.push_str("\n\n");
            }
            let title_raw = hit.title.as_deref().unwrap_or(&hit.url);
            let title = sanitize_markdown_link_label(title_raw);
            let url = sanitize_markdown_link_url(&hit.url);
            body.push_str("## [");
            body.push_str(&title);
            body.push_str("](");
            body.push_str(&url);
            body.push(')');
            if let Some(ref published) = hit.published {
                body.push_str("\nPublished: ");
                body.push_str(published);
            }
            if let Some(ref content) = hit.content {
                body.push_str("\n\n");
                body.push_str(content);
            }
        }
    }

    let suffix_len = degraded_note.as_ref().map_or(0, |n| n.chars().count() + 2);
    let body_chars = body.chars().count();
    if body_chars + suffix_len <= SEARCH_INLINE_MAX_CHARS {
        if let Some(ref note) = degraded_note {
            if !body.is_empty() {
                body.push_str("\n\n");
            }
            body.push_str(note);
        }
        return FormattedOutput {
            text: body,
            truncated: false,
            spilled_path: None,
        };
    }

    let total_chars = body_chars + suffix_len;
    let marker = format!(
        "\n\n[Search output truncated at {SEARCH_INLINE_MAX_CHARS} of {total_chars} chars]"
    );
    let reserve = suffix_len + marker.chars().count();
    let budget = SEARCH_INLINE_MAX_CHARS.saturating_sub(reserve);
    let cut = byte_index_at_char(body.as_str(), budget);
    body.truncate(cut);
    body.push_str(&marker);
    if let Some(ref note) = degraded_note {
        body.push_str("\n\n");
        body.push_str(note);
    }
    FormattedOutput {
        text: body,
        truncated: true,
        spilled_path: None,
    }
}

fn sanitize_markdown_link_label(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut prev_ws = false;
    for ch in raw.chars() {
        if matches!(ch, '\r' | '\n' | '\t') {
            if !prev_ws {
                out.push(' ');
                prev_ws = true;
            }
        } else {
            prev_ws = ch == ' ';
            if matches!(ch, '\\' | '[' | ']') {
                out.push('\\');
            }
            out.push(ch);
        }
    }
    out.trim().to_string()
}

fn sanitize_markdown_link_url(raw: &str) -> String {
    let trimmed = raw.trim();
    if !trimmed
        .bytes()
        .any(|b| b == b'(' || b == b')' || b <= b' ')
    {
        return trimmed.to_string();
    }
    let mut out = String::with_capacity(trimmed.len() + 8);
    for ch in trimmed.chars() {
        match ch {
            '(' => out.push_str("%28"),
            ')' => out.push_str("%29"),
            ' ' => out.push_str("%20"),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

fn format_truncated_fetch_output(
    content: &str,
    total_chars: usize,
    spilled_path: PathBuf,
) -> FormattedOutput {
    let head_end = byte_index_at_char(content, FETCH_HEAD_CHARS);
    let tail_start = byte_index_at_char_from_end(content, FETCH_TAIL_CHARS);
    let display_path = spilled_path.to_string_lossy().replace('\\', "/");

    let mut text = String::with_capacity(head_end + (content.len() - tail_start) + 256);
    text.push_str(&content[..head_end]);
    text.push_str("\n\n... [middle omitted] ...\n\n");
    text.push_str(&content[tail_start..]);
    let _ = write!(
        text,
        "\n\n[Output truncated: showing head and tail of {total_chars} chars. Full content saved to {display_path} — use read with offset/limit to inspect specific sections.]"
    );

    FormattedOutput {
        text,
        truncated: true,
        spilled_path: Some(spilled_path),
    }
}

/// Formats fetched page text; if over 20,000 chars, keeps 15k head + 5k tail and spills full UTF-8 to disk.
pub fn format_fetch_content(content: &str, extension: &str) -> Result<FormattedOutput, String> {
    if content.len() <= FETCH_INLINE_MAX_CHARS {
        return Ok(FormattedOutput {
            text: content.to_string(),
            truncated: false,
            spilled_path: None,
        });
    }
    let total_chars = content.chars().count();
    if total_chars <= FETCH_INLINE_MAX_CHARS {
        return Ok(FormattedOutput {
            text: content.to_string(),
            truncated: false,
            spilled_path: None,
        });
    }

    let spilled_path = write_spill_file(content, extension)?;
    Ok(format_truncated_fetch_output(
        content,
        total_chars,
        spilled_path,
    ))
}

const INTENT_EXTRACT_MIN_CHARS: usize = 8_000;
const INTENT_EXTRACT_MAX_CHARS: usize = 3_600;

/// Async fetch formatter with optional intent-focused passage extraction (`> 8,000` chars
/// for non-HTML outputs): always writes the full spill file to `spill_dir()` and returns
/// ~3–4 KB relevant passages when `intent` hits, falling back cleanly to `format_fetch_content`.
#[cfg(test)]
pub(crate) async fn format_fetch_content_with_intent_async(
    content: String,
    extension: String,
    intent: Option<String>,
    allow_intent_extract: bool,
) -> Result<FormattedOutput, String> {
    format_fetch_content_with_intent_and_url_async(
        content,
        extension,
        intent,
        allow_intent_extract,
        None,
    )
    .await
}

#[cfg(test)]
pub(crate) async fn format_fetch_content_with_intent_and_url_async(
    content: String,
    extension: String,
    intent: Option<String>,
    allow_intent_extract: bool,
    source_url: Option<&str>,
) -> Result<FormattedOutput, String> {
    format_fetch_content_with_options_async(
        content,
        extension,
        intent,
        None,
        None,
        allow_intent_extract,
        source_url,
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn format_fetch_content_with_options_async(
    content: String,
    extension: String,
    intent: Option<String>,
    section: Option<String>,
    lines: Option<String>,
    allow_intent_extract: bool,
    source_url: Option<&str>,
    spill: Option<FetchSpillSlot>,
) -> Result<FormattedOutput, String> {
    let source_url_owned = source_url.map(str::to_string);
    tokio::task::spawn_blocking(move || {
        format_fetch_content_with_options(
            content, extension, intent, section, lines, allow_intent_extract,
            source_url_owned.as_deref(), spill.as_ref(),
        )
    })
    .await
    .map_err(|e| format!("Failed joining web fetch format task: {e}"))?
}

#[allow(clippy::too_many_arguments)]
fn format_fetch_content_with_options(
    content: String,
    extension: String,
    intent: Option<String>,
    section: Option<String>,
    lines: Option<String>,
    allow_intent_extract: bool,
    source_url: Option<&str>,
    spill: Option<&FetchSpillSlot>,
) -> Result<FormattedOutput, String> {
    let intent_trimmed = intent
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let section_trimmed = section
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let lines_trimmed = lines
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    if let Some(ref line_spec) = lines_trimmed {
        let (start, end, sliced) = extract_line_range(&content, line_spec)?;
        let spilled_path = if content.len() > FETCH_INLINE_MAX_CHARS {
            Some(reuse_or_write_spill(&content, &extension, source_url, spill)?)
        } else {
            None
        };
        let spill_note = spilled_path
            .as_ref()
            .map(|p| format!(" | full saved to {}", p.to_string_lossy().replace('\\', "/")))
            .unwrap_or_default();
        return Ok(FormattedOutput {
            text: format!("[Lines {start}-{end}{spill_note}]\n\n{sliced}"),
            truncated: sliced.len() < content.len(),
            spilled_path,
        });
    }

    let mut missing_section_note: Option<String> = None;
    if let Some(ref sec_query) = section_trimmed {
        if let Some((start, end, sliced)) = extract_section_slice(&content, sec_query) {
            let spilled_path = if content.len() > FETCH_INLINE_MAX_CHARS {
                Some(reuse_or_write_spill(&content, &extension, source_url, spill)?)
            } else {
                None
            };
            let spill_note = spilled_path
                .as_ref()
                .map(|p| format!(" | full saved to {}", p.to_string_lossy().replace('\\', "/")))
                .unwrap_or_default();
            return Ok(FormattedOutput {
                text: format!(
                    "[Section \"{sec_query}\" (L{start}-L{end}){spill_note}]\n\n{sliced}"
                ),
                truncated: sliced.len() < content.len(),
                spilled_path,
            });
        }
        missing_section_note = Some(format!(
            "[Section \"{sec_query}\" not found; showing full page preview/map]"
        ));
    }

    if allow_intent_extract
        && intent_trimmed.is_none()
        && content.len() > INTENT_EXTRACT_MIN_CHARS
        && content.chars().count() > INTENT_EXTRACT_MIN_CHARS
    {
        if let Some(map_text) = build_structural_map(&content) {
            let mut formatted =
                format_fetch_content_with_url(content, &extension, source_url, spill)?;
            let prefix = match missing_section_note {
                Some(note) => format!("{note}\n\n{map_text}"),
                None => map_text,
            };
            formatted.text = format!("{prefix}\n\n{}", formatted.text);
            return Ok(formatted);
        }
    }

    let mut formatted = format_fetch_content_with_intent_inner(
        content,
        extension,
        intent_trimmed,
        allow_intent_extract,
        source_url,
        spill,
    )?;
    if let Some(note) = missing_section_note {
        formatted.text = format!("{note}\n\n{}", formatted.text);
    }
    Ok(formatted)
}

fn format_fetch_content_with_intent_inner(
    content: String,
    extension: String,
    intent_trimmed: Option<String>,
    allow_intent_extract: bool,
    source_url: Option<&str>,
    spill: Option<&FetchSpillSlot>,
) -> Result<FormattedOutput, String> {
    if allow_intent_extract {
        if let Some(intent_str) = intent_trimmed {
            if content.len() > INTENT_EXTRACT_MIN_CHARS
                && content.chars().count() > INTENT_EXTRACT_MIN_CHARS
            {
                let terms = crate::web::passages::tokenize_query_terms(&intent_str);
                if !terms.is_empty() {
                    if let Some(passages) =
                        crate::web::passages::extract_relevant_passages_scored(
                            &terms,
                            &content,
                            INTENT_EXTRACT_MAX_CHARS,
                        )
                        .filter(|p| p.matched_query)
                    {
                        let spilled_path =
                            reuse_or_write_spill(&content, &extension, source_url, spill)?;
                        let path_display = spilled_path.to_string_lossy().replace('\\', "/");
                        let body = format!(
                            "[Intent-filtered passages for \"{}\". Full content ({} bytes) saved to {}]\n\n{}",
                            intent_str,
                            content.len(),
                            path_display,
                            passages.text
                        );
                        return Ok(FormattedOutput {
                            text: body,
                            truncated: true,
                            spilled_path: Some(spilled_path),
                        });
                    }
                }
            }
        }
    }

    format_fetch_content_with_url(content, &extension, source_url, spill)
}

fn parse_markdown_heading(line: &str) -> Option<(usize, &str)> {
    let trimmed = line.trim_start();
    let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
    if !(1..=6).contains(&hashes) {
        return None;
    }
    let rest = &trimmed[hashes..];
    if !rest.starts_with(' ') && !rest.starts_with('\t') {
        return None;
    }
    let title = rest.trim();
    (!title.is_empty()).then_some((hashes, title))
}

pub(crate) fn build_structural_map(content: &str) -> Option<String> {
    let mut in_fence = false;
    let mut entries = Vec::new();
    let mut total_lines = 0usize;
    for (idx, line) in content.lines().enumerate() {
        total_lines = idx + 1;
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            continue;
        }
        if entries.len() < 40 {
            if let Some((level, title)) = parse_markdown_heading(line) {
                let prefix = "#".repeat(level);
                entries.push(format!("L{}: {prefix} {title}", idx + 1));
            }
        }
    }
    if entries.is_empty() {
        return None;
    }
    let body = entries.join("\n");
    let clipped = if body.len() > 2048 {
        mehh_ai::truncate_utf8_with_ellipsis(body, 2048)
    } else {
        body
    };
    Some(format!(
        "--- map (L1-L{total_lines}; drill down with `section` or `lines: \"A-B\"`) ---\n{clipped}"
    ))
}

pub(crate) fn extract_section_slice(
    content: &str,
    section_query: &str,
) -> Option<(usize, usize, String)> {
    let query_lower = section_query.trim().to_ascii_lowercase();
    if query_lower.is_empty() {
        return None;
    }
    let lines: Vec<&str> = content.lines().collect();
    let mut in_fence = false;
    let mut match_start: Option<(usize, usize)> = None;
    let mut match_end = lines.len();

    for (idx, line) in lines.iter().enumerate() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            continue;
        }
        if let Some((level, title)) = parse_markdown_heading(line) {
            if let Some((_, start_level)) = match_start {
                if level <= start_level {
                    match_end = idx;
                    break;
                }
            } else if title.to_ascii_lowercase().contains(&query_lower) {
                match_start = Some((idx, level));
            }
        }
    }

    let (start_idx, _) = match_start?;
    let mut joined = lines[start_idx..match_end].join("\n");
    if joined.chars().count() > FETCH_INLINE_MAX_CHARS {
        let cut = byte_index_at_char(&joined, FETCH_INLINE_MAX_CHARS);
        joined.truncate(cut);
        joined.push_str("\n... [section truncated]");
    }
    Some((start_idx + 1, match_end, joined))
}

pub(crate) fn extract_line_range(
    content: &str,
    spec: &str,
) -> Result<(usize, usize, String), String> {
    let trimmed = spec.trim();
    let (start, end) = if let Some((a, b)) = trimmed.split_once('-') {
        let s = a
            .trim()
            .parse::<usize>()
            .map_err(|_| format!("Invalid lines range '{spec}': expected 'start-end'"))?;
        let e = b
            .trim()
            .parse::<usize>()
            .map_err(|_| format!("Invalid lines range '{spec}': expected 'start-end'"))?;
        (s, e)
    } else {
        let s = trimmed
            .parse::<usize>()
            .map_err(|_| format!("Invalid lines range '{spec}': expected 'start-end' or 'line'"))?;
        (s, s)
    };
    if start == 0 || end < start {
        return Err(format!(
            "Invalid lines range '{spec}': expected 1-based inclusive range with start <= end"
        ));
    }
    let all_lines: Vec<&str> = content.lines().collect();
    if all_lines.is_empty() || start > all_lines.len() {
        return Err(format!(
            "Line range {start}-{end} is out of bounds (page has {} lines)",
            all_lines.len()
        ));
    }
    let clamped_end = end.min(all_lines.len());
    let mut joined = all_lines[start - 1..clamped_end].join("\n");
    if joined.chars().count() > FETCH_INLINE_MAX_CHARS {
        let cut = byte_index_at_char(&joined, FETCH_INLINE_MAX_CHARS);
        joined.truncate(cut);
        joined.push_str("\n... [line range truncated]");
    }
    Ok((start, clamped_end, joined))
}

fn format_fetch_content_with_url(
    content: String,
    extension: &str,
    source_url: Option<&str>,
    spill: Option<&FetchSpillSlot>,
) -> Result<FormattedOutput, String> {
    if content.len() <= FETCH_INLINE_MAX_CHARS {
        return Ok(FormattedOutput { text: content, truncated: false, spilled_path: None });
    }
    let total_chars = content.chars().count();
    if total_chars <= FETCH_INLINE_MAX_CHARS {
        return Ok(FormattedOutput { text: content, truncated: false, spilled_path: None });
    }
    let spilled_path = reuse_or_write_spill(&content, extension, source_url, spill)?;
    Ok(format_truncated_fetch_output(&content, total_chars, spilled_path))
}

use mehh_ai::{byte_index_at_char, byte_index_at_char_from_end};

/// Returns the canonical per-user directory used by `web_fetch` spill files.
pub fn spill_dir() -> PathBuf {
    #[cfg(unix)]
    {
        unix_spill_dir()
    }
    #[cfg(windows)]
    {
        windows_spill_dir()
    }
    #[cfg(not(any(unix, windows)))]
    {
        std::env::temp_dir().join("mehh-web-fetch")
    }
}

#[cfg(windows)]
fn windows_spill_dir() -> PathBuf {
    if let Some(local) = std::env::var_os("LOCALAPPDATA").filter(|s| !s.is_empty()) {
        return PathBuf::from(local).join("mehh").join("web-fetch");
    }
    std::env::temp_dir().join("mehh-web-fetch")
}

/// Creates `path` and any missing parent directories on Windows using restricted DACLs,
/// without modifying ACLs on directories that already exist.
#[cfg(windows)]
pub(crate) fn create_restricted_dir_recursive_windows(path: &std::path::Path) -> std::io::Result<()> {
    let mut missing = Vec::new();
    let mut cur = path;
    loop {
        match std::fs::symlink_metadata(cur) {
            Ok(_) => break,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                missing.push(cur);
                match cur.parent() {
                    Some(parent) if !parent.as_os_str().is_empty() && parent != cur => cur = parent,
                    _ => break,
                }
            }
            Err(e) => return Err(e),
        }
    }
    for dir in missing.into_iter().rev() {
        match mehh_sandbox::create_restricted_dir(dir) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

#[cfg(windows)]
fn verify_windows_web_spill_ancestors(dir: &std::path::Path) -> std::io::Result<()> {
    if let Some(root) = crate::session_spill::matching_profile_root(dir) {
        return crate::session_spill::verify_no_reparse_from_root(&root, dir);
    }
    use std::os::windows::fs::MetadataExt;
    for ancestor in dir.ancestors() {
        if ancestor.as_os_str().is_empty() {
            continue;
        }
        match std::fs::symlink_metadata(ancestor) {
            Ok(meta) if (meta.file_attributes() & 0x400) != 0 => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "Refusing reparse point in web fetch spill path",
                ));
            }
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

#[cfg(unix)]
fn unix_spill_dir() -> PathBuf {
    if let Some(runtime_dir) = std::env::var_os("XDG_RUNTIME_DIR").filter(|s| !s.is_empty()) {
        return PathBuf::from(runtime_dir).join("mehh-web-fetch");
    }
    if let Some(home) = std::env::var_os("HOME").filter(|s| !s.is_empty()) {
        return PathBuf::from(home)
            .join(".cache")
            .join("mehh")
            .join("web-fetch");
    }
    let user = std::env::var("USER")
        .or_else(|_| std::env::var("LOGNAME"))
        .unwrap_or_else(|_| std::process::id().to_string());
    let clean_user: String = user
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect();
    std::env::temp_dir().join(format!("mehh-web-fetch-{clean_user}"))
}

fn prune_spill_dir(dir: &std::path::Path, preserve: Option<&std::path::Path>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let now = std::time::SystemTime::now();
    let mut remaining: Vec<(PathBuf, std::time::SystemTime)> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if preserve.is_some_and(|p| {
            p == path || p.file_name() == Some(entry.file_name().as_os_str())
        }) {
            continue;
        }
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
        let modified = meta.modified().unwrap_or(now);
        if now.duration_since(modified).is_ok_and(|age| age > SPILL_MAX_AGE) {
            let _ = std::fs::remove_file(&path);
            continue;
        }
        remaining.push((path, modified));
    }

    let max_keep = SPILL_MAX_FILES.saturating_sub(1);
    if remaining.len() > max_keep {
        remaining.sort_by_key(|(_, modified)| *modified);
        let to_remove = remaining.len() - max_keep;
        for (path, _) in remaining.into_iter().take(to_remove) {
            let _ = std::fs::remove_file(&path);
        }
    }
}

fn spill_slug_from_url(url: &str) -> Option<String> {
    let parsed = reqwest::Url::parse(url).ok()?;
    let mut parts: Vec<&str> = Vec::new();
    if let Some(host) = parsed.host_str().filter(|h| !h.is_empty()) {
        parts.push(host);
    }
    if let Some(segs) = parsed.path_segments() {
        for seg in segs.filter(|s| !s.is_empty()) {
            parts.push(seg);
        }
    }
    if parts.is_empty() {
        return None;
    }
    let mut slug = String::with_capacity(48);
    for part in parts {
        if !slug.is_empty() && !slug.ends_with('-') && slug.len() < 48 {
            slug.push('-');
        }
        for ch in part.chars() {
            if slug.len() >= 48 {
                break;
            }
            if ch.is_ascii_alphanumeric() {
                slug.push(ch.to_ascii_lowercase());
            } else if !slug.is_empty() && !slug.ends_with('-') {
                slug.push('-');
            }
        }
        if slug.len() >= 48 {
            break;
        }
    }
    let trimmed = slug.trim_matches('-').to_string();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed)
    }
}

fn write_spill_file(content: &str, extension: &str) -> Result<PathBuf, String> {
    write_spill_file_with_url(content, extension, None)
}

fn reuse_or_write_spill(content: &str, extension: &str, source_url: Option<&str>, slot: Option<&FetchSpillSlot>) -> Result<PathBuf, String> {
    let Some(slot) = slot else { return write_spill_file_with_url(content, extension, source_url) };
    let mut cached = mehh_ai::lock_recover(slot);
    if let Some(path) = cached.as_ref() {
        let dir = spill_dir();
        if path.parent() == Some(dir.as_path()) {
            if let (Ok(dir_meta), Ok(file_meta)) = (std::fs::symlink_metadata(&dir), std::fs::symlink_metadata(path)) {
                let safe = dir_meta.is_dir() && file_meta.is_file() && !dir_meta.file_type().is_symlink() && !file_meta.file_type().is_symlink();
                #[cfg(unix)]
                let safe = {
                    use std::os::unix::fs::MetadataExt;
                    safe && dir_meta.mode() & 0o077 == 0 && file_meta.mode() & 0o077 == 0 && dir_meta.uid() == file_meta.uid()
                };
                #[cfg(windows)]
                let safe = {
                    use std::os::windows::fs::MetadataExt;
                    safe && dir_meta.file_attributes() & 0x400 == 0 && file_meta.file_attributes() & 0x400 == 0
                };
                if safe && file_meta.len() == content.len() as u64 {
                    use std::io::Read;
                    // The cached page is already in memory. Compare exact bytes,
                    // bounded even if another writer grows the file after stat.
                    let mut actual = Vec::with_capacity(content.len());
                    #[cfg(windows)]
                    let open_res = verify_windows_web_spill_ancestors(&dir)
                        .and_then(|()| mehh_sandbox::open_dir_nofollow(&dir))
                        .and_then(|dir_handle| mehh_sandbox::verify_private_dir_handle(&dir_handle))
                        .and_then(|()| mehh_sandbox::open_file_nofollow_read(path))
                        .and_then(|file| {
                            mehh_sandbox::verify_private_file_handle(&file)?;
                            Ok(file)
                        });
                    #[cfg(unix)]
                    let open_res = {
                        use std::os::unix::fs::OpenOptionsExt;
                        std::fs::OpenOptions::new()
                            .read(true)
                            .custom_flags(mehh_sandbox::o_nofollow_flag())
                            .open(path)
                            .and_then(|file| {
                                mehh_sandbox::verify_private_file_handle(&file)?;
                                Ok(file)
                            })
                    };
                    #[cfg(not(any(unix, windows)))]
                    let open_res = std::fs::File::open(path);
                    let matches = open_res
                        .and_then(|file| {
                            let opened = file.metadata()?;
                            #[cfg(unix)]
                            {
                                use std::os::unix::fs::MetadataExt;
                                if !opened.is_file()
                                    || opened.mode() & 0o077 != 0
                                    || opened.uid() != dir_meta.uid()
                                    || (opened.dev(), opened.ino())
                                        != (file_meta.dev(), file_meta.ino())
                                    || opened.len() != content.len() as u64
                                {
                                    return Ok(false);
                                }
                            }
                            #[cfg(windows)]
                            {
                                use std::os::windows::fs::MetadataExt;
                                if !opened.is_file()
                                    || opened.file_attributes() & 0x400 != 0
                                    || opened.len() != content.len() as u64
                                {
                                    return Ok(false);
                                }
                            }
                            #[cfg(not(any(unix, windows)))]
                            {
                                if !opened.is_file() || opened.len() != content.len() as u64 {
                                    return Ok(false);
                                }
                            }
                            file.take(content.len() as u64 + 1)
                                .read_to_end(&mut actual)?;
                            Ok(actual == content.as_bytes())
                        })
                        .unwrap_or(false);
                    if matches {
                        return Ok(path.clone());
                    }
                }
            }
        }
    }
    *cached = None;
    let path = write_spill_file_with_url(content, extension, source_url)?;
    *cached = Some(path.clone());
    Ok(path)
}

fn write_spill_file_with_url(
    content: &str,
    extension: &str,
    source_url: Option<&str>,
) -> Result<PathBuf, String> {
    let clean_ext: String = extension
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect();
    let ext = if clean_ext.is_empty() {
        "txt"
    } else {
        clean_ext.as_str()
    };
    let filename = match source_url.and_then(spill_slug_from_url) {
        Some(slug) => format!("{slug}-{}.{ext}", Uuid::new_v4()),
        None => format!("{}.{ext}", Uuid::new_v4()),
    };

    #[cfg(unix)]
    let path = {
        use std::io::Write;
        use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};

        let dir = spill_dir();
        if let Err(e) = std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)
        {
            if e.kind() != std::io::ErrorKind::AlreadyExists {
                return Err(format!("Failed creating web fetch spill directory: {e}"));
            }
        }
        let dir_meta = std::fs::symlink_metadata(&dir)
            .map_err(|e| format!("Failed inspecting web fetch spill directory: {e}"))?;
        if dir_meta.file_type().is_symlink() || !dir_meta.is_dir() {
            return Err("Refusing web fetch spill directory: not a regular directory".to_string());
        }
        if (dir_meta.mode() & 0o077) != 0 {
            return Err("Refusing web fetch spill directory with group/world permissions".to_string());
        }

        let path = dir.join(&filename);
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
            .map_err(|e| format!("Failed creating web fetch spill file: {e}"))?;
        let file_meta = file
            .metadata()
            .map_err(|e| format!("Failed reading spill file metadata: {e}"))?;
        if dir_meta.uid() != file_meta.uid() {
            drop(file);
            let _ = std::fs::remove_file(&path);
            return Err("Refusing web fetch spill directory owned by another user".to_string());
        }
        if let Err(e) = file.write_all(content.as_bytes()) {
            drop(file);
            let _ = std::fs::remove_file(&path);
            return Err(format!("Failed writing web fetch spill file: {e}"));
        }
        drop(file);
        prune_spill_dir(&dir, Some(&path));
        path
    };

    #[cfg(windows)]
    let path = {
        use std::io::Write;
        let dir = spill_dir();
        verify_windows_web_spill_ancestors(&dir)
            .map_err(|e| format!("Refusing web fetch spill directory: {e}"))?;
        if let Err(e) = std::fs::symlink_metadata(&dir) {
            if e.kind() == std::io::ErrorKind::NotFound {
                match create_restricted_dir_recursive_windows(&dir) {
                    Ok(()) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                    Err(e) => {
                        return Err(format!("Failed creating web fetch spill directory: {e}"))
                    }
                }
            } else {
                return Err(format!("Refusing web fetch spill directory: {e}"));
            }
        }
        verify_windows_web_spill_ancestors(&dir)
            .map_err(|e| format!("Refusing web fetch spill directory: {e}"))?;
        let dir_handle = mehh_sandbox::open_dir_nofollow(&dir)
            .map_err(|e| format!("Refusing web fetch spill directory: {e}"))?;
        mehh_sandbox::verify_private_dir_handle(&dir_handle)
            .map_err(|e| format!("Refusing web fetch spill directory: {e}"))?;

        let path = dir.join(&filename);
        let mut file = mehh_sandbox::create_restricted_file(&path)
            .map_err(|e| format!("Failed creating web fetch spill file: {e}"))?;
        if let Err(e) = file.write_all(content.as_bytes()) {
            drop(file);
            let _ = std::fs::remove_file(&path);
            return Err(format!("Failed writing web fetch spill file: {e}"));
        }
        drop(file);
        prune_spill_dir(&dir, Some(&path));
        path
    };

    #[cfg(not(any(unix, windows)))]
    let path = {
        use std::io::Write;
        let dir = spill_dir();
        std::fs::create_dir_all(&dir)
            .map_err(|e| format!("Failed creating web fetch spill directory: {e}"))?;
        let dir_meta = std::fs::symlink_metadata(&dir)
            .map_err(|e| format!("Failed inspecting web fetch spill directory: {e}"))?;
        if dir_meta.file_type().is_symlink() || !dir_meta.is_dir() {
            return Err("Refusing web fetch spill directory: not a regular directory".to_string());
        }
        prune_spill_dir(&dir, None);

        let path = dir.join(&filename);
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .map_err(|e| format!("Failed creating web fetch spill file: {e}"))?;
        if let Err(e) = file.write_all(content.as_bytes()) {
            drop(file);
            let _ = std::fs::remove_file(&path);
            return Err(format!("Failed writing web fetch spill file: {e}"));
        }
        path
    };

    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ReadTool;
    use mehh_agent::AgentTool;
    use mehh_ai::ToolResultContentBlock;
    use tokio_util::sync::CancellationToken;

    #[test]
    fn test_format_search_results_empty_and_markdown() {
        let empty = format_search_results(&[]);
        assert_eq!(empty.text, NO_SEARCH_RESULTS);
        assert!(!empty.truncated);

        let hits = vec![SearchHit {
            url: "https://docs.rs/reqwest".into(),
            title: Some("Reqwest".into()),
            published: Some("2026-01-01".into()),
            content: Some("ế".repeat(SEARCH_INLINE_MAX_CHARS + 200)),
        }];
        let out = format_search_results(&hits);
        assert!(out.truncated);
        assert!(out.text.starts_with("## [Reqwest](https://docs.rs/reqwest)\nPublished: 2026-01-01"));
        assert!(out.text.contains("Search output truncated at 16000"));

        let oversized = format_search_outcome(
            &hits,
            &["Direct answer".to_string()],
            &["did you mean".to_string()],
            &["a".to_string(), "b".to_string()],
        );
        assert!(oversized.truncated);
        assert!(oversized.text.chars().count() <= SEARCH_INLINE_MAX_CHARS);
        assert!(oversized.text.starts_with("## Answer\n\nDirect answer"));
        assert!(oversized.text.contains("Correction: did you mean"));
        assert!(oversized.text.contains("Some sources unavailable: a, b"));
    }

    #[tokio::test]
    async fn test_format_fetch_content_head_tail_and_spill() {
        let head_line = format!("{}\n", "đ".repeat(96)); // 97 chars, 193 bytes
        let mid_line = format!("{}\n", "á".repeat(96)); // 97 chars, 193 bytes
        let tail_line = format!("{}\n", "\u{1F680}".repeat(96)); // 97 chars, 385 bytes
        let full = format!(
            "{}{}{}",
            head_line.repeat(155),
            mid_line.repeat(105),
            tail_line.repeat(55)
        );
        assert_eq!(full.chars().count(), 30_555);

        let formatted = format_fetch_content(&full, "md").unwrap();
        assert!(formatted.truncated);
        let spilled = formatted.spilled_path.clone().unwrap();
        assert!(formatted.text.starts_with(&head_line));
        assert!(formatted.text.contains("Full content saved to"));
        assert!(formatted.text.contains(&tail_line));
        assert_eq!(std::fs::read_to_string(&spilled).unwrap(), full);

        let parent_dir = spilled.parent().unwrap().to_path_buf();
        let file_name = spilled.file_name().unwrap().to_string_lossy().to_string();
        let read_tool = ReadTool::new(parent_dir);
        let mut params = serde_json::Map::new();
        params.insert("path".into(), serde_json::json!(file_name));
        params.insert("limit".into(), serde_json::json!(400));

        let res = read_tool
            .execute("tc_read", params, CancellationToken::new(), None)
            .await
            .unwrap();
        let read_back = match &res.content[0] {
            ToolResultContentBlock::Text(t) => t.text.clone(),
            _ => panic!("expected text"),
        };
        assert!(read_back.contains(head_line.trim_end()));
        assert!(read_back.contains(mid_line.trim_end()));
        assert!(read_back.contains(tail_line.trim_end()));
        let _ = std::fs::remove_file(spilled);
    }

    #[tokio::test]
    async fn test_intent_extract_spills_full_page_and_returns_compact_passages() {
        let mut md = String::new();
        for i in 0..120 {
            md.push_str(&format!(
                "## Section {i}\nUnrelated boilerplate paragraph number {i} discussing general web navigation and cookies.\n\n"
            ));
        }
        md.push_str("## Tokyon Configuration Guide\nTo configure `max_keepalive_connections` and `tokio::time::sleep` timeouts cleanly, pass explicit timeout durations.\n\n");
        assert!(md.chars().count() > 8_000);

        let out = format_fetch_content_with_intent_async(
            md.clone(),
            "md".to_string(),
            Some("tokio sleep timeouts".to_string()),
            true,
        )
        .await
        .unwrap();
        assert!(out.truncated);
        let spilled = out.spilled_path.clone().unwrap();
        assert!(spilled.starts_with(spill_dir()));
        assert!(out.text.len() < md.len() / 2, "expected huge reduction: {}", out.text.len());
        assert!(out.text.contains("tokio::time::sleep"), "{}", out.text);
        let _ = std::fs::remove_file(spilled);

        // When allow_intent_extract is false (e.g. Html), must skip intent filtering.
        let small_html = format!("<html><body><p>tokio sleep timeouts</p>{}</body></html>", "x".repeat(8_500));
        let html_out = format_fetch_content_with_intent_async(
            small_html.clone(),
            "html".to_string(),
            Some("tokio sleep timeouts".to_string()),
            false,
        )
        .await
        .unwrap();
        assert!(!html_out.truncated);
        assert_eq!(html_out.text, small_html);
    }

    #[test]
    fn test_prune_spill_dir_caps_file_count() {
        let dir = crate::TempTestDir::new("spill_prune");
        for i in 0..(SPILL_MAX_FILES + 15) {
            std::fs::write(dir.path().join(format!("spill_{i:04}.txt")), "x").unwrap();
        }
        prune_spill_dir(dir.path(), None);
        let remaining = std::fs::read_dir(dir.path()).unwrap().count();
        assert!(
            remaining < SPILL_MAX_FILES,
            "expected < {SPILL_MAX_FILES} files after prune, got {remaining}"
        );
    }

    #[test]
    fn test_prune_spill_dir_preserves_target_with_identical_mtime() {
        let dir = crate::TempTestDir::new("spill_preserve");
        let newest = dir.path().join("0000_newest.txt");
        std::fs::write(&newest, "keep").unwrap();
        for i in 0..(SPILL_MAX_FILES + 15) {
            std::fs::write(dir.path().join(format!("spill_{i:04}.txt")), "x").unwrap();
        }
        prune_spill_dir(dir.path(), Some(&newest));
        assert!(
            newest.exists(),
            "preserved spill file must never be pruned even with identical mtime"
        );
        let remaining = std::fs::read_dir(dir.path()).unwrap().count();
        assert!(
            remaining <= SPILL_MAX_FILES,
            "expected <= {SPILL_MAX_FILES} total files including preserved, got {remaining}"
        );
    }

    #[test]
    fn sanitize_markdown_link_label_escapes_trailing_backslash() {
        assert_eq!(sanitize_markdown_link_label("foo\\"), "foo\\\\");
        assert_eq!(sanitize_markdown_link_label("[a]\\"), "\\[a\\]\\\\");
    }

    #[tokio::test]
    async fn format_fetch_content_with_intent_falls_back_when_matched_query_is_false() {
        let content = "Rust lifetime elision borrows slices safely.\n\n".repeat(260);
        assert!(content.len() > 10_000 && content.len() < FETCH_INLINE_MAX_CHARS);
        let out = format_fetch_content_with_intent_async(
            content.clone(),
            "md".to_string(),
            Some("kubernetes ingress controller".to_string()),
            true,
        )
        .await
        .unwrap();
        assert!(
            !out.truncated && out.spilled_path.is_none(),
            "non-matching intent on <20KB page must fall back inline instead of spilling: {:?}",
            out
        );
        assert!(
            !out.text.contains("[Intent-filtered passages"),
            "non-matching intent must not label unrelated passages as intent-filtered: {}",
            out.text
        );
        assert_eq!(out.text, content);
    }

    #[tokio::test]
    async fn format_fetch_content_uses_semantic_url_slug_and_strips_query_userinfo() {
        let large_md = format!(
            "# Guide\n\n{}",
            "Rust async runtime details line.\n\n".repeat(900)
        );
        assert!(large_md.len() > FETCH_INLINE_MAX_CHARS);

        let dirty_url = "https://user:secret_pass@docs.rs:8443/tokio/latest/tokio/time/fn.sleep.html?token=SECRET_TOK&foo=bar#frag_secret";

        // Intent miss fallback (>20KB) should still spill using sanitized host+path slug only.
        let out_miss = format_fetch_content_with_intent_and_url_async(
            large_md.clone(),
            "md".to_string(),
            Some("unrelated kubernetes ingress".to_string()),
            true,
            Some(dirty_url),
        )
        .await
        .unwrap();
        let spilled_miss = out_miss.spilled_path.clone().expect("must spill large miss");
        let name_miss = spilled_miss.file_name().unwrap().to_string_lossy().to_string();
        let _ = std::fs::remove_file(&spilled_miss);
        assert!(name_miss.contains("docs-rs"), "got: {name_miss}");
        assert!(name_miss.contains("tokio"), "got: {name_miss}");
        assert!(!name_miss.contains("secret_pass"), "leaked userinfo: {name_miss}");
        assert!(!name_miss.contains("SECRET_TOK"), "leaked query: {name_miss}");
        assert!(!name_miss.contains("frag_secret"), "leaked fragment: {name_miss}");

        // Intent match (>20KB) should also spill using sanitized slug.
        let out_hit = format_fetch_content_with_intent_and_url_async(
            large_md,
            "md".to_string(),
            Some("async runtime".to_string()),
            true,
            Some(dirty_url),
        )
        .await
        .unwrap();
        let spilled_hit = out_hit.spilled_path.clone().expect("must spill large hit");
        let name_hit = spilled_hit.file_name().unwrap().to_string_lossy().to_string();
        let _ = std::fs::remove_file(&spilled_hit);
        assert!(name_hit.contains("docs-rs"), "got: {name_hit}");
    }

    #[test]
    fn extract_line_range_rejects_out_of_bounds_start() {
        let err = extract_line_range("one\ntwo\nthree", "100-120").unwrap_err();
        assert!(err.contains("out of bounds"), "got: {err}");
        let empty_err = extract_line_range("", "1-5").unwrap_err();
        assert!(empty_err.contains("out of bounds"), "got: {empty_err}");
    }
}
