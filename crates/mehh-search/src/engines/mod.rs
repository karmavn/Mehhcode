//! Engine implementations kept in the Mehhcode embedded fork (pruned from upstream):
//! only engines enabled by default in the embedded `settings.toml` are present.
// trimmed for Mehhcode embedded use

pub mod arxiv;
pub mod artic;
pub mod crates;
pub mod crossref;
pub mod dailymotion;
pub mod europepmc;
pub mod github;
pub mod hackernews;
pub mod iconify;
pub mod json_engine;
pub mod mediawiki;
pub mod mixcloud;
pub mod mwmbl;
pub mod npm;
pub mod open_meteo;
pub mod openstreetmap;
pub mod openverse;
pub mod photon;
pub mod repology;
pub mod semantic_scholar;
pub mod stackexchange;
pub mod wikicommons;
pub mod wikidata;
pub mod wikipedia;

use crate::engine::EngineHandle;
use crate::settings::EngineConfig;

/// Build the engine implementation selected by `config.engine`.
pub fn build(config: &EngineConfig) -> Result<EngineHandle, String> {
    let handle: EngineHandle = match config.engine.as_str() {
        "artic" => artic::Artic::from_config(config)?,
        "arxiv" => arxiv::Arxiv::from_config(config)?,
        "crates" => crates::Crates::from_config(config)?,
        "crossref" => crossref::Crossref::from_config(config)?,
        "dailymotion" => dailymotion::Dailymotion::from_config(config)?,
        "europepmc" => europepmc::EuropePmc::from_config(config)?,
        "github" => github::GitHub::from_config(config)?,
        "hackernews" => hackernews::HackerNews::from_config(config)?,
        "iconify" => iconify::Iconify::from_config(config)?,
        "json_engine" => json_engine::JsonEngine::from_config(config)?,
        "mediawiki" => mediawiki::MediaWiki::from_config(config)?,
        "mixcloud" => mixcloud::Mixcloud::from_config(config)?,
        "mwmbl" => mwmbl::Mwmbl::from_config(config)?,
        "npm" => npm::Npm::from_config(config)?,
        "open_meteo" => open_meteo::OpenMeteo::from_config(config)?,
        "openstreetmap" => openstreetmap::Openstreetmap::from_config(config)?,
        "openverse" => openverse::Openverse::from_config(config)?,
        "photon" => photon::Photon::from_config(config)?,
        "repology" => repology::Repology::from_config(config)?,
        "semantic_scholar" => semantic_scholar::SemanticScholar::from_config(config)?,
        "stackexchange" => stackexchange::StackExchange::from_config(config)?,
        "wikicommons" => wikicommons::Wikicommons::from_config(config)?,
        "wikidata" => wikidata::Wikidata::from_config(config)?,
        "wikipedia" => wikipedia::Wikipedia::from_config(config)?,
        "wikipedia_any" => wikipedia::Wikipedia::any_words_from_config(config)?,
        "wikipedia_entities" => wikipedia::Wikipedia::entities_from_config(config)?,
        other => {
            return Err(format!(
                "engine {:?} uses the unknown engine type {other:?}",
                config.name
            ));
        }
    };
    Ok(handle)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::Settings;

    #[test]
    fn every_default_engine_builds() {
        let settings = Settings::defaults();
        for config in settings.enabled_engines() {
            build(config).unwrap_or_else(|error| {
                panic!("engine {:?} could not be built: {error}", config.name)
            });
        }
    }

    #[test]
    fn unknown_engine_types_are_rejected() {
        let config = EngineConfig::new("nope", "not_an_engine", "np", &["general"]);
        assert!(build(&config).is_err());
    }

    #[test]
    fn default_profile_enables_exactly_the_kept_engines() {
        let settings = Settings::defaults();
        let enabled: Vec<&str> = settings
            .enabled_engines()
            .map(|config| config.name.as_str())
            .collect();
        assert_eq!(enabled, ["mwmbl", "wikipedia", "wikipedia entities", "wikipedia any words", "wikidata", "hackernews", "github", "stack overflow", "crates.io", "npm", "arxiv", "crossref", "semantic scholar", "openstreetmap", "photon", "dailymotion", "openverse", "wikicommons", "mdn", "packagist", "wiby", "wikibooks", "wikinews", "wikiquote", "wikisource", "wikispecies", "wiktionary", "wikiversity", "wikivoyage", "mixcloud", "artic", "europepmc", "iconify", "repology", "open_meteo"]);
        // Every enabled name must resolve to a kept implementation: the
        // registry silently skips engines whose build fails, so an empty
        // failure list is what proves the pruning kept settings and
        // factory in agreement.
        let registry =
            crate::engine::EngineRegistry::from_settings(&settings).expect("registry builds");
        assert!(registry.failed().is_empty(), "{:?}", registry.failed());
    }
}
