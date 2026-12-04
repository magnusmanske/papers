use std::collections::HashMap;

use async_trait::async_trait;
use pubmed::*;

use crate::{
    adapter_helpers::{get_external_identifier_from_item, sanitize_author_name},
    generic_author_info::GenericAuthorInfo,
    identifiers::{is_pubmed_id, GenericWorkIdentifier, GenericWorkType, IdProp},
    scientific_publication_adapter::ScientificPublicationAdapter,
    *,
};

#[derive(Debug, Clone)]
pub struct Pubmed2Wikidata {
    author_cache: HashMap<String, String>,
    work_cache: HashMap<String, PubmedArticle>,
    query_cache: HashMap<String, Vec<u64>>,
    client: Client,
}

impl Default for Pubmed2Wikidata {
    fn default() -> Self {
        // Wire the shared papers reqwest::Client into the SDK so the
        // adapter shares the bot-wide connection pool + UA + timeout.
        let client = Client::new().http_client(crate::http_client::http_client().clone());
        Self::new_with_client(client)
    }
}

impl Pubmed2Wikidata {
    pub fn new() -> Self {
        Self::default()
    }

    /// New adapter with a caller-provided SDK client. Tests construct
    /// a `pubmed::Client::new().base_url(mock.uri())`; production uses
    /// `Default::default()` to share the bot-wide HTTP client.
    pub fn new_with_client(client: Client) -> Self {
        Pubmed2Wikidata {
            author_cache: HashMap::new(),
            work_cache: HashMap::new(),
            query_cache: HashMap::new(),
            client,
        }
    }

    pub fn get_cached_publication_from_id(&self, publication_id: &str) -> Option<&PubmedArticle> {
        self.work_cache.get(publication_id)
    }

    fn get_author_name_string(&self, author: &Author) -> Option<String> {
        if let Some(last_name) = author
            .last_name
            .as_deref()
            .filter(|name| !name.trim().is_empty())
        {
            let first_part = author.fore_name.as_deref().or(author.initials.as_deref());
            let full_name = match first_part {
                Some(first) => format!("{first} {last_name}"),
                None => last_name.to_string(),
            };
            let full_name = sanitize_author_name(&full_name);
            if !full_name.is_empty() {
                return Some(full_name);
            }
        }

        // PubMed stores consortia and group authors in `collective_name`
        // instead of `last_name`. Keep the group name as the P2093 string;
        // never fall through to an empty author name.
        author
            .collective_name
            .as_deref()
            .map(sanitize_author_name)
            .filter(|name| !name.is_empty())
    }

    async fn publication_id_from_pubmed(&mut self, publication_id: &str) -> Option<String> {
        if !is_pubmed_id(publication_id) {
            return None;
        }
        if !self.work_cache.contains_key(publication_id) {
            let pub_id_u64 = publication_id.parse::<u64>().ok()?;
            let work = self.client.article(pub_id_u64).await.ok()?;
            self.work_cache.insert(publication_id.to_string(), work);
        }
        Some(publication_id.to_string())
    }

    async fn publication_ids_from_doi(&mut self, doi: &str) -> Vec<String> {
        let query = doi.to_string();
        let work_ids: Vec<u64> = match self.query_cache.get(&query) {
            Some(work_ids) => work_ids.clone(),
            None => self
                .client
                .article_ids_from_query(&query, 10)
                .await
                .unwrap_or_default(),
        };
        self.query_cache.insert(query, work_ids.clone());
        for publication_id in &work_ids {
            if let std::collections::hash_map::Entry::Vacant(e) =
                self.work_cache.entry(publication_id.to_string())
            {
                match self.client.article(*publication_id).await {
                    Ok(work) => {
                        e.insert(work);
                    }
                    Err(e) => self.warn(&format!("pubmed::publication_ids_from_doi: {:?}", e)),
                }
            }
        }
        // Filter to only include articles that actually contain the queried DOI.
        // PubMed's text search can return unrelated articles that happen to match
        // the query string but have a different DOI (or no DOI at all).
        let doi_upper = doi.to_uppercase();
        work_ids
            .iter()
            .map(|s| s.to_string())
            .filter(|pub_id| {
                self.get_dois_from_cached_publication(pub_id)
                    .contains(&doi_upper)
            })
            .collect()
    }

    fn get_dois_from_cached_publication(&self, publication_id: &str) -> Vec<String> {
        let Some(work) = self.get_cached_publication_from_id(publication_id) else {
            return vec![];
        };
        let mut dois = vec![];

        // From pubmed_data.article_ids
        if let Some(article_ids) = work
            .pubmed_data
            .as_ref()
            .and_then(|d| d.article_ids.as_ref())
        {
            for id in &article_ids.ids {
                let (Some(key), Some(value)) = (&id.id_type, &id.id) else {
                    continue;
                };
                if key == "doi" {
                    dois.push(value.to_uppercase());
                }
            }
        }

        // From medline_citation.article.e_location_ids
        if let Some(article) = work
            .medline_citation
            .as_ref()
            .and_then(|m| m.article.as_ref())
        {
            for elid in &article.e_location_ids {
                if !elid.valid {
                    continue;
                }
                let (Some(id_type), Some(value)) = (&elid.e_id_type, &elid.id) else {
                    continue;
                };
                if id_type == "doi" {
                    dois.push(value.to_uppercase());
                }
            }
        }

        dois.sort();
        dois.dedup();
        dois
    }
}

#[async_trait]
impl ScientificPublicationAdapter for Pubmed2Wikidata {
    fn name(&self) -> &str {
        "Pubmed2Wikidata"
    }

    fn author_cache(&self) -> &HashMap<String, String> {
        &self.author_cache
    }

    fn author_cache_mut(&mut self) -> &mut HashMap<String, String> {
        &mut self.author_cache
    }

    fn publication_property(&self) -> Option<IdProp> {
        Some(IdProp::PMID)
    }

    fn has_cached_publication(&self, publication_id: &str) -> bool {
        self.get_cached_publication_from_id(publication_id)
            .is_some()
    }

    fn extract_extra_ids(&self, publication_id: &str) -> Vec<GenericWorkIdentifier> {
        let Some(work) = self.get_cached_publication_from_id(publication_id) else {
            return vec![];
        };
        let mut extras = Vec::new();
        // DOIs may appear under work.pubmed_data.article_ids[*]
        if let Some(pubmed_data) = &work.pubmed_data {
            if let Some(article_ids) = &pubmed_data.article_ids {
                for id in &article_ids.ids {
                    if let (Some(key), Some(id_val)) = (&id.id_type, &id.id) {
                        if key.as_str() == "doi" {
                            extras.push(GenericWorkIdentifier::new_prop(IdProp::DOI, id_val));
                        }
                    }
                }
            }
        }
        // DOIs may also appear under article.e_location_ids
        if let Some(article) = work
            .medline_citation
            .as_ref()
            .and_then(|m| m.article.as_ref())
        {
            for elid in &article.e_location_ids {
                if !elid.valid {
                    continue;
                }
                match (&elid.e_id_type, &elid.id) {
                    (Some(id_type), Some(id)) => match id_type.as_str() {
                        "doi" => extras.push(GenericWorkIdentifier::new_prop(IdProp::DOI, id)),
                        other => self.warn(&format!(
                            "pubmed2wikidata::extract_extra_ids unknown paper ID type '{other}'"
                        )),
                    },
                    _ => continue,
                }
            }
        }
        extras
    }

    async fn publication_id_from_item(&mut self, item: &Entity) -> Option<String> {
        let publication_id =
            get_external_identifier_from_item(item, &self.publication_property()?)?;
        self.publication_id_from_pubmed(&publication_id).await
    }

    fn get_work_titles(&self, publication_id: &str) -> Vec<LocaleString> {
        let article = self
            .get_cached_publication_from_id(publication_id)
            .and_then(|w| w.medline_citation.as_ref())
            .and_then(|c| c.article.as_ref());
        let article = match article {
            Some(article) => article,
            None => return vec![],
        };

        // PubMed uses ISO 639-2 codes ("eng", "ger", "fre", …). We only
        // have a reliable Wikidata locale tag for English; for other or
        // missing languages, leave the title to a language-aware adapter
        // rather than mislabelling it as English.
        let language = article.language.as_deref();
        if !matches!(language, Some("eng") | Some("en")) {
            return vec![];
        }

        match article.title.as_ref() {
            Some(title) => vec![LocaleString::new("en", title)],
            None => vec![],
        }
    }

    fn get_work_issn(&self, publication_id: &str) -> Option<String> {
        let work = self
            .get_cached_publication_from_id(publication_id)?
            .to_owned();
        let medline_citation = work.medline_citation?.to_owned();
        let article = medline_citation.article?.to_owned();
        let journal = article.journal?.to_owned();
        let issn = journal.issn?.to_owned();
        Some(issn)
    }

    async fn get_identifier_list(
        &mut self,
        ids: &[GenericWorkIdentifier],
    ) -> Vec<GenericWorkIdentifier> {
        let mut ret: Vec<GenericWorkIdentifier> = vec![];
        for id in ids {
            if let GenericWorkType::Property(prop) = id.work_type() {
                match prop {
                    IdProp::PMID => {
                        if let Some(publication_id) = self.publication_id_from_pubmed(id.id()).await
                        {
                            self.add_identifiers_from_cached_publication(&publication_id, &mut ret);
                        }
                    }
                    IdProp::DOI => {
                        for publication_id in self.publication_ids_from_doi(id.id()).await {
                            self.add_identifiers_from_cached_publication(&publication_id, &mut ret);
                        }
                    }
                    _ => {}
                }
            }
        }
        ret
    }

    async fn update_statements_for_publication_id(&self, publication_id: &str, item: &mut Entity) {
        let work = match self.get_cached_publication_from_id(publication_id) {
            Some(w) => w,
            None => return,
        };

        // Work language
        if !item.has_claims_with_property("P407") {
            if let Some(medline_citation) = &work.medline_citation {
                if let Some(article) = &medline_citation.article {
                    if let Some(language) = &article.language {
                        if let Some(q) = self.language2q(language).await {
                            let statement = Statement::new_normal(
                                Snak::new_item("P407", &q),
                                vec![],
                                self.reference(),
                            );
                            item.add_claim(statement);
                        }
                    }
                }
            }
        }
    }

    async fn get_language_item(&self, publication_id: &str) -> Option<String> {
        self.language2q(
            self.get_cached_publication_from_id(publication_id)?
                .medline_citation
                .as_ref()?
                .article
                .as_ref()?
                .language
                .as_ref()?,
        )
        .await
    }

    fn get_publication_date(&self, publication_id: &str) -> Option<(u32, Option<u8>, Option<u8>)> {
        let pub_date = self
            .get_cached_publication_from_id(publication_id)?
            .medline_citation
            .as_ref()?
            .article
            .as_ref()?
            .journal
            .as_ref()?
            .journal_issue
            .as_ref()?
            .pub_date
            .as_ref()?;
        let month = match pub_date.month {
            0 => None,
            x => Some(x),
        };
        let day = match pub_date.day {
            0 => None,
            x => Some(x),
        };
        Some((pub_date.year, month, day))
    }

    fn get_volume(&self, publication_id: &str) -> Option<String> {
        self.get_cached_publication_from_id(publication_id)?
            .medline_citation
            .as_ref()?
            .article
            .as_ref()?
            .journal
            .as_ref()?
            .journal_issue
            .as_ref()?
            .volume
            .as_ref()
            .map(|s| s.to_string())
    }

    fn get_issue(&self, publication_id: &str) -> Option<String> {
        self.get_cached_publication_from_id(publication_id)?
            .medline_citation
            .as_ref()?
            .article
            .as_ref()?
            .journal
            .as_ref()?
            .journal_issue
            .as_ref()?
            .issue
            .as_ref()
            .map(|s| s.to_string())
    }

    fn get_page(&self, publication_id: &str) -> Option<String> {
        self.get_cached_publication_from_id(publication_id)?
            .medline_citation
            .as_ref()?
            .article
            .as_ref()?
            .pagination
            .iter()
            .find_map(|pagination| match pagination {
                Pagination::MedlinePgn(page) if !page.is_empty() => Some(page.clone()),
                Pagination::MedlinePgn(_) => None,
            })
    }

    async fn do_cache_work(&mut self, publication_id: &str) -> Option<String> {
        let pub_id_u64 = publication_id.parse::<u64>().ok()?;
        let work = self.client.article(pub_id_u64).await.ok()?;
        self.work_cache.insert(publication_id.to_string(), work);
        Some(publication_id.to_string())
    }

    async fn get_author_list(&mut self, publication_id: &str) -> Vec<GenericAuthorInfo> {
        let work = match self.get_cached_publication_from_id(publication_id) {
            Some(w) => w,
            None => return vec![],
        };
        let mut ret: Vec<GenericAuthorInfo> = vec![];

        let medline_citation = match &work.medline_citation {
            Some(x) => x,
            None => return ret,
        };
        let article = match &medline_citation.article {
            Some(x) => x,
            None => return ret,
        };
        let author_list = match &article.author_list {
            Some(x) => x,
            None => return ret,
        };

        if !author_list.complete {
            return ret;
        }

        for (list_num, author) in (1..).zip(author_list.authors.iter()) {
            let mut prop2id: HashMap<String, String> = HashMap::new();
            for aid in &author.identifiers {
                if let (Some(source), Some(id)) = (&aid.source, &aid.id) {
                    match source.as_str() {
                        "ORCID" => {
                            // URL => ID
                            if let Some(id) = id.split('/').next_back() {
                                prop2id.insert("P496".to_string(), id.to_string());
                            }
                        }
                        other => self.warn(&format!("Unknown author source: {other}:{id}")),
                    }
                }
            }
            let mut gai = GenericAuthorInfo::new();
            gai.set_name(self.get_author_name_string(author));
            gai.set_list_number(Some(list_num.to_string()));
            *gai.prop2id_mut() = prop2id;
            ret.push(gai);
        }

        ret
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Helper: creates a PubmedArticle with the given PMID and DOI (in both
    /// pubmed_data.article_ids and article.e_location_ids).
    /// Optionally sets `title` and `issn` for testing those fields.
    fn make_article(pmid: u64, doi: Option<&str>) -> PubmedArticle {
        let article_ids = doi.map(|d| ArticleIdList {
            ids: vec![ArticleId {
                id_type: Some("doi".to_string()),
                id: Some(d.to_string()),
            }],
        });
        let e_location_ids = match doi {
            Some(d) => vec![ELocationID {
                e_id_type: Some("doi".to_string()),
                valid: true,
                id: Some(d.to_string()),
            }],
            None => vec![],
        };
        PubmedArticle {
            medline_citation: Some(MedlineCitation {
                pmid,
                article: Some(Article {
                    e_location_ids,
                    ..Article::new()
                }),
                ..MedlineCitation::new()
            }),
            pubmed_data: Some(PubmedData {
                article_ids,
                history: vec![],
                references: vec![],
                publication_status: None,
            }),
        }
    }

    fn make_author(
        last_name: Option<&str>,
        fore_name: Option<&str>,
        collective_name: Option<&str>,
    ) -> Author {
        Author {
            last_name: last_name.map(str::to_string),
            fore_name: fore_name.map(str::to_string),
            initials: None,
            suffix: None,
            collective_name: collective_name.map(str::to_string),
            affiliation_info: None,
            identifiers: vec![],
            valid: true,
        }
    }

    #[test]
    fn individual_author_name_is_built_from_last_and_fore_name() {
        let author = make_author(Some("Manske"), Some("Magnus"), None);
        assert_eq!(
            Pubmed2Wikidata::new().get_author_name_string(&author),
            Some("Magnus Manske".to_string())
        );
    }

    #[test]
    fn collective_name_is_used_when_last_name_is_absent() {
        let author = make_author(
            None,
            None,
            Some("Alzheimer's Disease Neuroimaging Initiative"),
        );
        assert_eq!(
            Pubmed2Wikidata::new().get_author_name_string(&author),
            Some("Alzheimer's Disease Neuroimaging Initiative".to_string())
        );
    }

    #[test]
    fn last_name_wins_over_collective_name() {
        let author = make_author(Some("Manske"), Some("Magnus"), Some("Some Consortium"));
        assert_eq!(
            Pubmed2Wikidata::new().get_author_name_string(&author),
            Some("Magnus Manske".to_string())
        );
    }

    #[test]
    fn author_without_any_name_returns_none() {
        let author = make_author(None, None, None);
        assert_eq!(Pubmed2Wikidata::new().get_author_name_string(&author), None);
    }

    #[tokio::test]
    async fn get_author_list_keeps_collective_names() {
        let mut article = make_article(26733866, None);
        article
            .medline_citation
            .as_mut()
            .and_then(|citation| citation.article.as_mut())
            .unwrap()
            .author_list = Some(AuthorList {
            complete: true,
            authors: vec![
                make_author(Some("Bellec"), Some("Pierre"), None),
                make_author(
                    None,
                    None,
                    Some("Alzheimer's Disease Neuroimaging Initiative"),
                ),
            ],
        });
        let mut pm = Pubmed2Wikidata::new();
        pm.work_cache.insert("26733866".to_string(), article);

        let authors = pm.get_author_list("26733866").await;
        assert_eq!(authors.len(), 2);
        assert_eq!(
            authors[1].name(),
            Some("Alzheimer's Disease Neuroimaging Initiative")
        );
    }

    #[test]
    fn test_get_dois_from_cached_publication_with_doi() {
        let mut pm = Pubmed2Wikidata::new();
        pm.work_cache.insert(
            "12345".to_string(),
            make_article(12345, Some("10.1234/test")),
        );
        let dois = pm.get_dois_from_cached_publication("12345");
        assert!(dois.contains(&"10.1234/TEST".to_string()));
    }

    #[test]
    fn test_get_dois_from_cached_publication_no_doi() {
        let mut pm = Pubmed2Wikidata::new();
        pm.work_cache
            .insert("99999".to_string(), make_article(99999, None));
        let dois = pm.get_dois_from_cached_publication("99999");
        assert!(dois.is_empty());
    }

    #[test]
    fn test_get_dois_from_cached_publication_missing_article() {
        let pm = Pubmed2Wikidata::new();
        let dois = pm.get_dois_from_cached_publication("nonexistent");
        assert!(dois.is_empty());
    }

    fn article_with_page(page: &str) -> PubmedArticle {
        let mut article = make_article(12345, None);
        article
            .medline_citation
            .as_mut()
            .and_then(|citation| citation.article.as_mut())
            .unwrap()
            .pagination = vec![Pagination::MedlinePgn(page.to_string())];
        article
    }

    #[test]
    fn test_get_page_reads_medline_pagination() {
        let mut pm = Pubmed2Wikidata::new();
        pm.work_cache
            .insert("12345".to_string(), article_with_page("123-456"));
        assert_eq!(pm.get_page("12345"), Some("123-456".to_string()));
        assert_eq!(pm.get_page("missing"), None);

        pm.work_cache
            .insert("12346".to_string(), article_with_page(""));
        assert_eq!(pm.get_page("12346"), None);
    }

    #[tokio::test]
    async fn test_publication_ids_from_doi_filters_wrong_articles() {
        // Simulate PubMed text search returning two articles for a DOI query,
        // but only one of them actually has that DOI.
        let target_doi = "10.3390/math10050822";
        let wrong_doi = "10.9999/unrelated";

        let mut pm = Pubmed2Wikidata::new();
        // Pre-populate query_cache so no network call is made
        pm.query_cache
            .insert(target_doi.to_string(), vec![11111, 22222]);
        // Pre-populate work_cache: article 11111 has the correct DOI,
        // article 22222 has a different DOI
        pm.work_cache
            .insert("11111".to_string(), make_article(11111, Some(target_doi)));
        pm.work_cache
            .insert("22222".to_string(), make_article(22222, Some(wrong_doi)));

        let result = pm.publication_ids_from_doi(target_doi).await;
        assert_eq!(result, vec!["11111".to_string()]);
        assert!(!result.contains(&"22222".to_string()));
    }

    #[tokio::test]
    async fn test_publication_ids_from_doi_filters_all_when_none_match() {
        let target_doi = "10.3390/math10050822";

        let mut pm = Pubmed2Wikidata::new();
        pm.query_cache.insert(target_doi.to_string(), vec![33333]);
        pm.work_cache.insert(
            "33333".to_string(),
            make_article(33333, Some("10.9999/different")),
        );

        let result = pm.publication_ids_from_doi(target_doi).await;
        assert!(result.is_empty());
    }

    #[tokio::test]
    async fn test_publication_ids_from_doi_case_insensitive() {
        // DOI comparison should be case-insensitive
        let target_doi = "10.3390/Math10050822"; // mixed case input
        let article_doi = "10.3390/math10050822"; // lowercase in article

        let mut pm = Pubmed2Wikidata::new();
        pm.query_cache.insert(target_doi.to_string(), vec![44444]);
        pm.work_cache
            .insert("44444".to_string(), make_article(44444, Some(article_doi)));

        let result = pm.publication_ids_from_doi(target_doi).await;
        assert_eq!(result, vec!["44444".to_string()]);
    }

    #[test]
    fn name_returns_expected_string() {
        assert_eq!(Pubmed2Wikidata::new().name(), "Pubmed2Wikidata");
    }

    #[test]
    fn publication_property_returns_pmid() {
        assert_eq!(
            Pubmed2Wikidata::new().publication_property(),
            Some(IdProp::PMID)
        );
    }

    #[test]
    fn get_work_titles_returns_english_title() {
        let mut pm = Pubmed2Wikidata::new();
        pm.work_cache.insert(
            "1".to_string(),
            PubmedArticle {
                medline_citation: Some(MedlineCitation {
                    pmid: 1,
                    article: Some(Article {
                        title: Some("A Test Paper Title".to_string()),
                        language: Some("eng".to_string()),
                        ..Article::new()
                    }),
                    ..MedlineCitation::new()
                }),
                pubmed_data: None,
            },
        );
        let titles = pm.get_work_titles("1");
        assert_eq!(titles.len(), 1);
        assert_eq!(titles[0].value(), "A Test Paper Title");
        assert_eq!(titles[0].language(), "en");
    }

    #[test]
    fn get_work_titles_skips_non_english_articles() {
        let mut pm = Pubmed2Wikidata::new();
        pm.work_cache.insert(
            "1".to_string(),
            PubmedArticle {
                medline_citation: Some(MedlineCitation {
                    pmid: 1,
                    article: Some(Article {
                        title: Some("Ein deutscher Titel".to_string()),
                        language: Some("ger".to_string()),
                        ..Article::new()
                    }),
                    ..MedlineCitation::new()
                }),
                pubmed_data: None,
            },
        );
        assert!(pm.get_work_titles("1").is_empty());
    }

    #[test]
    fn get_work_titles_skips_missing_language() {
        // A missing language is not proof that the title is English; adding
        // it as `@en` would mislabel the item.
        let mut pm = Pubmed2Wikidata::new();
        pm.work_cache.insert(
            "1".to_string(),
            PubmedArticle {
                medline_citation: Some(MedlineCitation {
                    pmid: 1,
                    article: Some(Article {
                        title: Some("A Title Without A Language".to_string()),
                        language: None,
                        ..Article::new()
                    }),
                    ..MedlineCitation::new()
                }),
                pubmed_data: None,
            },
        );
        assert!(pm.get_work_titles("1").is_empty());
    }

    #[test]
    fn get_work_titles_returns_empty_for_missing_publication() {
        let pm = Pubmed2Wikidata::new();
        assert!(pm.get_work_titles("nonexistent").is_empty());
    }

    #[test]
    fn get_work_titles_returns_empty_when_title_is_none() {
        let mut pm = Pubmed2Wikidata::new();
        pm.work_cache.insert("2".to_string(), make_article(2, None));
        assert!(pm.get_work_titles("2").is_empty());
    }

    #[test]
    fn get_work_issn_extracts_issn() {
        let mut pm = Pubmed2Wikidata::new();
        pm.work_cache.insert(
            "3".to_string(),
            PubmedArticle {
                medline_citation: Some(MedlineCitation {
                    pmid: 3,
                    article: Some(Article {
                        journal: Some(Journal {
                            issn: Some("1234-5678".to_string()),
                            ..Journal::new()
                        }),
                        ..Article::new()
                    }),
                    ..MedlineCitation::new()
                }),
                pubmed_data: None,
            },
        );
        assert_eq!(pm.get_work_issn("3"), Some("1234-5678".to_string()));
    }

    #[test]
    fn get_work_issn_returns_none_for_missing_publication() {
        let pm = Pubmed2Wikidata::new();
        assert_eq!(pm.get_work_issn("nonexistent"), None);
    }

    // === P2-10b: SDK DI via base_url ======================================

    use wiremock::matchers::method as wm_method;
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[tokio::test]
    async fn publication_id_from_pubmed_routes_through_injected_base_url() {
        // The PubMed SDK uses XML eutils. A 500 from the mock makes the
        // SDK's article() error out; the adapter swallows the error and
        // returns None. The point of the test is that the SDK actually
        // hit the mock URL, proving DI works.
        let server = MockServer::start().await;
        Mock::given(wm_method("GET"))
            .respond_with(ResponseTemplate::new(500))
            .expect(1..)
            .mount(&server)
            .await;

        let sdk = Client::new().base_url(server.uri());
        let mut adapter = Pubmed2Wikidata::new_with_client(sdk);
        let id = adapter.publication_id_from_pubmed("12345").await;
        assert!(id.is_none(), "expected None on SDK error, got {id:?}");
        // wiremock's `.expect(1..)` asserts on server drop that the mock
        // matched at least once — confirming the injected base_url was used.
    }

    #[tokio::test]
    async fn publication_id_from_pubmed_rejects_non_numeric_before_fetching() {
        // is_pubmed_id guard short-circuits before any SDK call.
        let server = MockServer::start().await;
        Mock::given(wm_method("GET"))
            .respond_with(ResponseTemplate::new(500))
            .expect(0)
            .mount(&server)
            .await;

        let sdk = Client::new().base_url(server.uri());
        let mut adapter = Pubmed2Wikidata::new_with_client(sdk);
        assert!(adapter
            .publication_id_from_pubmed("not-a-pmid")
            .await
            .is_none());
        // .expect(0) verifies no request was made.
    }
}
