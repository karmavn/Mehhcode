//! Result collection, scoring and ordering, ported from `searx/results.py`
//! and `searx/result_types/`.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use serde::{Deserialize, Serialize};

use crate::engine::EngineItem;

mod rank;

pub use rank::{
    ScoreBreakdown, canonical_host_for_query, diversify_by_host, page_language, query_terms,
    relevance_score,
};

pub(crate) use rank::diversify_for_query;
use rank::order_results;

/// Result priority, upstream `MainResult.PriorityType`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Priority {
    /// The engine explicitly marked the result as unimportant.
    Low,
    #[default]
    Medium,
    /// Answers / direct hits, always ranked first.
    High,
}

impl Priority {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
        }
    }
}

/// Template used to render a result, upstream `result.template`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Template {
    #[default]
    Default,
    Images,
    Videos,
    Map,
    Music,
    Packages,
    /// Key/value rows from a database backed engine (upstream keyvalue.html).
    KeyValue,
}

impl Template {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::Images => "images",
            Self::Videos => "videos",
            Self::Map => "map",
            Self::Music => "music",
            Self::Packages => "packages",
            Self::KeyValue => "keyvalue",
        }
    }
}

/// One search result, upstream `MainResult` / `LegacyResult`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SearchResult {
    pub url: String,
    pub title: String,
    #[serde(default)]
    pub content: String,
    /// The engine that produced the result (first one wins).
    pub engine: String,
    /// Every engine that produced this result.
    #[serde(default)]
    pub engines: Vec<String>,
    /// 1-based positions inside each engine's result list.
    #[serde(default)]
    pub positions: Vec<u32>,
    #[serde(default)]
    pub score: f64,
    #[serde(default)]
    pub category: String,
    #[serde(default, serialize_with = "serialize_template")]
    pub template: Template,
    #[serde(
        default,
        skip_serializing_if = "is_medium",
        serialize_with = "serialize_priority"
    )]
    pub priority: Priority,
    #[serde(
        rename = "publishedDate",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub published_date: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thumbnail: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub img_src: Option<String>,
    /// Engine specific extra fields (length, views, licence, ...).
    ///
    /// Upstream serialises these as one `"key: value | key: value"` string in
    /// the JSON API, so we do the same.
    #[serde(
        default,
        skip_serializing_if = "BTreeMap::is_empty",
        serialize_with = "serialize_metadata"
    )]
    pub metadata: BTreeMap<String, String>,
    /// A short URL shown in the UI.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pretty_url: Option<String>,
    /// Which extra result page this came from (0 = page 1).
    #[serde(skip)]
    pub deep_page: u32,
    /// Readable page text, only when the request asked for raw content.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_content: Option<String>,
    /// Whether optional raw content was cut at the configured character limit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_content_truncated: Option<bool>,
    /// Why the body is missing or degraded, only when the request asked for
    /// raw content: `ok`, `not_requested`, `too_large`, `fetch_failed`,
    /// `robots_blocked`, `extract_failed`, `render_failed` or `unknown`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_content_status: Option<String>,
    /// Short reader message behind `raw_content_status`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_content_error: Option<String>,
    /// 転載統合（distillation）でこの結果にまとめた転載元のタイトルと URL。
    ///
    /// SearXNG には無い上流超えの蒸留: 同じ原発表の転載（ベンダー公告 → 記事 → ミラー）を
    /// 1 件に統合し、独立した根拠を数え誤らせないようにする（D47）。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub merged_sources: Vec<String>,
    /// Where the evidence came from: `local`, `external` or `hybrid` (both).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_family: Option<String>,
    /// 検索クエリとの関連性（0.0〜1.0）。蒸留の可視化と、転載統合時の代表選択に使う。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relevance_score: Option<f64>,
    /// Components of `score`, only when the request asked for an explanation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub score_breakdown: Option<ScoreBreakdown>,
    /// Whether the result belongs to the group of the previous one (UI only).
    #[serde(skip)]
    pub open_group: bool,
    #[serde(skip)]
    pub close_group: bool,
}

fn is_medium(priority: &Priority) -> bool {
    *priority == Priority::Medium
}

/// Upstream renders `default.html`, `images.html`, ... in its JSON API.
fn serialize_template<S>(template: &Template, serializer: S) -> Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    serializer.serialize_str(&format!("{}.html", template.as_str()))
}

/// Upstream keeps the engine metadata as one human readable string.
fn serialize_metadata<S>(
    metadata: &BTreeMap<String, String>,
    serializer: S,
) -> Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    let text = metadata
        .iter()
        .map(|(key, value)| format!("{key}: {value}"))
        .collect::<Vec<_>>()
        .join(" | ");
    serializer.serialize_str(&text)
}

/// Upstream uses an empty string for the default priority.
fn serialize_priority<S>(priority: &Priority, serializer: S) -> Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    serializer.serialize_str(match priority {
        Priority::Medium => "",
        other => other.as_str(),
    })
}

impl SearchResult {
    pub fn new(url: impl Into<String>, title: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            title: title.into(),
            ..Default::default()
        }
    }

    pub fn with_content(mut self, content: impl Into<String>) -> Self {
        self.content = content.into();
        self
    }

    pub fn with_template(mut self, template: Template) -> Self {
        self.template = template;
        self
    }

    pub fn with_metadata(mut self, key: &str, value: impl Into<String>) -> Self {
        self.metadata.insert(key.to_string(), value.into());
        self
    }
}

/// An infobox, upstream `Infobox`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Infobox {
    pub id: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub content: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub img_src: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub urls: Vec<InfoboxUrl>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub attributes: BTreeMap<String, String>,
    #[serde(default)]
    pub engine: String,
}

/// A link of an infobox (`urls` in the infobox template).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct InfoboxUrl {
    pub title: String,
    pub url: String,
}

/// Engine timing, upstream `Timing`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Timing {
    pub engine: String,
    pub total: f64,
    pub load: f64,
}

/// An engine that did not answer, upstream `UnresponsiveEngine`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct UnresponsiveEngine {
    pub engine: String,
    #[serde(rename = "error_type")]
    pub error_type: String,
    pub suspended: bool,
}

/// Ranking coefficients blended into the position-fusion score.
///
/// The existing terms keep their meaning: relevance is the URL + title +
/// body coverage term and authority the canonical-site term. Consensus and
/// text_match are additive and default to zero for callers that use
/// ResultContainer::close, so the historical ranking API is unchanged.
#[derive(Debug, Clone, Copy, Default)]
pub struct RankingOptions {
    pub relevance: f64,
    pub authority: f64,
    /// Weight of multi-source agreement, discounted by reciprocal rank fusion.
    pub consensus: f64,
    /// Weight of title/snippet coverage and freshness/quality adjustments.
    pub text_match: f64,
}

/// How aggressively duplicate pages are collapsed while collecting results.
///
/// Both rules are conservative: a URL is only rewritten when it carries an
/// unmistakable copy marker, and a body match needs the same host, the same
/// title and a near-identical snippet. Turning them off restores the previous
/// URL-only deduplication, which is what the offline regression uses as its
/// baseline.
#[derive(Debug, Clone, Copy)]
pub struct DedupPolicy {
    /// Strip AMP / mobile / print markers from a URL before comparing it.
    pub url_variants: bool,
    /// Merge same-host results whose title and body are nearly identical.
    pub near_duplicates: bool,
}

impl Default for DedupPolicy {
    fn default() -> Self {
        Self {
            url_variants: true,
            near_duplicates: true,
        }
    }
}

/// Collects, deduplicates and scores the results of all engines.
#[derive(Debug, Default)]
pub struct ResultContainer {
    main: Vec<SearchResult>,
    index: HashMap<String, usize>,
    source_ranks: Vec<Vec<SourceRank>>,
    dedup: DedupPolicy,
    explain: bool,
    pub infoboxes: Vec<Infobox>,
    pub suggestions: BTreeSet<String>,
    pub answers: Vec<String>,
    pub corrections: BTreeSet<String>,
    pub engine_data: BTreeMap<String, BTreeMap<String, String>>,
    pub unresponsive_engines: Vec<UnresponsiveEngine>,
    pub timings: Vec<Timing>,
    pub paging: bool,
    pub redirect_url: Option<String>,
    closed: bool,
    ordered: Vec<SearchResult>,
}

#[derive(Debug, Clone, Copy)]
struct SourceRank {
    weight: f64,
    position: u32,
    deep_page: u32,
}

impl SourceRank {
    fn score(self, priority: Priority) -> f64 {
        let score = match priority {
            Priority::Low => 0.0,
            Priority::Medium => self.weight / f64::from(self.position),
            Priority::High => self.weight,
        };
        score * 0.5f64.powf(f64::from(self.deep_page))
    }
}

impl ResultContainer {
    pub fn new() -> Self {
        Self::default()
    }

    /// Merge the results of one engine, weighting them with `weight`.
    pub fn extend(&mut self, engine_name: &str, weight: f64, items: Vec<EngineItem>) {
        self.extend_from_page(engine_name, weight, items, 0);
    }

    /// Merge one engine's results where every item carries its own weight.
    ///
    /// Weighting a whole source uniformly loses information a source itself
    /// already ranked by: the local index blends a semantic score into its
    /// order, and that score has to reach the merged number as well. Weights
    /// must not increase along the source's own order, or a later hit could
    /// outrank an earlier one after the position fusion.
    pub fn extend_weighted(&mut self, engine_name: &str, items: Vec<(f64, EngineItem)>) {
        self.extend_items(engine_name, items, 0);
    }

    /// Merge one engine's results that came from a deeper result page.
    ///
    /// Deeper pages score lower because their positions are shifted by
    /// PAGE_POSITION_STRIDE per extra page, so a page-2 hit never outranks the
    /// same engine's page-1 hits.
    pub fn extend_from_page(
        &mut self,
        engine_name: &str,
        weight: f64,
        items: Vec<EngineItem>,
        page_offset: u32,
    ) {
        let items = items.into_iter().map(|item| (weight, item)).collect();
        self.extend_items(engine_name, items, page_offset);
    }

    fn extend_items(&mut self, engine_name: &str, items: Vec<(f64, EngineItem)>, page_offset: u32) {
        if self.closed {
            return;
        }
        const PAGE_POSITION_STRIDE: u32 = 100;
        let mut position = page_offset.saturating_mul(PAGE_POSITION_STRIDE);
        let deep_page = page_offset;
        for (weight, item) in items {
            self.merge_item(engine_name, weight, item, deep_page, &mut position);
        }
    }

    /// Merge results at the positions the caller recorded.
    ///
    /// The regular extend renumbers positions from one. A recorded replay has
    /// to keep the recorded values (and their gaps), so a result an engine
    /// placed at 7 keeps 1/7 in the position fusion. This entry point exists
    /// for the offline regression, which is why it is test-only.
    #[cfg(test)]
    pub(crate) fn extend_at_positions(
        &mut self,
        engine_name: &str,
        weight: f64,
        items: Vec<(u32, EngineItem)>,
    ) {
        if self.closed {
            return;
        }
        for (position, item) in items {
            let mut position = position.max(1);
            self.merge_item(engine_name, weight, item, 0, &mut position);
        }
    }

    fn merge_item(
        &mut self,
        engine_name: &str,
        weight: f64,
        item: EngineItem,
        deep_page: u32,
        position: &mut u32,
    ) {
        match item {
            EngineItem::Suggestion(suggestion) => {
                if !suggestion.trim().is_empty() {
                    self.suggestions.insert(suggestion);
                }
            }
            EngineItem::Answer(answer) => self.answers.push(answer),
            EngineItem::Correction(correction) => {
                if !correction.trim().is_empty() {
                    self.corrections.insert(correction);
                }
            }
            EngineItem::Infobox(mut infobox) => {
                infobox.img_src = infobox.img_src.filter(|url| is_web_url(url));
                infobox.url = infobox.url.filter(|url| is_web_url(url));
                infobox.urls.retain(|link| is_web_url(&link.url));
                infobox.engine = engine_name.to_string();
                if infobox.id.is_empty() {
                    infobox.id = format!("{engine_name}-{}", self.infoboxes.len());
                }
                match self
                    .infoboxes
                    .iter_mut()
                    .find(|existing| existing.id == infobox.id)
                {
                    Some(existing) => merge_infobox(existing, &infobox),
                    None => self.infoboxes.push(infobox),
                }
            }
            EngineItem::EngineData { key, value } => {
                self.engine_data
                    .entry(engine_name.to_string())
                    .or_default()
                    .insert(key, value);
            }
            EngineItem::Result(mut result) => {
                result.deep_page = deep_page;
                // Unwrap engine redirectors; drop dead wrappers outright so
                // a redirector URL never reaches the user.
                match unwrap_redirect(&result.url) {
                    Some(url) => result.url = url,
                    None => return,
                }
                let keyvalue =
                    result.template == Template::KeyValue && result.url.starts_with("keyvalue:");
                if !keyvalue && !is_web_url(&result.url) {
                    return;
                }
                result.img_src = result.img_src.filter(|url| is_web_url(url));
                result.thumbnail = result.thumbnail.filter(|url| is_web_url(url));
                *position = position.saturating_add(1);
                result.positions = vec![*position];
                result.engine = engine_name.to_string();
                result.engines = vec![engine_name.to_string()];
                result.score = weight;
                let rank = SourceRank {
                    weight,
                    position: *position,
                    deep_page,
                };
                let key = dedup_key_with(&result.url, self.dedup.url_variants);
                // Hosts that differ by www can serve independent pages at the same path.
                let existing = self.index.get(&key).copied().or_else(|| {
                    if !self.dedup.url_variants {
                        return None;
                    }
                    let title = normalize_title_for_dedup(&result.title);
                    if title.is_empty() {
                        return None;
                    }
                    let alternate = www_variant_key(&result.url)?;
                    let index = *self.index.get(&alternate)?;
                    (normalize_title_for_dedup(&self.main[index].title) == title).then_some(index)
                });
                match existing {
                    Some(existing) => {
                        self.index.insert(key, existing);
                        let merged = &mut self.main[existing];
                        let ranks = &mut self.source_ranks[existing];
                        match merged
                            .engines
                            .iter()
                            .position(|engine| engine == engine_name)
                        {
                            Some(source) => {
                                let previous = ranks[source];
                                let score = rank.score(merged.priority);
                                let previous_score = previous.score(merged.priority);
                                if score > previous_score
                                    || (score == previous_score && *position < previous.position)
                                {
                                    ranks[source] = rank;
                                    merged.positions[source] = *position;
                                }
                            }
                            None => {
                                ranks.push(rank);
                                merged.positions.push(*position);
                            }
                        }
                        merged.deep_page =
                            ranks.iter().map(|rank| rank.deep_page).min().unwrap_or(0);
                        merge_result(merged, &result);
                    }
                    None => {
                        self.index.insert(key, self.main.len());
                        self.main.push(result);
                        self.source_ranks.push(vec![rank]);
                    }
                }
            }
        }
    }

    /// Set how duplicate pages are collapsed. Call this before merging
    /// results; the defaults keep both conservative rules on.
    pub fn set_dedup(&mut self, policy: DedupPolicy) {
        self.dedup = policy;
    }

    /// Keeps each result's [ScoreBreakdown] when the container closes.
    pub fn set_explain(&mut self, explain: bool) {
        self.explain = explain;
    }

    /// Score and freeze the container (upstream close).
    ///
    /// This keeps the historical signature: the consensus and title/snippet
    /// terms are disabled, so a caller that does not know about them sees the
    /// same scores as before. Use [ResultContainer::close_with] to enable them.
    pub fn close(
        &mut self,
        weight_of: impl Fn(&str) -> f64,
        query_terms: &[String],
        relevance_weight: f64,
        query_text: &str,
        authority_weight: f64,
    ) {
        let options = RankingOptions {
            relevance: relevance_weight,
            authority: authority_weight,
            ..RankingOptions::default()
        };
        self.close_with(weight_of, query_terms, query_text, &options);
    }

    /// Score and freeze the container with every configured ranking term.
    pub fn close_with(
        &mut self,
        weight_of: impl Fn(&str) -> f64,
        query_terms: &[String],
        query_text: &str,
        options: &RankingOptions,
    ) {
        self.close_with_explanations(weight_of, query_terms, query_text, options, |_, _| {});
    }

    /// Like [Self::close_with], reporting each scored candidate before duplicate
    /// consolidation. Breakdowns stay out of the results unless
    /// [Self::set_explain] enabled them.
    pub fn close_with_explanations(
        &mut self,
        weight_of: impl Fn(&str) -> f64,
        query_terms: &[String],
        query_text: &str,
        options: &RankingOptions,
        explain: impl FnMut(&SearchResult, ScoreBreakdown),
    ) {
        self.close_with_understanding(weight_of, query_terms, query_text, options, None, explain);
    }

    /// Like [Self::close_with_explanations], with the query analysis the search
    /// pipeline uses: recency, focus terms, concepts and subquestions.
    pub fn close_with_understanding(
        &mut self,
        weight_of: impl Fn(&str) -> f64,
        query_terms: &[String],
        query_text: &str,
        options: &RankingOptions,
        understanding: Option<&crate::query::QueryUnderstanding>,
        mut explain: impl FnMut(&SearchResult, ScoreBreakdown),
    ) {
        if self.closed {
            return;
        }
        self.closed = true;
        self.infoboxes
            .sort_by_key(|infobox| infobox.img_src.is_none());

        let signals = rank::RankingSignals::new(understanding);
        let now = chrono::Utc::now();
        for (result, ranks) in self.main.iter_mut().zip(&self.source_ranks) {
            let mut weight = 1.0;
            for (source, engine) in result.engines.iter().enumerate() {
                weight *= ranks
                    .get(source)
                    .map(|rank| rank.weight)
                    .unwrap_or_else(|| weight_of(engine));
            }
            weight *= result.positions.len() as f64;
            let mut score = 0.0;
            for position in &result.positions {
                match result.priority {
                    Priority::Low => {}
                    Priority::High => score += weight,
                    Priority::Medium => score += weight / (*position as f64),
                }
            }
            let (relevance, breakdown) = rank::score_candidate(
                result,
                score,
                query_terms,
                query_text,
                options,
                &signals,
                now,
            );
            result.relevance_score = Some(relevance);
            result.score = breakdown.total();
            result.score_breakdown = self.explain.then_some(breakdown);
            explain(result, breakdown);
        }

        // --- near-duplicate consolidation ---
        // The URL key absorbs AMP, mobile and print copies, but the same
        // article published under two paths of one host (a re-published
        // version, a trailing-slash variant) can only be recognised from its
        // title and body. A wrong merge destroys evidence, so only a nearly
        // identical body qualifies.
        if self.dedup.near_duplicates {
            merge_near_duplicates(&mut self.main);
        }

        // --- 蒸留（上流超え）: 転載の統合 ---
        // 同じ原発表の転載（ベンダー公告 → 記事 → ミラー）が別ドメインで重複する。
        // これを 1 件に統合しないと「独立した根拠の数」を数え誤る（D47）。
        // 統合は保守的: タイトルの正規化一致、数字列の完全一致、Dice >= 0.95 のすべてを満たす場合のみ。
        distill_transfers(&mut self.main);

        // Merging adds engines, so provenance is only known from here on.
        for result in &mut self.main {
            result.source_family = Some(source_family(&result.engines).to_string());
        }

        self.ordered = order_results(&self.main);
    }

    /// Results sorted the way the UI shows them (upstream
    /// `get_ordered_results`).
    pub fn ordered(&self) -> &[SearchResult] {
        &self.ordered
    }

    /// Results without deduplication-group ordering, in score order.
    pub fn main_results(&self) -> &[SearchResult] {
        &self.main
    }

    /// Rough number of results (upstream reports the number of merged results).
    pub fn number_of_results(&self) -> u64 {
        self.main.len() as u64
    }

    pub fn add_unresponsive_engine(&mut self, engine: &str, error_type: &str, suspended: bool) {
        let entry = UnresponsiveEngine {
            engine: engine.to_string(),
            error_type: error_type.to_string(),
            suspended,
        };
        if !self.unresponsive_engines.contains(&entry) {
            self.unresponsive_engines.push(entry);
            self.unresponsive_engines.sort();
        }
    }

    pub fn add_timing(&mut self, engine: &str, total: f64, load: f64) {
        self.timings.push(Timing {
            engine: engine.to_string(),
            total,
            load,
        });
    }
}

/// Whether an engine name is one of this instance's own indexes.
pub(crate) fn is_local_source(name: &str) -> bool {
    name.eq_ignore_ascii_case("local_index") || name.eq_ignore_ascii_case("wikipedia_index")
}

impl SearchResult {
    pub(crate) fn merge_provenance(&mut self, other: Self) {
        for (engine, position) in other.engines.into_iter().zip(other.positions) {
            if !self.engines.contains(&engine) {
                self.engines.push(engine);
                self.positions.push(position);
            }
        }
        self.source_family = Some(source_family(&self.engines).to_string());
    }
}

/// The [SearchResult::source_family] of a result these engines returned.
fn source_family(engines: &[String]) -> &'static str {
    let local = engines.iter().any(|engine| is_local_source(engine));
    let external = engines.iter().any(|engine| !is_local_source(engine));
    match (local, external) {
        (true, true) => "hybrid",
        (true, false) => "local",
        _ => "external",
    }
}

/// Allow web links and relative Recoll paths.
fn is_web_url(value: &str) -> bool {
    match url::Url::parse(value) {
        Ok(url) => matches!(url.scheme(), "http" | "https"),
        Err(url::ParseError::RelativeUrlWithoutBase) => !value.trim().is_empty(),
        Err(_) => false,
    }
}

/// Merge `other` into `origin`, keeping the richer field of each pair.
fn merge_result(origin: &mut SearchResult, other: &SearchResult) {
    // Only upgrade to an HTTPS spelling that an engine actually returned.
    // MCP authorization still uses the exact final URL; no caller-provided
    // scheme substitution is accepted.
    if origin.url.starts_with("http://") && other.url.starts_with("https://") {
        origin.url = other.url.clone();
    }
    if !origin.engines.contains(&other.engine) {
        origin.engines.push(other.engine.clone());
    }
    if origin.title.is_empty() && !other.title.is_empty() {
        origin.title = other.title.clone();
    }
    if origin.content.len() < other.content.len() {
        origin.content = other.content.clone();
    }
    if origin.category.is_empty() && !other.category.is_empty() {
        origin.category = other.category.clone();
    }
    if origin.published_date.is_none() {
        origin.published_date = other.published_date.clone();
    }
    if origin.thumbnail.is_none() {
        origin.thumbnail = other.thumbnail.clone();
    }
    if origin.img_src.is_none() {
        origin.img_src = other.img_src.clone();
    }
    if origin.author.is_none() {
        origin.author = other.author.clone();
    }
    for (key, value) in &other.metadata {
        origin
            .metadata
            .entry(key.clone())
            .or_insert_with(|| value.clone());
    }
}

fn merge_infobox(origin: &mut Infobox, other: &Infobox) {
    if origin.title.is_empty() {
        origin.title = other.title.clone();
    }
    if origin.content.is_empty() {
        origin.content = other.content.clone();
    }
    if origin.img_src.is_none() {
        origin.img_src = other.img_src.clone();
    }
    if origin.url.is_none() {
        origin.url = other.url.clone();
    }
    for url in &other.urls {
        if !origin.urls.iter().any(|existing| existing.url == url.url) {
            origin.urls.push(url.clone());
        }
    }
    for (key, value) in &other.attributes {
        origin
            .attributes
            .entry(key.clone())
            .or_insert_with(|| value.clone());
    }
}

/// タイトルを正規化する（転載判定用）。
///
/// NFKC 相当の大文字小文字・記号・空白の揺れを吸収する。ただし数字列は残す
/// （版番号・CVE 番号の違いは別の記事の目印なので）。
fn normalize_title_for_dedup(title: &str) -> String {
    // 空白・記号を除去して比較する。日本語は空白で区切らないので、
    // 空白を残すと「PHP の脆弱性」と「PHPの脆弱性」が別物になってしまう。
    let mut out = String::with_capacity(title.len());
    for ch in title.chars() {
        if ch.is_alphanumeric() {
            for lower in ch.to_lowercase() {
                out.push(lower);
            }
        }
    }
    out
}

/// タイトルから数字列だけを抜く（版番号・CVE 番号の照合用）。
fn title_numbers(title: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = String::new();
    for ch in title.chars() {
        if ch.is_ascii_digit() {
            current.push(ch);
        } else if !current.is_empty() {
            out.push(std::mem::take(&mut current));
        }
    }
    if !current.is_empty() {
        out.push(current);
    }
    out
}

/// 転載の統合（distillation）。
///
/// 統合条件はすべてを満たす場合のみ（誤統合は根拠を失わせるので最悪）:
///  1. 正規化タイトルの完全一致（正規化後は空白を含まないため語集合 Dice は
///     常に 1.0 になり、別途の類似度検査は意味を持たない）
///  2. 数字列の完全一致（版番号・CVE 番号の違いは別の記事）
///  3. 異なるホスト間（同一ホストの別ページは転載ではない）
///
/// 統合時はスコアの高い方を代表とし、engines / positions / merged_sources を寄せる。
fn absorb_sources(winner: &mut SearchResult, loser: &mut SearchResult) {
    let absorbed = format!("{} | {}", loser.title, loser.url);
    winner.merged_sources.push(absorbed);
    for source in loser.merged_sources.drain(..) {
        if !winner.merged_sources.contains(&source) {
            winner.merged_sources.push(source);
        }
    }
    // engines / positions are parallel arrays: append position only for newly added engines.
    let positions = std::mem::take(&mut loser.positions);
    for (engine, position) in loser.engines.drain(..).zip(positions) {
        if !winner.engines.contains(&engine) {
            winner.engines.push(engine);
            winner.positions.push(position);
        }
    }
}

fn distill_transfers(results: &mut Vec<SearchResult>) {
    if results.len() < 2 {
        return;
    }
    // 正規化タイトル → keep 内の位置。同じタイトルを持つ結果だけが転載候補
    // なので、ペア比較をバケツ内に限定して入力サイズに対してほぼ線形にする。
    // （バケツをまたぐ全ペア比較は、エンジンが返す件数の2乗に比例する。）
    let mut buckets: HashMap<String, Vec<usize>> = HashMap::new();
    let mut keep: Vec<SearchResult> = Vec::with_capacity(results.len());
    'outer: for mut candidate in results.drain(..) {
        let cand_norm = normalize_title_for_dedup(&candidate.title);
        // タイトルが空の結果同士は転載判定できない（空文字同士が全件一致してしまう）。
        // 統合せず、そのまま残す。
        if cand_norm.is_empty() {
            keep.push(candidate);
            continue 'outer;
        }
        let cand_nums = title_numbers(&candidate.title);
        if let Some(indices) = buckets.get(&cand_norm) {
            for &index in indices {
                let existing = &mut keep[index];
                // 転載は「別ドメインでの再掲」。同じホストの別ページ（例: サイト内の一覧と詳細）は
                // タイトルが似ていても別のページなので統合しない。モバイル/AMP/www の
                // 表記揺れは同一発行者なので content_host で正規化して比較する。
                if content_host(&existing.url) == content_host(&candidate.url) {
                    continue;
                }
                let ex_norm = normalize_title_for_dedup(&existing.title);
                if ex_norm != cand_norm {
                    continue;
                }
                if title_numbers(&existing.title) != cand_nums {
                    continue; // 数字が違う = 別の記事（版番号・CVE 番号が違う）
                }
                // title_dice の検査は不要: ここに来る時点で正規化タイトルは
                // 文字列として一致しており、空白を含まない正規化済み文字列の
                // 語集合 Dice は常に 1.0 になる。
                if candidate.score > existing.score {
                    // より強い結果を構造体ごと代表にする。フィールド単位の交換だと
                    // published_date・thumbnail・metadata などが敗者側のまま残る。
                    // 正規化タイトルは一致済みなのでバケツの所属は変わらない。
                    std::mem::swap(existing, &mut candidate);
                }
                absorb_sources(existing, &mut candidate);
                continue 'outer;
            }
        }
        let index = keep.len();
        keep.push(candidate);
        buckets.entry(cand_norm).or_default().push(index);
    }
    *results = keep;
}

/// Merge results that are the same page reached through a different address.
///
/// The URL key already collapses tracking parameters and explicit AMP/print
/// copies. What remains is one host publishing the same page under two paths
/// (a re-published article, a trailing-slash variant, a mobile layout on a
/// subdomain). Title equality alone is not enough, because two different pages
/// of one site can share a title. Both snippets must be long enough for a
/// stable comparison and their character 4-gram Dice coefficient must be at
/// least 0.9.
fn merge_near_duplicates(results: &mut Vec<SearchResult>) {
    merge_near_duplicates_with(results, body_grams);
}

enum GramState {
    Pending,
    TooShort,
    Ready(BTreeSet<String>),
}

fn merge_near_duplicates_with(
    results: &mut Vec<SearchResult>,
    mut make_grams: impl FnMut(&str) -> Option<BTreeSet<String>>,
) {
    if results.len() < 2 {
        return;
    }
    // (host, normalized title) -> indices in `keep`. Only compute 4-grams when
    // a bucket already has a representative, and cache short snippets so they
    // are never recomputed or merged.
    let mut buckets: HashMap<(String, String), Vec<usize>> = HashMap::new();
    let mut grams: Vec<GramState> = Vec::with_capacity(results.len());
    let mut keep: Vec<SearchResult> = Vec::with_capacity(results.len());
    'outer: for mut candidate in results.drain(..) {
        let candidate_host = content_host(&candidate.url);
        let candidate_title = normalize_title_for_dedup(&candidate.title);
        if candidate_host.is_empty() || candidate_title.is_empty() {
            keep.push(candidate);
            grams.push(GramState::TooShort);
            continue 'outer;
        }
        let key = (candidate_host, candidate_title);
        let Some(indices) = buckets.get(&key) else {
            let index = keep.len();
            keep.push(candidate);
            grams.push(GramState::Pending);
            buckets.insert(key, vec![index]);
            continue 'outer;
        };
        let Some(candidate_grams) = make_grams(&candidate.content) else {
            keep.push(candidate);
            grams.push(GramState::TooShort);
            continue 'outer;
        };
        for &index in indices {
            let existing = &mut keep[index];
            if matches!(grams[index], GramState::Pending) {
                grams[index] = match make_grams(&existing.content) {
                    Some(g) => GramState::Ready(g),
                    None => GramState::TooShort,
                };
            }
            let GramState::Ready(ref existing_grams) = grams[index] else {
                continue;
            };
            let overlap = existing_grams.intersection(&candidate_grams).count();
            let dice =
                2.0 * overlap as f64 / (existing_grams.len() + candidate_grams.len()) as f64;
            if dice < 0.9 {
                continue;
            }
            if candidate.score > existing.score {
                std::mem::swap(existing, &mut candidate);
                grams[index] = GramState::Ready(candidate_grams);
            }
            absorb_sources(existing, &mut candidate);
            continue 'outer;
        }
        let index = keep.len();
        keep.push(candidate);
        grams.push(GramState::Ready(candidate_grams));
        buckets.entry(key).or_default().push(index);
    }
    *results = keep;
}

/// The host a result belongs to, ignoring a mobile or AMP subdomain prefix.
fn content_host(url: &str) -> String {
    let Ok(parsed) = url::Url::parse(url) else {
        return String::new();
    };
    let host = parsed
        .host_str()
        .unwrap_or_default()
        .trim_end_matches('.')
        .to_lowercase();
    let host = host.strip_prefix("www.").unwrap_or(&host).to_string();
    for prefix in ["m.", "mobile.", "amp."] {
        if let Some(rest) = host.strip_prefix(prefix) {
            if rest.contains('.') {
                return rest.to_string();
            }
        }
    }
    host
}

/// Character 4-grams of a snippet, or None when it is too short to compare.
///
/// A short snippet is too generic to prove that two pages are the same, so
/// merging stops there. Four-character shingles work for space-delimited and
/// CJK text alike.
fn body_grams(content: &str) -> Option<BTreeSet<String>> {
    const MIN_CHARS: usize = 80;
    const GRAM: usize = 4;
    let normalized: Vec<char> = content
        .chars()
        .filter(|character| character.is_alphanumeric())
        .flat_map(|character| character.to_lowercase())
        .collect();
    if normalized.len() < MIN_CHARS {
        return None;
    }
    Some(
        normalized
            .windows(GRAM)
            .map(|window| window.iter().collect())
            .collect(),
    )
}

/// Search engines wrap outbound links in their own redirector
/// (\`google.com/goto?url=\`, \`duckduckgo.com/l/?uddg=\`, ...). Left alone, those
/// wrappers pollute the result set with links that are not the page at all.
///
/// Returns the real destination, \`None\` when the wrapper carries no usable
/// target (the result must be dropped), and the input unchanged otherwise.
pub fn unwrap_redirect(url: &str) -> Option<String> {
    let trimmed = url.trim();
    let Ok(parsed) = url::Url::parse(trimmed) else {
        return Some(trimmed.to_string());
    };
    let host = parsed.host_str().unwrap_or_default().to_lowercase();
    let path = parsed.path().to_lowercase();

    // Which query parameter carries the destination, per wrapper.
    let wrapper = if (host.ends_with("google.") || host.contains(".google."))
        && (path.starts_with("/goto") || path.starts_with("/url"))
    {
        Some(&["url", "q", "continue"][..])
    } else if host.ends_with("duckduckgo.com") && path.starts_with("/l/") {
        Some(&["uddg"][..])
    } else if host.ends_with("bing.com") && path.starts_with("/ck/a") {
        Some(&["u", "url"][..])
    } else if host.ends_with("l.facebook.com") && path.starts_with("/l.php") {
        Some(&["u"][..])
    } else if (host.ends_with("link.zhihu.com") || host.ends_with("link.juejin.cn"))
        && path.starts_with("/")
    {
        Some(&["target"][..])
    } else {
        None
    };
    let Some(keys) = wrapper else {
        return Some(trimmed.to_string());
    };
    for (key, value) in parsed.query_pairs() {
        if keys.contains(&key.as_ref())
            && (value.starts_with("http://") || value.starts_with("https://"))
        {
            return Some(value.into_owned());
        }
    }
    // A wrapper without a target is a dead end: drop the result rather than
    // showing the redirector itself.
    None
}

/// The host of a URL, lowercased and without a port.
pub fn host_of(url: &str) -> Option<String> {
    let rest = url.split_once("://").map(|(_, rest)| rest)?;
    let authority = rest.split(['/', '?', '#']).next()?;
    let host = authority.rsplit('@').next()?.split(':').next()?;
    if host.is_empty() {
        None
    } else {
        Some(host.to_lowercase())
    }
}

/// Whether [host] is [domain] itself or one of its subdomains.
pub fn domain_matches(host: &str, domain: &str) -> bool {
    let domain = normalize_domain(domain);
    !domain.is_empty() && (host == domain || host.ends_with(&format!(".{domain}")))
}

pub(crate) fn normalize_domain(domain: &str) -> String {
    domain
        .trim()
        .trim_start_matches("http://")
        .trim_start_matches("https://")
        .split('/')
        .next()
        .unwrap_or(domain)
        .split(':')
        .next()
        .unwrap_or(domain)
        .trim_start_matches("www.")
        .to_lowercase()
}

/// Apply the optional agent-facing result filters.
pub fn filter_results(
    results: &mut Vec<SearchResult>,
    include_domains: &[String],
    exclude_domains: &[String],
    max_results: Option<usize>,
) {
    if !include_domains.is_empty() {
        results.retain(|result| {
            host_of(&result.url).is_some_and(|host| {
                include_domains
                    .iter()
                    .any(|domain| domain_matches(&host, domain))
            })
        });
    }
    if !exclude_domains.is_empty() {
        results.retain(|result| {
            host_of(&result.url).is_none_or(|host| {
                !exclude_domains
                    .iter()
                    .any(|domain| domain_matches(&host, domain))
            })
        });
    }
    if let Some(limit) = max_results {
        results.truncate(limit.max(1));
    }
}

/// The deduplication key of a URL: scheme independent, without fragment,
/// without the usual tracking parameters and without an unambiguous copy
/// marker (AMP or print variant of the same page).
///
/// The key is assembled from the parsed URL structure, not by concatenating
/// decoded text, so values and separators stay distinguishable:
///
/// - the host keeps its port, except the https default (443). The key always
///   assumes https, so `http://e.test/p`, `https://e.test/p` and
///   `https://e.test:443/p` share one key, while `:8443` and `:9443` differ;
/// - query pairs are re-encoded as pairs, so `?a=b%26c%3Dd` (one value holding
///   `&c=d`) never collapses into `?a=b&c=d` (two parameters);
/// - query order is preserved, since servers may treat it as significant.
///
/// A Wikipedia article has one key across equivalent title encodings.
///
/// Copy markers are stripped only when they are unmistakable: a dedicated AMP
/// or print query flag, a trailing `/amp` or `/print` segment that follows a
/// real page, or a `.amp.html` / `.print.html` suffix. A page such as
/// `/amp/settings` is untouched.
pub fn dedup_key(url: &str) -> String {
    dedup_key_with(url, true)
}

/// [dedup_key] with the copy-marker rules optionally disabled. The offline
/// regression replays the previous URL-only rules through this switch.
fn dedup_key_with(url: &str, strip_variants: bool) -> String {
    let trimmed = url.trim();
    let Ok(mut parsed) = url::Url::parse(trimmed) else {
        return trimmed.to_lowercase();
    };
    parsed.set_fragment(None);
    let _ = parsed.set_scheme("https");
    let host = parsed.host_str().unwrap_or_default().to_lowercase();
    let wiki_title = host.ends_with(".wikipedia.org") && parsed.path().starts_with("/wiki/");
    if strip_variants {
        strip_copy_markers(&mut parsed, !wiki_title);
    }
    // `port()` keeps an explicit port unless it is the default for the current
    // scheme, and `set_scheme` does not renormalise, so compare explicitly.
    let authority = match parsed.port().filter(|port| *port != 443) {
        Some(port) => format!("{host}:{port}"),
        None => host,
    };
    let path = parsed.path().trim_end_matches('/');
    let mut serializer = url::form_urlencoded::Serializer::new(String::new());
    for (key, value) in parsed.query_pairs() {
        if is_tracking_param(&key) {
            continue;
        }
        serializer.append_pair(&key, &value);
    }
    let query = serializer.finish();
    if strip_variants
        && query.is_empty()
        && wiki_title
        && let Some(article) = crate::official::article_of(&format!("https://{authority}{path}"))
    {
        return crate::official::article_iri(&article).replacen("https://", "", 1);
    }
    format!(
        "{authority}{path}{}",
        if query.is_empty() {
            String::new()
        } else {
            format!("?{query}")
        }
    )
}

fn www_variant_key(url: &str) -> Option<String> {
    let mut parsed = url::Url::parse(url).ok()?;
    let host = parsed.domain()?;
    let alias = match host.strip_prefix("www.") {
        Some(bare) if bare.contains('.') => bare.to_string(),
        Some(_) => return None,
        None if host.contains('.') => format!("www.{host}"),
        None => return None,
    };
    parsed.set_host(Some(&alias)).ok()?;
    Some(dedup_key(parsed.as_str()))
}

/// Remove the copy markers a site adds to the same page.
///
/// Every rule needs a positive marker, so a genuine page whose path contains
/// the word amp or print (for example /amp/settings) is left alone.
fn strip_copy_markers(parsed: &mut url::Url, strip_path: bool) {
    // Query flags first: ?amp=1, ?print=1, ?output=amp.
    let pairs: Vec<(String, String)> = parsed
        .query_pairs()
        .map(|(key, value)| (key.into_owned(), value.into_owned()))
        .collect();
    let kept: Vec<(String, String)> = pairs
        .iter()
        .filter(|(key, value)| !is_copy_marker_param(key, value))
        .cloned()
        .collect();
    if kept.len() != pairs.len() {
        let mut serializer = url::form_urlencoded::Serializer::new(String::new());
        for (key, value) in &kept {
            serializer.append_pair(key, value);
        }
        let query = serializer.finish();
        parsed.set_query(if query.is_empty() { None } else { Some(&query) });
    }
    if !strip_path {
        return;
    }
    // Path suffixes: /a/amp, /a/amp/, /a/amp.html, /a.print.html.
    let mut segments: Vec<String> = parsed
        .path_segments()
        .map(|segment| segment.map(str::to_string).collect())
        .unwrap_or_default();
    while segments.last().is_some_and(|segment| segment.is_empty()) {
        segments.pop();
    }
    let mut path_changed = false;
    if let Some(last) = segments.last().cloned() {
        let lower = last.to_ascii_lowercase();
        let stripped = [".amp.html", ".print.html", ".amp", ".print"]
            .iter()
            .find_map(|suffix| {
                lower
                    .strip_suffix(suffix)
                    .filter(|base| !base.is_empty())
                    .map(|base| last[..base.len()].to_string())
            });
        if let Some(base) = stripped {
            *segments.last_mut().expect("the last segment exists") = base;
            path_changed = true;
        } else if matches!(lower.as_str(), "amp" | "print" | "printable") && segments.len() > 1 {
            // A bare trailing segment marks a copy only when a page precedes
            // it; /amp on its own may be a real page and stays.
            segments.pop();
            path_changed = true;
        }
    }
    // Only rewrite a path that actually carried a marker; otherwise the URL
    // keeps the exact escaping it came with.
    if path_changed {
        let path = if segments.is_empty() {
            "/".to_string()
        } else {
            format!("/{}", segments.join("/"))
        };
        parsed.set_path(&path);
    }
}

/// Query parameters that only switch to a copy of the same page.
fn is_copy_marker_param(key: &str, value: &str) -> bool {
    let key = key.to_ascii_lowercase();
    let value = value.to_ascii_lowercase();
    match key.as_str() {
        "amp" | "print" | "printable" => matches!(value.as_str(), "" | "1" | "true" | "yes"),
        "amp_js_v" => !value.is_empty(),
        "output" => matches!(value.as_str(), "amp" | "print" | "printable"),
        _ => false,
    }
}

/// Tracking parameters removed when deduplicating (a subset of the ClearURLs
/// rules used by the tracker remover plugin).
pub fn is_tracking_param(key: &str) -> bool {
    let key = key.to_lowercase();
    key.starts_with("utm_")
        || matches!(
            key.as_str(),
            "fbclid"
                | "gclid"
                | "dclid"
                | "msclkid"
                | "yclid"
                | "_openstat"
                | "igshid"
                | "mc_eid"
                | "mkt_tok"
                | "vero_id"
                | "wickedid"
                | "oly_anon_id"
                | "oly_enc_id"
                | "s_cid"
                | "spm"
                | "ref_src"
                | "ref_url"
                | "cmpid"
                | "campaign_id"
        )
}

/// A short human readable URL for the UI.
pub fn pretty_url(url: &str) -> String {
    match url::Url::parse(url) {
        Ok(parsed) => {
            let host = parsed.host_str().unwrap_or_default();
            let path = parsed.path().trim_end_matches('/');
            if path.is_empty() || path == "/" {
                host.to_string()
            } else {
                format!("{host}{path}")
            }
        }
        Err(_) => url.to_string(),
    }
}

#[cfg(test)]
mod quality;
#[cfg(test)]
mod tests;
