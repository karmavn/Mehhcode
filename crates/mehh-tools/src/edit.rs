use std::borrow::Cow;
use std::path::PathBuf;
use std::sync::Arc;
use async_trait::async_trait;
use mehh_agent::{AgentTool, AgentToolResult, AgentToolUpdateCallback, ToolExecutionMode};
use mehh_ai::{TextContent, ToolResultContentBlock};
use serde_json::json;
use tokio_util::sync::CancellationToken;

use crate::core::context::{self, PathPolicy};
use crate::core::fs::{atomic_write_checked, read_file_bounded, MAX_DIFF_INPUT_BYTES};
use crate::core::output::truncate_head;
use crate::core::text::{
    apply_replacements_to_original, closest_line_hint, format_anchored_line, line_hash_tag,
    looks_like_echoed_anchors, normalize_crlf_cow, parse_line_anchor, split_bom,
    split_lines_with_offsets, LineSpan, MatchedReplacement,
};
use crate::undo_edit::{EditUndoStore, UNDO_UNAVAILABLE_WARNING};

const MAX_DIFF_BYTES: usize = 64 * 1024;
const MAX_EDIT_FILE_BYTES: u64 = 50 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct EditTool {
    pub cwd: PathBuf,
    pub path_policy: PathPolicy,
    pub undo_store: Option<Arc<EditUndoStore>>,
    pub sandbox_config: Option<crate::SharedSandboxConfig>,
}

impl EditTool {
    pub fn new(cwd: PathBuf) -> Self {
        Self {
            cwd,
            path_policy: PathPolicy::Unrestricted,
            undo_store: None,
            sandbox_config: None,
        }
    }

    pub fn with_undo_store(mut self, undo_store: Arc<EditUndoStore>) -> Self {
        self.undo_store = Some(undo_store);
        self
    }

    pub fn with_path_policy(mut self, policy: PathPolicy) -> Self {
        self.path_policy = policy;
        self
    }

    pub fn with_sandbox_config(mut self, sandbox_config: crate::SharedSandboxConfig) -> Self {
        self.sandbox_config = Some(sandbox_config);
        self
    }
}

#[derive(Debug, Clone)]
struct SingleEdit {
    old_text: Option<String>,
    new_text: String,
    start_anchor: Option<String>,
    end_anchor: Option<String>,
}

#[derive(Debug, Clone)]
struct MatchedEdit {
    index: usize,
    span: MatchedReplacement,
}

fn required_string<'a>(
    value: &'a serde_json::Value,
    aliases: &[&str],
    label: &str,
) -> Result<&'a str, String> {
    optional_item_string(value, aliases, label)?
        .ok_or_else(|| format!("Missing required parameter '{label}'"))
}

fn optional_item_string<'a>(
    value: &'a serde_json::Value,
    aliases: &[&str],
    label: &str,
) -> Result<Option<&'a str>, String> {
    for key in aliases {
        if let Some(v) = value.get(*key).filter(|v| !v.is_null()) {
            let s = v
                .as_str()
                .ok_or_else(|| format!("{label} must be a string"))?;
            return Ok(Some(s));
        }
    }
    Ok(None)
}

fn optional_string_alias<'a>(
    value: &'a serde_json::Map<String, serde_json::Value>,
    aliases: &[&str],
    label: &str,
) -> Result<Option<&'a str>, String> {
    for key in aliases {
        if let Some(v) = value.get(*key).filter(|v| !v.is_null()) {
            let s = v
                .as_str()
                .ok_or_else(|| format!("{label} must be a string"))?;
            return Ok(Some(s));
        }
    }
    Ok(None)
}

const OLD_TEXT_ALIASES: &[&str] = &["oldText", "old_text", "old_string"];
const NEW_TEXT_ALIASES: &[&str] = &["newText", "new_text", "new_string"];
const START_ANCHOR_ALIASES: &[&str] = &["startAnchor", "start_anchor"];
const END_ANCHOR_ALIASES: &[&str] = &["endAnchor", "end_anchor"];

fn has_non_empty_top_level_field(
    params: &serde_json::Map<String, serde_json::Value>,
    aliases: &[&str],
) -> bool {
    aliases.iter().any(|key| {
        params
            .get(*key)
            .filter(|v| !v.is_null())
            .is_some_and(|v| v.as_str().is_none_or(|s| !s.is_empty()))
    })
}

/// Returns true if `params` includes any edit payload field (`edits`, `oldText`,
/// `newText`, `startAnchor`, `endAnchor`, or their accepted aliases).
pub fn has_edit_payload(params: &serde_json::Map<String, serde_json::Value>) -> bool {
    params.contains_key("edits")
        || OLD_TEXT_ALIASES.iter().any(|k| params.contains_key(*k))
        || NEW_TEXT_ALIASES.iter().any(|k| params.contains_key(*k))
        || START_ANCHOR_ALIASES.iter().any(|k| params.contains_key(*k))
        || END_ANCHOR_ALIASES.iter().any(|k| params.contains_key(*k))
}

/// Validates `edit` tool parameters without touching the filesystem.
pub fn validate_edit_params(
    params: &serde_json::Map<String, serde_json::Value>,
) -> Result<(), String> {
    if !params.get("path").is_some_and(|v| v.is_string()) {
        return Err("Missing required parameter 'path'".to_string());
    }
    parse_edits(params).map(|_| ())
}

fn parse_edits(params: &serde_json::Map<String, serde_json::Value>) -> Result<Vec<SingleEdit>, String> {
    let mut edits = Vec::new();

    if let Some(edits_val) = params.get("edits").filter(|v| !v.is_null()) {
        let owned_items: Vec<serde_json::Value>;
        let items: &[serde_json::Value] = if let Some(arr) = edits_val.as_array() {
            arr.as_slice()
        } else if let Some(s) = edits_val.as_str() {
            owned_items = serde_json::from_str(s)
                .map_err(|e| format!("Failed to parse 'edits' JSON string: {e}"))?;
            &owned_items
        } else {
            return Err("Parameter 'edits' must be an array or a JSON string".to_string());
        };

        for (i, item) in items.iter().enumerate() {
            if !item.is_object() {
                return Err(format!("edits[{i}] must be an object"));
            }
            let old_text = optional_item_string(
                item,
                OLD_TEXT_ALIASES,
                &format!("edits[{i}].oldText"),
            )?
            .map(str::to_string);
            let new_text = required_string(
                item,
                NEW_TEXT_ALIASES,
                &format!("edits[{i}].newText"),
            )?
            .to_string();
            let start_anchor = optional_item_string(
                item,
                START_ANCHOR_ALIASES,
                &format!("edits[{i}].startAnchor"),
            )?
            .map(str::to_string);
            let end_anchor = optional_item_string(
                item,
                END_ANCHOR_ALIASES,
                &format!("edits[{i}].endAnchor"),
            )?
            .map(str::to_string);
            edits.push(SingleEdit {
                old_text,
                new_text,
                start_anchor,
                end_anchor,
            });
        }
    }

    let old = optional_string_alias(params, OLD_TEXT_ALIASES, "oldText")?;
    let new = optional_string_alias(params, NEW_TEXT_ALIASES, "newText")?;
    let start_anchor = optional_string_alias(params, START_ANCHOR_ALIASES, "startAnchor")?;
    let end_anchor = optional_string_alias(params, END_ANCHOR_ALIASES, "endAnchor")?;

    if !edits.is_empty() {
        // Ignore exact empty-string placeholders emitted by structured-output
        // models alongside `edits`, while still rejecting any non-empty
        // (including whitespace-only) or non-string conflicting top-level field
        // across all aliases.
        if has_non_empty_top_level_field(params, OLD_TEXT_ALIASES)
            || has_non_empty_top_level_field(params, NEW_TEXT_ALIASES)
            || has_non_empty_top_level_field(params, START_ANCHOR_ALIASES)
            || has_non_empty_top_level_field(params, END_ANCHOR_ALIASES)
        {
            return Err(
                "Cannot combine non-empty 'edits' array with top-level 'oldText'/'newText'/'startAnchor'/'endAnchor'"
                    .to_string(),
            );
        }
    } else if let Some(new_str) = new {
        edits.push(SingleEdit {
            old_text: old.map(str::to_string),
            new_text: new_str.to_string(),
            start_anchor: start_anchor.map(str::to_string),
            end_anchor: end_anchor.map(str::to_string),
        });
    } else if old.is_some() || start_anchor.is_some() || end_anchor.is_some() {
        return Err(
            "Single edit requires 'newText' along with 'oldText' or 'startAnchor'".to_string(),
        );
    }

    if edits.is_empty() {
        return Err(
            "Edit tool requires either 'edits' array or 'newText' with 'oldText' or 'startAnchor' parameters."
                .to_string(),
        );
    }

    for (i, edit) in edits.iter().enumerate() {
        if edit.end_anchor.is_some() && edit.start_anchor.is_none() {
            return Err(format!("edits[{i}].endAnchor requires startAnchor."));
        }
        if edit.old_text.as_deref().is_none_or(str::is_empty) && edit.start_anchor.is_none() {
            return Err(format!(
                "edits[{i}] requires non-empty oldText or startAnchor."
            ));
        }
    }

    Ok(edits)
}

use crate::file_mutation_queue::with_file_mutation_queue_key;

fn find_fuzzy_matches(content: &str, old_norm: &str) -> Vec<(usize, usize)> {
    let content_lines = split_lines_with_offsets(content);
    find_fuzzy_matches_in_lines(&content_lines, old_norm)
}

fn find_fuzzy_matches_in_lines(content_lines: &[LineSpan<'_>], old_norm: &str) -> Vec<(usize, usize)> {
    let had_trailing_nl = old_norm.ends_with('\n');
    let pat_body = if had_trailing_nl {
        &old_norm[..old_norm.len() - 1]
    } else {
        old_norm
    };
    let pat_lines: Vec<&str> = pat_body
        .split('\n')
        .map(|l| l.trim_end_matches([' ', '\t']))
        .collect();

    let mut matches = Vec::new();
    if pat_lines.is_empty() {
        return matches;
    }

    if pat_lines.len() == 1 && !had_trailing_nl {
        let pat = pat_lines[0];
        if pat.is_empty() {
            return matches;
        }
        let pat_trimmed_ws = pat.len() < pat_body.len();
        for span in content_lines {
            let trimmed = span.text.trim_end_matches([' ', '\t']);
            for (rel_idx, _) in trimmed.match_indices(pat) {
                if pat_trimmed_ws && rel_idx + pat.len() != trimmed.len() {
                    continue;
                }
                let abs_start = span.start + rel_idx;
                let abs_end = if rel_idx + pat.len() == trimmed.len() {
                    // Consume trailing whitespace on that line when matching up to line end
                    span.end_excl_nl
                } else {
                    abs_start + pat.len()
                };
                matches.push((abs_start, abs_end));
            }
        }
        return matches;
    }

    if pat_lines.len() > content_lines.len() {
        return matches;
    }

    for r in 0..=content_lines.len() - pat_lines.len() {
        let last_span = &content_lines[r + pat_lines.len() - 1];
        if had_trailing_nl && !last_span.has_nl {
            continue;
        }
        let all_match = pat_lines.iter().enumerate().all(|(k, pat_line)| {
            let trimmed = content_lines[r + k].text.trim_end_matches([' ', '\t']);
            trimmed == *pat_line
        });
        if all_match {
            let start = content_lines[r].start;
            let end = if had_trailing_nl {
                last_span.end_incl_nl
            } else {
                last_span.end_excl_nl
            };
            matches.push((start, end));
        }
    }
    matches
}

fn anchored_context_window(lines: &[LineSpan<'_>], center_line_1based: usize) -> String {
    if lines.is_empty() {
        return "(file is empty)".to_string();
    }
    let center_idx = center_line_1based.saturating_sub(1).min(lines.len() - 1);
    let lo = center_idx.saturating_sub(3);
    let hi = (center_idx + 4).min(lines.len());
    lines[lo..hi]
        .iter()
        .enumerate()
        .map(|(offset, span)| {
            let tag = line_hash_tag(span.text);
            let clipped: String = span.text.chars().take(200).collect();
            format_anchored_line(lo + offset + 1, tag, &clipped)
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[allow(clippy::too_many_arguments)]
fn resolve_anchored_range(
    normalized_content: &str,
    lines: &[LineSpan<'_>],
    start_anchor_str: &str,
    end_anchor_opt: Option<&str>,
    old_norm_opt: Option<&str>,
    new_norm: String,
    edit_idx: usize,
    path_str: &str,
) -> Result<(usize, usize, String), String> {
    let (start_line, start_tag) = parse_line_anchor(start_anchor_str).ok_or_else(|| {
        format!(
            "Invalid edits[{edit_idx}].startAnchor '{start_anchor_str}': expected `{{line}}#{{tag}}` from ReadTool output."
        )
    })?;
    let (end_line, end_tag) = match end_anchor_opt {
        Some(raw) => parse_line_anchor(raw).ok_or_else(|| {
            format!(
                "Invalid edits[{edit_idx}].endAnchor '{raw}': expected `{{line}}#{{tag}}` from ReadTool output."
            )
        })?,
        None => (start_line, start_tag),
    };

    if lines.is_empty() {
        return Err(format!(
            "Cannot apply anchored edit edits[{edit_idx}] to empty file {path_str}."
        ));
    }
    if start_line > end_line {
        return Err(format!(
            "Invalid anchored range in edits[{edit_idx}] for {path_str}: startAnchor line {start_line} > endAnchor line {end_line}."
        ));
    }
    if end_line > lines.len() {
        let win = anchored_context_window(lines, lines.len());
        return Err(format!(
            "Anchored range {start_line}..={end_line} in edits[{edit_idx}] exceeds {path_str} line count ({} lines). Current tail:\n{win}",
            lines.len()
        ));
    }

    let actual_start_tag = line_hash_tag(lines[start_line - 1].text);
    if actual_start_tag != start_tag {
        let win = anchored_context_window(lines, start_line);
        return Err(format!(
            "Stale startAnchor `{start_anchor_str}` in edits[{edit_idx}] for {path_str} (expected {}, file changed). Current context:\n{win}",
            format_anchored_line(start_line, actual_start_tag, lines[start_line - 1].text)
        ));
    }
    let actual_end_tag = line_hash_tag(lines[end_line - 1].text);
    if actual_end_tag != end_tag {
        let win = anchored_context_window(lines, end_line);
        return Err(format!(
            "Stale endAnchor `{}` in edits[{edit_idx}] for {path_str} (expected {}, file changed). Current context:\n{win}",
            end_anchor_opt.unwrap_or(start_anchor_str),
            format_anchored_line(end_line, actual_end_tag, lines[end_line - 1].text)
        ));
    }

    let range_start = lines[start_line - 1].start;
    let end_span = &lines[end_line - 1];
    if let Some(old_norm) = old_norm_opt.filter(|s| !s.is_empty()) {
        let search_end = if old_norm.ends_with('\n') {
            end_span.end_incl_nl
        } else {
            end_span.end_excl_nl
        };
        let sub = &normalized_content[range_start..search_end];
        let exact: Vec<(usize, usize)> = sub
            .match_indices(old_norm)
            .map(|(s, _)| (range_start + s, range_start + s + old_norm.len()))
            .collect();
        if exact.len() == 1 {
            return Ok((exact[0].0, exact[0].1, new_norm));
        }
        if exact.len() > 1 {
            return Err(format!(
                "Found {} exact matches of oldText inside anchored range {start_line}..={end_line} of {path_str}.",
                exact.len()
            ));
        }
        let fuzzy = find_fuzzy_matches(sub, old_norm);
        if fuzzy.len() == 1 {
            return Ok((range_start + fuzzy[0].0, range_start + fuzzy[0].1, new_norm));
        }
        let win = anchored_context_window(lines, start_line);
        return Err(format!(
            "oldText in edits[{edit_idx}] did not match inside anchored range {start_line}..={end_line} of {path_str}. Current context:\n{win}"
        ));
    }

    // Whole anchored line-range replacement/deletion (when oldText was omitted).
    if new_norm.is_empty() {
        // Delete whole lines cleanly (including trailing newline when present,
        // or preceding newline if deleting the final newline-less line after line 1).
        if end_span.has_nl || start_line == 1 {
            Ok((range_start, end_span.end_incl_nl, new_norm))
        } else {
            Ok((lines[start_line - 2].end_excl_nl, end_span.end_excl_nl, new_norm))
        }
    } else {
        let mut replacement = new_norm;
        if end_span.has_nl && replacement.ends_with('\n') {
            replacement.pop();
        }
        Ok((range_start, end_span.end_excl_nl, replacement))
    }
}

/// Leading whitespace analysis returning `(indent_char_if_any, count, rest)` while
/// rejecting lines whose leading indentation mixes spaces and tabs.
fn analyze_line_indent(line: &str) -> Option<(Option<char>, usize, &str)> {
    let bytes = line.as_bytes();
    let mut spaces = 0usize;
    let mut tabs = 0usize;
    let mut idx = 0usize;
    while idx < bytes.len() {
        match bytes[idx] {
            b' ' => spaces += 1,
            b'\t' => tabs += 1,
            _ => break,
        }
        idx += 1;
    }
    if spaces > 0 && tabs > 0 {
        return None;
    }
    let ch = if spaces > 0 {
        Some(' ')
    } else if tabs > 0 {
        Some('\t')
    } else {
        None
    };
    Some((ch, idx, &line[idx..]))
}

fn reindent_new_text(new_norm: &str, delta: isize, indent_char: char) -> String {
    if delta == 0 {
        return new_norm.to_string();
    }
    let had_trailing_nl = new_norm.ends_with('\n');
    let body = if had_trailing_nl {
        &new_norm[..new_norm.len() - 1]
    } else {
        new_norm
    };
    let mut out = String::with_capacity(new_norm.len() + 32);
    for (idx, line) in body.split('\n').enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        if line.trim().is_empty() {
            out.push_str(line);
            continue;
        }
        if delta > 0 {
            for _ in 0..(delta as usize) {
                out.push(indent_char);
            }
            out.push_str(line);
        } else {
            let mut to_strip = (-delta) as usize;
            let bytes = line.as_bytes();
            let mut skip = 0usize;
            while skip < bytes.len() && to_strip > 0 && bytes[skip] == indent_char as u8 {
                skip += 1;
                to_strip -= 1;
            }
            out.push_str(&line[skip..]);
        }
    }
    if had_trailing_nl {
        out.push('\n');
    }
    out
}

/// Tier 3 fallback: matches multi-line (>= 2 non-empty lines) blocks differing only
/// by a uniform leading indentation shift without mixed tabs/spaces, when unique.
fn find_uniform_indent_unique_match(
    content_lines: &[LineSpan<'_>],
    old_norm: &str,
    new_norm: &str,
    edit_idx: usize,
    path_str: &str,
) -> Result<Option<(usize, usize, String)>, String> {
    let had_trailing_nl = old_norm.ends_with('\n');
    let pat_body = if had_trailing_nl {
        &old_norm[..old_norm.len() - 1]
    } else {
        old_norm
    };
    let pat_lines: Vec<&str> = pat_body.split('\n').collect();
    if pat_lines.len() < 2 {
        return Ok(None);
    }
    let non_empty_pat_count = pat_lines.iter().filter(|l| !l.trim().is_empty()).count();
    if non_empty_pat_count < 2 {
        return Ok(None);
    }

    // Parse pattern line indents and reject mixed tab/space patterns.
    let mut pat_parsed = Vec::with_capacity(pat_lines.len());
    let mut pat_indent_char: Option<char> = None;
    for &pl in &pat_lines {
        if pl.trim().is_empty() {
            pat_parsed.push((None, 0usize, ""));
            continue;
        }
        let Some((ch_opt, len, rest)) = analyze_line_indent(pl) else {
            return Ok(None);
        };
        if let Some(ch) = ch_opt {
            if pat_indent_char.is_some_and(|prev| prev != ch) {
                return Ok(None);
            }
            pat_indent_char = Some(ch);
        }
        pat_parsed.push((ch_opt, len, rest.trim_end_matches([' ', '\t'])));
    }

    if pat_lines.len() > content_lines.len() {
        return Ok(None);
    }

    let mut matches: Vec<(usize, usize, usize, isize, char)> = Vec::new();
    for r in 0..=content_lines.len() - pat_lines.len() {
        let last_span = &content_lines[r + pat_lines.len() - 1];
        if had_trailing_nl && !last_span.has_nl {
            continue;
        }
        let mut window_delta: Option<isize> = None;
        let mut window_char: Option<char> = pat_indent_char;
        let mut ok = true;

        for (k, &(_pat_ch, pat_len, pat_trimmed_rest)) in pat_parsed.iter().enumerate() {
            let file_line = content_lines[r + k].text.trim_end_matches([' ', '\t']);
            if pat_lines[k].trim().is_empty() {
                if !file_line.trim().is_empty() {
                    ok = false;
                    break;
                }
                continue;
            }
            let Some((file_ch_opt, file_len, file_rest)) = analyze_line_indent(file_line) else {
                ok = false;
                break;
            };
            if file_rest != pat_trimmed_rest {
                ok = false;
                break;
            }
            if let Some(fch) = file_ch_opt {
                if window_char.is_some_and(|wch| wch != fch) {
                    ok = false;
                    break;
                }
                window_char = Some(fch);
            }
            let delta = file_len as isize - pat_len as isize;
            match window_delta {
                Some(prev) if prev != delta => {
                    ok = false;
                    break;
                }
                None => window_delta = Some(delta),
                _ => {}
            }
        }

        if ok {
            if let Some(delta) = window_delta {
                let start = content_lines[r].start;
                let end = if had_trailing_nl {
                    last_span.end_incl_nl
                } else {
                    last_span.end_excl_nl
                };
                matches.push((r + 1, start, end, delta, window_char.unwrap_or(' ')));
            }
        }
    }

    match matches.len() {
        0 => Ok(None),
        1 => {
            let (_, start, end, delta, indent_ch) = matches[0];
            Ok(Some((start, end, reindent_new_text(new_norm, delta, indent_ch))))
        }
        n => Err(format!(
            "Found {n} uniform-indent matches for edits[{edit_idx}] in {path_str} (lines {}). Provide more context or startAnchor/endAnchor to disambiguate.",
            matches.iter().map(|m| m.0.to_string()).collect::<Vec<_>>().join(", ")
        )),
    }
}

#[async_trait]
impl AgentTool for EditTool {
    fn name(&self) -> &str {
        "edit"
    }

    fn description(&self) -> &str {
        "Edit a file by replacing unique text (3-tier match: exact, trailing-whitespace, or uniform-indent multi-line fallback) or using `ReadTool` hash anchors (`startAnchor`/`endAnchor`). Read the target range first, keep `oldText` minimal yet unique (or anchor-bounded), batch multiple edits to the same file into one `edits` call, and never echo `N#xx|` prefixes into oldText or newText."
    }

    fn parameters(&self) -> serde_json::Value {
        json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "Path to the file to edit (relative or absolute)"
                },
                "oldText": {
                    "type": "string",
                    "description": "Exact text to replace (optional when using startAnchor)"
                },
                "newText": {
                    "type": "string",
                    "description": "Replacement text (for single edit)"
                },
                "startAnchor": {
                    "type": "string",
                    "description": "Optional ReadTool anchor (`{line}#{tag}`) for start of replacement range"
                },
                "endAnchor": {
                    "type": "string",
                    "description": "Optional ReadTool anchor (`{line}#{tag}`) for inclusive end of range (defaults to startAnchor)"
                },
                "edits": {
                    "type": "array",
                    "description": "List of targeted replacements",
                    "items": {
                        "type": "object",
                        "properties": {
                            "oldText": {
                                "type": "string",
                                "description": "Exact text to replace (optional when startAnchor is provided)"
                            },
                            "newText": {
                                "type": "string",
                                "description": "Replacement text"
                            },
                            "startAnchor": {
                                "type": "string",
                                "description": "Optional ReadTool anchor (`{line}#{tag}`) for start of range"
                            },
                            "endAnchor": {
                                "type": "string",
                                "description": "Optional ReadTool anchor (`{line}#{tag}`) for end of range"
                            }
                        },
                        "required": ["newText"]
                    }
                }
            },
            "required": ["path"]
        })
    }

    fn execution_mode(&self) -> ToolExecutionMode {
        ToolExecutionMode::Sequential
    }

    fn input_examples(&self) -> Vec<serde_json::Value> {
        vec![
            json!({
                "path": "src/lib.rs",
                "oldText": "let x = 1;",
                "newText": "let x = 2;"
            }),
            json!({
                "path": "src/lib.rs",
                "startAnchor": "12#ab",
                "endAnchor": "14#cd",
                "newText": "return Ok(value);"
            }),
        ]
    }

    fn is_read_only(&self) -> Option<bool> {
        Some(false)
    }

    async fn execute(
        &self,
        _tool_call_id: &str,
        params: serde_json::Map<String, serde_json::Value>,
        cancel: CancellationToken,
        _on_update: Option<AgentToolUpdateCallback>,
    ) -> Result<AgentToolResult, String> {
        if cancel.is_cancelled() {
            return Err("Tool execution cancelled".to_string());
        }

        let path_str = params
            .get("path")
            .and_then(|v| v.as_str())
            .ok_or_else(|| "Missing required parameter 'path'".to_string())?;

        let edits = parse_edits(&params)?;

        let effective_policy = context::effective_write_path_policy(
            &self.cwd,
            &self.path_policy,
            self.sandbox_config.as_ref(),
        )?;
        let full_path = context::resolve_path(&self.cwd, &effective_policy, path_str)?;
        // Bound to the path the security inspector approved, not to whatever
        // the path happens to resolve to now.
        let inspected_target = crate::core::fs::inspected_target(&params, &full_path).await;
        // The requested path passed policy, but a dangling symlink can resolve
        // to a target outside the allowed roots. Validate the target itself.
        effective_policy.validate(&inspected_target)?;
        let undo_store = self.undo_store.clone();
        let cancel_inner = cancel.clone();
        let queue_target = inspected_target.clone();
        with_file_mutation_queue_key(&queue_target, |queue_key| async move {
            // The queue await may have been waiting while the caller cancelled.
            if cancel_inner.is_cancelled() {
                return Err("Tool execution cancelled".to_string());
            }
            let current_target = crate::core::fs::resolve_write_target_checked(&full_path).await?;
            if !crate::core::fs::targets_match(&current_target, &inspected_target) {
                return Err(format!(
                    "Refusing to edit {}: target changed since it was inspected",
                    path_str
                ));
            }
            let meta = match tokio::fs::metadata(&full_path).await {
                Ok(m) => m,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    return Err(format!("File not found: {}", path_str));
                }
                Err(e) => return Err(format!("Failed to stat {}: {}", path_str, e)),
            };
            if meta.is_dir() {
                return Err(format!("Path is a directory: {}", path_str));
            }
            if !meta.file_type().is_file() {
                return Err(format!("Path is not a regular file: {}", path_str));
            }
            if meta.len() > MAX_EDIT_FILE_BYTES {
                return Err(format!(
                    "File {} is too large to edit ({} bytes exceeds {} byte limit)",
                    path_str,
                    meta.len(),
                    MAX_EDIT_FILE_BYTES
                ));
            }

            let raw_bytes = match read_file_bounded(&full_path, MAX_EDIT_FILE_BYTES)
                .await
                .map_err(|e| format!("Failed to read {}: {}", path_str, e))?
            {
                Some(b) => b,
                None => {
                    return Err(format!(
                        "File {} is too large to edit (exceeds {} byte limit)",
                        path_str, MAX_EDIT_FILE_BYTES
                    ));
                }
            };

            let undo_bytes = if undo_store.is_some()
                && raw_bytes.len() <= crate::undo_edit::MAX_SNAPSHOT_BYTES
            {
                Some(raw_bytes.clone())
            } else {
                None
            };

            let raw_content = String::from_utf8(raw_bytes)
                .map_err(|e| format!("File {} is not valid UTF-8: {}", path_str, e))?;

            let (bom, content) = split_bom(&raw_content);
            let normalized_content = normalize_crlf_cow(content);
            let content_is_lf = matches!(normalized_content, Cow::Borrowed(_));

            let mut matched_edits: Vec<MatchedEdit> = Vec::with_capacity(edits.len());
            let mut content_lines_cache: Option<Vec<LineSpan<'_>>> = None;

            for (i, edit) in edits.iter().enumerate() {
                let old_norm_opt = edit.old_text.as_deref().map(normalize_crlf_cow);
                let mut new_norm = normalize_crlf_cow(&edit.new_text).into_owned();

                if looks_like_echoed_anchors(&new_norm, &normalized_content) {
                    return Err(format!(
                        "edits[{i}].newText in {path_str} appears to contain echoed ReadTool line-hash prefixes (`N#xx|...`). Strip the `N#xx|` prefixes before editing."
                    ));
                }
                if let Some(ref old_norm) = old_norm_opt {
                    if looks_like_echoed_anchors(old_norm.as_ref(), &normalized_content) {
                        return Err(format!(
                            "edits[{i}].oldText in {path_str} appears to contain echoed ReadTool line-hash prefixes (`N#xx|...`). Strip `N#xx|` prefixes or pass startAnchor/endAnchor instead."
                        ));
                    }
                }

                let (start, end) = if let Some(ref start_anchor) = edit.start_anchor {
                    let lines = content_lines_cache
                        .get_or_insert_with(|| split_lines_with_offsets(&normalized_content));
                    let (s, e, resolved_new) = resolve_anchored_range(
                        &normalized_content,
                        lines,
                        start_anchor,
                        edit.end_anchor.as_deref(),
                        old_norm_opt.as_deref(),
                        new_norm,
                        i,
                        path_str,
                    )?;
                    new_norm = resolved_new;
                    (s, e)
                } else {
                    let old_norm = old_norm_opt.as_deref().unwrap_or("");
                    let mut exact_count = 0usize;
                    let mut first_exact = (0usize, 0usize);
                    for (m_start, _) in normalized_content.match_indices(old_norm) {
                        if exact_count == 0 {
                            first_exact = (m_start, m_start + old_norm.len());
                        }
                        exact_count += 1;
                    }

                    if exact_count == 1 {
                        first_exact
                    } else if exact_count > 1 {
                        return Err(format!(
                            "Found {} occurrences of edits[{}] in {}. Each oldText must be unique. Please provide more context or startAnchor/endAnchor.",
                            exact_count, i, path_str
                        ));
                    } else {
                        let lines = content_lines_cache
                            .get_or_insert_with(|| split_lines_with_offsets(&normalized_content));
                        let fuzzy_matches = find_fuzzy_matches_in_lines(lines, old_norm);
                        if fuzzy_matches.len() == 1 {
                            fuzzy_matches[0]
                        } else if fuzzy_matches.len() > 1 {
                            return Err(format!(
                                "Found {} fuzzy matches for edits[{}] in {}. Each oldText must be unique. Please provide more context or startAnchor/endAnchor.",
                                fuzzy_matches.len(), i, path_str
                            ));
                        } else if let Some((s, e, reindented_new)) = find_uniform_indent_unique_match(
                            lines,
                            old_norm,
                            &new_norm,
                            i,
                            path_str,
                        )? {
                            new_norm = reindented_new;
                            (s, e)
                        } else {
                            let hint = closest_line_hint(&normalized_content, old_norm)
                                .map(|h| format!("\n{h}"))
                                .unwrap_or_default();
                            return Err(format!(
                                "Could not find edits[{}] in {}. The oldText must match exact, trailing-whitespace-normalized, or unique uniform-indent text (or use startAnchor/endAnchor).{hint}",
                                i, path_str
                            ));
                        }
                    }
                };

                matched_edits.push(MatchedEdit {
                    index: i,
                    span: MatchedReplacement {
                        start,
                        end,
                        new_text: new_norm,
                    },
                });
            }

            matched_edits.sort_by_key(|m| (m.span.start, m.span.end));
            for i in 1..matched_edits.len() {
                let prev = &matched_edits[i - 1];
                let curr = &matched_edits[i];
                if prev.span.end > curr.span.start || prev.span.start == curr.span.start {
                    return Err(format!(
                        "edits[{}] and edits[{}] overlap in {}. Merge them into one edit or target disjoint regions.",
                        prev.index, curr.index, path_str
                    ));
                }
            }

            let replacements: Vec<MatchedReplacement> =
                matched_edits.into_iter().map(|m| m.span).collect();

            if replacements
                .iter()
                .all(|m| &normalized_content[m.start..m.end] == m.new_text.as_str())
            {
                return Err(format!(
                    "No changes made to {}. Replacement produced identical content.",
                    path_str
                ));
            }

            let final_body = if content_is_lf {
                let mut new_normalized = String::with_capacity(normalized_content.len());
                let mut last_idx = 0;
                for m in &replacements {
                    new_normalized.push_str(&normalized_content[last_idx..m.start]);
                    new_normalized.push_str(&m.new_text);
                    last_idx = m.end;
                }
                new_normalized.push_str(&normalized_content[last_idx..]);
                new_normalized
            } else {
                apply_replacements_to_original(content, &replacements)?
            };
            if final_body == content {
                return Err(format!(
                    "No changes made to {}. Replacement produced identical content.",
                    path_str
                ));
            }
            let final_content = if bom.is_empty() {
                final_body
            } else {
                let mut s = String::with_capacity(bom.len() + final_body.len());
                s.push_str(bom);
                s.push_str(&final_body);
                s
            };

            if cancel_inner.is_cancelled() {
                return Err("Tool execution cancelled".to_string());
            }

            atomic_write_checked(&full_path, &inspected_target, final_content.as_bytes()).await?;

            // Record undo history only after the write actually succeeded;
            // otherwise a failed write would leave a phantom snapshot.
            let mut undo_unavailable = false;
            if let Some(ref store) = undo_store {
                if let Some(bytes) = undo_bytes {
                    let post_hash = mehh_ai::sha256_bytes(final_content.as_bytes());
                    if !store.push_single_file_tx_with_permissions(
                        queue_key.clone(),
                        full_path.clone(),
                        inspected_target.clone(),
                        Some(bytes),
                        post_hash,
                        format!("edit {path_str}"),
                        Some(meta.permissions()),
                    ) {
                        undo_unavailable = true;
                    }
                } else {
                    undo_unavailable = true;
                }
                if undo_unavailable {
                    store.invalidate_file_with_key(&queue_key);
                }
            }

            let path_header = path_str.to_string();
            let diff = if raw_content.len() > MAX_DIFF_INPUT_BYTES
                || final_content.len() > MAX_DIFF_INPUT_BYTES
            {
                "(diff omitted: file exceeds 4 MiB diff limit)".to_string()
            } else {
                tokio::task::spawn_blocking(move || {
                    let raw_diff = similar::TextDiff::from_lines(&raw_content, &final_content)
                        .unified_diff()
                        .context_radius(3)
                        .header(&path_header, &path_header)
                        .to_string();
                    truncate_head(&raw_diff, MAX_DIFF_BYTES, "\n... [diff truncated]")
                })
                .await
                .map_err(|e| format!("Edit diff task failed: {e}"))?
            };

            let warning = if undo_unavailable {
                format!("\n\n{}", UNDO_UNAVAILABLE_WARNING)
            } else {
                String::new()
            };

            let display_path = context::display_relative_path(&full_path, &self.cwd);
            let details = json!({
                "diff": diff,
                "path": display_path,
            });

            Ok(AgentToolResult {
                content: vec![ToolResultContentBlock::Text(TextContent {
                    text: format!("Successfully edited {}.\n\n{}{}", path_str, diff, warning),
                    text_signature: None,
                })],
                details: Some(details),
                ..Default::default()
            })
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn b6_edit_anchors() {
        let dir = crate::TempTestDir::new("edit_anchor_examples");
        let tool = EditTool::new(dir.path().to_path_buf());
        let examples = tool.input_examples();
        let ex = &examples[1];
        for (key, line) in [("startAnchor", 12), ("endAnchor", 14)] {
            assert_eq!(crate::core::text::parse_line_anchor(ex[key].as_str().unwrap()).unwrap().0, line);
        }
    }

    #[tokio::test]
    async fn test_edit_tier2_fuzzy_trailing_whitespace_and_crlf() {
        let dir = crate::TempTestDir::new("edit_tier2");
        let file = dir.path().join("sample.rs");
        std::fs::write(&file, "fn a() {   \r\n    let x = 1;  \r\n}\r\n").unwrap();

        let tool = EditTool::new(dir.path().to_path_buf());
        let params = json!({
            "path": "sample.rs",
            "oldText": "fn a() {\n    let x = 1;\n}",
            "newText": "fn a() {\n    let x = 2;\n}"
        })
        .as_object()
        .unwrap()
        .clone();

        tool.execute("tc", params, CancellationToken::new(), None)
            .await
            .unwrap();
        let updated = std::fs::read_to_string(&file).unwrap();
        assert_eq!(updated, "fn a() {\r\n    let x = 2;\r\n}\r\n");
    }

    #[tokio::test]
    async fn test_edit_rejects_ambiguous_fuzzy_match_and_provides_hint_on_miss() {
        let dir = crate::TempTestDir::new("edit_ambig");
        let file = dir.path().join("dup.txt");
        std::fs::write(&file, "let value = 1;  \nlet value = 1;\n").unwrap();

        let tool = EditTool::new(dir.path().to_path_buf());
        let dup_params = json!({
            "path": "dup.txt",
            "oldText": "let value = 1;",
            "newText": "let value = 2;"
        })
        .as_object()
        .unwrap()
        .clone();
        let err_dup = tool
            .execute("tc1", dup_params, CancellationToken::new(), None)
            .await
            .unwrap_err();
        assert!(err_dup.contains("2"));

        std::fs::write(&file, "fn compute_total(items: &[i32]) -> i32 {\n    0\n}\n").unwrap();
        let miss_params = json!({
            "path": "dup.txt",
            "oldText": "fn compute_total(items: &[i64]) -> i64 {",
            "newText": "fn compute_total() {"
        })
        .as_object()
        .unwrap()
        .clone();
        let err_miss = tool
            .execute("tc2", miss_params, CancellationToken::new(), None)
            .await
            .unwrap_err();
        assert!(err_miss.contains("Closest match near line 1"));
    }

    #[tokio::test]
    async fn concurrent_edits_on_same_file_do_not_clobber() {
        let temp_dir = crate::TempTestDir::new("concurrent_edits");
        let file = temp_dir.path().join("concurrent.txt");
        std::fs::write(&file, "SECTION_A_START\nalpha\nSECTION_A_END\nSECTION_B_START\nbeta\nSECTION_B_END\n").unwrap();

        let tool = EditTool::new(temp_dir.path().to_path_buf());
        let tool_a = tool.clone();
        let tool_b = tool.clone();

        let task_a = tokio::spawn(async move {
            let params = serde_json::json!({
                "path": "concurrent.txt",
                "oldText": "alpha",
                "newText": "ALPHA_EDITED"
            })
            .as_object()
            .unwrap()
            .clone();
            tool_a.execute("tc_a", params, CancellationToken::new(), None).await
        });

        let task_b = tokio::spawn(async move {
            let params = serde_json::json!({
                "path": "concurrent.txt",
                "oldText": "beta",
                "newText": "BETA_EDITED"
            })
            .as_object()
            .unwrap()
            .clone();
            tool_b.execute("tc_b", params, CancellationToken::new(), None).await
        });

        let (res_a, res_b) = tokio::join!(task_a, task_b);
        assert!(res_a.unwrap().is_ok());
        assert!(res_b.unwrap().is_ok());

        let final_content = std::fs::read_to_string(&file).unwrap();
        assert!(final_content.contains("ALPHA_EDITED"));
        assert!(final_content.contains("BETA_EDITED"));
    }

    #[tokio::test]
    async fn edit_oversized_file_warns_that_undo_is_unavailable() {
        let dir = crate::TempTestDir::new("edit_oversized");
        let file = dir.path().join("huge.txt");
        // Snapshot cap is 4 MiB; make the original file larger than that so
        // push_snapshot cannot record it.
        let mut content = "fn keep() {}\n".to_string();
        content.push_str(&"x".repeat(5 * 1024 * 1024));
        content.push_str("\nUNIQUE_TARGET old\n");
        std::fs::write(&file, content.as_bytes()).unwrap();

        let undo_store = Arc::new(EditUndoStore::new());
        let tool = EditTool::new(dir.path().to_path_buf()).with_undo_store(undo_store.clone());
        let params = json!({
            "path": "huge.txt",
            "oldText": "UNIQUE_TARGET old",
            "newText": "UNIQUE_TARGET new"
        })
        .as_object()
        .unwrap()
        .clone();

        let res = tool
            .execute("tc_edit", params, CancellationToken::new(), None)
            .await
            .unwrap();
        let text = match &res.content[0] {
            ToolResultContentBlock::Text(t) => t.text.clone(),
            _ => panic!("expected text"),
        };
        assert!(
            text.contains("undo") && text.contains("unavailable"),
            "edit of an oversized file must warn that undo is unavailable, got: {}",
            &text[..text.len().min(200)]
        );

        // No snapshot was recorded, so undo_edit cannot revert the change.
        let undo = crate::UndoEditTool::new(dir.path().to_path_buf(), undo_store);
        let mut undo_params = serde_json::Map::new();
        undo_params.insert("path".to_string(), serde_json::json!("huge.txt"));
        let undo_err = undo
            .execute("tc_undo", undo_params, CancellationToken::new(), None)
            .await
            .unwrap_err();
        let lower = undo_err.to_lowercase();
        assert!(
            lower.contains("undo") && lower.contains("unavailable"),
            "undo_edit must say undo is unavailable, got: {}",
            undo_err
        );
        assert!(
            !undo_err.contains("No previous edit history found"),
            "undo_edit must not report the old cryptic message, got: {}",
            undo_err
        );
    }

    #[test]
    fn apply_replacements_preserves_lf_on_rust_lifetime_line_followed_by_crlf_later() {
        // Odd number of `'a` lifetimes on the target line itself must not bleed
        // past `\n` into a later `\r\n` line and misclassify the line ending.
        let original = "fn foo<'a>(s: &'a str, b: &'a str) {\n    println!(\"{s}\");\n}\n// trailing\r\n";
        let needle = "b: &'a str";
        let start = original.find(needle).unwrap();
        let replacements = vec![MatchedReplacement {
            start,
            end: start + needle.len(),
            new_text: "b: &'a str,\n    c: &'a str".to_string(),
        }];
        let out = apply_replacements_to_original(original, &replacements).unwrap();
        assert!(
            out.contains("b: &'a str,\n    c: &'a str"),
            "must preserve LF, got: {out:?}"
        );
        assert!(
            !out.contains("b: &'a str,\r\n"),
            "must not convert LF to CRLF on lifetime line: {out:?}"
        );
    }

    #[test]
    fn apply_replacements_preserves_lf_on_single_quoted_string_with_double_quote() {
        let original = "const s = 'say \"hello';\n// trailing\r\n";
        let needle = "const s = 'say \"hello';";
        let start = original.find(needle).unwrap();
        let replacements = vec![MatchedReplacement {
            start,
            end: start + needle.len(),
            new_text: "const s = 'a';\nconst t = 'b';".to_string(),
        }];
        let out = apply_replacements_to_original(original, &replacements).unwrap();
        assert!(
            out.contains("const s = 'a';\nconst t = 'b';"),
            "must preserve LF after closed single-quoted string with inner double quote, got: {out:?}"
        );
        assert!(
            !out.contains("const s = 'a';\r\nconst t = 'b';"),
            "must not bleed past single-quoted string into later CRLF: {out:?}"
        );
    }

    #[tokio::test]
    async fn edit_rejects_oversized_file_before_reading() {
        let dir = crate::TempTestDir::new("edit_too_large");
        let file = dir.path().join("too_big.txt");
        {
            let f = std::fs::File::create(&file).unwrap();
            f.set_len(MAX_EDIT_FILE_BYTES + 1).unwrap();
        }

        let tool = EditTool::new(dir.path().to_path_buf());
        let params = json!({
            "path": "too_big.txt",
            "oldText": "a",
            "newText": "b"
        })
        .as_object()
        .unwrap()
        .clone();

        let err = tool
            .execute("tc", params, CancellationToken::new(), None)
            .await
            .unwrap_err();
        assert!(err.contains("too large"), "unexpected error: {err}");
    }

    #[tokio::test]
    async fn edit_refuses_target_mismatch_at_queue_entry() {
        let dir = crate::TempTestDir::new("edit_target_mismatch");
        let file = dir.path().join("target.txt");
        let other = dir.path().join("other.txt");
        std::fs::write(&file, "hello").unwrap();
        std::fs::write(&other, "hello").unwrap();

        let tool = EditTool::new(dir.path().to_path_buf());
        let mut params = serde_json::Map::new();
        params.insert("path".into(), json!("target.txt"));
        params.insert("oldText".into(), json!("hello"));
        params.insert("newText".into(), json!("world"));
        params.insert(
            mehh_agent::INSPECTED_TARGET_ARG.into(),
            json!(other.to_string_lossy()),
        );

        let err = tool
            .execute("tc", params, CancellationToken::new(), None)
            .await
            .unwrap_err();
        assert!(err.contains("changed since it was inspected"), "got: {err}");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "hello");
    }

    #[tokio::test]
    async fn write_then_oversized_edit_invalidates_undo_instead_of_deleting_file() {
        let dir = crate::TempTestDir::new("edit_c15_no_delete");
        let file = dir.path().join("big.txt");
        let store = Arc::new(EditUndoStore::new());
        let write_tool =
            crate::WriteTool::new(dir.path().to_path_buf()).with_undo_store(store.clone());
        let edit_tool = EditTool::new(dir.path().to_path_buf()).with_undo_store(store.clone());

        let mut initial = "x".repeat(crate::undo_edit::MAX_SNAPSHOT_BYTES + 128);
        initial.push_str("\nUNIQUE_TARGET old\n");
        let wp = json!({ "path": "big.txt", "content": initial })
            .as_object()
            .unwrap()
            .clone();
        write_tool
            .execute("tc_w", wp, CancellationToken::new(), None)
            .await
            .unwrap();

        let ep = json!({
            "path": "big.txt",
            "oldText": "UNIQUE_TARGET old",
            "newText": "UNIQUE_TARGET new"
        })
        .as_object()
        .unwrap()
        .clone();
        let edit_res = edit_tool
            .execute("tc_e", ep, CancellationToken::new(), None)
            .await
            .unwrap();
        let edit_txt = match &edit_res.content[0] {
            ToolResultContentBlock::Text(t) => t.text.clone(),
            _ => panic!("expected text"),
        };
        assert!(
            edit_txt.contains("undo is unavailable"),
            "got: {edit_txt}"
        );

        let undo = crate::UndoEditTool::new(dir.path().to_path_buf(), store);
        let up = json!({ "path": "big.txt" }).as_object().unwrap().clone();
        let err = undo
            .execute("tc_u", up, CancellationToken::new(), None)
            .await
            .unwrap_err();
        assert!(err.to_lowercase().contains("unavailable"), "got: {err}");
        assert!(file.exists(), "undo must not delete the edited file");
        let on_disk = std::fs::read_to_string(&file).unwrap();
        assert!(on_disk.ends_with("UNIQUE_TARGET new\n"));
    }

    #[test]
    fn parse_edits_ignores_null_optional_keys_and_aliases() {
        let params = json!({
            "path": "a.txt",
            "edits": null,
            "oldText": null,
            "old_text": "before",
            "newText": null,
            "new_string": "after"
        })
        .as_object()
        .unwrap()
        .clone();

        let parsed = parse_edits(&params).expect("null edits and aliases must fall back");
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].old_text.as_deref(), Some("before"));
        assert_eq!(parsed[0].new_text, "after");
    }

    #[test]
    fn single_line_fuzzy_match_with_stripped_trailing_ws_requires_eol() {
        let matches = find_fuzzy_matches("let foobar = 1;\nlet x = foo   \n", "foo ");
        assert_eq!(matches.len(), 1, "must only match end-of-line foo: {matches:?}");
        assert_eq!(&"let foobar = 1;\nlet x = foo   \n"[matches[0].0..matches[0].1], "foo   ");
    }

    #[test]
    fn fuzzy_match_avoids_phantom_eof_blank_line_and_requires_real_trailing_newline() {
        assert!(find_fuzzy_matches("foo\n", "   \n").is_empty());
        assert!(find_fuzzy_matches("a   \n", "a\n\n").is_empty());
        assert!(find_fuzzy_matches("foo\nbar", "bar\n").is_empty());
        assert!(find_fuzzy_matches("foo  \n", "foo\n   ").is_empty());

        let blank_matches = find_fuzzy_matches("foo\n\n", "  \n");
        assert_eq!(blank_matches, vec![(4, 5)]);
    }

    #[tokio::test]
    async fn canceling_multi_edit_batch_is_rejected_as_noop() {
        let dir = crate::TempTestDir::new("edit_cancel_noop");
        let file = dir.path().join("sample.txt");
        std::fs::write(&file, "foo\nbar\n").unwrap();

        let store = std::sync::Arc::new(crate::EditUndoStore::new());
        let tool = EditTool::new(dir.path().to_path_buf()).with_undo_store(store.clone());
        let params = json!({
            "path": "sample.txt",
            "edits": [
                { "oldText": "foo", "newText": "foo\n" },
                { "oldText": "\nbar", "newText": "bar" }
            ]
        })
        .as_object()
        .unwrap()
        .clone();

        let err = tool
            .execute("tc", params, CancellationToken::new(), None)
            .await
            .unwrap_err();
        assert!(err.contains("No changes made"), "got: {err}");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "foo\nbar\n");
        assert!(!store.has_snapshot(&file), "no-op edit must not record undo snapshot");
    }

    #[tokio::test]
    async fn edit_tier0_anchored_replace_delete_and_stale_window() {
        let dir = crate::TempTestDir::new("edit_tier0_anchor");
        let file = dir.path().join("code.rs");
        std::fs::write(&file, "fn one() {}\nfn two() {\n    old_call();\n}\nfn three() {}\n")
            .unwrap();

        let tag2 = line_hash_tag("fn two() {");
        let tag3 = line_hash_tag("    old_call();");
        let tag4 = line_hash_tag("}");
        let anchor2 = format!("2#{}{}", tag2[0] as char, tag2[1] as char);
        let anchor3 = format!("3#{}{}", tag3[0] as char, tag3[1] as char);
        let anchor4 = format!("4#{}{}", tag4[0] as char, tag4[1] as char);

        let tool = EditTool::new(dir.path().to_path_buf());
        // Range replace without oldText using startAnchor..endAnchor
        let params = json!({
            "path": "code.rs",
            "startAnchor": anchor2,
            "endAnchor": anchor4,
            "newText": "fn two() {\n    new_call();\n}"
        })
        .as_object()
        .unwrap()
        .clone();
        tool.execute("tc1", params, CancellationToken::new(), None)
            .await
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "fn one() {}\nfn two() {\n    new_call();\n}\nfn three() {}\n"
        );

        // Using old stale tag on line 3 must fail closed and return ±3 anchored context window
        let stale_params = json!({
            "path": "code.rs",
            "startAnchor": anchor3,
            "newText": "    another();"
        })
        .as_object()
        .unwrap()
        .clone();
        let err = tool
            .execute("tc2", stale_params, CancellationToken::new(), None)
            .await
            .unwrap_err();
        assert!(err.contains("Stale startAnchor"), "got: {err}");
        let fresh_tag3 = line_hash_tag("    new_call();");
        assert!(
            err.contains(&format_anchored_line(3, fresh_tag3, "    new_call();")),
            "expected fresh anchored context in error: {err}"
        );

        // Deleting a single line via empty newText + anchor leaves no stray blank line
        let tag1 = line_hash_tag("fn one() {}");
        let del_params = json!({
            "path": "code.rs",
            "edits": [
                {
                    "startAnchor": format!("1#{}{}", tag1[0] as char, tag1[1] as char),
                    "newText": ""
                }
            ]
        })
        .as_object()
        .unwrap()
        .clone();
        tool.execute("tc3", del_params, CancellationToken::new(), None)
            .await
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "fn two() {\n    new_call();\n}\nfn three() {}\n"
        );
    }

    #[tokio::test]
    async fn edit_rejects_echoed_anchors_and_supports_tier3_uniform_indent() {
        let dir = crate::TempTestDir::new("edit_tier3_indent");
        let file = dir.path().join("bom_crlf.rs");
        let raw = "\u{feff}fn outer() {\r\n        let a = 1;\r\n        let b = 2;\r\n}\r\n";
        std::fs::write(&file, raw.as_bytes()).unwrap();

        let tool = EditTool::new(dir.path().to_path_buf());
        // Echoed ReadTool prefixes must be rejected cleanly
        let echo_params = json!({
            "path": "bom_crlf.rs",
            "oldText": "2#ab|        let a = 1;",
            "newText": "2#ab|        let a = 9;"
        })
        .as_object()
        .unwrap()
        .clone();
        let err = tool
            .execute("tc_echo", echo_params, CancellationToken::new(), None)
            .await
            .unwrap_err();
        assert!(err.contains("echoed ReadTool"), "got: {err}");

        // Tier 3 uniform-indent unique match: model shifted 8 spaces -> 2 spaces
        let tier3_params = json!({
            "path": "bom_crlf.rs",
            "oldText": "  let a = 1;\n  let b = 2;",
            "newText": "  let a = 10;\n  let b = 20;"
        })
        .as_object()
        .unwrap()
        .clone();
        tool.execute("tc_t3", tier3_params, CancellationToken::new(), None)
            .await
            .unwrap();
        let after = std::fs::read_to_string(&file).unwrap();
        assert_eq!(
            after,
            "\u{feff}fn outer() {\r\n        let a = 10;\r\n        let b = 20;\r\n}\r\n"
        );

        // Single-line indent shift (more spaces than the file line has) must NOT trigger Tier 3
        let single_line = json!({
            "path": "bom_crlf.rs",
            "oldText": "            let a = 10;",
            "newText": "            let a = 99;"
        })
        .as_object()
        .unwrap()
        .clone();
        assert!(tool
            .execute("tc_1l", single_line, CancellationToken::new(), None)
            .await
            .is_err());

        // Mixed tabs/spaces must NOT trigger Tier 3
        std::fs::write(&file, "fn outer() {\n\t  let x = 1;\n\t  let y = 2;\n}\n").unwrap();
        let mixed = json!({
            "path": "bom_crlf.rs",
            "oldText": "  let x = 1;\n  let y = 2;",
            "newText": "  let x = 2;\n  let y = 3;"
        })
        .as_object()
        .unwrap()
        .clone();
        assert!(tool
            .execute("tc_mix", mixed, CancellationToken::new(), None)
            .await
            .is_err());

        // Ambiguous uniform-indent (>1 match) must fail closed
        std::fs::write(
            &file,
            "fn f1() {\n    let x = 1;\n    let y = 2;\n}\nfn f2() {\n        let x = 1;\n        let y = 2;\n}\n",
        )
        .unwrap();
        let ambig = json!({
            "path": "bom_crlf.rs",
            "oldText": "let x = 1;\nlet y = 2;",
            "newText": "let x = 9;\nlet y = 8;"
        })
        .as_object()
        .unwrap()
        .clone();
        let err_ambig = tool
            .execute("tc_amb", ambig, CancellationToken::new(), None)
            .await
            .unwrap_err();
        assert!(err_ambig.contains("uniform-indent matches"), "got: {err_ambig}");
    }

    #[tokio::test]
    async fn qa03_parse_edits_ignores_empty_string_top_level_placeholders_and_preserves_conflicts_and_deletions() {
        let dir = crate::TempTestDir::new("edit_qa03");
        let file = dir.path().join("check.py");
        std::fs::write(&file, "if age > 18:\n    print('ok')\n").unwrap();

        let tool = EditTool::new(dir.path().to_path_buf());

        // 1. QA-03 repro: non-empty `edits` + exact empty-string top-level placeholders succeeds.
        let repro = json!({
            "path": "check.py",
            "oldText": "",
            "newText": "",
            "startAnchor": "",
            "endAnchor": "",
            "edits": [{ "oldText": "age > 18", "newText": "age >= 18" }]
        })
        .as_object()
        .unwrap()
        .clone();
        tool.execute("tc_repro", repro, CancellationToken::new(), None)
            .await
            .expect("empty top-level placeholders alongside non-empty edits must succeed");
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "if age >= 18:\n    print('ok')\n"
        );

        // Aliased empty-string top-level placeholders alongside non-empty edits also succeed.
        let aliased_empty = json!({
            "path": "check.py",
            "old_text": "",
            "new_string": "",
            "start_anchor": "",
            "end_anchor": "",
            "edits": [{ "oldText": "age >= 18", "newText": "age > 18" }]
        })
        .as_object()
        .unwrap()
        .clone();
        parse_edits(&aliased_empty).expect("empty aliased placeholders must be ignored");

        // 2. Truly conflicting non-empty or whitespace-only top-level fields with non-empty edits
        //    must still be rejected (including mixed empty + non-empty alias).
        for conflict in [
            json!({ "path": "check.py", "oldText": "bar", "edits": [{ "oldText": "age > 18", "newText": "age >= 18" }] }),
            json!({ "path": "check.py", "newText": "baz", "edits": [{ "oldText": "age > 18", "newText": "age >= 18" }] }),
            json!({ "path": "check.py", "oldText": "   ", "edits": [{ "oldText": "age > 18", "newText": "age >= 18" }] }),
            json!({ "path": "check.py", "newText": " ", "edits": [{ "oldText": "age > 18", "newText": "age >= 18" }] }),
            json!({ "path": "check.py", "newText": "\n", "edits": [{ "oldText": "age > 18", "newText": "age >= 18" }] }),
            json!({ "path": "check.py", "startAnchor": "1#aa", "edits": [{ "oldText": "age > 18", "newText": "age >= 18" }] }),
            json!({ "path": "check.py", "endAnchor": "2#bb", "edits": [{ "oldText": "age > 18", "newText": "age >= 18" }] }),
            json!({ "path": "check.py", "oldText": "", "old_text": "bar", "edits": [{ "oldText": "age > 18", "newText": "age >= 18" }] }),
            json!({ "path": "check.py", "newText": "", "new_string": " ", "edits": [{ "oldText": "age > 18", "newText": "age >= 18" }] }),
            json!({ "path": "check.py", "oldText": "", "old_text": 123, "edits": [{ "oldText": "age > 18", "newText": "age >= 18" }] }),
        ] {
            let map = conflict.as_object().unwrap().clone();
            let err = parse_edits(&map)
                .expect_err(&format!("conflicting edit args must fail: {conflict}"));
            assert!(
                err.contains("Cannot combine"),
                "expected conflict error for {conflict}, got: {err}"
            );
        }

        // Empty single edit without `edits` must still fail.
        let empty_single = json!({
            "path": "check.py",
            "oldText": "",
            "newText": ""
        })
        .as_object()
        .unwrap()
        .clone();
        assert!(parse_edits(&empty_single).is_err());

        // 3. Valid deletions via empty `newText` (top-level, empty `edits`, and inside `edits`)
        //    must continue to work.
        let top_level_del = json!({
            "path": "check.py",
            "oldText": "    print('ok')\n",
            "newText": ""
        })
        .as_object()
        .unwrap()
        .clone();
        tool.execute("tc_del_top", top_level_del, CancellationToken::new(), None)
            .await
            .expect("top-level deletion via empty newText must succeed");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "if age >= 18:\n");

        let empty_edits_del = json!({
            "path": "check.py",
            "edits": [],
            "oldText": " >= 18",
            "newText": ""
        })
        .as_object()
        .unwrap()
        .clone();
        tool.execute("tc_del_empty_edits", empty_edits_del, CancellationToken::new(), None)
            .await
            .expect("top-level deletion alongside empty edits array must succeed");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "if age:\n");

        let batch_del = json!({
            "path": "check.py",
            "oldText": "",
            "newText": "",
            "edits": [{ "oldText": "if ", "newText": "" }]
        })
        .as_object()
        .unwrap()
        .clone();
        tool.execute("tc_del_batch", batch_del, CancellationToken::new(), None)
            .await
            .expect("batch deletion via empty newText with empty top-level placeholders must succeed");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "age:\n");
    }

    #[tokio::test]
    async fn edit_anchored_range_avoids_duplicate_trailing_newline() {
        let dir = crate::TempTestDir::new("edit_anchored_trailing_nl");
        let file = dir.path().join("lines.txt");
        std::fs::write(&file, "old\nnext\n").unwrap();

        let tool = EditTool::new(dir.path().to_path_buf());
        let tag_old = line_hash_tag("old");
        let anchor_old = format!("1#{}{}", tag_old[0] as char, tag_old[1] as char);

        // Trailing newline in newText must not insert an extra blank line.
        let with_nl = json!({
            "path": "lines.txt",
            "startAnchor": anchor_old,
            "newText": "new\n"
        })
        .as_object()
        .unwrap()
        .clone();
        tool.execute("tc_with_nl", with_nl, CancellationToken::new(), None)
            .await
            .unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "new\nnext\n");

        // No trailing newline in newText preserves the original line newline.
        let tag_new = line_hash_tag("new");
        let anchor_new = format!("1#{}{}", tag_new[0] as char, tag_new[1] as char);
        let without_nl = json!({
            "path": "lines.txt",
            "startAnchor": anchor_new,
            "newText": "newer"
        })
        .as_object()
        .unwrap()
        .clone();
        tool.execute("tc_without_nl", without_nl, CancellationToken::new(), None)
            .await
            .unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "newer\nnext\n");

        // CRLF file and CRLF newText stay CRLF without extra blank line.
        let crlf_file = dir.path().join("crlf.txt");
        std::fs::write(&crlf_file, "old\r\nnext\r\n").unwrap();
        let crlf_edit = json!({
            "path": "crlf.txt",
            "startAnchor": anchor_old,
            "newText": "new\r\n"
        })
        .as_object()
        .unwrap()
        .clone();
        tool.execute("tc_crlf", crlf_edit, CancellationToken::new(), None)
            .await
            .unwrap();
        assert_eq!(std::fs::read_to_string(&crlf_file).unwrap(), "new\r\nnext\r\n");

        // Line without trailing newline keeps an explicit trailing newline in newText.
        let no_eof_nl = dir.path().join("no_eof.txt");
        std::fs::write(&no_eof_nl, "only").unwrap();
        let tag_only = line_hash_tag("only");
        let anchor_only = format!("1#{}{}", tag_only[0] as char, tag_only[1] as char);
        let add_nl = json!({
            "path": "no_eof.txt",
            "startAnchor": anchor_only,
            "newText": "updated\n"
        })
        .as_object()
        .unwrap()
        .clone();
        tool.execute("tc_add_nl", add_nl, CancellationToken::new(), None)
            .await
            .unwrap();
        assert_eq!(std::fs::read_to_string(&no_eof_nl).unwrap(), "updated\n");
    }
}
