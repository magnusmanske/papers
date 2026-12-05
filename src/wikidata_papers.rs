use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

use rayon::prelude::*;
use tokio::sync::RwLock;
use wikibase::mediawiki::api::Api;

use self::{
    identifiers::{GenericWorkIdentifier, GenericWorkType},
    wikidata_interaction::WikidataInteraction,
};
use crate::{
    error::{Error, Result},
    generic_author_info::GenericAuthorInfo,
    scientific_publication_adapter::ScientificPublicationAdapter,
    wikidata_string_cache::WikidataStringCache,
    *,
};

pub type Spas = Box<dyn ScientificPublicationAdapter + Send + Sync>;

lazy_static! {
    static ref SNAK_REMOVE_STATEMENT: Snak = Snak::new_no_value("P2093", SnakDataType::String);
}

/// Hard cap on the identifier-discovery convergence loop in
/// `update_from_paper_ids`. A misbehaving adapter that keeps inventing new
/// IDs each call would otherwise loop forever; the cap bounds the worst
/// case while still allowing real adapters (which converge in 2–3 passes)
/// to finish naturally.
pub(crate) const MAX_ID_DISCOVERY_PASSES: usize = 8;

/// Above this many `P50`/`P2093` statements, name-only `P2093`→`P50`
/// matching is disabled. Large collaborations have too many same-surname
/// authors for name matching to be safe; only an external-ID-backed
/// candidate may replace the name string.
pub(crate) const MAX_AUTHORS_FOR_NAME_ONLY_MATCH: usize = 50;

/// What the identifiers of one command resolve to on Wikidata.
///
/// Callers must not treat `Ambiguous`, `Conflict`, or `Unavailable` as
/// "create a new item". They are data/operational problems to surface.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ItemResolution {
    /// None of the identifiers matched an item.
    None,
    /// All identifiers agree on exactly one item.
    One(String),
    /// One or more identifiers matched several items.
    Ambiguous(Vec<String>),
    /// Identifiers matched different items, e.g. DOI → Q1, PMID → Q2.
    /// Each tuple is `(property, identifier, item)`.
    Conflict(Vec<(String, String, String)>),
    /// At least one lookup failed. Do not create or update.
    /// Each tuple is `(property, identifier)`.
    Unavailable(Vec<(String, String)>),
    /// The DOI redirects to a different DOI. Do not create under the old
    /// DOI; surface the canonical one instead.
    DoiRedirect {
        /// The DOI supplied by the caller.
        original: String,
        /// The DOI the proxy redirected to.
        canonical: String,
    },
}

fn sparql_string_literal(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
}

/// A side-effect-free preview of the change for one command.
#[derive(Debug, Clone)]
pub struct Preview {
    /// How the identifiers resolved.
    pub resolution: ItemResolution,
    /// The existing item ID, or empty for a new item.
    pub q: String,
    /// The `wbeditentity` diff (`EntityDiff::actions()`), or an empty object
    /// when the preview is blocked or there is nothing to change.
    pub diff: serde_json::Value,
    /// The edit summary that would be used.
    pub summary: Option<String>,
    /// The number of claims in the proposed item.
    pub claim_count: usize,
}

impl Preview {
    /// True if the preview contains an actionable change.
    pub fn is_actionable(&self) -> bool {
        self.diff
            .as_object()
            .is_some_and(|object| !object.is_empty())
    }
}

pub struct EditResult {
    q: String,
    edited: bool,
}

impl EditResult {
    pub fn q(&self) -> &str {
        &self.q
    }

    pub fn edited(&self) -> bool {
        self.edited
    }
}

pub struct WikidataPapers {
    adapters: Vec<Spas>,
    cache: Arc<WikidataStringCache>,
    edit_summary: Option<String>,
    testing: bool,
    entities: entity_container::EntityContainer,
    wdqs: crate::wdqs::Wdqs,
    doi_base_url: String,
    edit_tags: Vec<String>,
}

impl WikidataInteraction for WikidataPapers {}

impl WikidataPapers {
    pub fn new(cache: Arc<WikidataStringCache>) -> WikidataPapers {
        let mut entities = entity_container::EntityContainer::new();
        entities.allow_special_entity_data(false);
        WikidataPapers {
            adapters: vec![],
            cache,
            edit_summary: None,
            testing: false,
            entities,
            wdqs: crate::wdqs::Wdqs::default(),
            doi_base_url: crate::doi::DOI_BASE.to_string(),
            edit_tags: vec![],
        }
    }

    /// Use a custom WDQS client (tests point this at a mock).
    pub fn set_wdqs(&mut self, wdqs: crate::wdqs::Wdqs) {
        self.wdqs = wdqs;
    }

    /// Use a custom DOI proxy base (tests point this at a mock).
    pub fn set_doi_base_url(&mut self, base: impl Into<String>) {
        self.doi_base_url = base.into();
    }

    /// Change tags applied to edits made by this instance. The tag must
    /// exist on Wikidata; pass an empty list to leave edits untagged.
    pub fn set_edit_tags(&mut self, tags: Vec<String>) {
        self.edit_tags = tags;
    }

    pub fn edit_tags(&self) -> &[String] {
        &self.edit_tags
    }

    /// Constructor that registers every built-in provider adapter in the
    /// canonical order.
    ///
    /// The order is meaningful: `update_item_from_adapters` and
    /// `update_from_paper_ids` iterate `self.adapters` in registration
    /// order, so earlier adapters get first claim on identifier mappings
    /// and statement edits. Changing the order risks subtle behaviour
    /// shifts in production. Keep PMC → PubMed → Crossref → Semantic
    /// Scholar → ORCID → arXiv → OpenAlex → DataCite → EuropePMC in sync
    /// across binaries; this constructor is the single source of truth.
    pub fn with_default_adapters(cache: Arc<WikidataStringCache>) -> WikidataPapers {
        use crate::{
            arxiv2wikidata::Arxiv2Wikidata,
            crossref2wikidata::Crossref2Wikidata,
            datacite2wikidata::DataCite2Wikidata,
            europepmc2wikidata::EuropePMC2Wikidata,
            http_client::{HttpJsonFetcher, JsonFetcher},
            openalex2wikidata::OpenAlex2Wikidata,
            orcid2wikidata::Orcid2Wikidata,
            pmc2wikidata::PMC2Wikidata,
            pubmed2wikidata::Pubmed2Wikidata,
            semanticscholar2wikidata::Semanticscholar2Wikidata,
        };
        // One JSON fetcher shared across all DI-aware adapters. Cheap to
        // clone (the underlying reqwest::Client is a process-wide singleton).
        // Category-B SDK adapters (Pubmed, Crossref, Semanticscholar,
        // Orcid, Arxiv) construct their own clients — see audit P2-10b /
        // P2-HTTP-1 for the upstream-owner follow-up to add
        // `new_with_client` constructors.
        let fetcher: Arc<dyn JsonFetcher> = Arc::new(HttpJsonFetcher::default());
        let mut wdp = Self::new(cache);
        wdp.add_adapter(Box::new(PMC2Wikidata::new(fetcher.clone())));
        wdp.add_adapter(Box::new(Pubmed2Wikidata::new()));
        wdp.add_adapter(Box::new(Crossref2Wikidata::new()));
        wdp.add_adapter(Box::new(Semanticscholar2Wikidata::new()));
        wdp.add_adapter(Box::new(Orcid2Wikidata::new()));
        wdp.add_adapter(Box::new(Arxiv2Wikidata::new()));
        wdp.add_adapter(Box::new(OpenAlex2Wikidata::new(fetcher.clone())));
        wdp.add_adapter(Box::new(DataCite2Wikidata::new(fetcher.clone())));
        wdp.add_adapter(Box::new(EuropePMC2Wikidata::new(fetcher)));
        wdp
    }

    pub fn adapters_mut(&mut self) -> &mut Vec<Spas> {
        &mut self.adapters
    }

    pub fn add_adapter(&mut self, adapter_box: Spas) {
        self.adapters.push(adapter_box);
    }

    pub fn set_testing(&mut self, testing: bool) {
        self.testing = testing;
    }

    pub fn edit_summary(&self) -> &Option<String> {
        &self.edit_summary
    }

    pub fn set_edit_summary(&mut self, edit_summary: Option<String>) {
        self.edit_summary = edit_summary;
    }

    fn create_author_statements(&mut self, authors: &Vec<GenericAuthorInfo>, item: &mut Entity) {
        let mut seen_q_items: HashSet<String> = HashSet::new();
        // For P2093, the same name may legitimately occur more than once at
        // different positions (two different people). Only treat it as a
        // duplicate when the position is the same or unknown.
        let mut seen_name_ordinals: HashMap<String, HashSet<Option<String>>> = HashMap::new();
        for author in authors {
            // Skip duplicate wikidata items (prevents duplicate P50 for same person)
            if let Some(q) = author.wikidata_item() {
                if !seen_q_items.insert(q.to_string()) {
                    continue;
                }
            }
            // Skip duplicate author name strings for P2093
            if author.wikidata_item().is_none() {
                if let Some(name) = author.name() {
                    let key = GenericAuthorInfo::normalize_name(name);
                    if !key.is_empty() {
                        let ordinal = author.list_number().map(str::to_string);
                        let ordinals = seen_name_ordinals.entry(key).or_default();
                        let unknown_or_duplicate = ordinals.contains(&None)
                            || ordinal.is_none()
                            || ordinals.contains(&ordinal);
                        if unknown_or_duplicate {
                            continue;
                        }
                        ordinals.insert(ordinal);
                    }
                }
            }
            author.create_author_statement_in_paper_item(item);
        }
    }

    pub fn update_author_name_statement(
        &self,
        asn: &str,
        new_author: &GenericAuthorInfo,
        item: &mut Entity,
    ) {
        let author_q = match new_author.wikidata_item() {
            Some(q) => q,
            None => return,
        };
        if Self::get_p50s_from_item(item).contains(&author_q.to_string()) {
            return; // Had that author already
        }

        // Only act when the name string identifies exactly one P2093 on
        // this paper. Replacing all occurrences with the same person is a
        // classic same-name error.
        let matching = item
            .claims()
            .iter()
            .filter(|statement| statement.property() == "P2093")
            .filter_map(GenericAuthorInfo::new_from_statement)
            .filter(|author| author.name() == Some(asn))
            .count();
        if matching != 1 {
            tracing::warn!(
                paper = %item.id(),
                author_name = asn,
                occurrences = matching,
                "refusing to replace a non-unique P2093 name string"
            );
            return;
        }

        item.claims_mut()
            .par_iter_mut()
            .filter(|statement| statement.property() == "P2093")
            .filter_map(|statement| {
                let author = GenericAuthorInfo::new_from_statement(statement)?;
                Some((author, statement))
            })
            .filter(|(author, _statement)| author.name() == Some(asn))
            .for_each(|(_author, p2093_statement)| {
                let p50_statement = match &new_author.generate_author_statement() {
                    Some(p50_statement) => p50_statement.to_owned(),
                    None => return,
                };
                Self::replace_p2093_with_p50_in_place(&p50_statement, p2093_statement);
            });
        Self::remove_statements_with_no_value(item);
    }

    /// For each P2093 ("author name string") statement on `item`, tries to
    /// match it against `authors` (typically merged adapter-supplied
    /// authors) and either:
    /// - **replaces** the P2093 with a P50 ("author") pointing at the
    ///   matched Wikidata author item (via
    ///   [`Self::replace_p2093_with_p50_in_place`]), or
    /// - **removes** the P2093 if the matched author already has a P50
    ///   on the item, or if that candidate has already been used by an
    ///   earlier P2093 (prevents one matched candidate consuming
    ///   multiple P2093s and creating duplicate P50s).
    ///
    /// Despite the name `update_*`, the operation **rewrites** statements
    /// in place — see the per-method comments inside.
    fn update_author_statements(&self, authors: &[GenericAuthorInfo], item: &mut Entity) {
        let p50 = Self::get_p50s_from_item(item);
        let mut used_candidates: HashSet<usize> = HashSet::new();
        let author_statement_count = item
            .claims()
            .iter()
            .filter(|statement| matches!(statement.property(), "P50" | "P2093"))
            .count();
        let name_only_matching_allowed = author_statement_count <= MAX_AUTHORS_FOR_NAME_ONLY_MATCH;
        if !name_only_matching_allowed {
            tracing::info!(
                author_statement_count,
                "large author list; only external-ID-backed matches will replace P2093"
            );
        }

        // If a name occurs more than once on the paper, a name-only match
        // cannot tell the people apart. Require the same P1545 list
        // number in that case; otherwise leave the P2093 alone. P50s with a
        // P1932 qualifier count too: an already-linked author with the same
        // name makes the remaining name string ambiguous.
        let mut name_counts: HashMap<String, usize> = HashMap::new();
        for statement in item.claims() {
            if !matches!(statement.property(), "P2093" | "P50") {
                continue;
            }
            if let Some(author) = GenericAuthorInfo::new_from_statement(statement) {
                if let Some(name) = author.name() {
                    *name_counts
                        .entry(GenericAuthorInfo::normalize_name(name))
                        .or_default() += 1;
                }
            }
        }

        for statement in item.claims_mut().iter_mut() {
            if statement.property() != "P2093" {
                continue;
            }
            let author = match GenericAuthorInfo::new_from_statement(statement) {
                Some(a) => a,
                None => continue,
            };
            let (candidate, _points) = match author.find_best_match(authors) {
                Some(m) => m,
                None => continue,
            };
            let q = match authors[candidate].wikidata_item() {
                Some(q) => q,
                None => continue,
            };

            // On very large collaborations, name-only matching has a high
            // false-positive rate. Only convert when the adapter supplies an
            // external ID for the candidate.
            if !name_only_matching_allowed && authors[candidate].prop2id().is_empty() {
                continue;
            }

            let duplicate_name = author
                .name()
                .map(|name| {
                    name_counts
                        .get(&GenericAuthorInfo::normalize_name(name))
                        .copied()
                        .unwrap_or_default()
                        > 1
                })
                .unwrap_or(false);
            if duplicate_name {
                let same_list_number = matches!(
                    (author.list_number(), authors[candidate].list_number()),
                    (Some(a), Some(b)) if a == b
                );
                if !same_list_number {
                    continue;
                }
            }

            if p50.iter().any(|s| s == q) || used_candidates.contains(&candidate) {
                // Author already has P50 or candidate already used; remove redundant P2093
                Self::remove_p2093_statement(statement);
            } else if let Some(p50_statement) = &authors[candidate].generate_author_statement() {
                Self::replace_p2093_with_p50_in_place(p50_statement, statement);
                used_candidates.insert(candidate);
            }
        }

        Self::remove_statements_with_no_value(item);
    }

    pub fn create_or_update_author_statements(
        &mut self,
        item: &mut Entity,
        authors: &Vec<GenericAuthorInfo>,
    ) {
        // TODO check for duplicate P50/P2093
        if !item.has_claims_with_property("P50") && !item.has_claims_with_property("P2093") {
            self.create_author_statements(authors, item);
        } else {
            self.update_author_statements(authors, item);
        }
    }

    #[allow(clippy::ptr_arg)]
    fn merge_authors(
        &self,
        authors: &mut Vec<GenericAuthorInfo>,
        authors2: &Vec<GenericAuthorInfo>,
    ) {
        // Shortcut
        if authors.is_empty() {
            *authors = authors2.clone();
            return;
        }

        for author in authors2.iter() {
            match author.find_best_match(authors) {
                Some((candidate, _points)) => match authors[candidate].merge_from(author) {
                    Ok(_) => {}
                    Err(e) => {
                        tracing::warn!(?author, error = %e, "merge_authors: merge_from failed")
                    }
                },
                None => {
                    // Only add if there's truly no overlap with any existing author.
                    // If there's a partial match (ambiguous), skip to avoid duplicates.
                    if !author.has_partial_match(authors) {
                        authors.push(author.clone());
                    }
                }
            }
        }
    }

    pub async fn update_item_from_adapters(
        &mut self,
        item: &mut Entity,
        adapter2work_id: &mut HashMap<usize, String>,
        mw_api: Arc<RwLock<Api>>,
    ) -> Result<()> {
        let mut authors: Vec<GenericAuthorInfo> = vec![];
        // Collect journal candidates from every adapter; only add P1433 if
        // all sources that produced one agree.
        let mut journal_candidates: Vec<(String, Vec<Reference>)> = vec![];
        for adapter_id in 0..self.adapters.len() {
            let publication_id = match self.adapters[adapter_id]
                .publication_id_from_item(item)
                .await
            {
                Some(id) => id,
                _ => continue,
            };

            let adapter = &mut self.adapters[adapter_id];
            adapter2work_id.insert(adapter_id, publication_id.clone());
            adapter
                .update_statements_for_publication_id_default(
                    &publication_id,
                    item,
                    // self.cache.clone(),
                )
                .await;
            adapter
                .update_statements_for_publication_id(&publication_id, item)
                .await;

            // Authors
            let authors2 = adapter.get_author_list(&publication_id).await;
            self.merge_authors(&mut authors, &authors2);

            // Journal (P1433): resolve the ISSN through the cache, and only
            // if it identifies exactly one item. Zero, multiple, or a
            // lookup error means "add nothing".
            if let Some(issn) = self.adapters[adapter_id].get_work_issn(&publication_id) {
                match self.cache.issn2q(&issn).await {
                    crate::wikidata_string_cache::Lookup::Unique(q) => {
                        if !journal_candidates.iter().any(|(known, _)| known == &q) {
                            journal_candidates.push((q, self.adapters[adapter_id].reference()));
                        }
                    }
                    crate::wikidata_string_cache::Lookup::NotFound => {}
                    crate::wikidata_string_cache::Lookup::Multiple(items) => {
                        tracing::warn!(
                            issn,
                            candidates = ?items,
                            "ISSN resolves to multiple journals; not adding P1433"
                        );
                    }
                    crate::wikidata_string_cache::Lookup::Error(e) => {
                        tracing::warn!(
                            issn,
                            error = %e,
                            "ISSN lookup failed; not adding P1433"
                        );
                    }
                }
            }
        }

        // Only add P1433 when there is exactly one candidate across all
        // sources. A disagreement means we do not know the journal.
        if !item.has_claims_with_property("P1433") {
            match journal_candidates.len() {
                1 => {
                    let (q, reference) = journal_candidates.remove(0);
                    item.add_claim(Statement::new_normal(
                        Snak::new_item("P1433", &q),
                        vec![],
                        reference,
                    ));
                }
                0 => {}
                n => {
                    tracing::warn!(
                        candidates = ?journal_candidates.iter().map(|(q, _)| q).collect::<Vec<_>>(),
                        "journal sources disagree ({n} candidates); not adding P1433"
                    );
                }
            }
        }

        // Set P31 (instance of) based on work type from adapters, if not already set.
        // Adapters like Crossref can determine the correct type (book, article, etc.)
        if !item.has_claims_with_property("P31") {
            let work_type_q = adapter2work_id
                .iter()
                .find_map(|(adapter_id, pub_id)| self.adapters[*adapter_id].get_work_type(pub_id))
                .unwrap_or_else(|| "Q13442814".to_string()); // default: scientific article
            item.add_claim(Statement::new_normal(
                Snak::new_item("P31", &work_type_q),
                vec![],
                vec![],
            ));
        }

        // Final deduplication pass after all sources have been merged
        // CPU-bound: O(n²) author matching with regex — offload from async runtime
        let authors = tokio::task::spawn_blocking(move || {
            GenericAuthorInfo::deduplicate(&mut authors);
            authors
        })
        .await?;

        let new_authors = if self.testing {
            // A preview must not create author items. Resolve only authors
            // that already exist; the rest stay P2093 in the diff.
            let mut resolved = Vec::with_capacity(authors.len());
            for mut author in authors {
                if author.wikidata_item().is_none() {
                    if let Some(q) = author.find_existing_author_item(&self.cache).await {
                        author.set_wikidata_item(Some(q));
                    }
                }
                resolved.push(author);
            }
            resolved
        } else {
            let edit_tags = self.edit_tags.clone();
            let mut futures = vec![];
            for author in &authors {
                let future = author.get_or_create_author_item(
                    mw_api.clone(),
                    self.cache.clone(),
                    false,
                    &edit_tags,
                );
                futures.push(future);
            }
            futures::future::join_all(futures).await
        };

        if !self.testing {
            self.update_author_items(&new_authors, mw_api.clone()).await;
        }
        self.create_or_update_author_statements(item, &new_authors);
        Ok(())
    }

    pub async fn update_author_items(
        &mut self,
        authors: &Vec<GenericAuthorInfo>,
        mw_api: Arc<RwLock<Api>>,
    ) {
        let qs: Vec<String> = authors
            .iter()
            .filter_map(|a| a.wikidata_item().map(str::to_string))
            .collect();
        if qs.is_empty() {
            return;
        }

        let api = mw_api.read().await;
        if self.entities.load_entities(&api, &qs).await.is_err() {
            return;
        }
        drop(api);

        let tags = self.edit_tags.clone();
        for author in authors {
            author
                .update_author_item(&mut self.entities, mw_api.clone(), &tags)
                .await;
        }
    }

    fn update_item_with_ids(&self, item: &mut wikibase::Entity, ids: &Vec<GenericWorkIdentifier>) {
        for id in ids {
            let prop = match id.work_type() {
                GenericWorkType::Property(prop) => prop.to_owned(),
                _ => continue,
            };
            if item.has_claims_with_property(prop.as_str()) {
                // TODO use claims_with_property to check the individual values
                continue;
            }
            let id2statement = self
                .adapters
                .iter()
                .filter(|adapter| adapter.publication_property().as_ref() == Some(&prop))
                .find_map(|adapter| adapter.publication_id_for_statement(id.id()));
            if let Some(id) = id2statement {
                item.add_claim(Statement::new_normal(
                    Snak::new_external_id(prop.as_str(), &id),
                    vec![],
                    vec![],
                ))
            }
        }
    }

    pub async fn create_or_update_item_from_ids(
        &mut self,
        mw_api: Arc<RwLock<Api>>,
        ids: &Vec<GenericWorkIdentifier>,
    ) -> Result<Option<EditResult>> {
        if ids.is_empty() {
            return Ok(None);
        }
        let resolution = match self.testing {
            true => ItemResolution::None,
            false => self.resolve_items_for_ids(ids).await,
        };
        let items: Vec<String> = match resolution {
            ItemResolution::None => vec![],
            ItemResolution::One(q) => vec![q],
            ItemResolution::Ambiguous(items) => {
                return Err(Error::AmbiguousIdentifier {
                    identifier: ids
                        .iter()
                        .map(|id| format!("{}={}", id.work_type(), id.id()))
                        .collect::<Vec<_>>()
                        .join(", "),
                    items,
                });
            }
            ItemResolution::Conflict(details) => {
                return Err(Error::ConflictingIdentifiers {
                    details: format!("{details:?}"),
                });
            }
            ItemResolution::Unavailable(identifiers) => {
                return Err(Error::IdentifierLookup {
                    identifier: identifiers
                        .iter()
                        .map(|(prop, id)| format!("{prop}={id}"))
                        .collect::<Vec<_>>()
                        .join(", "),
                    reason: "one or more identifier lookups failed".to_string(),
                });
            }
            ItemResolution::DoiRedirect {
                original,
                canonical,
            } => {
                return Err(Error::DoiRedirect {
                    original,
                    canonical,
                });
            }
        };
        self.create_or_update_item_from_items(mw_api, ids, &items)
            .await
    }

    pub async fn create_or_update_item_from_q(
        &mut self,
        mw_api: Arc<RwLock<Api>>,
        q: &str,
    ) -> Result<Option<EditResult>> {
        let items = vec![q.to_owned()];
        self.create_or_update_item_from_items(mw_api, &vec![], &items)
            .await
    }

    fn new_publication_item(&self) -> Entity {
        Entity::new_empty_item()
    }

    async fn create_or_update_item_from_items(
        &mut self,
        mw_api: Arc<RwLock<Api>>,
        ids: &Vec<GenericWorkIdentifier>,
        items: &[String],
    ) -> Result<Option<EditResult>> {
        let Some((original_item, item)) = self
            .prepare_item_from_items(mw_api.clone(), ids, items)
            .await?
        else {
            return Ok(None);
        };
        self.apply_diff_for_item(original_item, item, mw_api).await
    }

    /// Builds the proposed item from adapters, without writing it.
    ///
    /// Returns `None` when the proposed item still has too few claims to
    /// be safe to write. Author items are not created while `testing` is
    /// set; preview callers rely on that to stay side-effect free.
    async fn prepare_item_from_items(
        &mut self,
        mw_api: Arc<RwLock<Api>>,
        ids: &Vec<GenericWorkIdentifier>,
        items: &[String],
    ) -> Result<Option<(Entity, Entity)>> {
        let mut item: Entity;
        let mut original_item = Entity::new_empty_item();
        match items.first() {
            Some(q) => {
                let api = mw_api.read().await;
                item = self
                    .entities
                    .load_entity(&api, q.clone())
                    .await
                    .map_err(|e| Error::LoadEntity {
                        q: q.clone(),
                        source: e,
                    })?
                    .to_owned();
                drop(api);
                original_item = item.clone();
            }
            None => item = self.new_publication_item(),
        }

        self.update_item_with_ids(&mut item, ids);

        let mut adapter2work_id = HashMap::new();
        self.update_item_from_adapters(&mut item, &mut adapter2work_id, mw_api)
            .await?;

        // Paranoia
        if item.claims().len() < 4 {
            tracing::warn!(
                ?ids,
                claim_count = item.claims().len(),
                "skipping: too few claims to write"
            );
            return Ok(None);
        }

        Ok(Some((original_item, item)))
    }

    fn diff_for_items(&self, original_item: &Entity, item: &Entity) -> EntityDiff {
        let mut params = EntityDiffParams::none();
        params.labels.add = EntityDiffParamState::All;
        params.aliases.add = EntityDiffParamState::All;
        params.claims.add = EntityDiffParamState::All;
        params.claims.remove = EntityDiffParamState::some(&vec!["P2093"]);
        params.references.list = vec![(
            EntityDiffParamState::All,
            EntityDiffParamState::except(&vec!["P813"]),
        )];
        let mut diff = EntityDiff::new(original_item, item, &params);
        diff.set_edit_summary(self.edit_summary.to_owned());
        diff
    }

    /// Returns a structured preview for a list of identifiers.
    ///
    /// This performs source lookups and builds the diff, but does not write
    /// an item or create author items. Inspect `resolution` for
    /// ambiguity/conflict/redirect outcomes.
    pub async fn preview_from_ids(
        &mut self,
        mw_api: Arc<RwLock<Api>>,
        ids: &[GenericWorkIdentifier],
    ) -> Result<Preview> {
        let resolution = self.resolve_items_for_ids(ids).await;
        let items: Vec<String> = match &resolution {
            ItemResolution::None => vec![],
            ItemResolution::One(q) => vec![q.clone()],
            _ => {
                return Ok(Preview {
                    resolution,
                    q: String::new(),
                    diff: serde_json::json!({}),
                    summary: self.edit_summary.clone(),
                    claim_count: 0,
                });
            }
        };
        self.preview_from_items(mw_api, &ids.to_vec(), &items, resolution)
            .await
    }

    /// Returns a structured preview for an existing item.
    pub async fn preview_from_q(&mut self, mw_api: Arc<RwLock<Api>>, q: &str) -> Result<Preview> {
        self.preview_from_items(
            mw_api,
            &vec![],
            &[q.to_string()],
            ItemResolution::One(q.to_string()),
        )
        .await
    }

    async fn preview_from_items(
        &mut self,
        mw_api: Arc<RwLock<Api>>,
        ids: &Vec<GenericWorkIdentifier>,
        items: &[String],
        resolution: ItemResolution,
    ) -> Result<Preview> {
        let was_testing = self.testing;
        self.testing = true;
        let prepared = self.prepare_item_from_items(mw_api, ids, items).await;
        self.testing = was_testing;
        let Some((original_item, item)) = prepared? else {
            return Ok(Preview {
                resolution,
                q: items.first().cloned().unwrap_or_default(),
                diff: serde_json::json!({}),
                summary: self.edit_summary.clone(),
                claim_count: 0,
            });
        };
        let diff = self.diff_for_items(&original_item, &item);
        Ok(Preview {
            resolution,
            q: original_item.id().to_string(),
            diff: diff.actions().clone(),
            summary: self.edit_summary.clone(),
            claim_count: item.claims().len(),
        })
    }

    /// Applies the diff between `original_item` and `item` to Wikidata.
    ///
    /// Returns:
    /// - `Ok(Some(EditResult))` for a successful write or an empty diff
    ///   against an existing item (in which case `edited == false`),
    /// - `Ok(None)` for an empty diff against an unsaved/empty original
    ///   or for the testing/dry-run branch,
    /// - `Err(_)` if the underlying Wikidata API write fails — so the
    ///   bot loop can mark the command FAILED instead of silently DUNNO.
    pub async fn apply_diff_for_item(
        &mut self,
        original_item: Entity,
        item: Entity,
        mw_api: Arc<RwLock<Api>>,
    ) -> Result<Option<EditResult>> {
        let diff = self.diff_for_items(&original_item, &item);

        if diff.is_empty() {
            return Ok(match original_item.id().as_str() {
                "" => None,
                id => Some(EditResult {
                    q: id.to_string(),
                    edited: false,
                }),
            });
        }

        if self.testing {
            println!("{}", diff.to_string_pretty().unwrap());
            Ok(None)
        } else {
            // `EntityDiff::apply_diff` takes `&mut Api` for the CSRF token;
            // the actual POST only needs `&Api`. We implement the POST
            // locally so we can pass change tags (upstream `apply_diff` has
            // no tags parameter).
            let target_id = original_item.id().to_string();
            let target = if target_id.is_empty() {
                None
            } else {
                Some(target_id.as_str())
            };
            let tags = self.edit_tags.clone();
            // Read the current revision before taking the write lock. A
            // failed query aborts the edit: better to write nothing than to
            // race another editor without `baserevid`.
            let baserevid = match target {
                Some(id) => {
                    let api = mw_api.read().await;
                    crate::wikidata_interaction::latest_revision(&api, id).await?
                }
                None => None,
            };
            let new_json = {
                let mut api = mw_api.write().await;
                crate::wikidata_interaction::apply_diff_with_tags(
                    &mut api, &diff, target, baserevid, &tags,
                )
                .await?
                // `api` (the write lock guard) drops here.
            };
            match EntityDiff::get_entity_id(&new_json) {
                Some(q) => Ok(Some(EditResult { q, edited: true })),
                None => Ok(None),
            }
        }
    }

    pub async fn update_from_paper_ids(
        &mut self,
        original_ids: &[GenericWorkIdentifier],
    ) -> Vec<GenericWorkIdentifier> {
        let mut ids: HashSet<GenericWorkIdentifier> = HashSet::new();
        original_ids
            .iter()
            .filter(|id| id.is_legit())
            .for_each(|id| {
                ids.insert(id.to_owned());
            });
        // Hard-cap the convergence loop: a misbehaving adapter that returns
        // a new ID on every call would otherwise spin forever. Real adapters
        // converge in 2–3 passes; MAX_ID_DISCOVERY_PASSES leaves slack for
        // legitimate multi-hop discovery (DOI → PMID → PMCID etc.) without
        // letting bad data hang the bot.
        for _ in 0..MAX_ID_DISCOVERY_PASSES {
            let last_id_size = ids.len();
            for adapter_id in 0..self.adapters.len() {
                let adapter = &mut self.adapters[adapter_id];
                // The id set is tiny (typically <20) — par_iter's thread-pool
                // dispatch costs more than the work it parallelises, and would
                // also block the tokio worker. Sequential is faster here.
                let vids: Vec<GenericWorkIdentifier> = ids.iter().cloned().collect();
                adapter
                    .get_identifier_list(&vids)
                    .await
                    .iter()
                    .filter(|id| id.is_legit())
                    .for_each(|id| {
                        ids.insert(id.clone());
                    });
            }
            if last_id_size == ids.len() {
                break;
            }
        }
        ids.iter().filter(|id| id.is_legit()).cloned().collect()
    }

    /// Resolves a list of identifiers to zero, one, or conflicting items.
    ///
    /// This is the safety gate before any create/update. It never picks a
    /// "first" item: multiple matches or different items across identifiers
    /// are returned as ambiguity/conflict so the caller can refuse to write.
    pub async fn resolve_items_for_ids(&self, ids: &[GenericWorkIdentifier]) -> ItemResolution {
        use std::collections::{BTreeMap, BTreeSet};

        let mut by_item: BTreeMap<String, Vec<(String, String)>> = BTreeMap::new();
        let mut ambiguous = BTreeSet::new();
        let mut unavailable = Vec::new();
        let mut doi_redirect: Option<(String, String)> = None;

        for id in ids {
            let (prop, key) = match id.work_type() {
                GenericWorkType::Property(prop) => (prop.as_str().to_string(), id.id().to_string()),
                GenericWorkType::Item => ("Q".to_string(), id.id().to_string()),
            };
            if prop == "Q" {
                if crate::identifiers::is_qid(&key) {
                    by_item
                        .entry(key)
                        .or_default()
                        .push((prop, id.id().to_string()));
                } else {
                    unavailable.push((prop, id.id().to_string()));
                }
                continue;
            }
            match self.cache.lookup(&prop, &key).await {
                crate::wikidata_string_cache::Lookup::Unique(q) => {
                    by_item.entry(q).or_default().push((prop, key));
                }
                crate::wikidata_string_cache::Lookup::NotFound => {
                    if prop == "P356" {
                        // `haswbstatement` may not expose deprecated ranks.
                        // Ask WDQS for any rank before allowing creation.
                        match self.items_for_doi_any_rank(&key).await {
                            Ok(items) if items.is_empty() => {
                                match crate::doi::canonical_doi_redirect(&key, &self.doi_base_url)
                                    .await
                                {
                                    crate::doi::DoiResolution::NotRedirected => {}
                                    crate::doi::DoiResolution::Redirected(canonical) => {
                                        doi_redirect = Some((key, canonical));
                                    }
                                    crate::doi::DoiResolution::Unavailable(reason) => {
                                        tracing::warn!(
                                            doi = %key,
                                            error = %reason,
                                            "DOI proxy check failed; refusing to create"
                                        );
                                        unavailable.push((prop, key));
                                    }
                                }
                            }
                            Ok(items) => {
                                // The DOI exists on Wikidata, but not in the
                                // active/primary rank. Use it rather than
                                // creating a duplicate.
                                if items.len() == 1 {
                                    tracing::warn!(
                                        doi = %key,
                                        item = %items[0],
                                        "DOI exists only in a non-primary rank; not creating a duplicate"
                                    );
                                    by_item
                                        .entry(items[0].clone())
                                        .or_default()
                                        .push((prop, key));
                                } else {
                                    ambiguous.extend(items);
                                }
                            }
                            Err(e) => {
                                tracing::warn!(
                                    doi = %key,
                                    error = %e,
                                    "all-ranks DOI lookup failed; refusing to create"
                                );
                                unavailable.push((prop, key));
                            }
                        }
                    }
                }
                crate::wikidata_string_cache::Lookup::Multiple(items) => {
                    ambiguous.extend(items);
                }
                crate::wikidata_string_cache::Lookup::Error(e) => {
                    tracing::warn!(prop, key, error = %e, "identifier lookup failed");
                    unavailable.push((prop, key));
                }
            }
        }

        if !unavailable.is_empty() {
            return ItemResolution::Unavailable(unavailable);
        }
        if let Some((original, canonical)) = doi_redirect {
            return ItemResolution::DoiRedirect {
                original,
                canonical,
            };
        }
        if !ambiguous.is_empty() {
            let mut items: Vec<String> = ambiguous.into_iter().collect();
            items.sort();
            return ItemResolution::Ambiguous(items);
        }
        match by_item.len() {
            0 => ItemResolution::None,
            1 => ItemResolution::One(by_item.into_keys().next().unwrap_or_default()),
            _ => ItemResolution::Conflict(
                by_item
                    .into_iter()
                    .flat_map(|(q, ids)| {
                        ids.into_iter().map(move |(prop, id)| (prop, id, q.clone()))
                    })
                    .collect(),
            ),
        }
    }

    /// Looks up a DOI in **all** ranks via WDQS.
    ///
    /// `haswbstatement` is not a reliable way to find deprecated or
    /// non-preferred statements, so creation checks this before adding a
    /// new item.
    pub async fn items_for_doi_any_rank(&self, doi: &str) -> Result<Vec<String>> {
        let literal = sparql_string_literal(&doi.to_uppercase());
        let query = format!(
            r#"SELECT DISTINCT ?q WHERE {{ ?q p:P356 ?statement . ?statement ps:P356 ?doi . FILTER(UCASE(STR(?doi)) = {literal}) }}"#
        );
        let result = self.wdqs.scholarly().query_json(&query).await?;
        let bindings =
            result["results"]["bindings"]
                .as_array()
                .ok_or(Error::InvalidSparqlResult {
                    context: "items_for_doi_any_rank",
                })?;
        let mut items: Vec<String> = bindings
            .iter()
            .filter_map(|binding| {
                binding["q"]["value"]
                    .as_str()
                    .and_then(|uri| uri.rsplit('/').next())
                    .filter(|q| crate::identifiers::is_qid(q))
                    .map(str::to_string)
            })
            .collect();
        items.sort();
        items.dedup();
        Ok(items)
    }

    pub fn entities_mut(&mut self) -> &mut entity_container::EntityContainer {
        &mut self.entities
    }

    fn get_p50s_from_item(item: &mut Entity) -> Vec<String> {
        item.claims()
            .par_iter()
            .filter(|statement| statement.property() == "P50")
            .filter_map(
                |statement| match statement.main_snak().data_value().as_ref()?.value() {
                    Value::Entity(entity) => Some(entity.id().to_string()),
                    _ => None,
                },
            )
            .collect()
    }

    /// Merges qualifiers from a P2093 statement (already-on-Wikidata) and a
    /// generated P50 statement (from the adapter), with **P2093 taking
    /// precedence** on conflicting properties — the existing Wikidata data
    /// is authoritative.
    ///
    /// Also adds the canonical P1932 ("object named as") qualifier built
    /// from the P2093's *original* author-name-string main snak, so that
    /// any accent/formatting differences in the adapter's name don't
    /// silently lose the original spelling Wikidata had.
    fn merge_qualifiers_with_p2093_precedence(
        p2093_statement: &Statement,
        p50_statement: &Statement,
    ) -> Vec<Snak> {
        let p2093_props: HashSet<&str> = p2093_statement
            .qualifiers()
            .iter()
            .map(|q| q.property())
            .collect();

        // Start with all of P2093's qualifiers (precedence).
        let mut merged: Vec<Snak> = p2093_statement.qualifiers().to_vec();

        // Add P50's non-conflicting qualifiers, but always exclude its P1932 —
        // we rebuild that from the P2093's actual name string below.
        for q in p50_statement.qualifiers() {
            if q.property() != "P1932" && !p2093_props.contains(q.property()) {
                merged.push(q.clone());
            }
        }

        // P1932 always comes from the P2093's main-snak string value.
        if let Some(dv) = p2093_statement.main_snak().data_value() {
            if let Value::StringValue(author_name_string) = dv.value() {
                merged.push(Snak::new_string("P1932", author_name_string));
            }
        }
        merged
    }

    /// Replaces `p2093_statement` in place with a P50 statement that
    /// carries the merged qualifiers (P2093 precedence — see
    /// [`Self::merge_qualifiers_with_p2093_precedence`]) and preserves
    /// the references that were on the original P2093.
    ///
    /// The function is named `replace_*_in_place` rather than `update_*`
    /// because it literally builds a new `Statement` and assigns it via
    /// `*p2093_statement = …`; calling it "update" historically hid
    /// that the entire statement is rewritten.
    fn replace_p2093_with_p50_in_place(p50_statement: &Statement, p2093_statement: &mut Statement) {
        let merged_qualifiers =
            Self::merge_qualifiers_with_p2093_precedence(p2093_statement, p50_statement);
        // Preserve references from the original P2093 — they may carry the
        // P813 ("retrieved") timestamp we want to keep.
        let references = p2093_statement.references().to_owned();
        *p2093_statement = Statement::new_normal(
            p50_statement.main_snak().clone(),
            merged_qualifiers,
            references,
        );
    }

    fn remove_p2093_statement(p2093_statement: &mut Statement) {
        // HACK change to "no value", then remove downstream
        p2093_statement.set_main_snak(SNAK_REMOVE_STATEMENT.to_owned());
    }

    fn remove_statements_with_no_value(item: &mut Entity) {
        // Remove no-value P2093s
        item.claims_mut()
            .retain(|statement| *statement.main_snak() != *SNAK_REMOVE_STATEMENT);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Helper: create a P2093 statement with name and ordinal qualifier P1545
    fn make_p2093(name: &str, ordinal: &str) -> Statement {
        Statement::new_normal(
            Snak::new_string("P2093", name),
            vec![Snak::new_string("P1545", ordinal)],
            vec![],
        )
    }

    /// Helper: create a P50 statement with an ordinal qualifier P1545
    fn make_p50(q: &str, ordinal: &str) -> Statement {
        Statement::new_normal(
            Snak::new_item("P50", q),
            vec![Snak::new_string("P1545", ordinal)],
            vec![],
        )
    }

    /// Helper: create a WikidataPapers with no adapters (for unit testing)
    /// and return the wiremock server so tests can add search mocks.
    async fn make_wdp_with_server() -> (WikidataPapers, wiremock::MockServer) {
        use wiremock::{
            matchers::{method, query_param},
            Mock, MockServer, ResponseTemplate,
        };

        const SITEINFO: &str = include_str!("../test_data/api_siteinfo.json");

        let mock_server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(query_param("meta", "siteinfo"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "application/json; charset=utf-8")
                    .set_body_string(SITEINFO),
            )
            .mount(&mock_server)
            .await;

        let mw_api = Arc::new(tokio::sync::RwLock::new(
            wikibase::mediawiki::api::Api::new(&mock_server.uri())
                .await
                .unwrap(),
        ));
        let cache = Arc::new(WikidataStringCache::new(mw_api));
        (WikidataPapers::new(cache), mock_server)
    }

    /// Helper: create a WikidataPapers with no adapters (for unit testing).
    /// Uses a wiremock server for the MediaWiki API so no real network calls
    /// are made.
    async fn make_wdp() -> WikidataPapers {
        // The server is dropped here; tests using `make_wdp` do not make
        // further HTTP calls.
        make_wdp_with_server().await.0
    }

    fn get_string_qualifier(statement: &Statement, property: &str) -> Option<String> {
        statement.qualifiers().iter().find_map(|q| {
            if q.property() != property {
                return None;
            }
            match q.data_value().as_ref()?.value() {
                Value::StringValue(s) => Some(s.to_string()),
                _ => None,
            }
        })
    }

    /// Extract P1545 qualifier value from a statement
    fn get_ordinal(statement: &Statement) -> Option<String> {
        get_string_qualifier(statement, "P1545")
    }

    // === Bug reproduction: ordinal swapping (issue #3) ===
    //
    // When a P2093 "Giorgio Alimonti" at ordinal #42 is matched to adapter
    // author with the same name and ordinal, the resulting P50 should keep
    // ordinal #42 (from Wikidata), not the adapter's copy.

    #[tokio::test]
    async fn update_author_statements_preserves_p2093_ordinal() {
        let wdp = make_wdp().await;
        let mut item = Entity::new_empty_item();
        item.add_claim(make_p2093("Giorgio Alimonti", "42"));

        let mut adapter_author = GenericAuthorInfo::new();
        adapter_author.set_name(Some("Giorgio Alimonti".to_string()));
        adapter_author.set_wikidata_item(Some("Q64863661".to_string()));
        adapter_author.set_list_number(Some("42".to_string()));

        wdp.update_author_statements(&[adapter_author], &mut item);

        // Should have exactly one claim: a P50 for Q64863661
        assert_eq!(item.claims().len(), 1, "Expected exactly one claim");
        let claim = &item.claims()[0];
        assert_eq!(claim.main_snak().property(), "P50", "Should be P50");

        let ordinal = get_ordinal(claim);
        assert_eq!(
            ordinal,
            Some("42".to_string()),
            "Ordinal should be preserved from the original P2093 statement, not taken from adapter"
        );
    }

    #[tokio::test]
    async fn update_author_statements_refuses_different_list_numbers() {
        // Same name but different positions: the adapter author is a
        // different person (or at least unproven to be the same). Replacing
        // the P2093 would put the wrong item at the wrong position.
        let wdp = make_wdp().await;
        let mut item = Entity::new_empty_item();
        item.add_claim(make_p2093("Giorgio Alimonti", "42"));

        let mut adapter_author = GenericAuthorInfo::new();
        adapter_author.set_name(Some("Giorgio Alimonti".to_string()));
        adapter_author.set_wikidata_item(Some("Q64863661".to_string()));
        adapter_author.set_list_number(Some("44".to_string()));

        wdp.update_author_statements(&[adapter_author], &mut item);

        assert!(
            !item.has_claims_with_property("P50"),
            "must not replace a P2093 with a different list number"
        );
        assert_eq!(
            item.claims()
                .iter()
                .filter(|s| s.property() == "P2093")
                .count(),
            1
        );
    }

    fn large_author_item(target: &str) -> Entity {
        let mut item = Entity::new_empty_item();
        item.add_claim(make_p2093(target, "1"));
        for i in 0..MAX_AUTHORS_FOR_NAME_ONLY_MATCH {
            item.add_claim(make_p2093(
                &format!("Other Author {i}"),
                &(i + 2).to_string(),
            ));
        }
        item
    }

    #[tokio::test]
    async fn large_author_list_refuses_name_only_match() {
        let wdp = make_wdp().await;
        let mut item = large_author_item("Giorgio Alimonti");

        let mut adapter_author = GenericAuthorInfo::new();
        adapter_author.set_name(Some("Giorgio Alimonti".to_string()));
        adapter_author.set_wikidata_item(Some("Q64863661".to_string()));
        adapter_author.set_list_number(Some("1".to_string()));

        wdp.update_author_statements(&[adapter_author], &mut item);

        assert!(
            !item.has_claims_with_property("P50"),
            "large author lists must not use name-only P2093->P50 matches"
        );
        assert_eq!(
            item.claims()
                .iter()
                .filter(|s| s.property() == "P2093")
                .count(),
            MAX_AUTHORS_FOR_NAME_ONLY_MATCH + 1
        );
    }

    #[tokio::test]
    async fn large_author_list_allows_external_id_match() {
        let wdp = make_wdp().await;
        let mut item = large_author_item("Giorgio Alimonti");

        let mut adapter_author = GenericAuthorInfo::new();
        adapter_author.set_name(Some("Giorgio Alimonti".to_string()));
        adapter_author.set_wikidata_item(Some("Q64863661".to_string()));
        adapter_author.set_list_number(Some("1".to_string()));
        adapter_author
            .prop2id_mut()
            .insert("P496".to_string(), "0000-0002-1825-0097".to_string());

        wdp.update_author_statements(&[adapter_author], &mut item);

        assert!(
            item.has_claims_with_property("P50"),
            "an external ID must still allow the replacement on a large paper"
        );
    }

    // === Bug reproduction: duplicate Q-item assignment (issue #3) ===
    //
    // If two P2093 statements for name variants of the same person both
    // match the same adapter author, only one P50 should be created and
    // the other P2093 should be removed.

    #[tokio::test]
    async fn update_author_statements_prevents_duplicate_p50() {
        let wdp = make_wdp().await;
        let mut item = Entity::new_empty_item();
        // Two P2093s for what is effectively the same person (different name orderings)
        item.add_claim(make_p2093("Giorgio Alimonti", "42"));
        item.add_claim(make_p2093("Alimonti Giorgio", "44"));

        let mut adapter_author = GenericAuthorInfo::new();
        adapter_author.set_name(Some("Giorgio Alimonti".to_string()));
        adapter_author.set_wikidata_item(Some("Q64863661".to_string()));
        adapter_author.set_list_number(Some("42".to_string()));

        wdp.update_author_statements(&[adapter_author], &mut item);

        // Count how many P50 statements reference Q64863661
        let p50_count = item
            .claims()
            .iter()
            .filter(|s| s.property() == "P50")
            .filter(|s| match s.main_snak().data_value() {
                Some(dv) => matches!(dv.value(), Value::Entity(e) if e.id() == "Q64863661"),
                None => false,
            })
            .count();

        assert!(
            p50_count <= 1,
            "Same Q-item should not appear in multiple P50 statements, got {}",
            p50_count
        );
    }

    // === Bug reproduction: conflicting ordinals (issue #3) ===
    //
    // When adapter gives two different authors the same ordinal but Wikidata
    // has them at different ordinals, the Wikidata ordinals should be preserved.

    #[tokio::test]
    async fn update_author_statements_no_conflicting_ordinals() {
        let wdp = make_wdp().await;
        let mut item = Entity::new_empty_item();
        // Two different authors at different positions on Wikidata
        item.add_claim(make_p2093("Jahred Adelman", "15"));
        item.add_claim(make_p2093("Stephanie Zimmermann", "2879"));

        // Adapter has both authors with Q-items but erroneously gives same ordinal
        let mut author1 = GenericAuthorInfo::new();
        author1.set_name(Some("Jahred Adelman".to_string()));
        author1.set_wikidata_item(Some("Q100001".to_string()));
        author1.set_list_number(Some("15".to_string()));

        let mut author2 = GenericAuthorInfo::new();
        author2.set_name(Some("Stephanie Zimmermann".to_string()));
        author2.set_wikidata_item(Some("Q100002".to_string()));
        author2.set_list_number(Some("15".to_string())); // adapter erroneously gives same ordinal

        wdp.update_author_statements(&[author1, author2], &mut item);

        // Collect ordinals from all claims
        let ordinals: Vec<String> = item.claims().iter().filter_map(get_ordinal).collect();

        // Ordinals should not conflict - each should be unique
        let mut unique = ordinals.clone();
        unique.sort();
        unique.dedup();
        assert_eq!(
            ordinals.len(),
            unique.len(),
            "Ordinals should be unique, but got duplicates: {:?}",
            ordinals
        );
    }

    /// Extract P1932 ("object named as") qualifier value from a statement
    fn get_named_as(statement: &Statement) -> Option<String> {
        get_string_qualifier(statement, "P1932")
    }

    // === Bug reproduction: P1932 uses adapter name instead of P2093 name (issue
    // #5) ===
    //
    // When converting P2093 "José García" to P50, the P1932 ("object named as")
    // qualifier should preserve the original P2093 name, not the adapter's
    // version (which may differ in accents, formatting, etc.).

    #[tokio::test]
    async fn update_author_statements_p1932_preserves_original_name() {
        let wdp = make_wdp().await;
        let mut item = Entity::new_empty_item();
        // P2093 with accented name as it appears on Wikidata
        item.add_claim(make_p2093("José García", "5"));

        // Adapter has ASCII-ified version of the name
        let mut adapter_author = GenericAuthorInfo::new();
        adapter_author.set_name(Some("Jose Garcia".to_string())); // different from Wikidata!
        adapter_author.set_wikidata_item(Some("Q12345".to_string()));
        adapter_author.set_list_number(Some("5".to_string()));

        wdp.update_author_statements(&[adapter_author], &mut item);

        assert_eq!(item.claims().len(), 1);
        let claim = &item.claims()[0];
        assert_eq!(claim.main_snak().property(), "P50");

        // P1932 should preserve the original P2093 name "José García",
        // NOT the adapter's "Jose Garcia"
        let named_as = get_named_as(claim);
        assert_eq!(
            named_as,
            Some("José García".to_string()),
            "P1932 should preserve the original author name string from Wikidata"
        );
    }

    // Same issue but with a completely different adapter name (e.g.
    // transliteration)
    #[tokio::test]
    async fn update_author_statements_p1932_preserves_original_name_transliteration() {
        let wdp = make_wdp().await;
        let mut item = Entity::new_empty_item();
        item.add_claim(make_p2093("Smith, John A.", "1"));

        // Adapter reformats the name
        let mut adapter_author = GenericAuthorInfo::new();
        adapter_author.set_name(Some("John Smith".to_string())); // reordered, no middle initial
        adapter_author.set_wikidata_item(Some("Q99999".to_string()));
        adapter_author.set_list_number(Some("1".to_string()));

        wdp.update_author_statements(&[adapter_author], &mut item);

        assert_eq!(item.claims().len(), 1);
        let claim = &item.claims()[0];
        assert_eq!(claim.main_snak().property(), "P50");

        // P1932 must be "Smith, John A." (the original), not "John Smith" (adapter)
        let named_as = get_named_as(claim);
        assert_eq!(
            named_as,
            Some("Smith, John A.".to_string()),
            "P1932 should preserve the original author name string from Wikidata"
        );
    }

    // === Bug reproduction: wrong P31 for non-article works (issue #14) ===

    #[tokio::test]
    async fn new_publication_item_has_no_p31() {
        // new_publication_item should NOT hardcode P31, so that adapters
        // can set it based on the actual work type.
        let wdp = make_wdp().await;
        let item = wdp.new_publication_item();
        assert!(
            !item.has_claims_with_property("P31"),
            "new_publication_item should not set P31; it should be set later based on work type"
        );
    }

    // === P1-6: convergence-loop termination =====================================

    /// A fake adapter that returns a brand-new DOI on every call to
    /// `get_identifier_list`. Without the cap in `update_from_paper_ids`,
    /// driving this adapter would grow the id set forever and hang the bot.
    struct FakeGrowingAdapter {
        counter: u64,
        author_cache: HashMap<String, String>,
    }

    #[async_trait::async_trait]
    impl crate::scientific_publication_adapter::ScientificPublicationAdapter for FakeGrowingAdapter {
        fn name(&self) -> &str {
            "FakeGrowingAdapter"
        }
        fn author_cache(&self) -> &HashMap<String, String> {
            &self.author_cache
        }
        fn author_cache_mut(&mut self) -> &mut HashMap<String, String> {
            &mut self.author_cache
        }
        async fn update_statements_for_publication_id(&self, _: &str, _: &mut Entity) {}
        async fn get_identifier_list(
            &mut self,
            _ids: &[GenericWorkIdentifier],
        ) -> Vec<GenericWorkIdentifier> {
            let n = self.counter;
            self.counter += 1;
            vec![GenericWorkIdentifier::new_prop(
                crate::identifiers::IdProp::DOI,
                &format!("10.9999/test{n}"),
            )]
        }
    }

    #[tokio::test]
    async fn update_from_paper_ids_terminates_with_misbehaving_adapter() {
        // A growing adapter would loop forever without MAX_ID_DISCOVERY_PASSES.
        // We assert termination via tokio::time::timeout (well over what a
        // bounded run takes, well under what a runaway loop would burn).
        let mut wdp = make_wdp().await;
        wdp.add_adapter(Box::new(FakeGrowingAdapter {
            counter: 0,
            author_cache: HashMap::new(),
        }));

        let initial = vec![GenericWorkIdentifier::new_prop(
            crate::identifiers::IdProp::DOI,
            "10.9999/initial",
        )];
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            wdp.update_from_paper_ids(&initial),
        )
        .await;

        let ids = result.expect("update_from_paper_ids must terminate even with a growing adapter");
        // The loop runs at most MAX_ID_DISCOVERY_PASSES; the fake adapter
        // produces one new id per pass, so the final set is bounded by
        // 1 (initial) + MAX_ID_DISCOVERY_PASSES.
        assert!(
            ids.len() <= 1 + MAX_ID_DISCOVERY_PASSES,
            "expected at most {} ids, got {}",
            1 + MAX_ID_DISCOVERY_PASSES,
            ids.len()
        );
        // And we should make some progress: at least the initial id survives.
        assert!(
            !ids.is_empty(),
            "expected at least the initial id to survive"
        );
    }

    #[tokio::test]
    async fn update_from_paper_ids_with_no_adapters_returns_legit_inputs() {
        // Empty adapter list: the loop exits on the first pass because
        // last_id_size == ids.len(). Output should be the legit inputs
        // (DOIs are canonicalised to uppercase by GenericWorkIdentifier).
        let mut wdp = make_wdp().await;
        let initial = vec![GenericWorkIdentifier::new_prop(
            crate::identifiers::IdProp::DOI,
            "10.9999/a",
        )];
        let ids = wdp.update_from_paper_ids(&initial).await;
        assert_eq!(ids.len(), 1);
        assert_eq!(ids[0].id(), "10.9999/A");
    }

    #[tokio::test]
    async fn update_from_paper_ids_filters_non_legit_inputs() {
        // GenericWorkIdentifier::is_legit rejects empty and "0" ids;
        // those must not survive into the output set.
        let mut wdp = make_wdp().await;
        let initial = vec![
            GenericWorkIdentifier::new_prop(crate::identifiers::IdProp::DOI, "10.9999/legit"),
            GenericWorkIdentifier::new_prop(crate::identifiers::IdProp::DOI, ""),
            GenericWorkIdentifier::new_prop(crate::identifiers::IdProp::DOI, "0"),
        ];
        let ids = wdp.update_from_paper_ids(&initial).await;
        assert_eq!(
            ids.len(),
            1,
            "expected only the legit DOI to survive; got {ids:?}"
        );
        assert_eq!(ids[0].id(), "10.9999/LEGIT");
    }

    // === P2-T2: merge_authors ===============================================
    //
    // The audit specifically called out the no-overlap branch (no match
    // found, and no partial-match either → append the new author) and
    // the partial-match branch (ambiguous overlap → skip to avoid
    // duplicates). Both are private inherent methods on WikidataPapers
    // and are testable via the in-module test access.

    fn author_named(name: &str, list_num: usize) -> GenericAuthorInfo {
        GenericAuthorInfo::new_from_name_num(name, list_num)
    }

    #[tokio::test]
    async fn merge_authors_shortcut_when_existing_is_empty() {
        // Shortcut: if `authors` starts empty, just clone authors2.
        let wdp = make_wdp().await;
        let mut authors = vec![];
        let authors2 = vec![author_named("Alice Smith", 1), author_named("Bob Jones", 2)];
        wdp.merge_authors(&mut authors, &authors2);
        assert_eq!(authors.len(), 2);
        assert_eq!(authors[0].name(), Some("Alice Smith"));
        assert_eq!(authors[1].name(), Some("Bob Jones"));
    }

    #[tokio::test]
    async fn merge_authors_appends_when_no_overlap() {
        // No partial match anywhere → the new author is appended.
        // (Tests the no-overlap branch the audit named.)
        let wdp = make_wdp().await;
        let mut authors = vec![author_named("Alice Smith", 1)];
        let authors2 = vec![author_named("Bob Jones", 2)];
        wdp.merge_authors(&mut authors, &authors2);
        assert_eq!(authors.len(), 2);
        assert!(authors.iter().any(|a| a.name() == Some("Bob Jones")));
    }

    #[tokio::test]
    async fn merge_authors_merges_when_best_match_found() {
        // find_best_match returns Some → merge_from is called.
        // Verify the merge happened by checking that data from author2 was
        // absorbed into authors[0] (here: a prop2id entry was added).
        let wdp = make_wdp().await;
        let mut a1 = author_named("Alice Smith", 1);
        let mut a2 = author_named("Alice Smith", 1);
        a2.prop2id_mut()
            .insert("P496".to_string(), "0000-0001-2345-6789".to_string());
        let mut authors = vec![a1.clone()];
        let authors2 = vec![a2];
        wdp.merge_authors(&mut authors, &authors2);
        assert_eq!(authors.len(), 1, "exact-match merge must not duplicate");
        assert_eq!(
            authors[0].prop2id().get("P496"),
            Some(&"0000-0001-2345-6789".to_string()),
            "ORCID from author2 should have merged into authors[0]"
        );
        // Suppress the unused-must-use lint on the clone we built for setup.
        let _ = &mut a1;
    }

    #[tokio::test]
    async fn merge_authors_skips_partial_match_to_avoid_duplicates() {
        // The no-best-match-but-partial-overlap branch: an author who
        // partially matches an existing one (e.g. same prop2id but
        // different name) should NOT be appended — that would create a
        // duplicate person in the paper.
        let wdp = make_wdp().await;
        let mut a1 = author_named("Alice Smith", 1);
        a1.prop2id_mut()
            .insert("P496".to_string(), "0000-0001-2345-6789".to_string());

        // Same ORCID, different name (partial match via has_partial_match).
        let mut a2 = author_named("A. Smith", 5);
        a2.prop2id_mut()
            .insert("P496".to_string(), "0000-0001-2345-6789".to_string());

        let mut authors = vec![a1];
        let authors2 = vec![a2];
        wdp.merge_authors(&mut authors, &authors2);
        // Partial match → either merged or skipped, depending on
        // find_best_match score. Either way, no duplicate must appear.
        assert!(
            authors.len() <= 1
                || authors
                    .iter()
                    .filter(|a| a.prop2id().get("P496").is_some())
                    .count()
                    <= 1,
            "ORCID-sharing authors must not appear twice; got {authors:?}",
        );
    }

    // === P2-T2: create_author_statements dedup ============================

    #[tokio::test]
    async fn create_author_statements_dedups_by_wikidata_item() {
        // Two authors with the same wikidata_item must not produce two P50s.
        let mut wdp = make_wdp().await;
        let mut a1 = author_named("Alice Smith", 1);
        a1.set_wikidata_item(Some("Q100".to_string()));
        let mut a2 = author_named("A. Smith", 2);
        a2.set_wikidata_item(Some("Q100".to_string())); // same Q!

        let mut item = Entity::new_empty_item();
        wdp.create_author_statements(&vec![a1, a2], &mut item);

        let p50_count = item
            .claims()
            .iter()
            .filter(|s| s.main_snak().property() == "P50")
            .count();
        assert_eq!(p50_count, 1, "duplicate Q-item must produce only one P50");
    }

    #[tokio::test]
    async fn create_author_statements_dedups_by_name_when_no_item() {
        // Two entries with the same name at the same position are the same
        // author from two sources; only one P2093 may be added.
        let mut wdp = make_wdp().await;
        let a1 = author_named("Alice Smith", 1);
        let a2 = author_named("alice smith", 1);

        let mut item = Entity::new_empty_item();
        wdp.create_author_statements(&vec![a1, a2], &mut item);

        let p2093_count = item
            .claims()
            .iter()
            .filter(|s| s.main_snak().property() == "P2093")
            .count();
        assert_eq!(
            p2093_count, 1,
            "duplicate simplified-name at the same position must produce only one P2093"
        );
    }

    #[tokio::test]
    async fn create_author_statements_keeps_same_name_at_different_ordinals() {
        // Two authors with the same name at different positions are two
        // different people; dropping one would break the author list.
        let mut wdp = make_wdp().await;
        let a1 = author_named("Alice Smith", 1);
        let a2 = author_named("Alice Smith", 2);

        let mut item = Entity::new_empty_item();
        wdp.create_author_statements(&vec![a1, a2], &mut item);

        let p2093_count = item
            .claims()
            .iter()
            .filter(|s| s.main_snak().property() == "P2093")
            .count();
        assert_eq!(
            p2093_count, 2,
            "same name at different positions must keep both authors"
        );
    }

    #[tokio::test]
    async fn create_author_statements_distinct_authors_both_produce_statements() {
        // Sanity: distinct names + distinct items each get their own statement.
        let mut wdp = make_wdp().await;
        let mut a1 = author_named("Alice Smith", 1);
        a1.set_wikidata_item(Some("Q100".to_string()));
        let a2 = author_named("Bob Jones", 2); // no item, will be P2093

        let mut item = Entity::new_empty_item();
        wdp.create_author_statements(&vec![a1, a2], &mut item);

        let p50_count = item
            .claims()
            .iter()
            .filter(|s| s.main_snak().property() == "P50")
            .count();
        let p2093_count = item
            .claims()
            .iter()
            .filter(|s| s.main_snak().property() == "P2093")
            .count();
        assert_eq!(p50_count, 1, "Alice's Q-item should produce a P50");
        assert_eq!(
            p2093_count, 1,
            "Bob's nameless author should produce a P2093"
        );
    }

    #[tokio::test]
    async fn create_author_statements_item_and_nameless_dup_with_same_simplified_name() {
        // Edge case: a1 has wikidata_item (gets P50, skips name-dedup);
        // a2 has the same simplified name but no item (gets P2093, no
        // collision with a1's seen_q_items set, so it's added).
        // Verifies the two dedup sets (q_items, names) are independent.
        let mut wdp = make_wdp().await;
        let mut a1 = author_named("Alice Smith", 1);
        a1.set_wikidata_item(Some("Q100".to_string()));
        let a2 = author_named("Alice Smith", 2); // no item, same name

        let mut item = Entity::new_empty_item();
        wdp.create_author_statements(&vec![a1, a2], &mut item);

        let p50_count = item
            .claims()
            .iter()
            .filter(|s| s.main_snak().property() == "P50")
            .count();
        let p2093_count = item
            .claims()
            .iter()
            .filter(|s| s.main_snak().property() == "P2093")
            .count();
        assert_eq!(p50_count, 1);
        assert_eq!(
            p2093_count, 1,
            "nameless author with same name as a Q-item author still gets a P2093"
        );
    }

    // === P0-1: journal resolution / P0-3: item resolution ================

    const SEARCH_Q1: &str = r#"{"batchcomplete":"","query":{"search":[{"title":"Q1"}]}}"#;
    const SEARCH_Q2: &str = r#"{"batchcomplete":"","query":{"search":[{"title":"Q2"}]}}"#;
    const SEARCH_MULTI: &str =
        r#"{"batchcomplete":"","query":{"search":[{"title":"Q1"},{"title":"Q2"}]}}"#;

    struct FakeJournalAdapter {
        issn: String,
        author_cache: HashMap<String, String>,
    }

    #[async_trait::async_trait]
    impl ScientificPublicationAdapter for FakeJournalAdapter {
        fn name(&self) -> &str {
            "FakeJournalAdapter"
        }
        fn author_cache(&self) -> &HashMap<String, String> {
            &self.author_cache
        }
        fn author_cache_mut(&mut self) -> &mut HashMap<String, String> {
            &mut self.author_cache
        }
        fn publication_property(&self) -> Option<crate::identifiers::IdProp> {
            Some(crate::identifiers::IdProp::DOI)
        }
        async fn publication_id_from_item(&mut self, item: &Entity) -> Option<String> {
            item.claims().iter().find_map(|statement| {
                if statement.property() != "P356" {
                    return None;
                }
                match statement.main_snak().data_value().as_ref()?.value() {
                    Value::StringValue(doi) => Some(doi.to_string()),
                    _ => None,
                }
            })
        }
        fn get_work_issn(&self, _publication_id: &str) -> Option<String> {
            Some(self.issn.clone())
        }
        async fn update_statements_for_publication_id(&self, _: &str, _: &mut Entity) {}
    }

    struct FakeAuthorAdapter {
        author_cache: HashMap<String, String>,
    }

    #[async_trait::async_trait]
    impl ScientificPublicationAdapter for FakeAuthorAdapter {
        fn name(&self) -> &str {
            "FakeAuthorAdapter"
        }
        fn author_cache(&self) -> &HashMap<String, String> {
            &self.author_cache
        }
        fn author_cache_mut(&mut self) -> &mut HashMap<String, String> {
            &mut self.author_cache
        }
        fn publication_property(&self) -> Option<crate::identifiers::IdProp> {
            Some(crate::identifiers::IdProp::DOI)
        }
        async fn publication_id_from_item(&mut self, item: &Entity) -> Option<String> {
            item.claims().iter().find_map(|statement| {
                if statement.property() != "P356" {
                    return None;
                }
                match statement.main_snak().data_value().as_ref()?.value() {
                    Value::StringValue(doi) => Some(doi.to_string()),
                    _ => None,
                }
            })
        }
        async fn update_statements_for_publication_id(&self, _: &str, _: &mut Entity) {}
        async fn get_author_list(&mut self, _: &str) -> Vec<GenericAuthorInfo> {
            let mut author = GenericAuthorInfo::new_from_name_num("John Smith", 1);
            author
                .prop2id_mut()
                .insert("P496".to_string(), "0000-0001-2345-6789".to_string());
            vec![author]
        }
    }

    fn doi_item(doi: &str) -> Entity {
        let mut item = Entity::new_empty_item();
        item.add_claim(Statement::new_normal(
            Snak::new_external_id("P356", doi),
            vec![],
            vec![],
        ));
        item
    }

    async fn dummy_api(
        server: &wiremock::MockServer,
    ) -> Arc<tokio::sync::RwLock<wikibase::mediawiki::api::Api>> {
        Arc::new(tokio::sync::RwLock::new(
            wikibase::mediawiki::api::Api::new(&server.uri())
                .await
                .unwrap(),
        ))
    }

    #[tokio::test]
    async fn journal_added_only_when_issn_is_unique() {
        let (mut wdp, server) = make_wdp_with_server().await;
        crate::test_helpers::add_search_mock(&server, "haswbstatement:P236=1234-5678", SEARCH_Q1)
            .await;
        wdp.add_adapter(Box::new(FakeJournalAdapter {
            issn: "1234-5678".to_string(),
            author_cache: HashMap::new(),
        }));
        let mut item = doi_item("10.9999/a");
        let api = dummy_api(&server).await;
        wdp.update_item_from_adapters(&mut item, &mut HashMap::new(), api)
            .await
            .unwrap();
        assert!(
            item.claims().iter().any(|s| {
                s.property() == "P1433"
                    && matches!(s.main_snak().data_value().as_ref().map(|d| d.value()), Some(Value::Entity(e)) if e.id() == "Q1")
            }),
            "expected P1433=Q1, got {:?}",
            item.claims()
        );
    }

    #[tokio::test]
    async fn journal_not_added_when_sources_disagree() {
        let (mut wdp, server) = make_wdp_with_server().await;
        crate::test_helpers::add_search_mock(&server, "haswbstatement:P236=1234-5678", SEARCH_Q1)
            .await;
        crate::test_helpers::add_search_mock(&server, "haswbstatement:P236=8765-4321", SEARCH_Q2)
            .await;
        wdp.add_adapter(Box::new(FakeJournalAdapter {
            issn: "1234-5678".to_string(),
            author_cache: HashMap::new(),
        }));
        wdp.add_adapter(Box::new(FakeJournalAdapter {
            issn: "8765-4321".to_string(),
            author_cache: HashMap::new(),
        }));
        let mut item = doi_item("10.9999/a");
        let api = dummy_api(&server).await;
        wdp.update_item_from_adapters(&mut item, &mut HashMap::new(), api)
            .await
            .unwrap();
        assert!(
            !item.has_claims_with_property("P1433"),
            "disagreeing journals must not pick one: {:?}",
            item.claims()
        );
    }

    #[tokio::test]
    async fn preview_mode_does_not_create_author_items() {
        use wiremock::matchers::{method, query_param};
        use wiremock::{Mock, ResponseTemplate};

        let (mut wdp, server) = make_wdp_with_server().await;
        Mock::given(method("POST"))
            .and(query_param("action", "wbeditentity"))
            .respond_with(ResponseTemplate::new(500))
            .expect(0)
            .mount(&server)
            .await;
        crate::test_helpers::add_search_mock(
            &server,
            "haswbstatement:P496=0000-0001-2345-6789",
            SEARCH_EMPTY,
        )
        .await;
        wdp.add_adapter(Box::new(FakeAuthorAdapter {
            author_cache: HashMap::new(),
        }));
        wdp.set_testing(true);
        let mut item = doi_item("10.9999/a");
        let api = dummy_api(&server).await;
        wdp.update_item_from_adapters(&mut item, &mut HashMap::new(), api)
            .await
            .unwrap();

        assert!(
            item.claims().iter().any(|s| s.property() == "P2093"),
            "unresolved author should be previewed as P2093"
        );
        assert!(
            !item.has_claims_with_property("P50"),
            "preview must not invent a P50 for an author item that does not exist"
        );
    }

    #[tokio::test]
    async fn journal_not_added_when_issn_is_ambiguous() {
        let (mut wdp, server) = make_wdp_with_server().await;
        crate::test_helpers::add_search_mock(
            &server,
            "haswbstatement:P236=1234-5678",
            SEARCH_MULTI,
        )
        .await;
        wdp.add_adapter(Box::new(FakeJournalAdapter {
            issn: "1234-5678".to_string(),
            author_cache: HashMap::new(),
        }));
        let mut item = doi_item("10.9999/a");
        let api = dummy_api(&server).await;
        wdp.update_item_from_adapters(&mut item, &mut HashMap::new(), api)
            .await
            .unwrap();
        assert!(
            !item.has_claims_with_property("P1433"),
            "ambiguous ISSN must not produce P1433: {:?}",
            item.claims()
        );
    }

    #[tokio::test]
    async fn preview_blocked_on_ambiguous_identifiers() {
        let (mut wdp, server) = make_wdp_with_server().await;
        crate::test_helpers::add_search_mock(
            &server,
            "haswbstatement:P356=10.9999/a",
            SEARCH_MULTI,
        )
        .await;
        let ids = vec![GenericWorkIdentifier::new_prop(
            crate::identifiers::IdProp::DOI,
            "10.9999/a",
        )];
        let preview = wdp
            .preview_from_ids(dummy_api(&server).await, &ids)
            .await
            .unwrap();
        assert!(matches!(preview.resolution, ItemResolution::Ambiguous(_)));
        assert!(!preview.is_actionable());
    }

    #[tokio::test]
    async fn preview_new_item_with_too_few_claims_is_not_actionable() {
        let (mut wdp, server) = make_wdp_with_server().await;
        crate::test_helpers::add_search_mock(&server, "haswbstatement:P698=123", SEARCH_EMPTY)
            .await;
        let ids = vec![GenericWorkIdentifier::new_prop(
            crate::identifiers::IdProp::PMID,
            "123",
        )];
        let preview = wdp
            .preview_from_ids(dummy_api(&server).await, &ids)
            .await
            .unwrap();
        assert_eq!(preview.resolution, ItemResolution::None);
        assert!(!preview.is_actionable());
        assert_eq!(preview.q, "");
    }

    #[tokio::test]
    async fn resolve_items_for_ids_unique_returns_one() {
        let (wdp, server) = make_wdp_with_server().await;
        crate::test_helpers::add_search_mock(&server, "haswbstatement:P356=10.9999/a", SEARCH_Q1)
            .await;
        let ids = vec![GenericWorkIdentifier::new_prop(
            crate::identifiers::IdProp::DOI,
            "10.9999/a",
        )];
        assert_eq!(
            wdp.resolve_items_for_ids(&ids).await,
            ItemResolution::One("Q1".to_string())
        );
    }

    #[tokio::test]
    async fn resolve_items_for_ids_conflicting_identifiers() {
        let (wdp, server) = make_wdp_with_server().await;
        crate::test_helpers::add_search_mock(&server, "haswbstatement:P356=10.9999/a", SEARCH_Q1)
            .await;
        crate::test_helpers::add_search_mock(&server, "haswbstatement:P698=123", SEARCH_Q2).await;
        let ids = vec![
            GenericWorkIdentifier::new_prop(crate::identifiers::IdProp::DOI, "10.9999/a"),
            GenericWorkIdentifier::new_prop(crate::identifiers::IdProp::PMID, "123"),
        ];
        match wdp.resolve_items_for_ids(&ids).await {
            ItemResolution::Conflict(details) => {
                assert_eq!(details.len(), 2, "{details:?}");
            }
            other => panic!("expected Conflict, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn resolve_items_for_ids_ambiguous_identifier() {
        let (wdp, server) = make_wdp_with_server().await;
        crate::test_helpers::add_search_mock(
            &server,
            "haswbstatement:P356=10.9999/a",
            SEARCH_MULTI,
        )
        .await;
        let ids = vec![GenericWorkIdentifier::new_prop(
            crate::identifiers::IdProp::DOI,
            "10.9999/a",
        )];
        assert_eq!(
            wdp.resolve_items_for_ids(&ids).await,
            ItemResolution::Ambiguous(vec!["Q1".to_string(), "Q2".to_string()])
        );
    }

    #[tokio::test]
    async fn resolve_items_for_ids_lookup_error_is_unavailable() {
        use wiremock::matchers::method;
        use wiremock::{Mock, ResponseTemplate};

        let (wdp, server) = make_wdp_with_server().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;
        let ids = vec![GenericWorkIdentifier::new_prop(
            crate::identifiers::IdProp::DOI,
            "10.9999/a",
        )];
        assert!(matches!(
            wdp.resolve_items_for_ids(&ids).await,
            ItemResolution::Unavailable(_)
        ));
    }

    // === P0-6: same-name author disambiguation ==========================

    #[tokio::test]
    async fn ambiguous_same_name_requires_list_number() {
        let wdp = make_wdp().await;
        let mut item = Entity::new_empty_item();
        item.add_claim(make_p2093("John Smith", "1"));
        item.add_claim(make_p2093("John Smith", "2"));

        let mut author = GenericAuthorInfo::new();
        author.set_name(Some("John Smith".to_string()));
        author.set_wikidata_item(Some("Q1".to_string()));
        author.set_list_number(Some("1".to_string()));

        wdp.update_author_statements(&[author], &mut item);

        let p50_count = item
            .claims()
            .iter()
            .filter(|s| s.property() == "P50")
            .count();
        let p2093_count = item
            .claims()
            .iter()
            .filter(|s| s.property() == "P2093")
            .count();
        assert_eq!(
            p50_count, 1,
            "only the matching list number may be converted"
        );
        assert_eq!(
            p2093_count, 1,
            "the other same-name P2093 must be left alone"
        );
    }

    #[tokio::test]
    async fn ambiguous_same_name_without_list_numbers_is_not_matched() {
        let wdp = make_wdp().await;
        let mut item = Entity::new_empty_item();
        for _ in 0..2 {
            item.add_claim(Statement::new_normal(
                Snak::new_string("P2093", "John Smith"),
                vec![],
                vec![],
            ));
        }

        let mut author = GenericAuthorInfo::new();
        author.set_name(Some("John Smith".to_string()));
        author.set_wikidata_item(Some("Q1".to_string()));

        wdp.update_author_statements(&[author], &mut item);

        assert!(!item.has_claims_with_property("P50"));
        assert_eq!(
            item.claims()
                .iter()
                .filter(|s| s.property() == "P2093")
                .count(),
            2
        );
    }

    #[tokio::test]
    async fn update_author_name_statement_refuses_duplicate_name() {
        let wdp = make_wdp().await;
        let mut item = Entity::new_empty_item();
        item.add_claim(make_p2093("John Smith", "1"));
        item.add_claim(make_p2093("John Smith", "2"));

        let mut author = GenericAuthorInfo::new();
        author.set_name(Some("John Smith".to_string()));
        author.set_wikidata_item(Some("Q1".to_string()));

        wdp.update_author_name_statement("John Smith", &author, &mut item);

        assert!(!item.has_claims_with_property("P50"));
        assert_eq!(
            item.claims()
                .iter()
                .filter(|s| s.property() == "P2093")
                .count(),
            2
        );
    }

    #[tokio::test]
    async fn update_author_name_statement_does_not_duplicate_existing_p50() {
        // If the paper already links the author, do not add a second P50
        // just because a P2093 with the same name is still present.
        let wdp = make_wdp().await;
        let mut item = Entity::new_empty_item();
        item.add_claim(make_p50("Q1", "1"));
        item.add_claim(make_p2093("John Smith", "1"));

        let mut author = GenericAuthorInfo::new();
        author.set_name(Some("John Smith".to_string()));
        author.set_wikidata_item(Some("Q1".to_string()));

        wdp.update_author_name_statement("John Smith", &author, &mut item);

        let p50_count = item
            .claims()
            .iter()
            .filter(|s| s.property() == "P50")
            .count();
        let p2093_count = item
            .claims()
            .iter()
            .filter(|s| s.property() == "P2093")
            .count();
        assert_eq!(p50_count, 1, "must not duplicate an existing P50");
        assert_eq!(p2093_count, 1, "the redundant P2093 is left untouched");
    }

    // === P0-4: all-ranks DOI and redirect checks ========================

    const SEARCH_EMPTY: &str = r#"{"batchcomplete":"","query":{"search":[]}}"#;

    fn sparql_doi_result(qs: &[&str]) -> serde_json::Value {
        let bindings: Vec<serde_json::Value> = qs
            .iter()
            .map(|q| {
                serde_json::json!({
                    "q": {"type": "uri", "value": format!("http://www.wikidata.org/entity/{q}")}
                })
            })
            .collect();
        serde_json::json!({"head": {"vars": ["q"]}, "results": {"bindings": bindings}})
    }

    async fn wdp_with_sparql_result(
        search_server: &wiremock::MockServer,
        sparql_server: &wiremock::MockServer,
        result: serde_json::Value,
    ) -> WikidataPapers {
        use wikimisc::sparql_endpoint::SparqlEndpoint;
        use wiremock::matchers::method;
        use wiremock::{Mock, ResponseTemplate};

        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(result))
            .mount(sparql_server)
            .await;
        let endpoint = SparqlEndpoint::new(format!("{}/sparql", sparql_server.uri()));
        let mut wdp = WikidataPapers::new(Arc::new(WikidataStringCache::new(Arc::new(
            tokio::sync::RwLock::new(
                wikibase::mediawiki::api::Api::new(&search_server.uri())
                    .await
                    .unwrap(),
            ),
        ))));
        wdp.set_wdqs(crate::wdqs::Wdqs::new(endpoint.clone(), endpoint));
        wdp
    }

    #[tokio::test]
    async fn deprecated_doi_item_is_used_instead_of_creating_duplicate() {
        let search_server = crate::test_helpers::start_mediawiki_mock_server().await;
        crate::test_helpers::add_search_mock(
            &search_server,
            "haswbstatement:P356=10.9999/a",
            SEARCH_EMPTY,
        )
        .await;
        let sparql_server = wiremock::MockServer::start().await;
        let wdp =
            wdp_with_sparql_result(&search_server, &sparql_server, sparql_doi_result(&["Q7"]))
                .await;
        let ids = vec![GenericWorkIdentifier::new_prop(
            crate::identifiers::IdProp::DOI,
            "10.9999/a",
        )];
        assert_eq!(
            wdp.resolve_items_for_ids(&ids).await,
            ItemResolution::One("Q7".to_string())
        );
    }

    #[tokio::test]
    async fn doi_redirect_to_another_doi_is_refused() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, ResponseTemplate};

        let search_server = crate::test_helpers::start_mediawiki_mock_server().await;
        crate::test_helpers::add_search_mock(
            &search_server,
            "haswbstatement:P356=10.9999/a",
            SEARCH_EMPTY,
        )
        .await;
        let sparql_server = wiremock::MockServer::start().await;
        let mut wdp =
            wdp_with_sparql_result(&search_server, &sparql_server, sparql_doi_result(&[])).await;

        let doi_server = wiremock::MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/10.9999/A"))
            .respond_with(
                ResponseTemplate::new(302).insert_header("location", "https://doi.org/10.9999/b"),
            )
            .mount(&doi_server)
            .await;
        wdp.set_doi_base_url(format!("{}/", doi_server.uri()));

        let ids = vec![GenericWorkIdentifier::new_prop(
            crate::identifiers::IdProp::DOI,
            "10.9999/a",
        )];
        assert_eq!(
            wdp.resolve_items_for_ids(&ids).await,
            ItemResolution::DoiRedirect {
                original: "10.9999/A".to_string(),
                canonical: "10.9999/B".to_string(),
            }
        );
    }

    #[tokio::test]
    async fn doi_proxy_failure_refuses_creation() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, ResponseTemplate};

        let search_server = crate::test_helpers::start_mediawiki_mock_server().await;
        crate::test_helpers::add_search_mock(
            &search_server,
            "haswbstatement:P356=10.9999/a",
            SEARCH_EMPTY,
        )
        .await;
        let sparql_server = wiremock::MockServer::start().await;
        let mut wdp =
            wdp_with_sparql_result(&search_server, &sparql_server, sparql_doi_result(&[])).await;

        let doi_server = wiremock::MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/10.9999/A"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&doi_server)
            .await;
        wdp.set_doi_base_url(format!("{}/", doi_server.uri()));

        let ids = vec![GenericWorkIdentifier::new_prop(
            crate::identifiers::IdProp::DOI,
            "10.9999/a",
        )];
        assert!(matches!(
            wdp.resolve_items_for_ids(&ids).await,
            ItemResolution::Unavailable(_)
        ));
    }
}
