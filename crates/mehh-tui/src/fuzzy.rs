//! Fuzzy matching and filtering utilities ported from TypeScript `packages/tui/src/fuzzy.ts`.
//! Matches if all query characters appear in order (not necessarily consecutive).
//! Lower score = better match.

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FuzzyMatch {
    pub matches: bool,
    pub score: f64,
}

#[inline]
fn is_word_sep_byte(b: u8) -> bool {
    matches!(
        b,
        b' ' | b'\t' | b'\n' | b'\r' | b'-' | b'_' | b'.' | b'/' | b':'
    )
}

#[inline]
fn is_word_sep_char(c: char) -> bool {
    matches!(
        c,
        ' ' | '\t' | '\n' | '\r' | '-' | '_' | '.' | '/' | ':'
    )
}

fn score_positions_ascii(text: &[u8], positions: &[usize]) -> f64 {
    let mut score = 0.0;
    let mut last_match_index: isize = -1;
    let mut consecutive_matches: usize = 0;

    for &i in positions {
        if last_match_index == i as isize - 1 {
            consecutive_matches += 1;
            score -= (consecutive_matches as f64) * 5.0;
        } else {
            consecutive_matches = 0;
            if last_match_index >= 0 {
                score += ((i as isize - last_match_index - 1) as f64) * 2.0;
            }
        }

        if i == 0 || is_word_sep_byte(text[i - 1]) {
            score -= 10.0;
        }

        score += (i as f64) * 0.1;
        last_match_index = i as isize;
    }

    score
}

#[inline]
fn score_contiguous_ascii(text: &[u8], start: usize, q_len: usize) -> f64 {
    let q = q_len as f64;
    let s = start as f64;
    let consec_sum = if start == 0 {
        q * (q + 1.0) * 0.5
    } else {
        (q - 1.0) * q * 0.5
    };
    let mut score = -5.0 * consec_sum + 0.1 * (q * s + (q - 1.0) * q * 0.5);
    for i in start..start + q_len {
        if i == 0 || is_word_sep_byte(text[i - 1]) {
            score -= 10.0;
        }
    }
    score
}

fn match_prepared_ascii(
    query: &[u8],
    text: &[u8],
    positions: &mut Vec<usize>,
) -> FuzzyMatch {
    if query.is_empty() {
        return FuzzyMatch {
            matches: true,
            score: 0.0,
        };
    }

    if query.len() > text.len() {
        return FuzzyMatch {
            matches: false,
            score: 0.0,
        };
    }

    positions.clear();
    let mut start_idx = 0usize;
    for &qb in query {
        let Some(offset) = text[start_idx..].iter().position(|&tb| tb == qb) else {
            return FuzzyMatch {
                matches: false,
                score: 0.0,
            };
        };
        let idx = start_idx + offset;
        positions.push(idx);
        start_idx = idx + 1;
    }

    let mut score = score_positions_ascii(text, positions);

    let q_len = query.len();
    let first_pos = positions[0];
    if !(first_pos == 0 && positions[q_len - 1] == q_len - 1) {
        for (rel_start, window) in text[first_pos..].windows(q_len).enumerate() {
            if window == query {
                let contig_score = score_contiguous_ascii(text, first_pos + rel_start, q_len);
                if contig_score < score {
                    score = contig_score;
                }
            }
        }
    }

    if query == text {
        score -= 100.0;
    }

    FuzzyMatch {
        matches: true,
        score,
    }
}

fn score_positions(text_chars: &[char], positions: &[usize]) -> f64 {
    let mut score = 0.0;
    let mut last_match_index: isize = -1;
    let mut consecutive_matches: usize = 0;

    for &i in positions {
        // Reward consecutive matches
        if last_match_index == i as isize - 1 {
            consecutive_matches += 1;
            score -= (consecutive_matches as f64) * 5.0;
        } else {
            consecutive_matches = 0;
            // Penalize gaps
            if last_match_index >= 0 {
                score += ((i as isize - last_match_index - 1) as f64) * 2.0;
            }
        }

        // Reward word boundary matches
        if i == 0 || is_word_sep_char(text_chars[i - 1]) {
            score -= 10.0;
        }

        // Slight penalty for later matches
        score += (i as f64) * 0.1;

        last_match_index = i as isize;
    }

    score
}

#[inline]
fn score_contiguous(text_chars: &[char], start: usize, q_len: usize) -> f64 {
    let q = q_len as f64;
    let s = start as f64;
    let consec_sum = if start == 0 {
        q * (q + 1.0) * 0.5
    } else {
        (q - 1.0) * q * 0.5
    };
    let mut score = -5.0 * consec_sum + 0.1 * (q * s + (q - 1.0) * q * 0.5);
    for i in start..start + q_len {
        if i == 0 || is_word_sep_char(text_chars[i - 1]) {
            score -= 10.0;
        }
    }
    score
}

fn match_prepared_chars(
    normalized_query: &str,
    query_chars: &[char],
    text_lower: &str,
    text_chars: &[char],
    positions: &mut Vec<usize>,
) -> FuzzyMatch {
    if query_chars.is_empty() {
        return FuzzyMatch {
            matches: true,
            score: 0.0,
        };
    }

    if query_chars.len() > text_chars.len() {
        return FuzzyMatch {
            matches: false,
            score: 0.0,
        };
    }

    // Greedy alignment: each query character at its first occurrence after the previous one.
    positions.clear();
    let mut last_match_index: isize = -1;

    for &qc in query_chars {
        let start_idx = (last_match_index + 1) as usize;
        let found = text_chars[start_idx..]
            .iter()
            .position(|&tc| tc == qc)
            .map(|offset| start_idx + offset);

        match found {
            Some(idx) => {
                positions.push(idx);
                last_match_index = idx as isize;
            }
            None => {
                return FuzzyMatch {
                    matches: false,
                    score: 0.0,
                };
            }
        }
    }

    let mut score = score_positions(text_chars, positions);

    // The greedy alignment can scatter the query over an earlier, unrelated part of the text.
    // Also score every contiguous occurrence and keep the best alignment.
    let q_len = query_chars.len();
    let first_pos = positions[0];
    if !(first_pos == 0 && positions[q_len - 1] == q_len - 1) {
        for (rel_start, window) in text_chars[first_pos..].windows(q_len).enumerate() {
            if window == query_chars {
                let contig_score = score_contiguous(text_chars, first_pos + rel_start, q_len);
                if contig_score < score {
                    score = contig_score;
                }
            }
        }
    }

    if normalized_query == text_lower {
        score -= 100.0;
    }

    FuzzyMatch {
        matches: true,
        score,
    }
}

struct PreparedToken {
    lower: String,
    chars: Vec<char>,
    is_ascii: bool,
    swapped: Option<(String, Vec<char>)>,
}

impl PreparedToken {
    fn new(token: &str) -> Self {
        let lower = token.to_lowercase();
        let is_ascii = lower.is_ascii();
        let chars: Vec<char> = if is_ascii {
            Vec::new()
        } else {
            lower.chars().collect()
        };
        let swapped = if let Some((letters, digits)) = split_letters_digits(&lower) {
            let s = format!("{digits}{letters}");
            let sc: Vec<char> = if is_ascii {
                Vec::new()
            } else {
                s.chars().collect()
            };
            Some((s, sc))
        } else if let Some((digits, letters)) = split_digits_letters(&lower) {
            let s = format!("{letters}{digits}");
            let sc: Vec<char> = if is_ascii {
                Vec::new()
            } else {
                s.chars().collect()
            };
            Some((s, sc))
        } else {
            None
        };
        Self {
            lower,
            chars,
            is_ascii,
            swapped,
        }
    }

    fn is_empty(&self) -> bool {
        self.lower.is_empty()
    }

    fn match_ascii(
        &self,
        text_lower_bytes: &[u8],
        positions: &mut Vec<usize>,
    ) -> FuzzyMatch {
        let primary = match_prepared_ascii(self.lower.as_bytes(), text_lower_bytes, positions);
        if primary.matches {
            return primary;
        }
        let Some((ref swapped_lower, _)) = self.swapped else {
            return primary;
        };
        let swapped_match =
            match_prepared_ascii(swapped_lower.as_bytes(), text_lower_bytes, positions);
        if !swapped_match.matches {
            return primary;
        }
        FuzzyMatch {
            matches: true,
            score: swapped_match.score + 5.0,
        }
    }

    fn match_prepared(
        &self,
        text_lower: &str,
        text_chars: &[char],
        positions: &mut Vec<usize>,
    ) -> FuzzyMatch {
        if self.is_ascii && text_lower.is_ascii() {
            return self.match_ascii(text_lower.as_bytes(), positions);
        }
        let owned_chars;
        let query_chars = if self.chars.is_empty() && !self.lower.is_empty() {
            owned_chars = self.lower.chars().collect::<Vec<char>>();
            &owned_chars
        } else {
            &self.chars
        };
        let primary = match_prepared_chars(
            &self.lower,
            query_chars,
            text_lower,
            text_chars,
            positions,
        );
        if primary.matches {
            return primary;
        }
        let Some((ref swapped_lower, ref swapped_chars)) = self.swapped else {
            return primary;
        };
        let owned_swapped;
        let swapped_q_chars = if swapped_chars.is_empty() && !swapped_lower.is_empty() {
            owned_swapped = swapped_lower.chars().collect::<Vec<char>>();
            &owned_swapped
        } else {
            swapped_chars
        };
        let swapped_match = match_prepared_chars(
            swapped_lower,
            swapped_q_chars,
            text_lower,
            text_chars,
            positions,
        );
        if !swapped_match.matches {
            return primary;
        }
        FuzzyMatch {
            matches: true,
            score: swapped_match.score + 5.0,
        }
    }
}

fn split_letters_digits(s: &str) -> Option<(&str, &str)> {
    let bytes = s.as_bytes();
    if bytes.is_empty() {
        return None;
    }
    let letter_count = bytes.iter().take_while(|b| b.is_ascii_lowercase()).count();
    if letter_count == 0 {
        return None;
    }
    let digit_count = bytes[letter_count..]
        .iter()
        .take_while(|b| b.is_ascii_digit())
        .count();
    if digit_count > 0 && letter_count + digit_count == bytes.len() {
        Some((&s[..letter_count], &s[letter_count..]))
    } else {
        None
    }
}

fn split_digits_letters(s: &str) -> Option<(&str, &str)> {
    let bytes = s.as_bytes();
    if bytes.is_empty() {
        return None;
    }
    let digit_count = bytes.iter().take_while(|b| b.is_ascii_digit()).count();
    if digit_count == 0 {
        return None;
    }
    let letter_count = bytes[digit_count..]
        .iter()
        .take_while(|b| b.is_ascii_lowercase())
        .count();
    if letter_count > 0 && digit_count + letter_count == bytes.len() {
        Some((&s[..digit_count], &s[digit_count..]))
    } else {
        None
    }
}

/// Matches if all characters in `query` appear in order in `text`.
/// Lower score = better match.
pub fn fuzzy_match(query: &str, text: &str) -> FuzzyMatch {
    let token = PreparedToken::new(query);
    if token.is_empty() {
        return FuzzyMatch {
            matches: true,
            score: 0.0,
        };
    }
    let mut positions = Vec::with_capacity(token.lower.len());
    if token.is_ascii && text.is_ascii() {
        let text_lower_bytes: Vec<u8> = text.bytes().map(|b| b.to_ascii_lowercase()).collect();
        return token.match_ascii(&text_lower_bytes, &mut positions);
    }
    let text_lower = text.to_lowercase();
    let text_chars: Vec<char> = text_lower.chars().collect();
    token.match_prepared(&text_lower, &text_chars, &mut positions)
}

/// Filter and sort items by fuzzy match quality, returning matched item indices and references.
/// Supports whitespace- and slash-separated tokens: all tokens must match.
pub fn fuzzy_filter_indexed<'a, T, S: AsRef<str>>(
    items: &'a [T],
    query: &str,
    get_text: impl Fn(&T) -> S,
) -> Vec<(usize, &'a T)> {
    let query_trimmed = query.trim();
    if query_trimmed.is_empty() {
        return items.iter().enumerate().collect();
    }

    let prepared_tokens: Vec<PreparedToken> = query_trimmed
        .split(|c: char| c.is_whitespace() || c == '/')
        .filter(|t| !t.is_empty())
        .map(PreparedToken::new)
        .collect();

    if prepared_tokens.is_empty() {
        return items.iter().enumerate().collect();
    }

    let all_tokens_ascii = prepared_tokens.iter().all(|t| t.is_ascii);
    let min_ascii_len = prepared_tokens
        .iter()
        .map(|t| t.lower.len())
        .max()
        .unwrap_or(0);
    let mut results: Vec<(usize, &'a T, f64)> = Vec::new();
    let mut text_lower_bytes: Vec<u8> = Vec::new();
    let mut text_chars: Vec<char> = Vec::new();
    let mut positions: Vec<usize> = Vec::new();

    for (idx, item) in items.iter().enumerate() {
        let text_ref = get_text(item);
        let text_s = text_ref.as_ref();

        let mut total_score = 0.0;
        let mut all_match = true;

        if all_tokens_ascii && text_s.is_ascii() {
            if text_s.len() < min_ascii_len {
                continue;
            }
            text_lower_bytes.clear();
            text_lower_bytes.extend(text_s.bytes().map(|b| b.to_ascii_lowercase()));
            for token in &prepared_tokens {
                let m = token.match_ascii(&text_lower_bytes, &mut positions);
                if m.matches {
                    total_score += m.score;
                } else {
                    all_match = false;
                    break;
                }
            }
        } else {
            let text_lower = text_s.to_lowercase();
            text_chars.clear();
            text_chars.extend(text_lower.chars());

            for token in &prepared_tokens {
                let m = token.match_prepared(&text_lower, &text_chars, &mut positions);
                if m.matches {
                    total_score += m.score;
                } else {
                    all_match = false;
                    break;
                }
            }
        }

        if all_match {
            results.push((idx, item, total_score));
        }
    }

    results.sort_by(|a, b| a.2.total_cmp(&b.2));

    results.into_iter().map(|(idx, item, _)| (idx, item)).collect()
}

/// Filter and sort items by fuzzy match quality (best matches first).
/// Supports whitespace- and slash-separated tokens: all tokens must match.
pub fn fuzzy_filter<'a, T, S: AsRef<str>>(
    items: &'a [T],
    query: &str,
    get_text: impl Fn(&T) -> S,
) -> Vec<&'a T> {
    fuzzy_filter_indexed(items, query, get_text)
        .into_iter()
        .map(|(_, item)| item)
        .collect()
}

fn damerau_levenshtein_slices<T: Copy + Eq>(a: &[T], b: &[T], norm: fn(T) -> T) -> usize {
    let n = a.len();
    let m = b.len();
    if n == 0 {
        return m;
    }
    if m == 0 {
        return n;
    }
    let mut prev2 = vec![0usize; m + 1];
    let mut prev1: Vec<usize> = (0..=m).collect();
    let mut curr = vec![0usize; m + 1];
    for i in 1..=n {
        curr[0] = i;
        let ai = norm(a[i - 1]);
        let a_prev = if i > 1 { Some(norm(a[i - 2])) } else { None };
        for j in 1..=m {
            let bj = norm(b[j - 1]);
            let cost = usize::from(ai != bj);
            let mut best = (prev1[j] + 1)
                .min(curr[j - 1] + 1)
                .min(prev1[j - 1] + cost);
            if let Some(ai2) = a_prev {
                if j > 1 && ai == norm(b[j - 2]) && ai2 == bj {
                    best = best.min(prev2[j - 2] + 1);
                }
            }
            curr[j] = best;
        }
        std::mem::swap(&mut prev2, &mut prev1);
        std::mem::swap(&mut prev1, &mut curr);
    }
    prev1[m]
}

fn damerau_levenshtein_ci(a: &str, b: &str) -> usize {
    if a.is_ascii() && b.is_ascii() {
        return damerau_levenshtein_slices(a.as_bytes(), b.as_bytes(), |byte| {
            byte.to_ascii_lowercase()
        });
    }
    let a_chars: Vec<char> = a.chars().map(|c| c.to_ascii_lowercase()).collect();
    let b_chars: Vec<char> = b.chars().map(|c| c.to_ascii_lowercase()).collect();
    damerau_levenshtein_slices(&a_chars, &b_chars, |ch| ch)
}

/// Suggest the closest candidate string within a conservative Damerau-Levenshtein budget (max 1-3).
pub fn suggest_closest<'a>(needle: &str, candidates: &[&'a str]) -> Option<&'a str> {
    let trimmed = needle.trim();
    if trimmed.is_empty() || candidates.is_empty() {
        return None;
    }
    let needle_len = trimmed.chars().count();
    let max_dist = if needle_len <= 3 {
        1
    } else if needle_len <= 6 {
        2
    } else {
        3
    };
    let mut best: Option<(&'a str, usize, usize)> = None;
    for &cand in candidates {
        let cand_len = cand.chars().count();
        let len_diff = cand_len.abs_diff(needle_len);
        if len_diff > max_dist {
            continue;
        }
        let dist = damerau_levenshtein_ci(trimmed, cand);
        if dist <= max_dist && dist * 2 <= needle_len.max(cand_len) {
            let replace = match best {
                None => true,
                Some((prev, prev_dist, prev_len_diff)) => {
                    dist < prev_dist
                        || (dist == prev_dist
                            && (len_diff < prev_len_diff
                                || (len_diff == prev_len_diff && cand < prev)))
                }
            };
            if replace {
                best = Some((cand, dist, len_diff));
            }
        }
    }
    best.map(|(cand, _, _)| cand)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_empty_query_matches_everything_with_zero_score() {
        let result = fuzzy_match("", "anything");
        assert!(result.matches);
        assert_eq!(result.score, 0.0);
    }

    #[test]
    fn test_query_longer_than_text_does_not_match() {
        let result = fuzzy_match("longquery", "short");
        assert!(!result.matches);
    }

    #[test]
    fn test_exact_match_has_good_score() {
        let result = fuzzy_match("test", "test");
        assert!(result.matches);
        assert!(result.score < 0.0);
    }

    #[test]
    fn test_characters_must_appear_in_order() {
        let match_in_order = fuzzy_match("abc", "aXbXc");
        assert!(match_in_order.matches);

        let match_out_of_order = fuzzy_match("abc", "cba");
        assert!(!match_out_of_order.matches);
    }

    #[test]
    fn test_case_insensitive_matching() {
        let result = fuzzy_match("ABC", "abc");
        assert!(result.matches);

        let result2 = fuzzy_match("abc", "ABC");
        assert!(result2.matches);
    }

    #[test]
    fn test_consecutive_matches_score_better_than_scattered_matches() {
        let consecutive = fuzzy_match("foo", "foobar");
        let scattered = fuzzy_match("foo", "f_o_o_bar");

        assert!(consecutive.matches);
        assert!(scattered.matches);
        assert!(consecutive.score < scattered.score);
    }

    #[test]
    fn test_word_boundary_matches_score_better() {
        let at_boundary = fuzzy_match("fb", "foo-bar");
        let not_at_boundary = fuzzy_match("fb", "afbx");

        assert!(at_boundary.matches);
        assert!(not_at_boundary.matches);
        assert!(at_boundary.score < not_at_boundary.score);
    }

    #[test]
    fn test_scores_contiguous_occurrence_instead_of_earlier_scattered_alignment() {
        let opus = fuzzy_match("opus", "openrouter openrouter/anthropic/claude-opus-4.1");
        let sonnet = fuzzy_match("opus", "openrouter openrouter/anthropic/claude-sonnet-4.5");
        let gpt_oss = fuzzy_match("opus", "openrouter openrouter/openai/gpt-oss-120b");

        assert!(opus.score < sonnet.score);
        assert!(opus.score < gpt_oss.score);
    }

    #[test]
    fn test_uses_best_contiguous_occurrence_not_first() {
        let embedded_first = fuzzy_match("opus", "xxopus opus");
        let boundary_only = fuzzy_match("opus", "xxxxxx opus");

        assert!((embedded_first.score - boundary_only.score).abs() < 1e-6);
    }

    #[test]
    fn test_matches_swapped_alpha_numeric_tokens() {
        let result = fuzzy_match("codex52", "gpt-5.2-codex");
        assert!(result.matches);
    }

    #[test]
    fn test_filter_empty_query_returns_all_items_unchanged() {
        let items = vec!["apple", "banana", "cherry"];
        let result = fuzzy_filter(&items, "", |x| *x);
        assert_eq!(result, items.iter().collect::<Vec<_>>());
    }

    #[test]
    fn test_filter_filters_out_non_matching_items() {
        let items = vec!["apple", "banana", "cherry"];
        let result = fuzzy_filter(&items, "an", |x| *x);
        assert!(result.contains(&&"banana"));
        assert!(!result.contains(&&"apple"));
        assert!(!result.contains(&&"cherry"));
    }

    #[test]
    fn test_filter_sorts_results_by_match_quality() {
        let items = vec!["a_p_p", "app", "application"];
        let result = fuzzy_filter(&items, "app", |x| *x);
        assert_eq!(*result[0], "app");
    }

    #[test]
    fn test_filter_prioritizes_exact_matches_over_longer_prefix_matches() {
        let items = vec!["clone", "cl"];
        let result = fuzzy_filter(&items, "cl", |x| *x);
        assert_eq!(result, vec![&"cl", &"clone"]);
    }

    #[test]
    fn test_filter_ranks_contiguous_above_shared_provider_prefix() {
        let items = vec![
            "radius radius/gpt-5.4 radius gpt-5.4 GPT 5.4",
            "radius radius/agentic radius agentic Agentic",
            "radius radius/gpt-6-sol radius gpt-6-sol GPT 6 Sol",
            "radius radius/gpt-6-astra radius gpt-6-astra GPT 6 Astra",
        ];
        let result = fuzzy_filter(&items, "astra", |x| *x);
        assert_eq!(*result[0], items[3]);
    }

    #[test]
    fn test_filter_matches_slash_separated_queries_against_reordered_text() {
        struct Model {
            id: &'static str,
            provider: &'static str,
        }
        let items = vec![Model {
            id: "gpt-5.5",
            provider: "openai-codex",
        }];
        let result = fuzzy_filter(&items, "openai-codex/gpt-5.5", |m| {
            format!("{} {}", m.id, m.provider)
        });
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].id, "gpt-5.5");
    }

    #[test]
    fn test_ascii_fast_path_and_unicode_parity() {
        // Verify start==0 and start>0 contiguous scoring match reference score_positions
        let exact = fuzzy_match("abc", "abc");
        let prefix = fuzzy_match("abc", "abcdef");
        assert!(exact.score < prefix.score);
        assert!((prefix.score - (-5.0 * 6.0 + 0.1 * 3.0 - 10.0)).abs() < 1e-9);

        // Unicode query and Unicode text still match and rank cleanly
        let items = vec!["tệp-cấu-hình", "tệp mẫu", "other"];
        let res = fuzzy_filter(&items, "tệp", |s| *s);
        assert_eq!(res.len(), 2);

        // Greek Final_Sigma parity between fuzzy_match and fuzzy_filter_indexed
        assert!(fuzzy_match("ΟΣ", "ΟΣ").matches);
        assert_eq!(fuzzy_filter_indexed(&["ΟΣ"], "ΟΣ", |s| *s).len(), 1);

        // Short-text early skip & mixed ASCII-query/Unicode-text parity
        let short_items = vec!["ab", "abcd", "ab_tệp"];
        let short_res = fuzzy_filter_indexed(&short_items, "abcd", |s| *s);
        assert_eq!(short_res.len(), 1);
        let mixed = fuzzy_filter_indexed(&short_items, "tệp", |s| *s);
        assert_eq!(mixed.len(), 1);
        assert!(fuzzy_match("ab", "ab_tệp").matches);
    }

    fn reference_damerau_levenshtein_full_matrix(a: &str, b: &str) -> usize {
        let a_chars: Vec<char> = a.to_ascii_lowercase().chars().collect();
        let b_chars: Vec<char> = b.to_ascii_lowercase().chars().collect();
        let n = a_chars.len();
        let m = b_chars.len();
        if n == 0 {
            return m;
        }
        if m == 0 {
            return n;
        }
        let mut dp = vec![vec![0usize; m + 1]; n + 1];
        for (i, row) in dp.iter_mut().enumerate() {
            row[0] = i;
        }
        for (j, cell) in dp[0].iter_mut().enumerate() {
            *cell = j;
        }
        for i in 1..=n {
            for j in 1..=m {
                let cost = usize::from(a_chars[i - 1] != b_chars[j - 1]);
                let mut best = (dp[i - 1][j] + 1)
                    .min(dp[i][j - 1] + 1)
                    .min(dp[i - 1][j - 1] + cost);
                if i > 1
                    && j > 1
                    && a_chars[i - 1] == b_chars[j - 2]
                    && a_chars[i - 2] == b_chars[j - 1]
                {
                    best = best.min(dp[i - 2][j - 2] + 1);
                }
                dp[i][j] = best;
            }
        }
        dp[n][m]
    }

    #[test]
    fn damerau_levenshtein_ci_handles_ascii_transpositions_and_unicode() {
        assert_eq!(damerau_levenshtein_ci("", ""), 0);
        assert_eq!(damerau_levenshtein_ci("abc", ""), 3);
        assert_eq!(damerau_levenshtein_ci("", "abcd"), 4);
        assert_eq!(damerau_levenshtein_ci("Commit", "cOmMiT"), 0);
        assert_eq!(damerau_levenshtein_ci("ab", "ba"), 1);
        assert_eq!(damerau_levenshtein_ci("form", "from"), 1);
        assert_eq!(damerau_levenshtein_ci("abc", "ac"), 1);
        assert_eq!(damerau_levenshtein_ci("ac", "abc"), 1);
        assert_eq!(damerau_levenshtein_ci("ti\u{1ebf}ng", "tieng"), 1);
        assert_eq!(
            damerau_levenshtein_ci("\u{65e5}\u{672c}", "\u{672c}\u{65e5}"),
            1
        );

        let pairs = [
            ("", ""),
            ("abc", ""),
            ("", "xyz"),
            ("Help", "help"),
            ("ab", "ba"),
            ("abcdef", "abcfed"),
            ("ca", "abc"),
            ("ti\u{1ebf}ng", "tieng"),
            ("Ti\u{1ebf}ng Vi\u{1ec7}t", "ti\u{1ebf}ng vi\u{1ec7}t"),
            ("TI\u{1EBE}NG", "ti\u{1ebf}ng"),
            ("\u{65e5}\u{672c}\u{8a9e}", "\u{65e5}\u{8a9e}\u{672c}"),
            ("g\u{00f5}abc", "goab"),
        ];
        for (a, b) in pairs {
            assert_eq!(
                damerau_levenshtein_ci(a, b),
                reference_damerau_levenshtein_full_matrix(a, b),
                "mismatch for ({a:?}, {b:?})"
            );
            assert_eq!(
                damerau_levenshtein_ci(b, a),
                reference_damerau_levenshtein_full_matrix(b, a),
                "mismatch for ({b:?}, {a:?})"
            );
        }
    }

    #[test]
    fn suggest_closest_picks_best_candidate_within_threshold() {
        let cmds = ["help", "commit", "status", "checkout", "interactive"];
        assert_eq!(suggest_closest("hlp", &cmds), Some("help"));
        assert_eq!(suggest_closest("hlep", &cmds), Some("help"));
        assert_eq!(suggest_closest("COMMTI", &cmds), Some("commit"));
        assert_eq!(suggest_closest("sttaus", &cmds), Some("status"));
        assert_eq!(suggest_closest("zzzzzzz", &cmds), None);
        assert_eq!(suggest_closest("   ", &cmds), None);
        assert_eq!(suggest_closest("help", &[]), None);
        assert_eq!(
            suggest_closest("tieng", &["ti\u{1ebf}ng", "khac"]),
            Some("ti\u{1ebf}ng")
        );
    }
}
