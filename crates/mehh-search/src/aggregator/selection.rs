use crate::engine::EngineHandle;
use crate::query::{QueryUnderstanding, SearchIntent};
use crate::results::is_local_source;
use crate::settings::SearchMode;

use super::{SearchRequest, Searcher};

impl Searcher {
    /// Engines that answer a request, in registry order.
    pub fn select_engines(&self, request: &SearchRequest) -> Vec<EngineHandle> {
        let explicit = request.explicit_engines();
        let wanted_categories: Vec<String> = if !request.categories.is_empty() {
            request.categories.clone()
        } else {
            vec![crate::categories::GENERAL.to_string()]
        };

        // SearXNG ignores unknown engine names: fall back to the default set
        // when nothing matched, instead of failing the request.
        let run = |explicit: &[String]| {
            let mut selected = Vec::new();
            for engine in self.registry.iter() {
                let name = engine.name().to_string();
                if !explicit.is_empty() {
                    if explicit
                        .iter()
                        .any(|wanted| wanted.eq_ignore_ascii_case(&name))
                    {
                        selected.push(engine.clone());
                    }
                    continue;
                }
                let matches = engine.categories().iter().any(|category| {
                    let normalised = crate::categories::normalize(category);
                    wanted_categories
                        .iter()
                        .any(|wanted| crate::categories::normalize(wanted) == normalised)
                });
                if matches {
                    selected.push(engine.clone());
                }
            }
            selected
        };
        let mut selected = run(&explicit);
        if selected.is_empty()
            && !explicit.is_empty()
            && !explicit.iter().any(|name| is_local_source(name))
        {
            selected = run(&[]);
        }
        // A disabled match is still a known name and must not trigger defaults.
        selected.retain(|engine| {
            !request
                .disabled_engines
                .iter()
                .any(|disabled| disabled.eq_ignore_ascii_case(engine.name()))
        });
        selected
    }

    /// The stable health sort keeps language and intent preferences only on equal scores.
    /// A weak intent is ignored: a wrong first tier costs more than a neutral one.
    /// Start with the selected set so a preference cannot add a provider.
    pub(super) fn rank_engines_by_health(
        &self,
        engines: &mut [EngineHandle],
        understanding: &QueryUnderstanding,
        prefer_language: bool,
    ) {
        use crate::categories::{CODE, IT, NEWS, PACKAGES, QA, REPOSITORIES, SCIENCE};
        let preferred: &[&str] = match understanding.intent {
            _ if !understanding.has_strong_intent() => &[],
            SearchIntent::CodeTechnical => &[IT, CODE, REPOSITORIES, PACKAGES, QA],
            SearchIntent::News => &[NEWS],
            SearchIntent::Factual => &[SCIENCE],
            SearchIntent::Navigational | SearchIntent::Informational => &[],
        };
        if prefer_language || !preferred.is_empty() {
            engines.sort_by_cached_key(|engine| {
                let matches_intent = engine.categories().iter().any(|category| {
                    preferred.contains(&crate::categories::normalize(category).as_str())
                });
                (
                    prefer_language && !engine.language_support(),
                    !matches_intent,
                )
            });
        }
        let names: Vec<String> = engines
            .iter()
            .map(|engine| engine.name().to_string())
            .collect();
        let ranked = self.states.rank_engines(&names, &self.settings.search);
        let position: std::collections::HashMap<String, usize> = ranked
            .into_iter()
            .enumerate()
            .map(|(index, name)| (name, index))
            .collect();
        engines.sort_by_key(|engine| position.get(engine.name()).copied().unwrap_or(usize::MAX));
    }

    pub(super) fn index_is_selected(
        &self,
        request: &SearchRequest,
        name: &str,
        mode: SearchMode,
    ) -> bool {
        if request
            .disabled_engines
            .iter()
            .any(|disabled| disabled.eq_ignore_ascii_case(name))
        {
            return false;
        }
        let explicit = request.explicit_engines();
        if !explicit.is_empty() {
            return explicit
                .iter()
                .any(|selected| selected.eq_ignore_ascii_case(name));
        }
        mode != SearchMode::ExternalOnly && request.is_general_search()
    }

    /// Specialised engines a general search names by their own name
    /// ("attention is all you need arxiv", "tokio-rs tokio github"), with the
    /// request they should get: the same query without the site's name.
    /// Only engines of developer and science categories are routed, so a
    /// common word that happens to be an engine name does not add requests.
    pub(super) fn site_routes(
        &self,
        request: &SearchRequest,
        selected: &[EngineHandle],
    ) -> Option<(Vec<EngineHandle>, SearchRequest)> {
        const ROUTABLE: &[&str] = &[
            crate::categories::IT,
            crate::categories::REPOSITORIES,
            crate::categories::PACKAGES,
            crate::categories::QA,
            crate::categories::SCIENCE,
            crate::categories::SCIENTIFIC_PUBLICATIONS,
        ];
        const MAX_ROUTED: usize = 2;
        if !request.is_general_search() {
            return None;
        }
        let words: Vec<String> = request
            .query
            .user_query_parts
            .iter()
            .map(|word| word.to_lowercase())
            .collect();
        let mut routed: Vec<EngineHandle> = Vec::new();
        let mut matched: Vec<usize> = Vec::new();
        for engine in self.registry.iter() {
            if routed.len() >= MAX_ROUTED {
                break;
            }
            let name = engine.name().to_lowercase();
            if request
                .disabled_engines
                .iter()
                .any(|disabled| disabled.eq_ignore_ascii_case(&name))
                || selected.iter().any(|known| known.name() == engine.name())
                || !engine.categories().iter().any(|category| {
                    ROUTABLE.contains(&crate::categories::normalize(category).as_str())
                })
            {
                continue;
            }
            let name_words: Vec<&str> = name.split_whitespace().collect();
            if name_words.is_empty() || name.chars().count() < 3 || words.len() <= name_words.len()
            {
                continue;
            }
            let found = words
                .windows(name_words.len())
                .position(|window| window.iter().zip(&name_words).all(|(a, b)| a == b));
            if let Some(start) = found {
                routed.push(engine.clone());
                matched.extend(start..start + name_words.len());
            }
        }
        if routed.is_empty() {
            return None;
        }
        // Words that only say what kind of thing is wanted ("serde crate",
        // "react package") match unrelated entries inside the source itself.
        const KIND_WORDS: &[&str] = &[
            "crate",
            "crates",
            "package",
            "packages",
            "repo",
            "repository",
            "library",
            "paper",
        ];
        let kept: Vec<String> = request
            .query
            .user_query_parts
            .iter()
            .enumerate()
            .filter(|(index, _)| !matched.contains(index))
            .map(|(_, word)| word.clone())
            .collect();
        let without_kind: Vec<String> = kept
            .iter()
            .filter(|word| !KIND_WORDS.contains(&word.to_lowercase().as_str()))
            .cloned()
            .collect();
        let mut routed_request = request.clone();
        routed_request.query.user_query_parts = if without_kind.is_empty() {
            kept
        } else {
            without_kind
        };
        tracing::debug!(
            engines = ?routed.iter().map(|engine| engine.name().to_string()).collect::<Vec<_>>(),
            "query names a specialised source"
        );
        Some((routed, routed_request))
    }
}
