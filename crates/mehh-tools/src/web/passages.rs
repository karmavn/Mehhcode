//! Query-relevant Markdown passage extraction for `web_fetch` intent filtering.
//! Relocated from the legacy `web::native::rank` module.

use std::collections::HashSet;

use mehh_ai::truncate_with_ellipsis;

fn is_stopword(tok: &str) -> bool {
    matches!(
        tok,
        "in" | "to"
            | "of"
            | "is"
            | "it"
            | "on"
            | "or"
            | "as"
            | "at"
            | "an"
            | "by"
            | "be"
            | "if"
            | "do"
            | "no"
            | "so"
            | "up"
            | "we"
            | "he"
            | "my"
            | "us"
            | "am"
            | "me"
            | "the"
            | "and"
            | "for"
            | "with"
            | "from"
            | "that"
            | "this"
            | "what"
            | "how"
            | "why"
            | "are"
            | "was"
            | "were"
            | "into"
            | "onto"
            | "about"
            | "your"
            | "can"
            | "not"
    )
}

fn is_cjk_or_kana_hangul(c: char) -> bool {
    matches!(
        c as u32,
        0x3040..=0x30FF | 0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0xAC00..=0xD7AF | 0xF900..=0xFAFF
    )
}

fn count_term_matches(haystack_lower: &str, term: &str) -> usize {
    if term.is_empty() {
        return 0;
    }
    let enforce_left = term
        .chars()
        .next()
        .is_some_and(|c| !is_cjk_or_kana_hangul(c));
    let enforce_right = term
        .chars()
        .last()
        .is_some_and(|c| !is_cjk_or_kana_hangul(c));
    let mut count = 0usize;
    for (start, _) in haystack_lower.match_indices(term) {
        let end = start + term.len();
        let left_ok = !enforce_left
            || haystack_lower[..start]
                .chars()
                .next_back()
                .is_none_or(|c| !c.is_alphanumeric());
        let right_ok = !enforce_right
            || haystack_lower[end..]
                .chars()
                .next()
                .is_none_or(|c| !c.is_alphanumeric());
        if left_ok && right_ok {
            count += 1;
        }
    }
    count
}

pub(crate) fn tokenize_query_terms(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for raw in text.split(|c: char| !c.is_alphanumeric()) {
        if raw.chars().nth(1).is_none() {
            continue;
        }
        let lower = raw.to_lowercase();
        if is_stopword(&lower) || !seen.insert(lower.clone()) {
            continue;
        }
        out.push(lower);
    }
    out
}

fn is_nav_boilerplate(block: &str) -> bool {
    let trimmed = block.trim();
    if trimmed.is_empty() {
        return true;
    }
    let mut lines = 0usize;
    let mut nav_lines = 0usize;
    for line in trimmed.lines() {
        lines += 1;
        let ts = line.trim_start();
        if ts.starts_with("- [") || ts.starts_with("* [") {
            nav_lines += 1;
        }
    }
    if lines >= 4 && nav_lines * 2 >= lines {
        return true;
    }
    let link_chars = trimmed.match_indices("](").count().saturating_mul(24);
    if link_chars > 0 && !trimmed.contains(". ") {
        let total_chars = trimmed.chars().count();
        if link_chars > total_chars {
            return true;
        }
    }
    false
}

fn push_formatted_block(out: &mut String, heading: Option<&str>, block: &str) {
    if let Some(h) = heading {
        if !block.starts_with('#') && !h.is_empty() {
            out.push_str("### ");
            out.push_str(h);
            out.push('\n');
        }
    }
    out.push_str(block);
}

fn block_char_len(heading: Option<&str>, block: &str) -> usize {
    let prefix_chars = match heading {
        Some(h) if !block.starts_with('#') && !h.is_empty() => 4 + h.chars().count() + 1,
        _ => 0,
    };
    prefix_chars + block.chars().count()
}

/// Passage extracted for intent filtering along with whether it matched any query terms.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ExtractedPassage {
    pub text: String,
    pub matched_query: bool,
}

fn parse_fence_open(line: &str) -> Option<(char, usize)> {
    let trimmed = line.trim_start();
    let ch = trimmed.chars().next()?;
    if ch != '`' && ch != '~' {
        return None;
    }
    let count = trimmed.bytes().take_while(|&b| b == ch as u8).count();
    if count < 3 {
        return None;
    }
    let rest = &trimmed[count..];
    if ch == '`' && rest.contains('`') {
        return None;
    }
    Some((ch, count))
}

fn is_fence_close(line: &str, fch: char, flen: usize) -> bool {
    let trimmed = line.trim();
    trimmed.len() >= flen && trimmed.bytes().all(|b| b == fch as u8)
}

fn split_markdown_blocks(trimmed_md: &str) -> Vec<&str> {
    let mut blocks = Vec::new();
    let mut block_start: Option<usize> = None;
    let mut last_content_end = 0usize;
    let mut in_fence: Option<(char, usize)> = None;
    let mut offset = 0usize;

    for raw_line in trimmed_md.split('\n') {
        let line_start = offset;
        let line_no_cr = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        let line_content_end = line_start + line_no_cr.len();
        offset = line_start + raw_line.len() + 1;

        if let Some((fch, flen)) = in_fence {
            if block_start.is_none() {
                block_start = Some(line_start);
            }
            last_content_end = line_content_end;
            if is_fence_close(line_no_cr, fch, flen) {
                in_fence = None;
            }
            continue;
        }

        if let Some(fence) = parse_fence_open(line_no_cr) {
            if block_start.is_none() {
                block_start = Some(line_start);
            }
            last_content_end = line_content_end;
            in_fence = Some(fence);
            continue;
        }

        if line_no_cr.trim().is_empty() {
            if let Some(start) = block_start.take() {
                let block = trimmed_md[start..last_content_end].trim();
                if !block.is_empty() {
                    blocks.push(block);
                }
            }
        } else {
            if block_start.is_none() {
                block_start = Some(line_start);
            }
            last_content_end = line_content_end;
        }
    }

    if let Some(start) = block_start {
        let block = trimmed_md[start..last_content_end.min(trimmed_md.len())].trim();
        if !block.is_empty() {
            blocks.push(block);
        }
    }
    blocks
}

pub(crate) fn extract_relevant_passages_scored(
    query_terms: &[String],
    markdown: &str,
    max_chars: usize,
) -> Option<ExtractedPassage> {
    let trimmed_md = markdown.trim();
    if trimmed_md.is_empty() || max_chars == 0 {
        return None;
    }

    struct RawCandidate<'a> {
        idx: usize,
        heading: Option<String>,
        block: &'a str,
    }

    struct Candidate<'a> {
        idx: usize,
        score: f64,
        heading: Option<String>,
        block: &'a str,
    }

    let mut raw_candidates: Vec<RawCandidate<'_>> = Vec::new();
    let mut heading_stack: Vec<(usize, &str)> = Vec::new();

    for (idx, mut block) in split_markdown_blocks(trimmed_md).into_iter().enumerate() {
        if block.is_empty() {
            continue;
        }
        while let Some(first_nl) = block.find('\n') {
            let first_line = block[..first_nl].trim_end_matches('\r');
            let hashes = first_line.bytes().take_while(|&b| b == b'#').count();
            let is_heading = (1..=6).contains(&hashes)
                && first_line[hashes..]
                    .bytes()
                    .next()
                    .is_some_and(|b| b == b' ' || b == b'\t');
            if !is_heading {
                break;
            }
            let h = first_line[hashes..].trim();
            heading_stack.retain(|(lvl, _)| *lvl < hashes);
            if !h.is_empty() {
                heading_stack.push((hashes, h));
            }
            block = block[first_nl + 1..].trim_start_matches(['\r', '\n']);
        }
        if block.is_empty() {
            continue;
        }
        if !block.contains('\n') {
            let hashes = block.bytes().take_while(|&b| b == b'#').count();
            if (1..=6).contains(&hashes)
                && block[hashes..]
                    .bytes()
                    .next()
                    .is_some_and(|b| b == b' ' || b == b'\t')
            {
                let h = block[hashes..].trim();
                heading_stack.retain(|(lvl, _)| *lvl < hashes);
                if !h.is_empty() {
                    heading_stack.push((hashes, h));
                }
                continue;
            }
        }
        if is_nav_boilerplate(block) {
            continue;
        }
        let heading = (!heading_stack.is_empty()).then(|| {
            heading_stack
                .iter()
                .map(|(_, title)| *title)
                .collect::<Vec<_>>()
                .join(" > ")
        });
        raw_candidates.push(RawCandidate {
            idx,
            heading,
            block,
        });
    }

    if raw_candidates.is_empty() {
        return None;
    }

    let mut has_scored_match = false;
    let mut candidates: Vec<Candidate<'_>> = Vec::with_capacity(raw_candidates.len());

    if query_terms.is_empty() {
        for cand in raw_candidates {
            candidates.push(Candidate {
                idx: cand.idx,
                score: 0.0,
                heading: None,
                block: cand.block,
            });
        }
    } else {
        let mut weighted_docs: Vec<(std::collections::HashMap<String, f64>, f64)> =
            Vec::with_capacity(raw_candidates.len());
        let mut code_flags: Vec<bool> = Vec::with_capacity(raw_candidates.len());

        for cand in &raw_candidates {
            let block_lower = cand.block.to_lowercase();
            let heading_lower = cand.heading.as_deref().unwrap_or("").to_lowercase();
            let dl = (heading_lower.split_whitespace().count()
                + block_lower.split_whitespace().count())
            .max(1) as f64;

            let mut tf_map = std::collections::HashMap::with_capacity(query_terms.len());
            for term in query_terms {
                let tf_body = count_term_matches(&block_lower, term.as_str()) as f64;
                let tf_heading = count_term_matches(&heading_lower, term.as_str()) as f64;
                let tf = tf_body + tf_heading * 2.0;
                if tf > 0.0 {
                    tf_map.insert(term.clone(), tf);
                }
            }
            weighted_docs.push((tf_map, dl));
            code_flags.push(cand.block.contains("```") || cand.block.contains('`'));
        }

        let bm25_scores = crate::bm25::Bm25Index::from_weighted_docs(weighted_docs)
            .score_query_tokens(query_terms);
        for ((cand, bm25), has_code) in raw_candidates
            .into_iter()
            .zip(bm25_scores)
            .zip(code_flags)
        {
            let score = if bm25 > 0.0 {
                let code_bonus = if has_code { 0.15 } else { 0.0 };
                bm25 + code_bonus
            } else {
                0.0
            };
            let heading_for_block = if score > 0.0 {
                has_scored_match = true;
                cand.heading
            } else {
                None
            };
            candidates.push(Candidate {
                idx: cand.idx,
                score,
                heading: heading_for_block,
                block: cand.block,
            });
        }
    }

    if !has_scored_match {
        let mut fallback = String::with_capacity(max_chars.min(trimmed_md.len()));
        let mut fallback_chars = 0usize;
        for cand in candidates {
            let b_chars = cand.block.chars().count();
            if b_chars < 40 && fallback_chars > 0 {
                continue;
            }
            let sep = if fallback_chars == 0 { "" } else { "\n\n" };
            let sep_chars = if fallback_chars == 0 { 0 } else { 2 };
            let next_chars = fallback_chars + sep_chars + b_chars;
            if next_chars > max_chars {
                if fallback_chars == 0 {
                    fallback.push_str(&truncate_with_ellipsis(cand.block, max_chars));
                }
                break;
            }
            fallback.push_str(sep);
            fallback.push_str(cand.block);
            fallback_chars = next_chars;
        }
        return (!fallback.is_empty()).then_some(ExtractedPassage {
            text: fallback,
            matched_query: false,
        });
    }

    candidates.sort_by(|a, b| b.score.total_cmp(&a.score).then_with(|| a.idx.cmp(&b.idx)));

    let mut picked: Vec<(usize, Option<String>, &str, Option<String>)> = Vec::new();
    let mut used_chars = 0usize;
    for cand in candidates {
        if cand.score <= 0.0 {
            break;
        }
        let sep_len = if picked.is_empty() { 0 } else { 7 }; // "\n\n...\n\n"
        let b_chars = block_char_len(cand.heading.as_deref(), cand.block);
        if used_chars + sep_len + b_chars <= max_chars {
            used_chars += sep_len + b_chars;
            picked.push((cand.idx, cand.heading, cand.block, None));
        } else if picked.is_empty() {
            let mut single = String::with_capacity(cand.block.len() + 32);
            push_formatted_block(&mut single, cand.heading.as_deref(), cand.block);
            let truncated = truncate_with_ellipsis(&single, max_chars);
            picked.push((cand.idx, None, "", Some(truncated)));
            break;
        }
    }

    picked.sort_by_key(|(idx, _, _, _)| *idx);
    let mut out = String::with_capacity(max_chars.min(trimmed_md.len()) + 16);
    let mut last_heading: Option<String> = None;
    for (pos, (_, heading, block, owned_trunc)) in picked.into_iter().enumerate() {
        if pos > 0 {
            out.push_str("\n\n...\n\n");
        }
        if let Some(t) = owned_trunc {
            out.push_str(&t);
        } else {
            let render_heading = match heading {
                Some(h) if last_heading.as_deref() != Some(h.as_str()) => {
                    last_heading = Some(h.clone());
                    Some(h)
                }
                _ => None,
            };
            push_formatted_block(&mut out, render_heading.as_deref(), block);
        }
    }
    (!out.is_empty()).then_some(ExtractedPassage {
        text: out,
        matched_query: true,
    })
}
