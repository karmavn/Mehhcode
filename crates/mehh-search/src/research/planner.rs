//! Deterministic query planning.

use std::collections::{BTreeMap, BTreeSet};

use crate::evidence::char_prefix;
use crate::query::{MAX_QUERY_CHARS, QueryUnderstanding};

/// Follow-up queries one run may add after its first stage.
pub(crate) const MAX_FOLLOW_UPS: usize = 3;
/// Terms kept in a generated query.
const MAX_QUERY_TERMS: usize = 6;
/// Entities must appear in this many sources to be worth a follow-up.
const MIN_ENTITY_SOURCES: usize = 2;

/// Plans first-stage queries from the question alone: its sub-questions, its
/// combined entities, then localised expansions.
pub(crate) fn fallback_queries(question: &str, max: usize) -> Vec<String> {
    let base = question.trim();
    let mut queries = vec![base.to_string()];
    // Bangs and `:lang` filters are engine syntax, not terms to recombine.
    let has_syntax = base
        .split_whitespace()
        .any(|word| word.starts_with(['!', ':', '<']));
    if !has_syntax {
        let understanding = QueryUnderstanding::analyze(base);
        queries.extend(
            understanding
                .ranking_hints()
                .questions
                .iter()
                .map(|terms| terms.join(" ")),
        );
        if (2..=MAX_QUERY_TERMS).contains(&understanding.entities.len()) {
            queries.push(understanding.entities.join(" "));
        }
    }
    let suffixes = if base
        .chars()
        .any(|ch| matches!(ch, '\u{AC00}'..='\u{D7A3}' | '\u{3130}'..='\u{318F}'))
    {
        ["개요", "모범 사례", "예시"]
    } else if base
        .chars()
        .any(|ch| matches!(ch, '\u{3040}'..='\u{30FF}' | '\u{4E00}'..='\u{9FFF}'))
    {
        ["概要", "ベストプラクティス", "例"]
    } else {
        ["overview", "best practices", "examples"]
    };
    queries.extend(suffixes.iter().map(|suffix| {
        let prefix = char_prefix(base, MAX_QUERY_CHARS - suffix.chars().count() - 1);
        format!("{} {suffix}", prefix.trim_end())
    }));
    distinct_queries(queries, max)
}

/// Trims queries and drops blank or repeated ones, ignoring case and spacing.
pub(crate) fn distinct_queries(queries: Vec<String>, max: usize) -> Vec<String> {
    let mut seen = BTreeSet::new();
    queries
        .into_iter()
        .map(|query| {
            char_prefix(query.trim(), MAX_QUERY_CHARS)
                .trim_end()
                .to_string()
        })
        .filter(|query| !query.is_empty() && seen.insert(query_key(query)))
        .take(max)
        .collect()
}

fn query_key(query: &str) -> String {
    query
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

/// Lowercase topic terms of a text, in order of appearance.
///
/// Hiragana separates terms, which splits unspaced Japanese at its particles
/// ("Rustの所有権とは" gives "rust" and "所有権").
pub(crate) fn focus_terms(text: &str) -> Vec<String> {
    let mut terms: Vec<String> = Vec::new();
    let mut push = |run: &mut String| {
        let term = std::mem::take(run);
        let term = term.trim_matches(|c: char| !c.is_alphanumeric());
        let long_enough = if term.is_ascii() {
            term.len() >= 3 || term.chars().any(|c| c.is_ascii_digit())
        } else {
            term.chars().count() >= 2
        };
        if long_enough && !GENERIC_TERMS.contains(&term) && !terms.iter().any(|t| t == term) {
            terms.push(term.to_string());
        }
    };
    let mut run = String::new();
    for c in text.to_lowercase().chars() {
        let hiragana = matches!(c, '\u{3040}'..='\u{309F}');
        let inner = matches!(c, '.' | '_' | '+' | '#') && run.is_ascii() && !run.is_empty();
        let script_change = run
            .chars()
            .next_back()
            .is_some_and(|last| last.is_ascii() != c.is_ascii());
        if script_change {
            push(&mut run);
        }
        if inner || (c.is_alphanumeric() && !hiragana) {
            run.push(c);
        } else {
            push(&mut run);
        }
    }
    push(&mut run);
    terms
}

/// Whether `text` (lowercase) mentions `term`.
pub(crate) fn mentions(text: &str, term: &str) -> bool {
    if crate::query::contains_concept(text, term) {
        return true;
    }
    if term.is_ascii() {
        // Only a plural `s` separates many titles from the question's noun.
        return term.len() >= 4 && crate::query::contains_concept(text, &format!("{term}s"))
            || term
                .strip_suffix('s')
                .is_some_and(|stem| stem.len() >= 4 && crate::query::contains_concept(text, stem));
    }
    // Korean attaches a one-syllable particle to the noun.
    let chars: Vec<char> = term.chars().collect();
    let hangul = chars.iter().all(|c| matches!(c, '\u{AC00}'..='\u{D7A3}'));
    hangul
        && chars.len() >= 3
        && text.contains(&chars[..chars.len() - 1].iter().collect::<String>())
}

/// Generates follow-up queries from what the first stage left open.
///
/// Question terms no source mentions come first, then names that several
/// sources share but no query asked for. An empty result means the first
/// stage already covered the question.
pub(crate) fn follow_up_queries(
    question: &str,
    sources: &[(&str, &str)],
    searched: &[String],
    max: usize,
) -> Vec<String> {
    let terms = focus_terms(question);
    if terms.is_empty() || sources.is_empty() {
        return Vec::new();
    }
    let texts: Vec<String> = sources
        .iter()
        .map(|(title, snippet)| format!("{title} {snippet}").to_lowercase())
        .collect();
    let (covered, uncovered): (Vec<&String>, Vec<&String>) = terms
        .iter()
        .partition(|term| texts.iter().any(|text| mentions(text, term)));
    let anchor: Vec<&str> = covered
        .iter()
        .take(MAX_QUERY_TERMS / 2)
        .map(|term| term.as_str())
        .collect();

    let mut queries: Vec<String> = Vec::new();
    if !uncovered.is_empty() {
        // One anchor keeps the topic without repeating the whole question.
        let missing = uncovered.iter().map(|term| term.as_str());
        queries.push(
            anchor
                .iter()
                .copied()
                .take(1)
                .chain(missing)
                .take(MAX_QUERY_TERMS)
                .collect::<Vec<_>>()
                .join(" "),
        );
    }

    let mut support: BTreeMap<String, usize> = BTreeMap::new();
    for (title, snippet) in sources {
        let entities: BTreeSet<String> = QueryUnderstanding::analyze(title)
            .entities
            .into_iter()
            .chain(QueryUnderstanding::analyze(snippet).entities)
            .flat_map(|entity| focus_terms(&entity))
            .collect();
        for entity in entities {
            *support.entry(entity).or_default() += 1;
        }
    }
    let known = format!("{question} {}", searched.join(" ")).to_lowercase();
    let mut shared: Vec<(String, usize)> = support
        .into_iter()
        .filter(|(entity, count)| {
            *count >= MIN_ENTITY_SOURCES
                && !entity.chars().all(|c| c.is_ascii_digit())
                && !mentions(&known, entity)
        })
        .collect();
    shared.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let base = if anchor.is_empty() {
        terms
            .iter()
            .take(MAX_QUERY_TERMS / 2)
            .map(String::as_str)
            .collect()
    } else {
        anchor
    }
    .join(" ");
    queries.extend(shared.iter().map(|(entity, _)| format!("{base} {entity}")));

    let searched: BTreeSet<String> = searched.iter().map(|query| query_key(query)).collect();
    queries.retain(|query| !searched.contains(&query_key(char_prefix(query, MAX_QUERY_CHARS))));
    distinct_queries(queries, max.min(MAX_FOLLOW_UPS))
}

/// Words that name no topic: question words and page-title boilerplate.
const GENERIC_TERMS: &[&str] = &[
    "about",
    "and",
    "are",
    "best",
    "between",
    "can",
    "did",
    "docs",
    "documentation",
    "does",
    "example",
    "examples",
    "for",
    "from",
    "guide",
    "has",
    "have",
    "home",
    "how",
    "into",
    "introduction",
    "learn",
    "new",
    "not",
    "official",
    "overview",
    "page",
    "practices",
    "should",
    "site",
    "that",
    "the",
    "their",
    "this",
    "tutorial",
    "use",
    "using",
    "was",
    "were",
    "what",
    "when",
    "where",
    "which",
    "who",
    "why",
    "wikipedia",
    "will",
    "with",
    "you",
    "your",
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subquestions_and_entities_precede_the_expansions() {
        assert_eq!(
            fallback_queries(
                "what is rust ownership and how does tokio schedule tasks",
                4
            ),
            [
                "what is rust ownership and how does tokio schedule tasks",
                "rust ownership",
                "tokio schedule tasks",
                "what is rust ownership and how does tokio schedule tasks overview",
            ]
        );
        let queries = fallback_queries("How does Tokio differ from Rayon", 3);
        assert_eq!(queries[1], "tokio rayon");
    }

    #[test]
    fn engine_syntax_is_not_recombined() {
        assert_eq!(
            fallback_queries("!images Tokio Rayon", 2),
            ["!images Tokio Rayon", "!images Tokio Rayon overview"]
        );
    }

    #[test]
    fn focus_terms_split_unspaced_japanese_and_skip_question_words() {
        assert_eq!(focus_terms("Rustの所有権とは"), ["rust", "所有権"]);
        assert_eq!(
            focus_terms("What is the Rust 2024 borrow-checker?"),
            ["rust", "2024", "borrow", "checker"]
        );
        assert_eq!(focus_terms("node.js vs c++"), ["node.js"]);
    }

    #[test]
    fn follow_ups_target_uncovered_terms_then_shared_names() {
        let sources = [
            ("Rust ownership explained", "Moves and borrows in Polonius."),
            (
                "Understanding Rust ownership",
                "Polonius refines lifetimes.",
            ),
        ];
        let searched = ["rust ownership lifetimes async".to_string()];
        assert_eq!(
            follow_up_queries("rust ownership pinning", &sources, &searched, 3),
            ["rust pinning", "rust ownership polonius"]
        );
    }

    #[test]
    fn covered_questions_need_no_follow_up() {
        let sources = [("Rust ownership", "Ownership in rust.")];
        let searched = ["rust ownership".to_string()];
        assert!(follow_up_queries("rust ownership", &sources, &searched, 3).is_empty());
        assert!(follow_up_queries("rust", &[], &searched, 3).is_empty());
    }

    #[test]
    fn searched_queries_are_never_repeated() {
        let sources = [("Rust", "A language.")];
        let searched = ["Rust  pinning".to_string()];
        assert!(follow_up_queries("rust pinning", &sources, &searched, 3).is_empty());
    }
}
