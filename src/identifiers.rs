use std::str::FromStr;

use regex::Regex;
use wikimisc::entity_id::ItemId;

const PROP_PMID: &str = "P698";
const PROP_PMCID: &str = "P932";
const PROP_DOI: &str = "P356";
const PROP_ARXIV: &str = "P818";
const PROP_SEMANTIC_SCHOLAR: &str = "P4011";

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum IdProp {
    PMID,
    PMCID,
    DOI,
    ARXIV,
    SemanticScholar,
}

/// Parsing an [`IdProp`] from a string failed.
#[derive(Debug, thiserror::Error)]
#[error("Invalid ID property: {0}")]
pub struct InvalidIdProp(pub String);

impl FromStr for IdProp {
    type Err = InvalidIdProp;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_uppercase().trim() {
            PROP_PMID => Ok(IdProp::PMID),
            PROP_PMCID => Ok(IdProp::PMCID),
            PROP_DOI => Ok(IdProp::DOI),
            PROP_ARXIV => Ok(IdProp::ARXIV),
            PROP_SEMANTIC_SCHOLAR => Ok(IdProp::SemanticScholar),
            _ => Err(InvalidIdProp(s.to_string())),
        }
    }
}

impl std::fmt::Display for IdProp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}",
            match self {
                IdProp::PMID => PROP_PMID,
                IdProp::PMCID => PROP_PMCID,
                IdProp::DOI => PROP_DOI,
                IdProp::ARXIV => PROP_ARXIV,
                IdProp::SemanticScholar => PROP_SEMANTIC_SCHOLAR,
            }
        )
    }
}

impl IdProp {
    pub fn as_str(&self) -> &str {
        match self {
            IdProp::PMID => PROP_PMID,
            IdProp::PMCID => PROP_PMCID,
            IdProp::DOI => PROP_DOI,
            IdProp::ARXIV => PROP_ARXIV,
            IdProp::SemanticScholar => PROP_SEMANTIC_SCHOLAR,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum GenericWorkType {
    Property(IdProp),
    Item,
}

impl std::fmt::Display for GenericWorkType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}",
            match self {
                GenericWorkType::Property(prop) => prop.to_string(),
                GenericWorkType::Item => "Item".to_string(),
            }
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct GenericWorkIdentifier {
    work_type: GenericWorkType,
    id: String,
}

/// Normalizes a DOI, or returns `None` if it is not a plausible DOI.
///
/// DOIs are case-insensitive, so the result is uppercased. The DOI prefix
/// must be `10.` followed by 4-9 digits, then `/` and a non-empty suffix.
/// Whitespace, control characters, quotes, angle brackets and backslashes
/// are rejected: they are either invalid in a DOI or a sign that the value
/// came from mangled HTML/CSV. A trailing slash is deliberately preserved;
/// `10.x/y` and `10.x/y/` are different DOIs.
pub fn normalize_doi(doi: &str) -> Option<String> {
    lazy_static::lazy_static! {
        static ref RE_DOI: Regex = Regex::new(r"^10\.\d{4,9}/\S+$").expect("RE_DOI");
    }
    let mut s = doi.trim();
    for prefix in [
        "https://doi.org/",
        "http://doi.org/",
        "https://dx.doi.org/",
        "http://dx.doi.org/",
        "doi:",
    ] {
        if s.get(..prefix.len())
            .is_some_and(|start| start.eq_ignore_ascii_case(prefix))
        {
            s = &s[prefix.len()..];
            break;
        }
    }
    let s = s.trim();
    if s.is_empty()
        || s.chars()
            .any(|c| c.is_whitespace() || c.is_control() || matches!(c, '"' | '<' | '>' | '\\'))
    {
        return None;
    }
    if !RE_DOI.is_match(s) {
        return None;
    }
    Some(s.to_uppercase())
}

impl GenericWorkIdentifier {
    pub fn new_prop(prop: IdProp, id: &str) -> Self {
        let id = match &prop {
            // Invalid DOIs become empty, which `is_legit()` rejects. Never
            // pass an unvalidated DOI through to a search or an edit.
            IdProp::DOI => normalize_doi(id).unwrap_or_default(),
            IdProp::SemanticScholar => id.to_lowercase(), /* Semantic Scholar IDs are always
             * lowercase */
            _other => id.to_string(),
        };
        Self {
            work_type: GenericWorkType::Property(prop),
            id,
        }
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn is_legit(&self) -> bool {
        !self.id.is_empty() && self.id != "0"
    }

    pub fn work_type(&self) -> &GenericWorkType {
        &self.work_type
    }

    /// Parses a free-form identifier string into zero or more
    /// `GenericWorkIdentifier`s. Recognises valid DOIs (`10.x/y`), PubMed
    /// IDs (digits only) and PMC IDs (`PMCnnn`). Q-items are intentionally
    /// excluded; callers handle those separately.
    pub fn parse_ids_from_str(s: &str) -> Vec<Self> {
        lazy_static::lazy_static! {
            static ref RE_PMID:  Regex = Regex::new(r"^(\d+)$").expect("RE_PMID");
            static ref RE_PMCID: Regex = Regex::new(r"^(PMC\d+)$").expect("RE_PMCID");
        }
        let mut ids = vec![];
        if let Some(doi) = normalize_doi(s) {
            ids.push(Self::new_prop(IdProp::DOI, &doi));
        }
        if let Some(x) = RE_PMID.captures(s).and_then(|c| c.get(1)) {
            ids.push(Self::new_prop(IdProp::PMID, x.as_str()));
        }
        if let Some(x) = RE_PMCID.captures(s).and_then(|c| c.get(1)) {
            ids.push(Self::new_prop(IdProp::PMCID, x.as_str()));
        }
        ids
    }

    /// Parses a SourceMD command identifier.
    ///
    /// This accepts the plain forms handled by [`Self::parse_ids_from_str`]
    /// plus the JSON object produced by the ORCID batch action:
    /// `{"doi": ..., "pmid": ..., "pmc"/"pmcid": ...}`.
    pub fn parse_ids_from_command(s: &str) -> Vec<Self> {
        let mut ids = Self::parse_ids_from_str(s);
        if let Ok(value) = serde_json::from_str::<serde_json::Value>(s) {
            for (key, prop) in [
                ("doi", IdProp::DOI),
                ("pmid", IdProp::PMID),
                ("pmc", IdProp::PMCID),
                ("pmcid", IdProp::PMCID),
            ] {
                if let Some(id) = value[key].as_str() {
                    let id = id
                        .trim()
                        .strip_prefix("doi:")
                        .unwrap_or(id)
                        .trim()
                        .strip_prefix("PMCID:")
                        .unwrap_or(id)
                        .trim();
                    if !id.is_empty() {
                        ids.push(Self::new_prop(prop, id));
                    }
                }
            }
        }
        ids
    }
}

/// Returns `true` if `id` consists entirely of ASCII digits (i.e. is a raw
/// PubMed ID).
pub fn is_pubmed_id(id: &str) -> bool {
    !id.is_empty() && id.chars().all(|c| c.is_ascii_digit())
}

lazy_static::lazy_static! {
    static ref RE_PMCID: Regex = Regex::new(r"^PMC\d+$").expect("RE_PMCID");
    static ref RE_ORCID: Regex = Regex::new(r"^\d{4}-\d{4}-\d{4}-\d{4}$").expect("RE_ORCID");
}

/// Returns `true` if `s` is a Wikidata Q-ID like `"Q12345"`, in canonical
/// form (no lowercase `q`, leading zeros, `Q0` or whitespace).
pub fn is_qid(s: &str) -> bool {
    s.parse::<ItemId>().is_ok()
}

/// Returns `true` if `s` is a PMCID like `"PMC1234567"`.
pub fn is_pmcid(s: &str) -> bool {
    RE_PMCID.is_match(s)
}

/// Returns `true` if `s` is an ORCID like `"0000-0001-2345-6789"`.
pub fn is_orcid(s: &str) -> bool {
    RE_ORCID.is_match(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_idprop_from_str() {
        assert_eq!(IdProp::from_str(PROP_PMID).unwrap(), IdProp::PMID);
        assert_eq!(IdProp::from_str(PROP_PMCID).unwrap(), IdProp::PMCID);
        assert_eq!(IdProp::from_str(PROP_DOI).unwrap(), IdProp::DOI);
        assert_eq!(IdProp::from_str(PROP_ARXIV).unwrap(), IdProp::ARXIV);
        assert_eq!(
            IdProp::from_str(PROP_SEMANTIC_SCHOLAR).unwrap(),
            IdProp::SemanticScholar
        );
        assert!(IdProp::from_str("P123").is_err());
    }

    #[test]
    fn test_idprop_display() {
        assert_eq!(IdProp::PMID.to_string(), PROP_PMID);
        assert_eq!(IdProp::PMCID.to_string(), PROP_PMCID);
        assert_eq!(IdProp::DOI.to_string(), PROP_DOI);
        assert_eq!(IdProp::ARXIV.to_string(), PROP_ARXIV);
        assert_eq!(IdProp::SemanticScholar.to_string(), PROP_SEMANTIC_SCHOLAR);
    }

    #[test]
    fn is_qid_accepts_valid_qids() {
        assert!(is_qid("Q1"));
        assert!(is_qid("Q12345"));
        assert!(is_qid("Q9999999"));
    }

    #[test]
    fn is_qid_rejects_invalid() {
        assert!(!is_qid(""));
        assert!(!is_qid("Q"));
        assert!(!is_qid("q12")); // lowercase
        assert!(!is_qid("Q12 ")); // trailing space
        assert!(!is_qid(" Q12")); // leading space
        assert!(!is_qid("Q12abc")); // mixed
        assert!(!is_qid("P12")); // property, not item
        assert!(!is_qid("Q0"));
        assert!(!is_qid("Q012")); // leading zero
        assert!(!is_qid("Q12\nQ34")); // multi-line (anchors are line-anchored by default? regex has ^$ so only matches a single line)
    }

    #[test]
    fn is_pmcid_accepts_valid_pmcids() {
        assert!(is_pmcid("PMC1"));
        assert!(is_pmcid("PMC1234567"));
    }

    #[test]
    fn is_pmcid_rejects_invalid() {
        assert!(!is_pmcid(""));
        assert!(!is_pmcid("PMC"));
        assert!(!is_pmcid("pmc1")); // lowercase
        assert!(!is_pmcid("1234567")); // no prefix
        assert!(!is_pmcid("PMC12 34"));
    }

    #[test]
    fn is_orcid_accepts_valid_orcid() {
        assert!(is_orcid("0000-0001-2345-6789"));
        assert!(is_orcid("0000-0000-0000-0000"));
        assert!(is_orcid("9999-9999-9999-9999"));
    }

    #[test]
    fn is_orcid_rejects_invalid() {
        assert!(!is_orcid(""));
        assert!(!is_orcid("0000000123456789")); // no dashes
        assert!(!is_orcid("0000-0001-2345")); // too short
        assert!(!is_orcid("0000-0001-2345-6789-0")); // too long
        assert!(!is_orcid("000A-0001-2345-6789")); // non-digit
        assert!(!is_orcid("https://orcid.org/0000-0001-2345-6789")); // URL form
    }

    #[test]
    fn test_genericworkidentifier_new_prop() {
        let prop = IdProp::DOI;
        let id = "10.1234/foobar";
        let gwi = GenericWorkIdentifier::new_prop(prop.to_owned(), id);
        assert_eq!(gwi.id(), id.to_uppercase());
        assert_eq!(gwi.work_type(), &GenericWorkType::Property(prop));
    }

    #[test]
    fn test_genericworkidentifier_is_legit() {
        let prop = IdProp::DOI;
        let id = "10.1234/foobar";
        let gwi = GenericWorkIdentifier::new_prop(prop.to_owned(), id);
        assert!(gwi.is_legit());
        let gwi = GenericWorkIdentifier::new_prop(prop.to_owned(), "");
        assert!(!gwi.is_legit());
        let gwi = GenericWorkIdentifier::new_prop(prop.to_owned(), "0");
        assert!(!gwi.is_legit());
    }

    #[test]
    fn test_genericworkidentifier_work_type() {
        let prop = IdProp::DOI;
        let id = "10.1234/foobar";
        let gwi = GenericWorkIdentifier::new_prop(prop.to_owned(), id);
        assert_eq!(gwi.work_type(), &GenericWorkType::Property(prop));
    }

    #[test]
    fn test_genericworktype_display() {
        assert_eq!(GenericWorkType::Item.to_string(), "Item");
        assert_eq!(GenericWorkType::Property(IdProp::DOI).to_string(), PROP_DOI);
    }

    // === IdProp::as_str ===

    #[test]
    fn test_idprop_as_str() {
        assert_eq!(IdProp::PMID.as_str(), PROP_PMID);
        assert_eq!(IdProp::PMCID.as_str(), PROP_PMCID);
        assert_eq!(IdProp::DOI.as_str(), PROP_DOI);
        assert_eq!(IdProp::ARXIV.as_str(), PROP_ARXIV);
        assert_eq!(IdProp::SemanticScholar.as_str(), PROP_SEMANTIC_SCHOLAR);
    }

    // === parse_ids_from_str ===

    #[test]
    fn parse_ids_from_str_doi() {
        let ids = GenericWorkIdentifier::parse_ids_from_str("10.1234/foobar");
        assert_eq!(ids.len(), 1);
        assert_eq!(ids[0].id(), "10.1234/FOOBAR"); // DOIs are uppercased
        assert_eq!(ids[0].work_type(), &GenericWorkType::Property(IdProp::DOI));
    }

    #[test]
    fn parse_ids_from_str_pmid() {
        let ids = GenericWorkIdentifier::parse_ids_from_str("12345678");
        assert_eq!(ids.len(), 1);
        assert_eq!(ids[0].id(), "12345678");
        assert_eq!(ids[0].work_type(), &GenericWorkType::Property(IdProp::PMID));
    }

    #[test]
    fn parse_ids_from_str_pmcid() {
        let ids = GenericWorkIdentifier::parse_ids_from_str("PMC12345");
        assert_eq!(ids.len(), 1);
        assert_eq!(ids[0].id(), "PMC12345");
        assert_eq!(
            ids[0].work_type(),
            &GenericWorkType::Property(IdProp::PMCID)
        );
    }

    #[test]
    fn parse_ids_from_command_accepts_json() {
        let ids = GenericWorkIdentifier::parse_ids_from_command(
            r#"{"doi":"10.9999/foo","pmid":"123","pmcid":"PMC456"}"#,
        );
        assert!(ids.iter().any(|id| id.id() == "10.9999/FOO"));
        assert!(ids.iter().any(|id| id.id() == "123"));
        assert!(ids.iter().any(|id| id.id() == "PMC456"));
    }

    #[test]
    fn parse_ids_from_str_empty_returns_nothing() {
        let ids = GenericWorkIdentifier::parse_ids_from_str("");
        assert!(ids.is_empty());
    }

    #[test]
    fn parse_ids_from_str_q_item_excluded() {
        // Q-items are intentionally not parsed by this function
        let ids = GenericWorkIdentifier::parse_ids_from_str("Q12345");
        assert!(ids.is_empty());
    }

    #[test]
    fn parse_ids_from_str_doi_is_uppercased() {
        let ids = GenericWorkIdentifier::parse_ids_from_str("10.1000/xyz123");
        assert!(ids.iter().any(|id| id.id() == "10.1000/XYZ123"));
    }

    #[test]
    fn parse_ids_from_str_doi_with_slash_only() {
        // A slash alone is not enough: the DOI prefix is required.
        let ids = GenericWorkIdentifier::parse_ids_from_str("a/b");
        assert!(ids.is_empty());
    }

    #[test]
    fn normalize_doi_accepts_and_uppercases() {
        assert_eq!(
            normalize_doi("10.1234/fooBar").as_deref(),
            Some("10.1234/FOOBAR")
        );
        assert_eq!(
            normalize_doi("  https://doi.org/10.1234/fooBar  ").as_deref(),
            Some("10.1234/FOOBAR")
        );
        assert_eq!(
            normalize_doi("http://dx.doi.org/10.1234/fooBar").as_deref(),
            Some("10.1234/FOOBAR")
        );
        assert_eq!(
            normalize_doi("doi:10.1234/fooBar").as_deref(),
            Some("10.1234/FOOBAR")
        );
    }

    #[test]
    fn normalize_doi_preserves_trailing_slash() {
        assert_eq!(
            normalize_doi("10.1641/B580303/").as_deref(),
            Some("10.1641/B580303/")
        );
        assert_ne!(
            normalize_doi("10.1641/B580303/"),
            normalize_doi("10.1641/B580303")
        );
    }

    #[test]
    fn normalize_doi_rejects_invalid_forms() {
        for bad in [
            "",
            "   ",
            "a/b",
            "10.12/x",          // prefix too short
            "10.1234/",         // empty suffix
            "10.1234/foo bar",  // whitespace
            "10.1234/foo\"bar", // quote
            "10.1234/foo<bar",  // angle bracket
            "10.1234/foo\nbar", // control character
        ] {
            assert_eq!(normalize_doi(bad), None, "{bad:?} should be rejected");
        }
    }

    #[test]
    fn new_prop_rejects_invalid_doi_by_making_it_non_legit() {
        let gwi = GenericWorkIdentifier::new_prop(IdProp::DOI, "a/b");
        assert!(!gwi.is_legit());
        assert_eq!(gwi.id(), "");
    }
}
