// Keep the fork's parser style while inheriting workspace safety lints.
#![allow(clippy::collapsible_if, clippy::manual_is_multiple_of)]

//! mehhsearch — Mehhsearch metasearch engine embedded in Mehhcode.
//!
//! A trimmed, rebranded fork of the upstream engine (see `NOTICE`);
//! this crate is distributed under AGPL-3.0-or-later like the original.
//! Only the search core, fetch path and research pipeline are kept; the web
//! server, MCP server, crawler and real local index are not present.
// trimmed for Mehhcode embedded use: module list trimmed to the embedded set.

pub mod aggregator;
pub mod answerers;
pub mod budget;
pub mod cache;
pub mod categories;
pub mod content;
pub mod engine;
pub mod engines;
pub mod evidence;
pub mod fetch;
pub mod locales;
pub mod metrics;
pub mod network;
pub mod official;
pub mod plugins;
pub mod quality;
pub mod query;
pub mod research;
pub mod results;
pub mod robots;
pub mod settings;

pub use aggregator::{SearchRequest, SearchResponse, Searcher};
pub use engine::EngineRegistry;
pub use query::Query;
pub use settings::Settings;
