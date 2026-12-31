//! Shared Okapi BM25 scorer and code-aware tokenizer.

use std::collections::HashMap;

pub const BM25_K1: f64 = 1.2;
pub const BM25_B: f64 = 0.75;

/// Splits text into lowercase alphanumeric tokens, decomposing camelCase and acronym boundaries
/// while also keeping multi-part identifiers whole so exact snake/camel lookups match cleanly.
pub fn tokenize_terms(text: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    for chunk in text.split(|c: char| !c.is_alphanumeric()) {
        if chunk.is_empty() {
            continue;
        }
        let chars: Vec<char> = chunk.chars().collect();
        let mut sub_tokens = Vec::new();
        let mut curr = String::new();
        for i in 0..chars.len() {
            let ch = chars[i];
            if i > 0 && ch.is_uppercase() {
                let prev_is_upper = chars[i - 1].is_uppercase();
                let next_is_lower = chars.get(i + 1).is_some_and(|n| n.is_lowercase());
                if (!prev_is_upper || next_is_lower) && !curr.is_empty() {
                    sub_tokens.push(std::mem::take(&mut curr));
                }
            }
            for lc in ch.to_lowercase() {
                curr.push(lc);
            }
        }
        if !curr.is_empty() {
            sub_tokens.push(curr);
        }
        let emit_whole = sub_tokens.len() > 1;
        tokens.extend(sub_tokens);
        if emit_whole {
            tokens.push(chunk.to_lowercase());
        }
    }
    tokens
}

/// Shared Okapi BM25 scorer used by deferred tool search, session search, and `repo_map` ranking.
#[derive(Debug, Clone)]
pub struct Bm25Index {
    docs: Vec<(HashMap<String, f64>, f64)>,
    avgdl: f64,
    df_map: HashMap<String, f64>,
}

impl Bm25Index {
    pub fn from_weighted_docs(docs: Vec<(HashMap<String, f64>, f64)>) -> Self {
        let num_docs = docs.len() as f64;
        let mut df_map = HashMap::new();
        let mut total_len = 0.0;

        for (tf_map, doc_len) in &docs {
            for (term, &tf) in tf_map {
                if tf > 0.0 {
                    *df_map.entry(term.clone()).or_insert(0.0) += 1.0;
                }
            }
            total_len += *doc_len;
        }

        let avgdl = if num_docs > 0.0 && total_len > 0.0 {
            total_len / num_docs
        } else {
            1.0
        };

        Self {
            docs,
            avgdl,
            df_map,
        }
    }

    pub fn from_texts<S: AsRef<str>>(texts: &[S]) -> Self {
        let mut docs = Vec::with_capacity(texts.len());
        for text in texts {
            let mut tf_map = HashMap::new();
            let mut doc_len = 0.0;
            for tok in tokenize_terms(text.as_ref()) {
                *tf_map.entry(tok).or_insert(0.0) += 1.0;
                doc_len += 1.0;
            }
            docs.push((tf_map, doc_len));
        }
        Self::from_weighted_docs(docs)
    }

    pub fn score_query_tokens(&self, query_tokens: &[String]) -> Vec<f64> {
        if self.docs.is_empty() || query_tokens.is_empty() {
            return vec![0.0; self.docs.len()];
        }

        let num_docs = self.docs.len() as f64;
        let avgdl = self.avgdl.max(f64::EPSILON);
        let mut seen = std::collections::HashSet::with_capacity(query_tokens.len());
        let idfs: Vec<(&String, f64)> = query_tokens
            .iter()
            .filter(|q_term| seen.insert(q_term.as_str()))
            .filter_map(|q_term| {
                let df = self.df_map.get(q_term).copied().unwrap_or(0.0);
                if df > 0.0 {
                    let idf = ((num_docs - df + 0.5) / (df + 0.5) + 1.0).ln();
                    Some((q_term, idf))
                } else {
                    None
                }
            })
            .collect();

        self.docs
            .iter()
            .map(|(tf_map, doc_len)| {
                let mut score = 0.0f64;
                for &(q_term, idf) in &idfs {
                    if let Some(&tf) = tf_map.get(q_term) {
                        let numerator = tf * (BM25_K1 + 1.0);
                        let denominator =
                            tf + BM25_K1 * (1.0 - BM25_B + BM25_B * (*doc_len / avgdl));
                        score += idf * (numerator / denominator);
                    }
                }
                score
            })
            .collect()
    }

    pub fn search(&self, query: &str, max_results: usize) -> Vec<(usize, f64)> {
        let query_tokens = tokenize_terms(query);
        let scores = self.score_query_tokens(&query_tokens);
        let mut ranked: Vec<(usize, f64)> = scores
            .into_iter()
            .enumerate()
            .filter(|(_, s)| *s > 0.001)
            .collect();
        ranked.sort_by(|a, b| {
            b.1.partial_cmp(&a.1)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.0.cmp(&b.0))
        });
        ranked.truncate(max_results);
        ranked
    }
}
