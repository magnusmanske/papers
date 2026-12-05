//! Pure-function helpers used across the provider adapters.
//!
//! Extracted from the `ScientificPublicationAdapter` trait so that
//! - they're testable without an adapter instance,
//! - they can't be accidentally overridden per-adapter (they're not
//!   polymorphism points — they're plumbing), and
//! - the trait surface shrinks toward "true" per-adapter behaviour.
//!
//! See `audits/STATUS.md` P2-6.

use regex::Regex;
use wikibase::{Entity, EntityTrait, Reference, SnakType, Statement, Value};
use wikimisc::{
    date::Date,
    entity_id::PropertyId,
    statements::{statement, time_snak},
};

use crate::identifiers::IdProp;

lazy_static::lazy_static! {
    static ref RE_HTML: Regex =
        Regex::new(r"<[^>]+>").expect("RE_HTML");

    static ref RE_SUP_TAG: Regex = Regex::new(r"(?is)<sup>(.*?)</sup>").expect("RE_SUP_TAG");
    static ref RE_SUB_TAG: Regex = Regex::new(r"(?is)<sub>(.*?)</sub>").expect("RE_SUB_TAG");
    static ref RE_DISPLAY_MATH: Regex =
        Regex::new(r"(?s)\$\$(.+?)\$\$").expect("RE_DISPLAY_MATH");
    static ref RE_INLINE_MATH: Regex =
        Regex::new(r"\$([^$]*[\\^_{}][^$]*)\$").expect("RE_INLINE_MATH");
    static ref RE_MATHBB: Regex =
        Regex::new(r"\\mathbb\s*\{([^{}]*)\}").expect("RE_MATHBB");
    static ref RE_MATH_WRAPPER: Regex =
        Regex::new(r"\\(?:mathrm|mathbf|mathit|text|operatorname|mathcal)\s*\{([^{}]*)\}")
            .expect("RE_MATH_WRAPPER");
    static ref RE_SQRT: Regex = Regex::new(r"\\sqrt\s*\{([^{}]*)\}").expect("RE_SQRT");
    static ref RE_FRAC: Regex =
        Regex::new(r"\\frac\s*\{([^{}]*)\}\s*\{([^{}]*)\}").expect("RE_FRAC");
    static ref RE_COMMAND: Regex = Regex::new(r"\\([a-zA-Z]+)").expect("RE_COMMAND");
    static ref RE_SUP: Regex = Regex::new(r"\^\{([^{}]*)\}|\^(\S)").expect("RE_SUP");
    static ref RE_SUB: Regex = Regex::new(r"_\{([^{}]*)\}|_(\S)").expect("RE_SUB");
    static ref RE_SPACING: Regex = Regex::new(r"\\[,;! ]|\\\\").expect("RE_SPACING");
}

/// Strips HTML/XML tags from a string and collapses internal whitespace
/// to a single space. Upstream APIs (Crossref, PubMed) return titles
/// peppered with `<i>`, `<b>`, `<sub>` etc.; we strip those before
/// using the title as a label.
///
/// `"Correction: <i>Accidental aspiration</i>"` → `"Correction: Accidental aspiration"`.
pub fn strip_html_tags(s: &str) -> String {
    let result = RE_HTML.replace_all(s, "");
    result.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Converts common LaTeX/MathML-ish markup in a title to Unicode and
/// collapses whitespace. This is deliberately conservative: it handles the
/// constructs seen in Crossref titles (`\mathbb`, Greek letters, super- and
/// subscripts) and removes a duplicated plain-text fallback, but leaves
/// unknown markup alone rather than guessing.
pub fn normalize_title(s: &str) -> String {
    let s = convert_sup_sub_tags(s);
    let s = convert_math_spans(&s);
    strip_html_tags(&s)
}

fn convert_sup_sub_tags(s: &str) -> String {
    let s = RE_SUP_TAG.replace_all(s, |caps: &regex::Captures| {
        let content = caps.get(1).map_or("", |m| m.as_str());
        superscript(content).unwrap_or_else(|| format!("^{content}"))
    });
    let s = RE_SUB_TAG.replace_all(&s, |caps: &regex::Captures| {
        let content = caps.get(1).map_or("", |m| m.as_str());
        subscript(content).unwrap_or_else(|| format!("_{content}"))
    });
    s.into_owned()
}

fn convert_math_spans(s: &str) -> String {
    let s = replace_math_spans(s, &RE_DISPLAY_MATH);
    replace_math_spans(&s, &RE_INLINE_MATH)
}

fn replace_math_spans(s: &str, re: &Regex) -> String {
    if !re.is_match(s) {
        return s.to_string();
    }
    let mut out = String::new();
    let mut last = 0;
    for caps in re.captures_iter(s) {
        let Some(whole) = caps.get(0) else {
            continue;
        };
        let math = caps.get(1).map_or("", |m| m.as_str());
        out.push_str(&s[last..whole.start()]);
        let converted = convert_math_expression(math);
        out.push_str(&converted);
        let rest = &s[whole.end()..];
        last = whole.end() + redundant_fallback_len(rest, math, &converted);
    }
    out.push_str(&s[last..]);
    out
}

/// Converts a single math expression to Unicode. Unknown commands are
/// dropped, and their braced arguments remain as plain text.
fn convert_math_expression(math: &str) -> String {
    let mut s = RE_MATHBB
        .replace_all(math, |caps: &regex::Captures| {
            caps.get(1).map_or_else(String::new, |m| {
                m.as_str().chars().map(double_struck).collect()
            })
        })
        .into_owned();
    s = RE_MATH_WRAPPER.replace_all(&s, "$1").into_owned();
    s = RE_SQRT.replace_all(&s, "√($1)").into_owned();
    s = RE_FRAC.replace_all(&s, "$1/$2").into_owned();
    s = RE_SPACING.replace_all(&s, " ").into_owned();
    s = RE_COMMAND
        .replace_all(&s, |caps: &regex::Captures| {
            caps.get(1)
                .and_then(|m| latex_command_to_unicode(m.as_str()))
                .unwrap_or("")
                .to_string()
        })
        .into_owned();
    s = RE_SUP
        .replace_all(&s, |caps: &regex::Captures| {
            let content = caps
                .get(1)
                .or_else(|| caps.get(2))
                .map_or("", |m| m.as_str());
            superscript(content).unwrap_or_else(|| format!("^{content}"))
        })
        .into_owned();
    s = RE_SUB
        .replace_all(&s, |caps: &regex::Captures| {
            let content = caps
                .get(1)
                .or_else(|| caps.get(2))
                .map_or("", |m| m.as_str());
            subscript(content).unwrap_or_else(|| format!("_{content}"))
        })
        .into_owned();
    s = s.replace(['{', '}'], "");
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Length of a redundant plain-text math fallback after a converted span.
///
/// Crossref sometimes emits `$${\mathbb {P}}^6$$ P 6`; the `P 6` repeats the
/// rendered math without formatting. Remove it only when the following token
/// sequence exactly matches the converted math and ends on a word boundary.
fn redundant_fallback_len(rest: &str, raw_math: &str, converted_math: &str) -> usize {
    if !rest.chars().next().is_some_and(char::is_whitespace) {
        return 0;
    }
    let target: Vec<char> = flatten_for_compare(raw_math, converted_math)
        .chars()
        .collect();
    if target.is_empty() {
        return 0;
    }

    let mut matched = 0;
    let mut matched_end = 0;
    for (idx, c) in rest.char_indices() {
        if c.is_whitespace() || !c.is_ascii_alphanumeric() {
            continue;
        }
        if matched >= target.len() || c.to_ascii_lowercase() != target[matched] {
            break;
        }
        matched += 1;
        matched_end = idx + c.len_utf8();
    }

    if matched != target.len() {
        return 0;
    }
    if rest[matched_end..]
        .chars()
        .next()
        .is_some_and(char::is_alphanumeric)
    {
        return 0;
    }
    matched_end
}

fn flatten_for_compare(raw_math: &str, converted_math: &str) -> String {
    let without_commands = RE_COMMAND.replace_all(raw_math, "");
    let raw: String = without_commands
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_lowercase())
        .collect();
    if !raw.is_empty() {
        return raw;
    }
    deunicode::deunicode(converted_math)
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

fn double_struck(c: char) -> char {
    const UPPER: [char; 26] = [
        '𝔸', '𝔹', 'ℂ', '𝔻', '𝔼', '𝔽', '𝔾', 'ℍ', '𝕀', '𝕁', '𝕂', '𝕃', '𝕄', 'ℕ', '𝕆', 'ℙ', 'ℚ', 'ℝ',
        '𝕊', '𝕋', '𝕌', '𝕍', '𝕎', '𝕏', '𝕐', 'ℤ',
    ];
    const LOWER: [char; 26] = [
        '𝕒', '𝕓', '𝕔', '𝕕', '𝕖', '𝕗', '𝕘', '𝕙', '𝕚', '𝕛', '𝕜', '𝕝', '𝕞', '𝕟', '𝕠', '𝕡', '𝕢', '𝕣',
        '𝕤', '𝕥', '𝕦', '𝕧', '𝕨', '𝕩', '𝕪', '𝕫',
    ];
    const DIGITS: [char; 10] = ['𝟘', '𝟙', '𝟚', '𝟛', '𝟜', '𝟝', '𝟞', '𝟟', '𝟠', '𝟡'];
    match c {
        'A'..='Z' => UPPER[(c as u8 - b'A') as usize],
        'a'..='z' => LOWER[(c as u8 - b'a') as usize],
        '0'..='9' => DIGITS[(c as u8 - b'0') as usize],
        _ => c,
    }
}

fn superscript(s: &str) -> Option<String> {
    s.chars().map(superscript_char).collect()
}

fn superscript_char(c: char) -> Option<char> {
    Some(match c {
        '0' => '⁰',
        '1' => '¹',
        '2' => '²',
        '3' => '³',
        '4' => '⁴',
        '5' => '⁵',
        '6' => '⁶',
        '7' => '⁷',
        '8' => '⁸',
        '9' => '⁹',
        '+' => '⁺',
        '-' => '⁻',
        '=' => '⁼',
        '(' => '⁽',
        ')' => '⁾',
        'a' => 'ᵃ',
        'b' => 'ᵇ',
        'c' => 'ᶜ',
        'd' => 'ᵈ',
        'e' => 'ᵉ',
        'f' => 'ᶠ',
        'g' => 'ᵍ',
        'h' => 'ʰ',
        'i' => 'ⁱ',
        'j' => 'ʲ',
        'k' => 'ᵏ',
        'l' => 'ˡ',
        'm' => 'ᵐ',
        'n' => 'ⁿ',
        'o' => 'ᵒ',
        'p' => 'ᵖ',
        'r' => 'ʳ',
        's' => 'ˢ',
        't' => 'ᵗ',
        'u' => 'ᵘ',
        'v' => 'ᵛ',
        'w' => 'ʷ',
        'x' => 'ˣ',
        'y' => 'ʸ',
        'z' => 'ᶻ',
        _ => return None,
    })
}

fn subscript(s: &str) -> Option<String> {
    s.chars().map(subscript_char).collect()
}

fn subscript_char(c: char) -> Option<char> {
    Some(match c {
        '0' => '₀',
        '1' => '₁',
        '2' => '₂',
        '3' => '₃',
        '4' => '₄',
        '5' => '₅',
        '6' => '₆',
        '7' => '₇',
        '8' => '₈',
        '9' => '₉',
        '+' => '₊',
        '-' => '₋',
        '=' => '₌',
        '(' => '₍',
        ')' => '₎',
        'a' => 'ₐ',
        'e' => 'ₑ',
        'h' => 'ₕ',
        'i' => 'ᵢ',
        'j' => 'ⱼ',
        'k' => 'ₖ',
        'l' => 'ₗ',
        'm' => 'ₘ',
        'n' => 'ₙ',
        'o' => 'ₒ',
        'p' => 'ₚ',
        'r' => 'ᵣ',
        's' => 'ₛ',
        't' => 'ₜ',
        'u' => 'ᵤ',
        'v' => 'ᵥ',
        'x' => 'ₓ',
        _ => return None,
    })
}

fn latex_command_to_unicode(name: &str) -> Option<&'static str> {
    Some(match name {
        "alpha" => "α",
        "beta" => "β",
        "gamma" => "γ",
        "delta" => "δ",
        "epsilon" | "varepsilon" => "ε",
        "zeta" => "ζ",
        "eta" => "η",
        "theta" => "θ",
        "vartheta" => "ϑ",
        "iota" => "ι",
        "kappa" => "κ",
        "lambda" => "λ",
        "mu" => "μ",
        "nu" => "ν",
        "xi" => "ξ",
        "omicron" => "ο",
        "pi" => "π",
        "varpi" => "ϖ",
        "rho" => "ρ",
        "varrho" => "ϱ",
        "sigma" => "σ",
        "varsigma" => "ς",
        "tau" => "τ",
        "upsilon" => "υ",
        "phi" => "φ",
        "varphi" => "ϕ",
        "chi" => "χ",
        "psi" => "ψ",
        "omega" => "ω",
        "Gamma" => "Γ",
        "Delta" => "Δ",
        "Theta" => "Θ",
        "Lambda" => "Λ",
        "Xi" => "Ξ",
        "Pi" => "Π",
        "Sigma" => "Σ",
        "Upsilon" => "Υ",
        "Phi" => "Φ",
        "Psi" => "Ψ",
        "Omega" => "Ω",
        "times" => "×",
        "cdot" => "·",
        "pm" => "±",
        "mp" => "∓",
        "leq" | "le" => "≤",
        "geq" | "ge" => "≥",
        "neq" | "ne" => "≠",
        "approx" => "≈",
        "sim" => "∼",
        "simeq" => "≃",
        "cong" => "≅",
        "propto" => "∝",
        "infty" => "∞",
        "partial" => "∂",
        "nabla" => "∇",
        "sum" => "∑",
        "prod" => "∏",
        "int" => "∫",
        "rightarrow" | "to" => "→",
        "leftarrow" => "←",
        "leftrightarrow" => "↔",
        "Rightarrow" => "⇒",
        "Leftarrow" => "⇐",
        "mapsto" => "↦",
        "in" => "∈",
        "notin" => "∉",
        "subset" => "⊂",
        "supset" => "⊃",
        "subseteq" => "⊆",
        "supseteq" => "⊇",
        "cup" => "∪",
        "cap" => "∩",
        "forall" => "∀",
        "exists" => "∃",
        "emptyset" => "∅",
        "ldots" => "…",
        "cdots" => "⋯",
        "quad" | "qquad" => " ",
        "left" | "right" => "",
        _ => return None,
    })
}

/// Loose equality for title strings: case-insensitive, ignoring trailing
/// `.`, and trimming whitespace.
pub fn titles_are_equal(t1: &str, t2: &str) -> bool {
    if t1 == t2 {
        return true;
    }
    let t1 = t1.to_lowercase();
    let t1 = t1.trim_end_matches('.').trim();
    let t2 = t2.to_lowercase();
    let t2 = t2.trim_end_matches('.').trim();
    t1 == t2
}

/// Removes the affiliation-marker glyphs (`†`, `‡`) that some
/// publishers append to author names, then trims whitespace.
pub fn sanitize_author_name(author_name: &str) -> String {
    author_name.replace(['†', '‡'], "").trim().to_string()
}

/// "publication date"
pub const PUBLICATION_DATE: PropertyId = PropertyId::new(577);

/// Returns a Wikidata `time` statement for the property `property` at the
/// precision dictated by which of `year`/`month`/`day` are provided:
/// 9 (year), 10 (month), 11 (day).
///
/// A day or month that does not exist (`2021-02-30`, month 13) is dropped,
/// lowering the precision, rather than sent to Wikidata, which would reject
/// the whole edit. Returns `None` only for year 0, which does not exist.
///
/// `references` is the per-adapter reference list to attach.
pub fn wb_time_from_partial(
    property: PropertyId,
    year: u32,
    month: Option<u8>,
    day: Option<u8>,
    references: Vec<Reference>,
) -> Option<Statement> {
    let year = i64::from(year);
    let date = Date::new(year, month, day)
        .or_else(|_| Date::new(year, month, None))
        .or_else(|_| Date::new(year, None, None))
        .ok()?;
    Some(statement(time_snak(property, &date), references))
}

/// Finds the first `string`-valued claim on `item` whose property matches
/// `property` (and whose snak type is `Value`, i.e. not "no value" or
/// "unknown value"), and returns its string.
pub fn get_external_identifier_from_item(item: &Entity, property: &IdProp) -> Option<String> {
    item.claims()
        .iter()
        .filter(|claim| {
            claim.main_snak().property() == property.as_str()
                && *claim.main_snak().snak_type() == SnakType::Value
        })
        .find_map(
            |claim| match claim.main_snak().data_value().as_ref()?.value() {
                Value::StringValue(s) => Some(s.to_string()),
                _ => None,
            },
        )
}

/// Parses a date string like `"2023-01-15"` or `"2023-01-15T00:00:00Z"`
/// into `(year, month, day)`. Re-exported here so adapter modules can
/// import all pure helpers from a single place.
pub fn parse_date(date_str: &str) -> Option<(u32, Option<u8>, Option<u8>)> {
    crate::scientific_publication_adapter::parse_date(date_str)
}

/// Fetches a DOI's JSON record via the given [`JsonFetcher`] and returns
/// `(uppercased_doi, json)` on 2xx + parse success. Returns `None` for
/// transport failure, non-2xx response, or JSON-parse failure.
///
/// The `url_for` closure builds the per-adapter URL pattern. Adapter
/// callers do any post-fetch validation (e.g. checking for an expected
/// JSON path) on the returned value before caching it.
///
/// Used by the three DOI-based adapters
/// (`datacite2wikidata`, `europepmc2wikidata`, `openalex2wikidata`)
/// to avoid duplicating the URL+fetch+uppercase pattern. See audit P2-3.
pub async fn fetch_doi_json<F>(
    fetcher: &dyn crate::http_client::JsonFetcher,
    doi: &str,
    url_for: F,
) -> Option<(String, serde_json::Value)>
where
    F: FnOnce(&str) -> String,
{
    let url = url_for(doi);
    let json = fetcher.fetch_json(&url).await?;
    Some((doi.to_uppercase(), json))
}

#[cfg(test)]
mod tests {
    use super::*;
    use wikibase::Snak;

    // === strip_html_tags ===================================================

    #[test]
    fn strip_html_tags_removes_italic_tags() {
        assert_eq!(
            strip_html_tags(
                "Correction: <i>Accidental aspiration of a solid tablet of sodium hydroxide</i>"
            ),
            "Correction: Accidental aspiration of a solid tablet of sodium hydroxide"
        );
    }

    #[test]
    fn strip_html_tags_removes_various_tags() {
        assert_eq!(
            strip_html_tags("The <i>Drosophila</i> <b>gene</b>"),
            "The Drosophila gene"
        );
    }

    #[test]
    fn strip_html_tags_handles_sub_sup() {
        assert_eq!(
            strip_html_tags("H<sub>2</sub>O and CO<sub>2</sub>"),
            "H2O and CO2"
        );
        assert_eq!(strip_html_tags("x<sup>2</sup> + y<sup>2</sup>"), "x2 + y2");
    }

    #[test]
    fn strip_html_tags_no_tags_unchanged() {
        assert_eq!(strip_html_tags("A simple title"), "A simple title");
    }

    #[test]
    fn strip_html_tags_collapses_whitespace() {
        assert_eq!(
            strip_html_tags("Before  <i> middle </i>  after"),
            "Before middle after"
        );
    }

    // === normalize_title ==================================================

    #[test]
    fn normalize_title_converts_double_struck_superscript_and_fallback() {
        assert_eq!(
            normalize_title("Calabi–Yau threefolds in $${\\mathbb {P}}^6$$ P 6"),
            "Calabi–Yau threefolds in ℙ⁶"
        );
    }

    #[test]
    fn normalize_title_converts_greek_and_operators() {
        assert_eq!(
            normalize_title("$$\\alpha + \\beta = \\gamma$$"),
            "α + β = γ"
        );
        assert_eq!(normalize_title("$$x \\times y$$"), "x × y");
    }

    #[test]
    fn normalize_title_converts_html_sup_sub() {
        assert_eq!(
            normalize_title("H<sub>2</sub>O and x<sup>2</sup>"),
            "H₂O and x²"
        );
        assert_eq!(normalize_title("2<sup>nd</sup> edition"), "2ⁿᵈ edition");
    }

    #[test]
    fn normalize_title_keeps_plain_titles_unchanged() {
        assert_eq!(normalize_title("A simple title"), "A simple title");
        assert_eq!(normalize_title("Costs $5 and $10"), "Costs $5 and $10");
    }

    #[test]
    fn normalize_title_does_not_remove_non_matching_fallback() {
        assert_eq!(normalize_title("$$2$$ 2D"), "2 2D");
    }

    #[test]
    fn normalize_title_still_strips_other_tags() {
        assert_eq!(
            normalize_title("The <i>Drosophila</i> $$x^2$$ x2 gene"),
            "The Drosophila x² gene"
        );
    }

    // === sanitize_author_name ==============================================

    #[test]
    fn sanitize_author_name_removes_dagger() {
        assert_eq!(sanitize_author_name("Smith†"), "Smith");
        assert_eq!(sanitize_author_name("Jones‡"), "Jones");
    }

    #[test]
    fn sanitize_author_name_trims_whitespace_after_removal() {
        assert_eq!(sanitize_author_name("Alice †"), "Alice");
        assert_eq!(sanitize_author_name("Bob ‡ "), "Bob");
    }

    #[test]
    fn sanitize_author_name_unchanged_when_no_special_chars() {
        assert_eq!(sanitize_author_name("Jane Doe"), "Jane Doe");
        assert_eq!(sanitize_author_name(""), "");
    }

    // === titles_are_equal ===================================================

    #[test]
    fn titles_are_equal_exact_match() {
        assert!(titles_are_equal("Hello World", "Hello World"));
    }

    #[test]
    fn titles_are_equal_case_insensitive() {
        assert!(titles_are_equal("hello world", "HELLO WORLD"));
        assert!(titles_are_equal("Hello World", "hello world"));
    }

    #[test]
    fn titles_are_equal_trailing_period_stripped() {
        assert!(titles_are_equal("A title.", "A title"));
        assert!(titles_are_equal("A title", "A title."));
        assert!(titles_are_equal("A title.", "A title."));
    }

    #[test]
    fn titles_are_equal_different_titles_return_false() {
        assert!(!titles_are_equal("Title One", "Title Two"));
    }

    // === wb_time_from_partial ===============================================

    /// The time string and precision of `stmt`'s main snak.
    fn time_of(stmt: &Statement) -> (String, u64) {
        match stmt.main_snak().data_value().as_ref().map(|dv| dv.value()) {
            Some(Value::Time(tv)) => (tv.time().to_string(), *tv.precision()),
            other => panic!("Expected Time value, got {other:?}"),
        }
    }

    #[test]
    fn wb_time_year_only_has_precision_9() {
        let stmt = wb_time_from_partial(PUBLICATION_DATE, 2021, None, None, vec![]).unwrap();
        assert_eq!(stmt.main_snak().property(), "P577");
        assert_eq!(time_of(&stmt), ("+2021-00-00T00:00:00Z".to_string(), 9));
    }

    #[test]
    fn wb_time_year_month_has_precision_10() {
        let stmt = wb_time_from_partial(PUBLICATION_DATE, 2021, Some(6), None, vec![]).unwrap();
        assert_eq!(time_of(&stmt), ("+2021-06-00T00:00:00Z".to_string(), 10));
    }

    #[test]
    fn wb_time_full_date_has_precision_11() {
        let stmt = wb_time_from_partial(PUBLICATION_DATE, 2021, Some(3), Some(15), vec![]).unwrap();
        assert_eq!(time_of(&stmt), ("+2021-03-15T00:00:00Z".to_string(), 11));
    }

    #[test]
    fn wb_time_drops_parts_that_do_not_exist() {
        let stmt = wb_time_from_partial(PUBLICATION_DATE, 2021, Some(2), Some(30), vec![]).unwrap();
        assert_eq!(time_of(&stmt), ("+2021-02-00T00:00:00Z".to_string(), 10));
        let stmt = wb_time_from_partial(PUBLICATION_DATE, 2021, Some(13), Some(1), vec![]).unwrap();
        assert_eq!(time_of(&stmt), ("+2021-00-00T00:00:00Z".to_string(), 9));
        assert!(wb_time_from_partial(PUBLICATION_DATE, 0, None, None, vec![]).is_none());
    }

    // === get_external_identifier_from_item ==================================

    #[test]
    fn get_external_identifier_finds_matching_property() {
        let mut item = Entity::new_empty_item();
        item.add_claim(Statement::new_normal(
            Snak::new_external_id("P356", "10.1234/TEST"),
            vec![],
            vec![],
        ));
        let result = get_external_identifier_from_item(&item, &IdProp::DOI);
        assert_eq!(result, Some("10.1234/TEST".to_string()));
    }

    #[test]
    fn get_external_identifier_returns_none_for_wrong_property() {
        let mut item = Entity::new_empty_item();
        item.add_claim(Statement::new_normal(
            Snak::new_external_id("P356", "10.1234/TEST"),
            vec![],
            vec![],
        ));
        let result = get_external_identifier_from_item(&item, &IdProp::PMID);
        assert_eq!(result, None);
    }

    #[test]
    fn get_external_identifier_returns_none_for_empty_item() {
        let item = Entity::new_empty_item();
        let result = get_external_identifier_from_item(&item, &IdProp::DOI);
        assert_eq!(result, None);
    }

    // === parse_date =========================================================

    #[test]
    fn parse_date_full() {
        assert_eq!(parse_date("2023-06-15"), Some((2023, Some(6), Some(15))));
    }

    #[test]
    fn parse_date_year_only() {
        assert_eq!(parse_date("2023"), Some((2023, None, None)));
    }

    #[test]
    fn parse_date_with_time_suffix() {
        assert_eq!(
            parse_date("2023-06-15T00:00:00Z"),
            Some((2023, Some(6), Some(15)))
        );
    }

    #[test]
    fn parse_date_empty_returns_none() {
        assert_eq!(parse_date(""), None);
    }
}
