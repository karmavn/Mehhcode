use std::borrow::Cow;
use std::collections::HashMap;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChunkLineOp {
    Keep(String),
    Remove(String),
    Add(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateChunk {
    pub change_context: Option<String>,
    pub ops: Vec<ChunkLineOp>,
    pub is_end_of_file: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PatchHunk {
    AddFile {
        path: String,
        contents: String,
    },
    DeleteFile {
        path: String,
    },
    UpdateFile {
        path: String,
        move_to: Option<String>,
        chunks: Vec<UpdateChunk>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PatchPathOp {
    Add(String),
    Delete(String),
    Update(String),
    Move { from: String, to: String },
}

pub fn extract_patch_input(params: &serde_json::Map<String, serde_json::Value>) -> Option<&str> {
    ["patch", "input", "diff"]
        .iter()
        .find_map(|key| params.get(*key).and_then(|v| v.as_str()))
}

fn validate_patch_path(raw: &str, directive: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(format!("Empty path in '{directive}' header"));
    }
    Ok(trimmed.to_string())
}

fn push_resolved_components<'a>(
    parts: &mut Vec<&'a str>,
    comps: impl Iterator<Item = &'a str>,
    is_abs: bool,
) {
    for comp in comps {
        match comp {
            "" | "." => {}
            ".." => {
                if let Some(last) = parts.last() {
                    if *last != ".." {
                        parts.pop();
                    } else if !is_abs {
                        parts.push("..");
                    }
                } else if !is_abs {
                    parts.push("..");
                }
            }
            other => parts.push(other),
        }
    }
}

fn normalize_lexical_patch_key(path: &str) -> String {
    let trimmed = path.trim();
    let unified = trimmed.replace('\\', "/");
    let mut parts: Vec<&str> = Vec::new();
    let is_unc = (trimmed.starts_with(r"\\") || cfg!(windows))
        && unified.starts_with("//")
        && !unified.starts_with("///");
    if is_unc {
        if let Some(after_unc) = unified.strip_prefix("//") {
            let mut comps = after_unc.split('/').filter(|s| !s.is_empty());
            let prefix = match (comps.next(), comps.next()) {
                (Some(server), Some(share)) => format!("//{server}/{share}"),
                (Some(server), None) => format!("//{server}"),
                (None, _) => "//".to_string(),
            };
            push_resolved_components(&mut parts, comps, true);
            return if parts.is_empty() {
                prefix
            } else {
                format!("{prefix}/{}", parts.join("/"))
            };
        }
    }
    let bytes = unified.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        let drive = (bytes[0] as char).to_ascii_uppercase();
        let rest = &unified[2..];
        if rest.starts_with('/') {
            push_resolved_components(&mut parts, rest.split('/'), true);
            return format!("{drive}:/{}", parts.join("/"));
        }
        push_resolved_components(&mut parts, rest.split('/'), false);
        return format!("{drive}:{}", parts.join("/"));
    }
    if let Some(rest) = unified.strip_prefix('/') {
        push_resolved_components(&mut parts, rest.split('/'), true);
        return format!("/{}", parts.join("/"));
    }
    push_resolved_components(&mut parts, unified.split('/'), false);
    parts.join("/")
}

fn is_hunk_or_end_header(trimmed: &str) -> bool {
    trimmed == "*** End Patch"
        || trimmed.starts_with("*** Add File:")
        || trimmed.starts_with("*** Delete File:")
        || trimmed.starts_with("*** Update File:")
}

fn parse_at_header(line_trim_start: &str) -> Option<Option<String>> {
    let rest = line_trim_start.strip_prefix("@@")?;
    if rest.trim().is_empty() {
        return Some(None);
    }
    if !rest.starts_with(char::is_whitespace) {
        return None;
    }
    let after_delim = rest.strip_prefix(' ').unwrap_or(rest).trim_end();
    if after_delim.trim().is_empty() {
        return Some(None);
    }
    // Tolerate standard unified-diff `-l[,s] +l[,s] @@ [ctx]` headers emitted by models.
    let trimmed_for_range = after_delim.trim_start();
    if let Some(after_minus) = trimmed_for_range.strip_prefix('-') {
        if let Some(closing_idx) = after_minus.find("@@") {
            let range_part = after_minus[..closing_idx].trim();
            let looks_like_unified_range = !range_part.is_empty()
                && range_part.split_whitespace().all(|tok| {
                    tok.trim_start_matches(['-', '+'])
                        .split(',')
                        .all(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()))
                });
            if looks_like_unified_range {
                let raw_ctx = &after_minus[closing_idx + 2..];
                let ctx = raw_ctx.strip_prefix(' ').unwrap_or(raw_ctx).trim_end();
                return Some(if ctx.trim().is_empty() {
                    None
                } else {
                    Some(ctx.to_string())
                });
            }
        }
    }
    Some(Some(after_delim.to_string()))
}

fn finalize_chunk(chunk: UpdateChunk, path: &str) -> Result<UpdateChunk, String> {
    let has_mutation = chunk
        .ops
        .iter()
        .any(|op| matches!(op, ChunkLineOp::Remove(_) | ChunkLineOp::Add(_)));
    if !has_mutation {
        return Err(format!(
            "Update chunk in '{path}' must contain at least one '+' or '-' line"
        ));
    }
    Ok(chunk)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PathTouchKind {
    PureUpdate,
    Exclusive,
}

pub fn parse_patch(input: &str) -> Result<Vec<PatchHunk>, String> {
    if input.contains('\0') {
        return Err("Patch input must not contain NUL bytes".to_string());
    }

    let norm: Cow<'_, str> = if input.contains('\r') {
        Cow::Owned(input.replace("\r\n", "\n").replace('\r', "\n"))
    } else {
        Cow::Borrowed(input)
    };

    let mut lines: Vec<&str> = norm.split('\n').collect();
    if let Some(first) = lines.first_mut() {
        *first = mehh_ai::strip_utf8_bom(first);
    }

    let mut start = 0usize;
    let mut end = lines.len();
    while start < end && lines[start].trim().is_empty() {
        start += 1;
    }
    while end > start && lines[end - 1].trim().is_empty() {
        end -= 1;
    }

    if end.saturating_sub(start) >= 2 {
        let open_trimmed = lines[start].trim_start();
        let open_ticks = open_trimmed.bytes().take_while(|&b| b == b'`').count();
        let close_trimmed = lines[end - 1].trim();
        let close_ticks = close_trimmed.len();
        if open_ticks >= 3
            && close_ticks >= open_ticks
            && close_trimmed.bytes().all(|b| b == b'`')
        {
            start += 1;
            end -= 1;
            while start < end && lines[start].trim().is_empty() {
                start += 1;
            }
            while end > start && lines[end - 1].trim().is_empty() {
                end -= 1;
            }
        }
    }

    if start >= end || lines[start].trim() != "*** Begin Patch" {
        if start < end && lines[start].trim_start().starts_with("--- ") {
            return Err(
                "Invalid patch header: expected '*** Begin Patch' envelope (unified diff '--- a/' / '+++ b/' headers are not supported)"
                    .to_string(),
            );
        }
        return Err("Invalid patch: missing '*** Begin Patch' header".to_string());
    }

    let mut i = start + 1;
    let mut raw_hunks: Vec<PatchHunk> = Vec::new();
    let mut found_end = false;

    while i < end {
        let trimmed = lines[i].trim();
        if trimmed.is_empty() {
            i += 1;
            continue;
        }
        if trimmed == "*** End Patch" {
            for trailing in &lines[i + 1..end] {
                if !trailing.trim().is_empty() {
                    return Err(format!(
                        "Unexpected content after '*** End Patch': {}",
                        trailing.trim()
                    ));
                }
            }
            found_end = true;
            break;
        }

        if let Some(raw_path) = trimmed.strip_prefix("*** Add File:") {
            let path = validate_patch_path(raw_path, "*** Add File:")?;
            i += 1;
            let mut added_lines: Vec<&str> = Vec::new();
            while i < end {
                let line = lines[i];
                if let Some(body) = line.strip_prefix('+') {
                    added_lines.push(body);
                    i += 1;
                    continue;
                }
                let t = line.trim();
                if is_hunk_or_end_header(t) {
                    break;
                }
                if t.is_empty() {
                    let mut peek = i + 1;
                    while peek < end && lines[peek].trim().is_empty() {
                        peek += 1;
                    }
                    if peek < end && is_hunk_or_end_header(lines[peek].trim()) {
                        i = peek;
                        break;
                    }
                }
                return Err(format!(
                    "Invalid line in Add File '{path}': expected '+' prefix, got {:?}",
                    line
                ));
            }
            let contents = if added_lines.is_empty() {
                String::new()
            } else {
                format!("{}\n", added_lines.join("\n"))
            };
            raw_hunks.push(PatchHunk::AddFile { path, contents });
            continue;
        }

        if let Some(raw_path) = trimmed.strip_prefix("*** Delete File:") {
            let path = validate_patch_path(raw_path, "*** Delete File:")?;
            raw_hunks.push(PatchHunk::DeleteFile { path });
            i += 1;
            continue;
        }

        if let Some(raw_path) = trimmed.strip_prefix("*** Update File:") {
            let path = validate_patch_path(raw_path, "*** Update File:")?;
            i += 1;

            let mut move_to: Option<String> = None;
            if i < end {
                let mut probe = i;
                while probe < end && lines[probe].trim().is_empty() {
                    probe += 1;
                }
                if probe < end && !lines[probe].starts_with([' ', '+', '-']) {
                    if let Some(raw_dest) = lines[probe].trim().strip_prefix("*** Move to:") {
                        let dest = validate_patch_path(raw_dest, "*** Move to:")?;
                        if normalize_lexical_patch_key(&path) == normalize_lexical_patch_key(&dest)
                        {
                            return Err(format!(
                                "Invalid '*** Move to:' in '{path}': source and destination resolve to the same path"
                            ));
                        }
                        move_to = Some(dest);
                        i = probe + 1;
                    }
                }
            }

            let mut chunks: Vec<UpdateChunk> = Vec::new();
            let mut cur_chunk: Option<UpdateChunk> = None;

            while i < end {
                let line = lines[i];
                // Check raw chunk line prefixes before header matching so literal
                // lines like `+*** End Patch` inside code are preserved verbatim.
                if let Some(rest) = line.strip_prefix(' ') {
                    let c = cur_chunk.get_or_insert_with(|| UpdateChunk {
                        change_context: None,
                        ops: Vec::new(),
                        is_end_of_file: false,
                    });
                    if c.is_end_of_file {
                        return Err(format!(
                            "Unexpected diff line after '*** End of File' in '{path}'"
                        ));
                    }
                    c.ops.push(ChunkLineOp::Keep(rest.to_string()));
                    i += 1;
                    continue;
                }
                if let Some(rest) = line.strip_prefix('-') {
                    let c = cur_chunk.get_or_insert_with(|| UpdateChunk {
                        change_context: None,
                        ops: Vec::new(),
                        is_end_of_file: false,
                    });
                    if c.is_end_of_file {
                        return Err(format!(
                            "Unexpected diff line after '*** End of File' in '{path}'"
                        ));
                    }
                    c.ops.push(ChunkLineOp::Remove(rest.to_string()));
                    i += 1;
                    continue;
                }
                if let Some(rest) = line.strip_prefix('+') {
                    let c = cur_chunk.get_or_insert_with(|| UpdateChunk {
                        change_context: None,
                        ops: Vec::new(),
                        is_end_of_file: false,
                    });
                    if c.is_end_of_file {
                        return Err(format!(
                            "Unexpected diff line after '*** End of File' in '{path}'"
                        ));
                    }
                    c.ops.push(ChunkLineOp::Add(rest.to_string()));
                    i += 1;
                    continue;
                }

                let t = line.trim();
                if t == "*** End of File" {
                    let Some(c) = cur_chunk.as_mut() else {
                        return Err(format!(
                            "'*** End of File' appears outside any update chunk in '{path}'"
                        ));
                    };
                    if c.ops.is_empty() {
                        return Err(format!(
                            "'*** End of File' appears before any chunk lines in '{path}'"
                        ));
                    }
                    c.is_end_of_file = true;
                    i += 1;
                    continue;
                }

                if let Some(ctx) = parse_at_header(line.trim_start()) {
                    if let Some(prev) = cur_chunk.take() {
                        chunks.push(finalize_chunk(prev, &path)?);
                    }
                    cur_chunk = Some(UpdateChunk {
                        change_context: ctx,
                        ops: Vec::new(),
                        is_end_of_file: false,
                    });
                    i += 1;
                    continue;
                }

                if is_hunk_or_end_header(t) {
                    break;
                }

                if t.is_empty() {
                    let mut peek = i + 1;
                    while peek < end
                        && !lines[peek].starts_with(' ')
                        && lines[peek].trim().is_empty()
                    {
                        peek += 1;
                    }
                    let next_is_header = peek < end
                        && !lines[peek].starts_with(' ')
                        && (is_hunk_or_end_header(lines[peek].trim())
                            || parse_at_header(lines[peek].trim()).is_some());
                    let Some(c) = cur_chunk.as_mut() else {
                        i = peek;
                        continue;
                    };
                    if peek >= end || next_is_header {
                        i = peek;
                        continue;
                    }
                    if c.is_end_of_file {
                        return Err(format!(
                            "Unexpected blank context line after '*** End of File' in '{path}'"
                        ));
                    }
                    c.ops.push(ChunkLineOp::Keep(String::new()));
                    i += 1;
                    continue;
                }

                return Err(format!(
                    "Unexpected line in Update File '{path}': {}",
                    t
                ));
            }

            if let Some(last) = cur_chunk.take() {
                chunks.push(finalize_chunk(last, &path)?);
            }
            if move_to.is_none() && chunks.is_empty() {
                return Err(format!(
                    "Update File '{path}' has no update chunks and no '*** Move to:' target"
                ));
            }
            raw_hunks.push(PatchHunk::UpdateFile {
                path,
                move_to,
                chunks,
            });
            continue;
        }

        return Err(format!("Unexpected line in patch: {trimmed}"));
    }

    if !found_end {
        return Err("Invalid patch: missing '*** End Patch' terminator".to_string());
    }
    if raw_hunks.is_empty() {
        return Err("Invalid patch: patch contains no file operations".to_string());
    }

    // Merge multiple pure UpdateFile hunks targeting the same lexical path and
    // reject duplicate or conflicting path operations.
    let mut merged: Vec<PatchHunk> = Vec::with_capacity(raw_hunks.len());
    let mut seen: HashMap<String, (PathTouchKind, usize)> = HashMap::new();

    for hunk in raw_hunks {
        match hunk {
            PatchHunk::AddFile { path, contents } => {
                let key = normalize_lexical_patch_key(&path);
                if seen.contains_key(&key) {
                    return Err(format!("Conflicting or duplicate patch operation on '{path}'"));
                }
                let idx = merged.len();
                merged.push(PatchHunk::AddFile { path, contents });
                seen.insert(key, (PathTouchKind::Exclusive, idx));
            }
            PatchHunk::DeleteFile { path } => {
                let key = normalize_lexical_patch_key(&path);
                if seen.contains_key(&key) {
                    return Err(format!("Conflicting or duplicate patch operation on '{path}'"));
                }
                let idx = merged.len();
                merged.push(PatchHunk::DeleteFile { path });
                seen.insert(key, (PathTouchKind::Exclusive, idx));
            }
            PatchHunk::UpdateFile {
                path,
                move_to: None,
                chunks,
            } => {
                let key = normalize_lexical_patch_key(&path);
                match seen.get(&key).copied() {
                    Some((PathTouchKind::PureUpdate, idx)) => {
                        if let Some(PatchHunk::UpdateFile {
                            chunks: existing, ..
                        }) = merged.get_mut(idx)
                        {
                            existing.extend(chunks);
                        }
                    }
                    Some((PathTouchKind::Exclusive, _)) => {
                        return Err(format!("Conflicting patch operation on '{path}'"));
                    }
                    None => {
                        let idx = merged.len();
                        merged.push(PatchHunk::UpdateFile {
                            path,
                            move_to: None,
                            chunks,
                        });
                        seen.insert(key, (PathTouchKind::PureUpdate, idx));
                    }
                }
            }
            PatchHunk::UpdateFile {
                path,
                move_to: Some(dest),
                chunks,
            } => {
                let src_key = normalize_lexical_patch_key(&path);
                let dst_key = normalize_lexical_patch_key(&dest);
                if seen.contains_key(&src_key) || seen.contains_key(&dst_key) {
                    return Err(format!(
                        "Conflicting or duplicate patch operation involving '{path}' -> '{dest}'"
                    ));
                }
                let idx = merged.len();
                merged.push(PatchHunk::UpdateFile {
                    path,
                    move_to: Some(dest),
                    chunks,
                });
                seen.insert(src_key, (PathTouchKind::Exclusive, idx));
                seen.insert(dst_key, (PathTouchKind::Exclusive, idx));
            }
        }
    }

    Ok(merged)
}

pub fn extract_patch_paths(input: &str) -> Result<Vec<PatchPathOp>, String> {
    let hunks = parse_patch(input)?;
    Ok(hunks
        .into_iter()
        .map(|h| match h {
            PatchHunk::AddFile { path, .. } => PatchPathOp::Add(path),
            PatchHunk::DeleteFile { path } => PatchPathOp::Delete(path),
            PatchHunk::UpdateFile {
                path,
                move_to: Some(to),
                ..
            } => PatchPathOp::Move { from: path, to },
            PatchHunk::UpdateFile {
                path,
                move_to: None,
                ..
            } => PatchPathOp::Update(path),
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fuzz_patch_inspection_matches_parser() {
        let seed = b"*** Begin Patch\n*** Update File: a\n@@\n-old\n+new\n*** End Patch";
        for input in mehh_test_support::mutated_inputs(seed) {
            let text = String::from_utf8_lossy(&input);
            assert_eq!(parse_patch(&text).is_ok(), extract_patch_paths(&text).is_ok(), "{text:?}");
        }
    }

    #[test]
    fn property_add_patch_paths_agree_and_reject_truncation() {
        for path in ["a", "thư mục/file.rs", "sub/file.txt", "a:b"] {
            for text in ["", "漢字", "*** End Patch", "+", "a b"] {
                let input = format!("*** Begin Patch\n*** Add File: {path}\n+{text}\n*** End Patch");
                assert!(matches!(&parse_patch(&input).unwrap()[..], [PatchHunk::AddFile { path: actual, .. }] if actual == path));
                assert_eq!(extract_patch_paths(&input).unwrap(), [PatchPathOp::Add(path.to_owned())]);
                for (cut, _) in input.char_indices() {
                    let prefix = &input[..cut];
                    assert!(parse_patch(prefix).is_err());
                    assert!(extract_patch_paths(prefix).is_err());
                }
            }
        }
    }

    #[test]
    fn parse_patch_handles_codex_grammar_fences_blank_context_unified_headers_and_merges_pure_updates()
    {
        let patch = concat!(
            "```patch\r\n",
            "*** Begin Patch\r\n",
            "*** Add File: empty.txt\r\n",
            "*** Add File: blank.txt\r\n",
            "+\r\n",
            "*** Add File: note.txt\r\n",
            "+hello  \r\n",
            "+*** End Patch\r\n",
            "+world\r\n",
            "*** Update File: src/a.rs\r\n",
            "@@ -10,4 +10,5 @@ fn target() {\r\n",
            " \r\n",
            "\r\n",
            "-old  \r\n",
            "+new  \r\n",
            "\r\n",
            "*** Update File: ./src/a.rs\r\n",
            "@@ -1,2 +1,2 @@\r\n",
            "+*** End Patch\r\n",
            " keep\r\n",
            "\r\n",
            "*** Update File: src/foo.rs\r\n",
            "*** Move to: src/Foo.rs\r\n",
            "*** Update File: moved_only.txt\r\n",
            "*** Move to: moved_dest.txt\r\n",
            "@@ impl Bar\r\n",
            "-x\r\n",
            "+y\r\n",
            "*** Delete File: dead.txt\r\n",
            "*** End Patch\r\n",
            "```\r\n",
        );

        let hunks = parse_patch(patch).expect("valid patch");
        assert_eq!(hunks.len(), 7, "two pure updates to src/a.rs must merge");

        assert_eq!(
            hunks[0],
            PatchHunk::AddFile {
                path: "empty.txt".into(),
                contents: String::new(),
            }
        );
        assert_eq!(
            hunks[1],
            PatchHunk::AddFile {
                path: "blank.txt".into(),
                contents: "\n".into(),
            }
        );
        assert_eq!(
            hunks[2],
            PatchHunk::AddFile {
                path: "note.txt".into(),
                contents: "hello  \n*** End Patch\nworld\n".into(),
            }
        );
        assert_eq!(
            hunks[3],
            PatchHunk::UpdateFile {
                path: "src/a.rs".into(),
                move_to: None,
                chunks: vec![
                    UpdateChunk {
                        change_context: Some("fn target() {".into()),
                        ops: vec![
                            ChunkLineOp::Keep(String::new()),
                            ChunkLineOp::Keep(String::new()),
                            ChunkLineOp::Remove("old  ".into()),
                            ChunkLineOp::Add("new  ".into()),
                        ],
                        is_end_of_file: false,
                    },
                    UpdateChunk {
                        change_context: None,
                        ops: vec![
                            ChunkLineOp::Add("*** End Patch".into()),
                            ChunkLineOp::Keep("keep".into()),
                        ],
                        is_end_of_file: false,
                    },
                ],
            }
        );
        assert_eq!(
            hunks[4],
            PatchHunk::UpdateFile {
                path: "src/foo.rs".into(),
                move_to: Some("src/Foo.rs".into()),
                chunks: Vec::new(),
            }
        );
        assert_eq!(
            hunks[5],
            PatchHunk::UpdateFile {
                path: "moved_only.txt".into(),
                move_to: Some("moved_dest.txt".into()),
                chunks: vec![UpdateChunk {
                    change_context: Some("impl Bar".into()),
                    ops: vec![
                        ChunkLineOp::Remove("x".into()),
                        ChunkLineOp::Add("y".into()),
                    ],
                    is_end_of_file: false,
                }],
            }
        );
        assert_eq!(
            hunks[6],
            PatchHunk::DeleteFile {
                path: "dead.txt".into(),
            }
        );

        let ops = extract_patch_paths(patch).expect("extract paths");
        assert_eq!(
            ops,
            vec![
                PatchPathOp::Add("empty.txt".into()),
                PatchPathOp::Add("blank.txt".into()),
                PatchPathOp::Add("note.txt".into()),
                PatchPathOp::Update("src/a.rs".into()),
                PatchPathOp::Move {
                    from: "src/foo.rs".into(),
                    to: "src/Foo.rs".into(),
                },
                PatchPathOp::Move {
                    from: "moved_only.txt".into(),
                    to: "moved_dest.txt".into(),
                },
                PatchPathOp::Delete("dead.txt".into()),
            ]
        );

        let mut map = serde_json::Map::new();
        map.insert("patch".into(), serde_json::Value::Null);
        map.insert("input".into(), serde_json::json!("abc"));
        assert_eq!(extract_patch_input(&map), Some("abc"));
        map.remove("input");
        map.insert("diff".into(), serde_json::json!("xyz"));
        assert_eq!(extract_patch_input(&map), Some("xyz"));
    }

    #[test]
    fn parse_patch_handles_four_backtick_fence_bom_eof_headerless_spacing_and_windows_unc_keys() {
        // 1. BOM + 4-backtick fence + cosmetic blank line + leading-space "*** Move to:" context + *** End of File.
        let fenced_bom = concat!(
            "\u{feff}````patch\n",
            "*** Begin Patch\n",
            "*** Update File: a.rs\n",
            "\n",
            "-old\n",
            "+new\n",
            "*** Update File: b.rs\n",
            " *** Move to: other.rs\n",
            "-x\n",
            "+y\n",
            "*** End of File\n",
            "*** End Patch\n",
            "````\n",
        );
        let hunks = parse_patch(fenced_bom).expect("BOM + 4-backtick fence must parse");
        assert_eq!(
            hunks,
            vec![
                PatchHunk::UpdateFile {
                    path: "a.rs".into(),
                    move_to: None,
                    chunks: vec![UpdateChunk {
                        change_context: None,
                        ops: vec![
                            ChunkLineOp::Remove("old".into()),
                            ChunkLineOp::Add("new".into()),
                        ],
                        is_end_of_file: false,
                    }],
                },
                PatchHunk::UpdateFile {
                    path: "b.rs".into(),
                    move_to: None,
                    chunks: vec![UpdateChunk {
                        change_context: None,
                        ops: vec![
                            ChunkLineOp::Keep("*** Move to: other.rs".into()),
                            ChunkLineOp::Remove("x".into()),
                            ChunkLineOp::Add("y".into()),
                        ],
                        is_end_of_file: true,
                    }],
                },
            ]
        );

        // 2. Windows drive roots & UNC roots must not collapse or collide with relative / POSIX paths.
        let drive_patch = concat!(
            "*** Begin Patch\n",
            "*** Update File: foo.rs\n",
            "@@\n",
            "-a\n",
            "+b\n",
            "*** Update File: C:\\..\\foo.rs\n",
            "@@\n",
            "-c\n",
            "+d\n",
            "*** End Patch\n",
        );
        assert_eq!(parse_patch(drive_patch).unwrap().len(), 2);

        let unc_patch = concat!(
            "*** Begin Patch\n",
            "*** Update File: \\\\server\\share\\dir\\..\\a.rs\n",
            "@@\n",
            "-a\n",
            "+b\n",
            "*** Update File: /server/share/a.rs\n",
            "@@\n",
            "-c\n",
            "+d\n",
            "*** End Patch\n",
        );
        assert_eq!(parse_patch(unc_patch).unwrap().len(), 2);

        // 3. extract_patch_input returns None when keys are missing or non-string.
        let mut non_str = serde_json::Map::new();
        assert_eq!(extract_patch_input(&non_str), None);
        non_str.insert("patch".into(), serde_json::json!(123));
        non_str.insert("input".into(), serde_json::json!(true));
        assert_eq!(extract_patch_input(&non_str), None);
    }

    #[test]
    fn parse_patch_rejects_malformed_envelopes_conflicting_paths_nul_and_self_move() {
        let cases = [
            // Missing Begin / End
            "*** Add File: a.txt\n+x\n*** End Patch",
            "*** Begin Patch\n*** Add File: a.txt\n+x",
            // Standard unified diff headers rejected
            "--- a/foo.rs\n+++ b/foo.rs\n@@ -1 +1 @@\n-a\n+b",
            // Zero hunks
            "*** Begin Patch\n*** End Patch",
            // NUL byte
            "*** Begin Patch\n*** Add File: a.txt\n+a\0b\n*** End Patch",
            // Empty path
            "*** Begin Patch\n*** Delete File:   \n*** End Patch",
            // Lexical self-move & Windows drive-letter case self-move
            "*** Begin Patch\n*** Update File: src/a.rs\n*** Move to: ./src/a.rs\n*** End Patch",
            "*** Begin Patch\n*** Update File: C:\\a.rs\n*** Move to: c:/a.rs\n*** End Patch",
            // Conflicting delete + update, and Move to destination collision
            "*** Begin Patch\n*** Delete File: a.rs\n*** Update File: a.rs\n@@\n-x\n+y\n*** End Patch",
            "*** Begin Patch\n*** Add File: dest.rs\n+hi\n*** Update File: src.rs\n*** Move to: dest.rs\n*** End Patch",
            // Duplicate add
            "*** Begin Patch\n*** Add File: a.rs\n+x\n*** Add File: a.rs\n+y\n*** End Patch",
            // Empty Update File with no chunks and no Move to
            "*** Begin Patch\n*** Update File: a.rs\n*** End Patch",
            // Zero-mutation chunk
            "*** Begin Patch\n*** Update File: a.rs\n@@\n keep\n*** End Patch",
            // *** End of File edge errors
            "*** Begin Patch\n*** Update File: a.rs\n*** End of File\n-x\n+y\n*** End Patch",
            "*** Begin Patch\n*** Update File: a.rs\n@@ fn f\n*** End of File\n*** End Patch",
            "*** Begin Patch\n*** Update File: a.rs\n-x\n+y\n*** End of File\n+z\n*** End Patch",
            "*** Begin Patch\n*** Update File: a.rs\n-x\n+y\n*** End of File\n\n+z\n*** End Patch",
            // Trailing junk after End Patch
            "*** Begin Patch\n*** Delete File: a.rs\n*** End Patch\nextra",
        ];

        for case in cases {
            assert!(
                parse_patch(case).is_err(),
                "expected error for malformed patch: {case:?}"
            );
        }
    }

    #[test]
    fn parse_patch_preserves_explicit_space_keep_blank_line_before_hunk() {
        let patch = concat!(
            "*** Begin Patch\n",
            "*** Update File: a.rs\n",
            "@@ fn first\n",
            "-old\n",
            "+new\n",
            "\n",
            "  \n",
            "@@ fn second\n",
            "-x\n",
            "+y\n",
            "*** Update File: b.rs\n",
            "\n",
            "  \n",
            "+z\n",
            "*** End Patch\n",
        );
        let hunks = parse_patch(patch).unwrap();
        let PatchHunk::UpdateFile { chunks, .. } = &hunks[0] else {
            panic!("expected UpdateFile");
        };
        assert_eq!(chunks.len(), 2);
        assert_eq!(
            chunks[0].ops,
            vec![
                ChunkLineOp::Remove("old".to_string()),
                ChunkLineOp::Add("new".to_string()),
                ChunkLineOp::Keep(String::new()),
                ChunkLineOp::Keep(" ".to_string()),
            ]
        );
        let PatchHunk::UpdateFile {
            chunks: b_chunks, ..
        } = &hunks[1]
        else {
            panic!("expected UpdateFile");
        };
        assert_eq!(
            b_chunks[0].ops,
            vec![
                ChunkLineOp::Keep(" ".to_string()),
                ChunkLineOp::Add("z".to_string()),
            ]
        );
    }
}
