use super::parser::{ChunkLineOp, UpdateChunk};
use crate::core::text::{
    apply_replacements_to_original, closest_line_hint, normalize_crlf_cow, split_bom,
    MatchedReplacement,
};

struct LineSpan<'a> {
    start: usize,
    end_excl_nl: usize,
    end_incl_nl: usize,
    has_nl: bool,
    text: &'a str,
}

fn build_line_spans(body_norm: &str) -> Vec<LineSpan<'_>> {
    let mut spans = Vec::new();
    let mut offset = 0usize;
    for part in body_norm.split_inclusive('\n') {
        let end_incl_nl = offset + part.len();
        let (has_nl, text) = match part.strip_suffix('\n') {
            Some(stripped) => (true, stripped),
            None => (false, part),
        };
        let end_excl_nl = offset + text.len();
        spans.push(LineSpan {
            start: offset,
            end_excl_nl,
            end_incl_nl,
            has_nl,
            text,
        });
        offset = end_incl_nl;
    }
    spans
}

#[inline]
fn map_unicode_punct(c: char) -> char {
    match c {
        '\u{2010}'..='\u{2015}' | '\u{2212}' => '-',
        '\u{2018}'..='\u{201B}' => '\'',
        '\u{201C}'..='\u{201F}' => '"',
        '\u{00A0}' | '\u{2002}'..='\u{200A}' | '\u{202F}' | '\u{205F}' | '\u{3000}' => ' ',
        other => other,
    }
}

fn normalize_unicode_punctuation(s: &str) -> String {
    s.trim().chars().map(map_unicode_punct).collect()
}

fn eq_unicode_punctuation(a: &str, b: &str) -> bool {
    let at = a.trim();
    let bt = b.trim();
    if at.is_ascii() && bt.is_ascii() {
        return at == bt;
    }
    at.chars()
        .map(map_unicode_punct)
        .eq(bt.chars().map(map_unicode_punct))
}

fn seek_sequence_with(
    lines: &[LineSpan<'_>],
    pattern: &[&str],
    start: usize,
    eof: bool,
    eq_fn: fn(&str, &str) -> bool,
) -> Option<usize> {
    if pattern.is_empty() {
        return Some(if eof {
            lines.len()
        } else {
            start.min(lines.len())
        });
    }
    if pattern.len() > lines.len() {
        return None;
    }
    let max_start = lines.len() - pattern.len();
    if eof {
        return (max_start >= start
            && lines[max_start..lines.len()]
                .iter()
                .zip(pattern.iter())
                .all(|(l, p)| eq_fn(l.text, p)))
        .then_some(max_start);
    }
    if start > max_start {
        return None;
    }
    (start..=max_start).find(|&idx| {
        lines[idx..idx + pattern.len()]
            .iter()
            .zip(pattern.iter())
            .all(|(l, p)| eq_fn(l.text, p))
    })
}

fn seek_sequence(
    lines: &[LineSpan<'_>],
    pattern: &[&str],
    start: usize,
    eof: bool,
) -> Option<usize> {
    let tiers: [fn(&str, &str) -> bool; 4] = [
        |a, b| a == b,
        |a, b| a.trim_end_matches([' ', '\t']) == b.trim_end_matches([' ', '\t']),
        |a, b| a.trim() == b.trim(),
        eq_unicode_punctuation,
    ];
    tiers
        .iter()
        .find_map(|eq_fn| seek_sequence_with(lines, pattern, start, eof, *eq_fn))
}

fn find_from_cursor_or_start(
    lines: &[LineSpan<'_>],
    cursor: usize,
    mut pred: impl FnMut(&str) -> bool,
) -> Option<usize> {
    let start = cursor.min(lines.len());
    (start..lines.len())
        .find(|&i| pred(lines[i].text))
        .or_else(|| (start > 0).then(|| (0..start).find(|&i| pred(lines[i].text))).flatten())
}

fn seek_context(lines: &[LineSpan<'_>], ctx: &str, cursor: usize) -> Option<usize> {
    let ctx_pat = [ctx];
    if let Some(idx) = seek_sequence(lines, &ctx_pat, cursor, false).or_else(|| {
        if cursor > 0 {
            seek_sequence(lines, &ctx_pat, 0, false)
        } else {
            None
        }
    }) {
        return Some(idx);
    }

    let ctx_t = ctx.trim();
    if !ctx_t.is_empty() {
        if let Some(idx) =
            find_from_cursor_or_start(lines, cursor, |text| text.trim().starts_with(ctx_t))
        {
            return Some(idx);
        }
    }

    let ctx_u = normalize_unicode_punctuation(ctx);
    if !ctx_u.is_empty() {
        let ctx_ascii = ctx_u.is_ascii();
        if let Some(idx) = find_from_cursor_or_start(lines, cursor, |text| {
            if text.is_ascii() {
                ctx_ascii && text.trim().contains(&ctx_u)
            } else {
                normalize_unicode_punctuation(text).contains(&ctx_u)
            }
        }) {
            return Some(idx);
        }
    }

    None
}

fn build_run_replacement(
    lines: &[LineSpan<'_>],
    run_start_line: usize,
    removed_count: usize,
    added: &[&str],
) -> MatchedReplacement {
    if removed_count > 0 {
        let first = &lines[run_start_line];
        let last = &lines[run_start_line + removed_count - 1];
        if added.is_empty() {
            MatchedReplacement {
                start: first.start,
                end: last.end_incl_nl,
                new_text: String::new(),
            }
        } else if last.has_nl {
            let mut new_text = added.join("\n");
            new_text.push('\n');
            MatchedReplacement {
                start: first.start,
                end: last.end_incl_nl,
                new_text,
            }
        } else {
            MatchedReplacement {
                start: first.start,
                end: last.end_excl_nl,
                new_text: added.join("\n"),
            }
        }
    } else if run_start_line < lines.len() {
        let pos = lines[run_start_line].start;
        let mut new_text = added.join("\n");
        new_text.push('\n');
        MatchedReplacement {
            start: pos,
            end: pos,
            new_text,
        }
    } else if lines.is_empty() {
        let mut new_text = added.join("\n");
        new_text.push('\n');
        MatchedReplacement {
            start: 0,
            end: 0,
            new_text,
        }
    } else {
        let prev = &lines[run_start_line - 1];
        let pos = prev.end_incl_nl;
        if prev.has_nl {
            let mut new_text = added.join("\n");
            new_text.push('\n');
            MatchedReplacement {
                start: pos,
                end: pos,
                new_text,
            }
        } else {
            MatchedReplacement {
                start: pos,
                end: pos,
                new_text: format!("\n{}", added.join("\n")),
            }
        }
    }
}

pub(crate) fn apply_update_chunks(
    original: &str,
    path_label: &str,
    chunks: &[UpdateChunk],
) -> Result<String, String> {
    if chunks.is_empty() {
        return Ok(original.to_string());
    }
    let (bom, body_raw) = split_bom(original);
    let body_norm = normalize_crlf_cow(body_raw);
    let lines = build_line_spans(body_norm.as_ref());

    let mut replacements: Vec<MatchedReplacement> = Vec::new();
    let mut cursor = 0usize;

    for (chunk_idx, chunk) in chunks.iter().enumerate() {
        let old_lines: Vec<&str> = chunk
            .ops
            .iter()
            .filter_map(|op| match op {
                ChunkLineOp::Keep(s) | ChunkLineOp::Remove(s) => Some(s.as_str()),
                ChunkLineOp::Add(_) => None,
            })
            .collect();

        let mut search_from = cursor;
        let mut ctx_idx_opt = None;
        if let Some(ref ctx) = chunk.change_context {
            let ctx_idx = seek_context(&lines, ctx, cursor).ok_or_else(|| {
                let hint = closest_line_hint(body_norm.as_ref(), ctx)
                    .map(|h| format!("\n{h}"))
                    .unwrap_or_default();
                format!(
                    "Could not find context line {:?} for chunk {} in {}{hint}",
                    ctx,
                    chunk_idx + 1,
                    path_label
                )
            })?;
            ctx_idx_opt = Some(ctx_idx);
            search_from = if old_lines.is_empty() {
                (ctx_idx + 1).min(lines.len())
            } else {
                ctx_idx
            };
        }

        let match_start = seek_sequence(&lines, &old_lines, search_from, chunk.is_end_of_file)
            .or_else(|| {
                if let (Some(ref ctx), Some(ctx_idx)) = (&chunk.change_context, ctx_idx_opt) {
                    if cursor > 0 {
                        if let Some(ctx_idx_0) = seek_context(&lines, ctx, 0) {
                            if ctx_idx_0 < ctx_idx {
                                let search_from_0 = if old_lines.is_empty() {
                                    (ctx_idx_0 + 1).min(lines.len())
                                } else {
                                    ctx_idx_0
                                };
                                return seek_sequence(
                                    &lines,
                                    &old_lines,
                                    search_from_0,
                                    chunk.is_end_of_file,
                                );
                            }
                        }
                    }
                    None
                } else if search_from > 0 {
                    seek_sequence(&lines, &old_lines, 0, chunk.is_end_of_file)
                } else {
                    None
                }
            })
            .ok_or_else(|| {
                let old_joined = old_lines.join("\n");
                let hint = closest_line_hint(body_norm.as_ref(), &old_joined)
                    .map(|h| format!("\n{h}"))
                    .unwrap_or_default();
                format!(
                    "Could not find hunk {} in {}{hint}",
                    chunk_idx + 1,
                    path_label
                )
            })?;

        let mut file_idx = match_start;
        let mut op_idx = 0usize;
        let mut last_mutated_cursor = match_start;

        while op_idx < chunk.ops.len() {
            if matches!(chunk.ops[op_idx], ChunkLineOp::Keep(_)) {
                file_idx += 1;
                op_idx += 1;
                continue;
            }

            let run_start_line = file_idx;
            let mut removed_count = 0usize;
            let mut added: Vec<&str> = Vec::new();
            while op_idx < chunk.ops.len() {
                match &chunk.ops[op_idx] {
                    ChunkLineOp::Keep(_) => break,
                    ChunkLineOp::Remove(_) => {
                        removed_count += 1;
                        file_idx += 1;
                        op_idx += 1;
                    }
                    ChunkLineOp::Add(s) => {
                        added.push(s.as_str());
                        op_idx += 1;
                    }
                }
            }
            replacements.push(build_run_replacement(
                &lines,
                run_start_line,
                removed_count,
                &added,
            ));
            last_mutated_cursor = file_idx;
        }

        cursor = if old_lines.is_empty() {
            last_mutated_cursor
        } else {
            last_mutated_cursor.max((match_start + 1).min(lines.len()))
        };
    }

    replacements.sort_by_key(|r| (r.start, r.end));
    for w in replacements.windows(2) {
        let adjacent_delete_and_eof_nl_insert = w[0].end == w[1].start
            && w[0].start < w[0].end
            && w[1].start == w[1].end
            && w[1].new_text.starts_with('\n');
        if w[0].end > w[1].start
            || (w[0].start == w[1].start && w[0].end == w[0].start && w[1].end == w[1].start)
            || adjacent_delete_and_eof_nl_insert
        {
            return Err(format!(
                "Update chunks overlap in {path_label} at normalized byte offsets [{}..{}] and [{}..{}]",
                w[0].start, w[0].end, w[1].start, w[1].end
            ));
        }
    }

    let patched_body = if matches!(body_norm, std::borrow::Cow::Borrowed(_)) {
        let mut out = String::with_capacity(body_raw.len());
        let mut pos = 0usize;
        for m in &replacements {
            out.push_str(&body_raw[pos..m.start]);
            out.push_str(&m.new_text);
            pos = m.end;
        }
        out.push_str(&body_raw[pos..]);
        out
    } else {
        apply_replacements_to_original(body_raw, &replacements)?
    };
    if bom.is_empty() {
        Ok(patched_body)
    } else {
        let mut out = String::with_capacity(bom.len() + patched_body.len());
        out.push_str(bom);
        out.push_str(&patched_body);
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::apply_patch::parser::{ChunkLineOp, UpdateChunk};

    #[test]
    fn matcher_preserves_untouched_context_bytes_and_handles_overlapping_chunk_context() {
        // 1. Tab indentation & smart quotes on untouched Keep lines survive Tier 4 match.
        let src_unicode = "\tfn alpha() {\n\t\tlet msg = “hello”;\n\t\tlet x = 1;\n\t\tlet end = “done”;\n\t}\n";
        let chunk_unicode = vec![UpdateChunk {
            change_context: None,
            ops: vec![
                ChunkLineOp::Keep("    let msg = \"hello\";".into()),
                ChunkLineOp::Remove("    let x = 1;".into()),
                ChunkLineOp::Add("    let x = 2;".into()),
                ChunkLineOp::Keep("    let end = \"done\";".into()),
            ],
            is_end_of_file: false,
        }];
        let out_unicode = apply_update_chunks(src_unicode, "u.rs", &chunk_unicode).unwrap();
        assert_eq!(
            out_unicode,
            "\tfn alpha() {\n\t\tlet msg = “hello”;\n    let x = 2;\n\t\tlet end = “done”;\n\t}\n"
        );

        // 2. Overlapping context across two chunks 2 lines apart succeeds without error.
        let src_overlap = "L1\nL2\nL3\nL4\nL5\nL6\nL7\nL8\n";
        let chunks_overlap = vec![
            UpdateChunk {
                change_context: None,
                ops: vec![
                    ChunkLineOp::Keep("L1".into()),
                    ChunkLineOp::Remove("L2".into()),
                    ChunkLineOp::Add("L2_NEW".into()),
                    ChunkLineOp::Keep("L3".into()),
                    ChunkLineOp::Keep("L4".into()),
                ],
                is_end_of_file: false,
            },
            UpdateChunk {
                change_context: None,
                ops: vec![
                    ChunkLineOp::Keep("L3".into()),
                    ChunkLineOp::Keep("L4".into()),
                    ChunkLineOp::Remove("L5".into()),
                    ChunkLineOp::Add("L5_NEW".into()),
                    ChunkLineOp::Keep("L6".into()),
                ],
                is_end_of_file: false,
            },
        ];
        let out_overlap = apply_update_chunks(src_overlap, "ov.txt", &chunks_overlap).unwrap();
        assert_eq!(
            out_overlap,
            "L1\nL2_NEW\nL3\nL4\nL5_NEW\nL6\nL7\nL8\n"
        );

        // 3. Out-of-order chunks succeed via full-file fallback and sort cleanly.
        let mut lines: Vec<String> = (1..=20).map(|i| format!("line_{i}")).collect();
        lines.push(String::new());
        let src_ooo = lines.join("\n");
        let chunks_ooo = vec![
            UpdateChunk {
                change_context: None,
                ops: vec![
                    ChunkLineOp::Keep("line_14".into()),
                    ChunkLineOp::Remove("line_15".into()),
                    ChunkLineOp::Add("LINE_15_NEW".into()),
                    ChunkLineOp::Keep("line_16".into()),
                ],
                is_end_of_file: false,
            },
            UpdateChunk {
                change_context: None,
                ops: vec![
                    ChunkLineOp::Keep("line_1".into()),
                    ChunkLineOp::Remove("line_2".into()),
                    ChunkLineOp::Add("LINE_2_NEW".into()),
                    ChunkLineOp::Keep("line_3".into()),
                ],
                is_end_of_file: false,
            },
        ];
        let out_ooo = apply_update_chunks(&src_ooo, "ooo.txt", &chunks_ooo).unwrap();
        assert!(out_ooo.contains("line_1\nLINE_2_NEW\nline_3\n"));
        assert!(out_ooo.contains("line_14\nLINE_15_NEW\nline_16\n"));

        // 4. BOM + CRLF + no-trailing-newline EOF replacement and EOF pure insertion.
        let src_no_eof = "\u{feff}first\r\nlast";
        let eof_replace = vec![UpdateChunk {
            change_context: None,
            ops: vec![
                ChunkLineOp::Keep("first".into()),
                ChunkLineOp::Remove("last".into()),
                ChunkLineOp::Add("LAST".into()),
                ChunkLineOp::Add("FINAL".into()),
            ],
            is_end_of_file: true,
        }];
        assert_eq!(
            apply_update_chunks(src_no_eof, "bom.txt", &eof_replace).unwrap(),
            "\u{feff}first\r\nLAST\r\nFINAL"
        );

        let eof_insert = vec![UpdateChunk {
            change_context: None,
            ops: vec![
                ChunkLineOp::Keep("first".into()),
                ChunkLineOp::Keep("last".into()),
                ChunkLineOp::Add("APPENDED".into()),
            ],
            is_end_of_file: true,
        }];
        assert_eq!(
            apply_update_chunks(src_no_eof, "bom.txt", &eof_insert).unwrap(),
            "\u{feff}first\r\nlast\r\nAPPENDED"
        );

        // 5. Pure deletion, empty-file pure insertion, closest_line_hint on miss, and conflicting mutation overlap.
        let out_del = apply_update_chunks(
            "a\nb\nc\n",
            "del.txt",
            &[UpdateChunk {
                change_context: None,
                ops: vec![
                    ChunkLineOp::Keep("a".into()),
                    ChunkLineOp::Remove("b".into()),
                    ChunkLineOp::Keep("c".into()),
                ],
                is_end_of_file: false,
            }],
        )
        .unwrap();
        assert_eq!(out_del, "a\nc\n");

        let out_empty = apply_update_chunks(
            "",
            "empty.txt",
            &[UpdateChunk {
                change_context: None,
                ops: vec![ChunkLineOp::Add("first".into()), ChunkLineOp::Add("second".into())],
                is_end_of_file: false,
            }],
        )
        .unwrap();
        assert_eq!(out_empty, "first\nsecond\n");

        let err_hint = apply_update_chunks(
            "fn compute_total(items: &[i32]) -> i32 {\n    0\n}\n",
            "hint.rs",
            &[UpdateChunk {
                change_context: None,
                ops: vec![
                    ChunkLineOp::Remove("fn compute_total(items: &[i64]) -> i64 {".into()),
                    ChunkLineOp::Add("fn compute_total() {".into()),
                ],
                is_end_of_file: false,
            }],
        )
        .unwrap_err();
        assert!(err_hint.contains("Closest match near line 1"), "got: {err_hint}");

        let err_overlap = apply_update_chunks(
            "a\nb\nc\n",
            "collide.txt",
            &[
                UpdateChunk {
                    change_context: None,
                    ops: vec![
                        ChunkLineOp::Keep("a".into()),
                        ChunkLineOp::Remove("b".into()),
                        ChunkLineOp::Add("X".into()),
                    ],
                    is_end_of_file: false,
                },
                UpdateChunk {
                    change_context: None,
                    ops: vec![
                        ChunkLineOp::Keep("a".into()),
                        ChunkLineOp::Remove("b".into()),
                        ChunkLineOp::Add("Y".into()),
                    ],
                    is_end_of_file: false,
                },
            ],
        )
        .unwrap_err();
        assert!(
            err_overlap.to_lowercase().contains("overlap"),
            "got: {err_overlap}"
        );
    }

    #[test]
    fn matcher_respects_change_context_boundaries_pure_insert_and_abbreviated_headers() {
        // 1. Specified @@ context must not fall back to earlier lines before @@ match.
        let src_scoped = "fn alpha() {\n    let x = 1;\n}\nfn beta() {\n    let x = 2;\n}\n";
        let err = apply_update_chunks(
            src_scoped,
            "scoped.rs",
            &[UpdateChunk {
                change_context: Some("fn beta() {".into()),
                ops: vec![
                    ChunkLineOp::Remove("    let x = 1;".into()),
                    ChunkLineOp::Add("    let x = 99;".into()),
                ],
                is_end_of_file: false,
            }],
        )
        .unwrap_err();
        assert!(err.contains("Could not find hunk"), "got: {err}");

        // 2. Pure insertion under @@ inserts AFTER the @@ context line, including at last line without trailing \n.
        let src_beta = "fn beta() {\n    b();\n}\n";
        let out_after_ctx = apply_update_chunks(
            src_beta,
            "beta.rs",
            &[UpdateChunk {
                change_context: Some("fn beta() {".into()),
                ops: vec![ChunkLineOp::Add("    log();".into())],
                is_end_of_file: false,
            }],
        )
        .unwrap();
        assert_eq!(out_after_ctx, "fn beta() {\n    log();\n    b();\n}\n");

        let out_tail = apply_update_chunks(
            "fn tail() {",
            "tail.rs",
            &[UpdateChunk {
                change_context: Some("fn tail() {".into()),
                ops: vec![ChunkLineOp::Add("    log();".into())],
                is_end_of_file: false,
            }],
        )
        .unwrap();
        assert_eq!(out_tail, "fn tail() {\n    log();");

        // 3. Abbreviated @@ headers match prefix/substring, while full-line out-of-order beats later substring.
        let out_impl = apply_update_chunks(
            "impl Bar {\n    fn x() {}\n}\n",
            "bar.rs",
            &[UpdateChunk {
                change_context: Some("impl Bar".into()),
                ops: vec![
                    ChunkLineOp::Remove("    fn x() {}".into()),
                    ChunkLineOp::Add("    fn y() {}".into()),
                ],
                is_end_of_file: false,
            }],
        )
        .unwrap();
        assert_eq!(out_impl, "impl Bar {\n    fn y() {}\n}\n");

        let out_sig = apply_update_chunks(
            "fn dummy() {}\n    pub async fn target(x: i32) {\n        old();\n    }\n",
            "sig.rs",
            &[UpdateChunk {
                change_context: Some("fn target(".into()),
                ops: vec![
                    ChunkLineOp::Remove("        old();".into()),
                    ChunkLineOp::Add("        new();".into()),
                ],
                is_end_of_file: false,
            }],
        )
        .unwrap();
        assert!(out_sig.contains("        new();\n"));

        let out_full_beats_sub = apply_update_chunks(
            "fn target() {\n    old();\n}\n// later cursor anchor\n// calls fn target() {\n",
            "priority.rs",
            &[
                UpdateChunk {
                    change_context: None,
                    ops: vec![
                        ChunkLineOp::Remove("// later cursor anchor".into()),
                        ChunkLineOp::Add("// updated anchor".into()),
                    ],
                    is_end_of_file: false,
                },
                UpdateChunk {
                    change_context: Some("fn target() {".into()),
                    ops: vec![
                        ChunkLineOp::Remove("    old();".into()),
                        ChunkLineOp::Add("    new();".into()),
                    ],
                    is_end_of_file: false,
                },
            ],
        )
        .unwrap();
        assert_eq!(
            out_full_beats_sub,
            "fn target() {\n    new();\n}\n// updated anchor\n// calls fn target() {\n"
        );
    }

    #[test]
    fn matcher_eof_anchoring_sequential_leading_inserts_multi_run_and_parse_pipeline() {
        // 1. eof = true prefers Tier-2 EOF match over earlier Tier-1 match.
        let src_eof_tier = "fn a() {\n    done();\n}\nfn b() {\n    done();   \n}\n";
        let out_eof_tier = apply_update_chunks(
            src_eof_tier,
            "eof_tier.rs",
            &[UpdateChunk {
                change_context: None,
                ops: vec![
                    ChunkLineOp::Keep("    done();".into()),
                    ChunkLineOp::Remove("}".into()),
                    ChunkLineOp::Add("} // eof".into()),
                ],
                is_end_of_file: true,
            }],
        )
        .unwrap();
        assert_eq!(
            out_eof_tier,
            "fn a() {\n    done();\n}\nfn b() {\n    done();   \n} // eof\n"
        );

        // 2. Stale eof = true must fail rather than mutating an earlier match.
        let src_stale_eof = "fn a() {\n    done();\n}\nfn b() {\n    other();\n}\n";
        let err_stale = apply_update_chunks(
            src_stale_eof,
            "stale_eof.rs",
            &[UpdateChunk {
                change_context: None,
                ops: vec![
                    ChunkLineOp::Keep("    done();".into()),
                    ChunkLineOp::Remove("}".into()),
                    ChunkLineOp::Add("} // eof".into()),
                ],
                is_end_of_file: true,
            }],
        )
        .unwrap_err();
        assert!(err_stale.contains("Could not find hunk"), "got: {err_stale}");

        // 3. Sequential leading pure-insertion chunks before identical context lines advance cursor cleanly.
        let src_inserts = "fn a() {\n    body();\n}\nfn b() {\n    body();\n}\n";
        let out_inserts = apply_update_chunks(
            src_inserts,
            "inserts.rs",
            &[
                UpdateChunk {
                    change_context: None,
                    ops: vec![
                        ChunkLineOp::Add("    log_a();".into()),
                        ChunkLineOp::Keep("    body();".into()),
                    ],
                    is_end_of_file: false,
                },
                UpdateChunk {
                    change_context: None,
                    ops: vec![
                        ChunkLineOp::Add("    log_b();".into()),
                        ChunkLineOp::Keep("    body();".into()),
                    ],
                    is_end_of_file: false,
                },
            ],
        )
        .unwrap();
        assert_eq!(
            out_inserts,
            "fn a() {\n    log_a();\n    body();\n}\nfn b() {\n    log_b();\n    body();\n}\n"
        );

        // 4. Multiple mutation runs in one chunk preserve untouched Tier-4 Keep lines between runs.
        let src_multi = "\ta = 1;\n\tmsg = “keep”;\n\tb = 2;\n";
        let out_multi = apply_update_chunks(
            src_multi,
            "multi.rs",
            &[UpdateChunk {
                change_context: None,
                ops: vec![
                    ChunkLineOp::Remove("    a = 1;".into()),
                    ChunkLineOp::Add("    a = 10;".into()),
                    ChunkLineOp::Keep("    msg = \"keep\";".into()),
                    ChunkLineOp::Remove("    b = 2;".into()),
                    ChunkLineOp::Add("    b = 20;".into()),
                ],
                is_end_of_file: false,
            }],
        )
        .unwrap();
        assert_eq!(
            out_multi,
            "    a = 10;\n\tmsg = “keep”;\n    b = 20;\n"
        );

        // 5. End-to-end parse_patch -> apply_update_chunks round-trip.
        let raw_patch = concat!(
            "*** Begin Patch\n",
            "*** Update File: demo.rs\n",
            "@@ impl Bar\n",
            "-fn one() {}\n",
            "+fn one_v2() {}\n",
            "\n",
            "-let old = 1;\n",
            "+let new = 2;\n",
            " }\n",
            "*** End of File\n",
            "*** End Patch\n",
        );
        let hunks = crate::apply_patch::parse_patch(raw_patch).unwrap();
        let crate::apply_patch::PatchHunk::UpdateFile { chunks, .. } = &hunks[0] else {
            panic!("expected UpdateFile");
        };
        let src_pipe = "impl Bar {\nfn one() {}\n\nlet old = 1;\n}";
        let out_pipe = apply_update_chunks(src_pipe, "demo.rs", chunks).unwrap();
        assert_eq!(out_pipe, "impl Bar {\nfn one_v2() {}\n\nlet new = 2;\n}");

        // 6. Preserve leading indentation in `@@` context header so indented method is targeted instead of top-level fn.
        let indent_patch = concat!(
            "*** Begin Patch\n",
            "*** Update File: cfg.rs\n",
            "@@     pub fn default_port() -> u16 {\n",
            "-        8080\n",
            "+        9090\n",
            "*** End Patch\n",
        );
        let indent_hunks = crate::apply_patch::parse_patch(indent_patch).unwrap();
        let crate::apply_patch::PatchHunk::UpdateFile {
            chunks: indent_chunks,
            ..
        } = &indent_hunks[0]
        else {
            panic!("expected UpdateFile");
        };
        let src_indent = concat!(
            "impl Config {\n",
            "    pub fn default_port() -> u16 {\n",
            "        8080\n",
            "    }\n",
            "}\n",
            "pub fn default_port() -> u16 {\n",
            "    8080\n",
            "}\n",
        );
        let out_indent = apply_update_chunks(src_indent, "cfg.rs", indent_chunks).unwrap();
        assert_eq!(
            out_indent,
            concat!(
                "impl Config {\n",
                "    pub fn default_port() -> u16 {\n",
                "        9090\n",
                "    }\n",
                "}\n",
                "pub fn default_port() -> u16 {\n",
                "    8080\n",
                "}\n",
            )
        );

        // 7. Merged/out-of-order Update File blocks under repeated `@@ #[test]` headers resolve via wrap-around.
        let out_of_order_patch = concat!(
            "*** Begin Patch\n",
            "*** Update File: tests.rs\n",
            "@@ #[test]\n",
            "-    let b = 2;\n",
            "+    let b = 20;\n",
            "*** Update File: tests.rs\n",
            "@@ #[test]\n",
            "-    let a = 1;\n",
            "+    let a = 10;\n",
            "*** End Patch\n",
        );
        let ooo_hunks = crate::apply_patch::parse_patch(out_of_order_patch).unwrap();
        let crate::apply_patch::PatchHunk::UpdateFile {
            chunks: ooo_chunks, ..
        } = &ooo_hunks[0]
        else {
            panic!("expected UpdateFile");
        };
        let src_ooo = concat!(
            "#[test]\nfn first() {\n    let a = 1;\n}\n",
            "#[test]\nfn second() {\n    let b = 2;\n}\n",
            "#[test]\nfn third() {\n    let c = 3;\n}\n",
        );
        let out_ooo = apply_update_chunks(src_ooo, "tests.rs", ooo_chunks).unwrap();
        assert_eq!(
            out_ooo,
            concat!(
                "#[test]\nfn first() {\n    let a = 10;\n}\n",
                "#[test]\nfn second() {\n    let b = 20;\n}\n",
                "#[test]\nfn third() {\n    let c = 3;\n}\n",
            )
        );

        // 8. Out-of-order wrap-around works without a trailing third decoy and with unique headers.
        let src_two = concat!(
            "#[test]\nfn first() {\n    let a = 1;\n}\n",
            "#[test]\nfn second() {\n    let b = 2;\n}\n",
        );
        let out_two = apply_update_chunks(src_two, "tests.rs", ooo_chunks).unwrap();
        assert_eq!(
            out_two,
            concat!(
                "#[test]\nfn first() {\n    let a = 10;\n}\n",
                "#[test]\nfn second() {\n    let b = 20;\n}\n",
            )
        );

        let unique_ooo_patch = concat!(
            "*** Begin Patch\n",
            "*** Update File: tests.rs\n",
            "@@ fn second()\n",
            "-    let b = 2;\n",
            "+    let b = 200;\n",
            "@@ fn first()\n",
            "-    let a = 1;\n",
            "+    let a = 100;\n",
            "*** End Patch\n",
        );
        let u_hunks = crate::apply_patch::parse_patch(unique_ooo_patch).unwrap();
        let crate::apply_patch::PatchHunk::UpdateFile {
            chunks: u_chunks, ..
        } = &u_hunks[0]
        else {
            panic!("expected UpdateFile");
        };
        let out_u = apply_update_chunks(src_two, "tests.rs", u_chunks).unwrap();
        assert_eq!(
            out_u,
            concat!(
                "#[test]\nfn first() {\n    let a = 100;\n}\n",
                "#[test]\nfn second() {\n    let b = 200;\n}\n",
            )
        );
    }

    #[test]
    fn matcher_rejects_adjacent_delete_plus_eof_pure_insert_on_no_trailing_nl() {
        let chunks = vec![
            UpdateChunk {
                change_context: None,
                ops: vec![ChunkLineOp::Remove("last".to_string())],
                is_end_of_file: false,
            },
            UpdateChunk {
                change_context: None,
                ops: vec![
                    ChunkLineOp::Keep("last".to_string()),
                    ChunkLineOp::Add("appended".to_string()),
                ],
                is_end_of_file: true,
            },
        ];
        let err = apply_update_chunks("first\nlast", "no_nl.txt", &chunks).unwrap_err();
        assert!(err.contains("overlap"), "got: {err}");
    }
}
