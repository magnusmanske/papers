#[macro_use]
extern crate serde_json;
#[macro_use]
extern crate lazy_static;

use wikibase::{entity_diff::*, *};

pub mod adapter_helpers;
pub mod arxiv2wikidata;
pub mod author_name_string;
pub mod crossref2wikidata;
pub mod datacite2wikidata;
pub mod doi;
pub mod error;
pub mod europepmc2wikidata;
pub mod generic_author_info;
pub mod http_client;
pub mod identifiers;
pub mod language_cache;
pub mod openalex2wikidata;
pub mod orcid2wikidata;
pub mod pmc2wikidata;
pub mod pubmed2wikidata;
pub mod rate_limit_log;
pub mod scientific_publication_adapter;
pub mod semanticscholar2wikidata;
pub mod sourcemd_bot;
pub mod sourcemd_command;
pub mod sourcemd_config;
#[cfg(test)]
pub(crate) mod test_helpers;
pub mod wdqs;
pub mod wikidata_interaction;
pub mod wikidata_papers;
pub mod wikidata_string_cache;

pub use error::{Error, Result};
