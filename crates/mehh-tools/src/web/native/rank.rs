//! Pure domain core for query classification, URL canonicalization, RRF ranking,
//! and query-relevant Markdown passage extraction.

use std::collections::{HashMap, HashSet};

use reqwest::Url;

use crate::web::types::SearchHit;

const RRF_K: f64 = 60.0;
const MAX_STAGE1_SOURCES: usize = 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum SourceId {
    DuckDuckGo,
    Bing,
    Wikipedia,
    GitHub,
    CratesIo,
    Npm,
    StackOverflow,
}

impl SourceId {
    pub(crate) const ALL: [Self; 7] = [
        Self::DuckDuckGo,
        Self::Bing,
        Self::Wikipedia,
        Self::GitHub,
        Self::CratesIo,
        Self::Npm,
        Self::StackOverflow,
    ];

    #[inline]
    pub(crate) const fn index(self) -> usize {
        match self {
            Self::DuckDuckGo => 0,
            Self::Bing => 1,
            Self::Wikipedia => 2,
            Self::GitHub => 3,
            Self::CratesIo => 4,
            Self::Npm => 5,
            Self::StackOverflow => 6,
        }
    }

    pub(crate) fn weight(self) -> f64 {
        match self {
            Self::DuckDuckGo | Self::Bing | Self::CratesIo | Self::Npm => 1.0,
            Self::GitHub | Self::StackOverflow => 0.95,
            Self::Wikipedia => 0.85,
        }
    }

    pub(crate) fn is_general_web(self) -> bool {
        matches!(self, Self::DuckDuckGo | Self::Bing)
    }

    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::DuckDuckGo => "duckduckgo",
            Self::Bing => "bing",
            Self::Wikipedia => "wikipedia",
            Self::GitHub => "github",
            Self::CratesIo => "crates.io",
            Self::Npm => "npm",
            Self::StackOverflow => "stackoverflow",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RawHit {
    pub source: SourceId,
    pub rank: usize,
    pub url: String,
    pub title: Option<String>,
    pub snippet: Option<String>,
    pub published: Option<String>,
}

/// Selects Stage 1 search sources for `query`: always `DuckDuckGo` + `Bing`, plus up to
/// 3 intent-matched official JSON APIs (total capped at `MAX_STAGE1_SOURCES`).
pub(crate) fn classify_query(query: &str) -> Vec<SourceId> {
    let lower = query.to_ascii_lowercase();
    let words: Vec<&str> = lower
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '.' && c != '+' && c != '#')
        .map(|w| w.trim_matches('.'))
        .filter(|w| !w.is_empty())
        .collect();

    let has_word = |candidates: &[&str]| words.iter().any(|w| candidates.contains(w));
    let has_phrase = |phrases: &[&str]| phrases.iter().any(|p| lower.contains(p));

    let mut sources = Vec::with_capacity(MAX_STAGE1_SOURCES);
    sources.push(SourceId::DuckDuckGo);
    sources.push(SourceId::Bing);

    let is_rust = has_word(&[
        "rust", "cargo", "crate", "crates", "crates.io", "tokio", "serde", "axum", "reqwest",
        "rustc", "clippy",
    ]);
    let is_js = has_word(&[
        "npm",
        "node",
        "nodejs",
        "typescript",
        "javascript",
        "react",
        "nextjs",
        "next.js",
        "vite",
        "bun",
        "pnpm",
        "yarn",
        "express",
        "tsconfig",
    ]);
    let is_repo = has_word(&[
        "github",
        "repo",
        "repository",
        "opensource",
        "library",
        "sdk",
        "cli",
        "release",
        "issues",
    ]) || has_phrase(&["open source", "pull request"]);
    let is_qa = has_word(&[
        "error",
        "exception",
        "panic",
        "cannot",
        "failed",
        "fix",
        "undefined",
        "segfault",
        "stackoverflow",
        "traceback",
    ]) || has_phrase(&["how to", "why does", "not working"])
        || words.iter().any(|w| w.starts_with("e0") && w.len() == 5);
    let is_ref = has_phrase(&["what is", "who is", "history of", "definition of"])
        || has_word(&["wikipedia", "overview", "meaning", "explain"]);

    if is_rust {
        sources.push(SourceId::CratesIo);
    }
    if is_js {
        sources.push(SourceId::Npm);
    }
    if is_repo {
        sources.push(SourceId::GitHub);
    }
    if is_qa && sources.len() < MAX_STAGE1_SOURCES {
        sources.push(SourceId::StackOverflow);
    }

    let no_dev_specialist = !is_rust && !is_js && !is_repo && !is_qa;
    if (is_ref || no_dev_specialist) && sources.len() < MAX_STAGE1_SOURCES {
        sources.push(SourceId::Wikipedia);
    }

    sources.truncate(MAX_STAGE1_SOURCES);
    sources
}

pub(crate) fn is_tracking_param(key: &str) -> bool {
    (key.len() >= 4 && key.as_bytes()[..4].eq_ignore_ascii_case(b"utm_"))
        || key.eq_ignore_ascii_case("fbclid")
        || key.eq_ignore_ascii_case("gclid")
        || key.eq_ignore_ascii_case("msclkid")
        || key.eq_ignore_ascii_case("mc_cid")
        || key.eq_ignore_ascii_case("mc_eid")
        || key.eq_ignore_ascii_case("ref_src")
        || key.eq_ignore_ascii_case("igshid")
        || key.eq_ignore_ascii_case("si")
}

/// Normalizes an HTTP/HTTPS URL into a canonical deduplication key, stripping tracking params,
/// fragments, `www.` host prefix, and trailing slashes on non-root paths.
pub(crate) fn canonicalize_url(raw: &str) -> Option<String> {
    let mut url = Url::parse(raw.trim()).ok()?;
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    if !url.username().is_empty() || url.password().is_some() {
        let _ = url.set_username("");
        let _ = url.set_password(None);
    }
    let raw_host = url.host_str()?;
    let trimmed_host = raw_host.trim_end_matches('.');
    if trimmed_host.is_empty() {
        return None;
    }
    let strip_www = trimmed_host.len() > 4
        && trimmed_host.as_bytes()[..4].eq_ignore_ascii_case(b"www.")
        && trimmed_host[4..].contains('.');
    let without_www = if strip_www {
        &trimmed_host[4..]
    } else {
        trimmed_host
    };
    if raw_host != without_www || without_www.bytes().any(|b| b.is_ascii_uppercase()) {
        let lower_host = without_www.to_ascii_lowercase();
        url.set_host(Some(&lower_host)).ok()?;
    }

    if url.scheme() != "https" {
        let _ = url.set_scheme("https");
    }
    url.set_fragment(None);

    let path = url.path();
    if path.is_empty() {
        url.set_path("/");
    } else if path.len() > 1 && path.ends_with('/') {
        let trimmed = path.trim_end_matches('/');
        let clean_path = if trimmed.is_empty() {
            "/".to_string()
        } else {
            trimmed.to_string()
        };
        url.set_path(&clean_path);
    }

    if url.query().is_some() {
        let mut pairs: Vec<(String, String)> = url
            .query_pairs()
            .filter(|(k, _)| !is_tracking_param(k))
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        if pairs.is_empty() {
            url.set_query(None);
        } else {
            pairs.sort();
            let mut ser = url.query_pairs_mut();
            ser.clear();
            for (k, v) in &pairs {
                ser.append_pair(k, v);
            }
        }
    }

    Some(url.into())
}

struct MergedEntry {
    display_url: String,
    title: Option<String>,
    snippet: Option<String>,
    published: Option<String>,
    best_per_source: [usize; 7],
    best_rank: usize,
}

fn has_https_scheme(url: &str) -> bool {
    url.len() >= 8 && url.as_bytes()[..8].eq_ignore_ascii_case(b"https://")
}

fn is_clean_single_spaced(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.is_empty() {
        return false;
    }
    if bytes[0].is_ascii_whitespace() || bytes[bytes.len() - 1].is_ascii_whitespace() {
        return false;
    }
    let mut prev_space = false;
    for ch in s.chars() {
        if ch == ' ' {
            if prev_space {
                return false;
            }
            prev_space = true;
        } else if ch.is_whitespace() {
            return false;
        } else {
            prev_space = false;
        }
    }
    true
}

fn clean_opt(value: Option<String>) -> Option<String> {
    let s = value?;
    if is_clean_single_spaced(&s) {
        return Some(s);
    }
    let mut out = String::with_capacity(s.len());
    for word in s.split_whitespace() {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(word);
    }
    (!out.is_empty()).then_some(out)
}

fn pick_richer(existing: Option<String>, candidate: Option<String>) -> Option<String> {
    match (existing, clean_opt(candidate)) {
        (None, cand) => cand,
        (Some(cur), Some(cand)) if cand.len() > cur.len() => Some(cand),
        (cur, _) => cur,
    }
}

/// Deduplicates raw multi-source hits by canonical URL and merges ranks with Reciprocal Rank Fusion
/// plus a narrow query-aware BM25 tie-breaker over title and snippet.
pub(crate) fn fuse_and_rank(hits: Vec<RawHit>, query: &str, max_results: usize) -> Vec<SearchHit> {
    if max_results == 0 || hits.is_empty() {
        return Vec::new();
    }

    let mut by_canon: HashMap<String, MergedEntry> = HashMap::with_capacity(hits.len());
    for raw in hits {
        let Some(canon) = canonicalize_url(&raw.url) else {
            continue;
        };
        let rank = raw.rank.max(1);
        let entry = by_canon.entry(canon).or_insert_with(|| MergedEntry {
            display_url: raw.url.trim().to_string(),
            title: None,
            snippet: None,
            published: None,
            best_per_source: [0; 7],
            best_rank: rank,
        });

        // Prefer https:// display URL when deduplicating http vs https hits.
        let trimmed_url = raw.url.trim();
        if !has_https_scheme(&entry.display_url) && has_https_scheme(trimmed_url) {
            entry.display_url.clear();
            entry.display_url.push_str(trimmed_url);
        }
        entry.best_rank = entry.best_rank.min(rank);
        let slot = &mut entry.best_per_source[raw.source.index()];
        *slot = if *slot == 0 { rank } else { (*slot).min(rank) };

        entry.title = pick_richer(entry.title.take(), raw.title);
        entry.snippet = pick_richer(entry.snippet.take(), raw.snippet);
        if entry.published.is_none() {
            entry.published = clean_opt(raw.published);
        }
    }

    let query_terms = tokenize_query_terms(query);
    let mut entries: Vec<(String, MergedEntry)> = by_canon.into_iter().collect();
    let tie_breaks: Vec<f64> = if query_terms.is_empty() || entries.is_empty() {
        vec![0.0; entries.len()]
    } else {
        let n = entries.len() as f64;
        let mut df = vec![0.0f64; query_terms.len()];
        let mut doc_stats: Vec<(Vec<f64>, f64)> = Vec::with_capacity(entries.len());
        let mut total_dl = 0.0f64;

        for (_, entry) in &entries {
            let title_lower = entry.title.as_deref().unwrap_or("").to_lowercase();
            let snippet_lower = entry.snippet.as_deref().unwrap_or("").to_lowercase();
            let dl = (title_lower.split_whitespace().count()
                + snippet_lower.split_whitespace().count())
            .max(1) as f64;
            total_dl += dl;
            let mut tfs = vec![0.0f64; query_terms.len()];
            for (i, term) in query_terms.iter().enumerate() {
                let tf_title = count_term_matches(&title_lower, term.as_str()) as f64;
                let tf_snippet = count_term_matches(&snippet_lower, term.as_str()) as f64;
                let tf = tf_snippet + tf_title * 2.0;
                if tf > 0.0 {
                    df[i] += 1.0;
                }
                tfs[i] = tf;
            }
            doc_stats.push((tfs, dl));
        }

        let avgdl = (total_dl / n).max(1.0);
        doc_stats
            .into_iter()
            .map(|(tfs, dl)| {
                let mut bm25 = 0.0f64;
                for (i, tf) in tfs.into_iter().enumerate() {
                    if tf <= 0.0 {
                        continue;
                    }
                    let idf = (((n - df[i] + 0.5) / (df[i] + 0.5)) + 1.0).ln();
                    let denom = tf + 1.2 * (1.0 - 0.75 + 0.75 * (dl / avgdl));
                    bm25 += idf * (tf * 2.2) / denom;
                }
                if bm25 > 0.0 {
                    0.003 * bm25 / (bm25 + 1.0)
                } else {
                    0.0
                }
            })
            .collect()
    };

    let mut scored: Vec<(f64, usize, String, SearchHit)> = Vec::with_capacity(entries.len());
    for ((canon_key, entry), tie_break) in entries.drain(..).zip(tie_breaks) {
        let mut rrf_score = 0.0f64;
        for source in SourceId::ALL {
            let rank = entry.best_per_source[source.index()];
            if rank > 0 {
                rrf_score += source.weight() / (RRF_K + (rank as f64));
            }
        }
        let hit = SearchHit {
            url: entry.display_url,
            title: entry.title,
            published: entry.published,
            content: entry.snippet,
        };
        scored.push((rrf_score + tie_break, entry.best_rank, canon_key, hit));
    }

    scored.sort_by(|a, b| {
        b.0.total_cmp(&a.0)
            .then_with(|| a.1.cmp(&b.1))
            .then_with(|| a.2.cmp(&b.2))
    });

    scored
        .into_iter()
        .take(max_results)
        .map(|(_, _, _, hit)| hit)
        .collect()
}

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

/// Passage extracted by Stage 2 Auto-Enrich along with whether it matched any query terms.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ExtractedPassage {
    pub text: String,
    pub matched_query: bool,
}

/// Extracts top query-relevant passages from rendered Markdown up to `max_chars` UTF-8 safe chars,
/// preserving document order and filtering navigation boilerplate.
#[cfg(test)]
pub(crate) fn extract_relevant_passages(
    query: &str,
    markdown: &str,
    max_chars: usize,
) -> Option<String> {
    let query_terms = tokenize_query_terms(query);
    extract_relevant_passages_with_terms(&query_terms, markdown, max_chars)
}

#[cfg(test)]
pub(crate) fn extract_relevant_passages_with_terms(
    query_terms: &[String],
    markdown: &str,
    max_chars: usize,
) -> Option<String> {
    extract_relevant_passages_scored(query_terms, markdown, max_chars).map(|p| p.text)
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

use mehh_ai::truncate_with_ellipsis;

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

    for (idx, block) in split_markdown_blocks(trimmed_md).into_iter().enumerate() {
        if block.is_empty() {
            continue;
        }
        if block.starts_with('#') && !block.contains('\n') {
            let level = block.bytes().take_while(|&b| b == b'#').count().clamp(1, 6);
            let h = block.trim_start_matches('#').trim();
            heading_stack.retain(|(lvl, _)| *lvl < level);
            if !h.is_empty() {
                heading_stack.push((level, h));
            }
            continue;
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
        let n = raw_candidates.len() as f64;
        let mut df = vec![0.0f64; query_terms.len()];
        let mut doc_stats: Vec<(Vec<f64>, f64)> = Vec::with_capacity(raw_candidates.len());
        let mut total_dl = 0.0f64;

        for cand in &raw_candidates {
            let block_lower = cand.block.to_lowercase();
            let heading_lower = cand.heading.as_deref().unwrap_or("").to_lowercase();
            let dl = (heading_lower.split_whitespace().count()
                + block_lower.split_whitespace().count())
            .max(1) as f64;
            total_dl += dl;

            let mut tfs = vec![0.0f64; query_terms.len()];
            for (i, term) in query_terms.iter().enumerate() {
                let tf_body = count_term_matches(&block_lower, term.as_str()) as f64;
                let tf_heading = count_term_matches(&heading_lower, term.as_str()) as f64;
                let tf = tf_body + tf_heading * 2.0;
                if tf > 0.0 {
                    df[i] += 1.0;
                }
                tfs[i] = tf;
            }
            doc_stats.push((tfs, dl));
        }

        let avgdl = (total_dl / n).max(1.0);
        for (cand, (tfs, dl)) in raw_candidates.into_iter().zip(doc_stats) {
            let mut bm25 = 0.0f64;
            let mut matched_any = false;
            for (i, tf) in tfs.into_iter().enumerate() {
                if tf <= 0.0 {
                    continue;
                }
                matched_any = true;
                let idf = (((n - df[i] + 0.5) / (df[i] + 0.5)) + 1.0).ln();
                let denom = tf + 1.2 * (1.0 - 0.75 + 0.75 * (dl / avgdl));
                bm25 += idf * (tf * 2.2) / denom;
            }
            let score = if matched_any {
                let code_bonus = if cand.block.contains("```") || cand.block.contains('`') {
                    0.15
                } else {
                    0.0
                };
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_classify_query_routes_dev_and_general_sources() {
        let rust = classify_query("cargo tokio spawn_blocking tutorial");
        assert!(rust.contains(&SourceId::DuckDuckGo));
        assert!(rust.contains(&SourceId::Bing));
        assert!(rust.contains(&SourceId::CratesIo));
        assert!(rust.len() <= MAX_STAGE1_SOURCES);

        let js = classify_query("npm react router v7 migration");
        assert!(js.contains(&SourceId::Npm));
        assert!(!js.contains(&SourceId::CratesIo));

        let qa = classify_query("why does rust panic E0382 borrow error");
        assert!(qa.contains(&SourceId::StackOverflow));
        assert!(qa.contains(&SourceId::CratesIo));

        let general = classify_query("what is photosynthesis");
        assert_eq!(
            general,
            vec![SourceId::DuckDuckGo, SourceId::Bing, SourceId::Wikipedia]
        );
    }

    #[test]
    fn test_canonicalize_url_strips_tracking_www_fragment_and_rejects_non_http() {
        assert_eq!(
            canonicalize_url("http://www.Example.COM/docs/?utm_source=bing&b=2&a=1&fbclid=xyz#top")
                .as_deref(),
            Some("https://example.com/docs?a=1&b=2")
        );
        assert_eq!(
            canonicalize_url("https://rust-lang.org/#section").as_deref(),
            Some("https://rust-lang.org/")
        );
        assert!(canonicalize_url("javascript:alert(1)").is_none());
        assert!(canonicalize_url("file:///etc/passwd").is_none());
    }

    #[test]
    fn test_fuse_and_rank_rrf_boosts_consensus_and_merges_best_fields() {
        let hits = vec![
            RawHit {
                source: SourceId::DuckDuckGo,
                rank: 1,
                url: "https://only-ddg.example/a".into(),
                title: Some("Only DDG".into()),
                snippet: Some("Single source top hit".into()),
                published: None,
            },
            RawHit {
                source: SourceId::DuckDuckGo,
                rank: 2,
                url: "http://consensus.example/page/?utm_medium=cpc".into(),
                title: Some("Short".into()),
                snippet: Some("Short snippet".into()),
                published: None,
            },
            RawHit {
                source: SourceId::Bing,
                rank: 2,
                url: "https://www.consensus.example/page".into(),
                title: Some("Consensus Authoritative Guide".into()),
                snippet: Some("Much longer detailed snippet from Bing".into()),
                published: Some("2026-11-01".into()),
            },
        ];

        let ranked = fuse_and_rank(hits, "", 10);
        assert_eq!(ranked.len(), 2);
        // Consensus result appearing in both DDG and Bing at rank 2 outranks single-source rank 1.
        assert_eq!(ranked[0].url, "https://www.consensus.example/page");
        assert_eq!(
            ranked[0].title.as_deref(),
            Some("Consensus Authoritative Guide")
        );
        assert_eq!(
            ranked[0].content.as_deref(),
            Some("Much longer detailed snippet from Bing")
        );
        assert_eq!(ranked[0].published.as_deref(), Some("2026-11-01"));
    }

    #[test]
    fn test_extract_relevant_passages_selects_matching_blocks_and_respects_utf8_boundaries() {
        let md = "\
- [Home](/home)
- [Docs](/docs)
- [Pricing](/pricing)
- [Login](/login)

# Introduction

Welcome to our general portal page with unrelated marketing copy.

# Tokio Blocking Pool

Use `tokio::task::spawn_blocking` when running synchronous CPU work or blocking file I/O so Tokio worker threads never stall.

Tài liệu tiếng Việt hỗ trợ tìm kiếm nhanh chóng với `spawn_blocking` và xử lý UTF-8 an toàn.";

        let passage = extract_relevant_passages("tokio spawn_blocking", md, 240).unwrap();
        assert!(passage.contains("Tokio Blocking Pool"));
        assert!(passage.contains("spawn_blocking"));
        assert!(!passage.contains("Pricing"));

        // Ensure multi-byte Vietnamese truncation does not panic or slice mid-codepoint.
        let vi_only = "Hướng dẫn lập trình tiếng Việt rất chi tiết về bất đồng bộ trong Rust với Tokio runtime.";
        let cut = extract_relevant_passages("tiếng Việt Rust", vi_only, 30).unwrap();
        assert!(cut.chars().count() <= 30);
    }

    #[test]
    fn canonicalize_url_keeps_ref_param_and_passages_preserve_heading_across_gap() {
        assert_ne!(
            canonicalize_url("https://github.com/org/repo/blob/main/lib.rs?ref=v1"),
            canonicalize_url("https://github.com/org/repo/blob/main/lib.rs?ref=v2")
        );

        let md = "\
# Memory Safety Details

This first introductory paragraph has no search keywords at all.

When writing unsafe Rust blocks, check alignment invariants carefully.

Unrelated trailing paragraph.";
        let passage = extract_relevant_passages("alignment invariants", md, 400).unwrap();
        assert!(
            passage.contains("### Memory Safety Details"),
            "heading was lost across non-matching gap paragraph: {passage}"
        );
    }

    #[test]
    fn stopword_word_boundary_boilerplate_guard_and_punctuation_and_fence_edges() {
        // 1. 2-letter stopwords & word boundaries prevent "in"/"to" matching inside login/continue boilerplate
        let terms = tokenize_query_terms("tokio runtime in rust");
        assert!(!terms.contains(&"in".to_string()));
        let boilerplate = "Please login to continue browsing our website and click the button.";
        let res = extract_relevant_passages_scored(&terms, boilerplate, 300).unwrap();
        assert!(!res.matched_query);

        // Technical 2-letter tokens are preserved and matched only at word boundaries
        let go_terms = tokenize_query_terms("go channels");
        assert!(go_terms.contains(&"go".to_string()));
        let false_go = extract_relevant_passages_scored(
            &["go".to_string()],
            "Good algorithms optimize cargo builds.",
            300,
        )
        .unwrap();
        assert!(!false_go.matched_query);

        // 2. Trailing dot does not break classify_query
        assert!(classify_query("explain serde.").contains(&SourceId::CratesIo));
        assert!(classify_query("fix E0382.").contains(&SourceId::StackOverflow));

        // 3. canonicalize_url strips credentials & fuse_and_rank handles uppercase HTTPS://
        assert_eq!(
            canonicalize_url("http://user:secret@Example.COM/path").as_deref(),
            Some("https://example.com/path")
        );
        let ranked = fuse_and_rank(
            vec![
                RawHit {
                    source: SourceId::DuckDuckGo,
                    rank: 1,
                    url: "http://example.com/a".into(),
                    title: None,
                    snippet: None,
                    published: None,
                },
                RawHit {
                    source: SourceId::Bing,
                    rank: 2,
                    url: "HTTPS://example.com/a".into(),
                    title: None,
                    snippet: None,
                    published: None,
                },
            ],
            "",
            5,
        );
        assert_eq!(ranked[0].url, "HTTPS://example.com/a");

        // 4. Heading preserved onto stronger second paragraph & deduplicated when both picked
        let multi = "\
# Memory Safety Details

Minor mention of invariants.

Alignment invariants and safety invariants and pointer invariants in unsafe Rust.";
        let out = extract_relevant_passages("alignment invariants", multi, 600).unwrap();
        assert_eq!(out.matches("### Memory Safety Details").count(), 1);
        assert!(out.contains("Minor mention"));

        // 5. Fenced code block containing blank line is kept intact
        let fenced = "\
Intro text.

```rust
fn first_tokio() {}

fn second_tokio() {}
```";
        let fenced_out = extract_relevant_passages("first_tokio", fenced, 400).unwrap();
        assert!(fenced_out.contains("fn second_tokio()"));

        // 6. Tiny max_chars <= 3 never exceeds max_chars
        let tiny = extract_relevant_passages("tokio", "tokio runtime guide", 2).unwrap();
        assert!(tiny.chars().count() <= 2, "got {tiny:?}");
    }

    #[test]
    fn extract_relevant_passages_preserves_h1_h2_h3_stack_and_bm25_length_norm() {
        let noisy_words: String = std::iter::repeat("filler ")
            .take(995)
            .chain(std::iter::once("oauth token flow"))
            .collect();
        let md = format!(
            "\
# Security

## Misc

{noisy_words}

## Auth

### OAuth Tokens

Use PKCE for OAuth token exchange.

## Empty Body Heading Match

### Callback Handler

See the configuration steps below."
        );

        let short_win =
            extract_relevant_passages("auth oauth token", &md, 140).expect("must extract");
        assert!(
            short_win.contains("### Security > Auth > OAuth Tokens"),
            "short exact nested section must outscore 1000-word noisy block and render full heading stack, got:\n{short_win}"
        );
        assert!(
            short_win.contains("Use PKCE for OAuth token exchange."),
            "got:\n{short_win}"
        );

        let heading_only = extract_relevant_passages_scored(
            &tokenize_query_terms("callback handler"),
            &md,
            200,
        )
        .expect("heading-only match must extract");
        assert!(
            heading_only.matched_query,
            "heading-only match must set matched_query = true"
        );
        assert!(
            heading_only
                .text
                .contains("### Security > Empty Body Heading Match > Callback Handler"),
            "heading-only match must inherit parent heading stack, got:\n{}",
            heading_only.text
        );
        assert!(heading_only.text.contains("See the configuration steps below."));
    }

    #[test]
    fn fuse_and_rank_tiebreaks_exact_error_code_or_crate_match_with_query() {
        let hits = vec![
            RawHit {
                source: SourceId::DuckDuckGo,
                rank: 1,
                url: "https://a-generic.example/rust".into(),
                title: Some("General Rust Async Programming Guide".into()),
                snippet: Some("Overview of futures and executors in Rust.".into()),
                published: None,
            },
            RawHit {
                source: SourceId::Bing,
                rank: 1,
                url: "https://z-exact.example/e0382".into(),
                title: Some("Fixing E0382 borrow of moved value in tokio".into()),
                snippet: Some("Resolve E0382 when spawning tokio tasks.".into()),
                published: None,
            },
        ];

        let ranked = fuse_and_rank(hits, "E0382 tokio", 10);
        assert_eq!(ranked.len(), 2);
        assert_eq!(
            ranked[0].url, "https://z-exact.example/e0382",
            "query-aware BM25 tie-break must promote exact E0382/tokio match over equal-RRF generic hit"
        );
    }
}
