# `papers` issue list from the SourceMD rewrite audit

**Source:** audit of `sourcemd` (PHP) against this crate, 2026-12-03.  
**Context:** these are defects/risks found while deciding whether the
SourceMD web tool can be rebuilt on `papers`. They are ordered by
bad-edit potential. Add a test for each fix.

The rule that governs all of these:

> Do not make bad Wikidata edits. When in doubt, do not add the statement,
> or even offer it as a choice.

## Fix status (2026-12-03)

| Issue | Status |
|---|---|
| P0-1 empty `P1433` | **Fixed**: journal is resolved in `WikidataPapers`; requires a unique ISSN match |
| P0-2 cache first-of-many / error caching | **Fixed**: typed `Lookup`; `Multiple`/`Error` are not cached and not treated as “not found” |
| P0-3 first-item wins | **Fixed**: `ItemResolution` refuses ambiguity/conflict/unavailable |
| P0-4 DOI validation | **Fixed**: syntax/canonicalisation, all-ranks WDQS check, and `doi.org` redirect check; lookup/proxy failures fail closed |
| P0-5 empty/zero metadata | **Fixed**: `should_add_string` rejects empty/`0`/`n/a` |
| P0-6 same-name authors | **Fixed for duplicate names**: requires matching `P1545`; external-ID preference still open |
| P0-7 author creation from names | **Fixed**: name-only creation disabled; creation requires ORCID |
| P0-8 `amend_author_item` over-edit | **Fixed**: split into `initialize_author_item` (new) and `amend_author_item` (external IDs only) |
| P0-9 PubMed title language | **Mitigated**: non-English titles are skipped rather than labelled `en`; full language-aware titles still open |
| P0-10 edit tags | **Mechanism fixed**: writes accept configurable tags (`WikidataPapers::set_edit_tags`, or `SOURCE_MD_EDIT_TAGS` for the bot); the tag must be registered on Wikidata, so the default remains empty |

---

## P0 — must fix before any web UI or new batch action

### P0-1 — `P1433` is written as an empty item

**Where:** `src/scientific_publication_adapter.rs:422-439`
(`update_work_item_with_journal`).

```rust
if let Some(_issn) = self.get_work_issn(publication_id) {
    let r = Some("".to_string()); // cache.issn2q(&issn).await;
    if let Some(q) = r {
        item.add_claim(Statement::new_normal(Snak::new_item("P1433", &q), …))
    }
}
```

Any adapter that returns an ISSN therefore adds `P1433 = ""`.

**Fix:** resolve the ISSN through `WikidataStringCache::issn2q`, require
exactly one match, and otherwise add nothing. The cache lookup needs to
live where the cache is available (`WikidataPapers::update_item_from_adapters`)
or the trait needs a cache-aware hook. Remove the dead `Some("")`.

**Tests:** one match → `P1433` added; zero/multiple/error → no `P1433`.
No diff may ever contain an empty Q-id.

---

### P0-2 — the string cache picks “first of many” and caches errors as “not found”

**Where:** `src/wikidata_string_cache.rs:149-159` (`search`).

- `Ok(items) => items.first()` silently chooses an arbitrary item when
  several match. For unique identifiers (ORCID, ISSN, DOI), this is a
  data conflict, not a choice.
- `Err(_) => None` is then cached via `self.set(...)`, so a transient API
  failure is remembered as “does not exist”. Callers such as
  `GenericAuthorInfo::get_or_create_author_item` then create duplicates.

**Fix:** introduce a typed lookup result, e.g.

```rust
pub enum Lookup {
    Unique(String),
    NotFound,
    Multiple(Vec<String>),
    Error(String),
}
```

- Cache only `Unique` and `NotFound`.
- Never cache `Multiple` or `Error`.
- Callers must treat `Multiple`/`Error` as “do nothing”, not “not found”.

**Tests:** unique, none, multiple, API error; second call after an error
must retry (no negative cache), and a multiple result must not be
cached as a single item.

---

### P0-3 — existing-item resolution is “first one wins”

**Where:** `src/wikidata_papers.rs:399-445`
(`create_or_update_item_from_ids`), `:582-601` (`get_items_for_ids`).

`get_items_for_ids` returns every match; `create_or_update_item_from_ids`
then uses `items.first()`. If DOI → Q1 and PMID → Q2, the tool updates Q1
and adds the PMID there, creating a conflict and leaving Q2 stale.

**Fix:** resolve to an explicit type:

```rust
pub enum ItemResolution {
    None,
    One(String),
    Ambiguous(Vec<String>),          // one identifier matched several items
    Conflict(Vec<(String, String, String)>), // (prop, id, q)
    Unavailable(Vec<(String, String)>),      // lookup error
}
```

- `None` → create (subject to strong-identity rules).
- `One` → update.
- `Ambiguous`/`Conflict`/`Unavailable` → return an error and do not write.
- A batch command should show the conflict/error, not mark it DONE.

**Tests:** zero, one, several matches for one ID, two IDs pointing at
different items, lookup error.

---

### P0-4 — no DOI validation / deprecated-DOI guard

**Where:** `src/identifiers.rs` (`GenericWorkIdentifier::parse_ids_from_str`,
`new_prop`); `WikidataPapers::create_or_update_item_from_ids`.

- `parse_ids_from_str` treats any string containing `/` as a DOI
  (including `a/b`).
- There is no syntax validation, no canonicalisation, no check for
  deprecated ranks, and no check for DOI redirects.

**Fix:**
1. Add `normalize_doi(&str) -> Option<String>`: trim; strip `doi:`,
   `https://doi.org/`, `http://dx.doi.org/`; reject whitespace, quotes,
   `<`, `>` and control characters; require `^10\.\d{4,9}/\S+$`; do not
   strip a trailing slash (it is significant).
2. Use it in parsing/`new_prop`; invalid DOI → non-legit identifier
   (empty/`is_legit() == false`), never a new item.
3. Before creation, check Wikidata for the DOI in **all ranks**
   (`p:P356/ps:P356`), not just `haswbstatement`; if any item exists,
   update/conflict rather than create.
4. Optionally check the `doi.org` redirect; if it points to a different
   canonical DOI, refuse and surface the canonical one.

**Tests:** valid/invalid forms, case, trailing slash, deprecated rank,
redirect, `<`/quotes/whitespace.

---

### P0-5 — empty/zero metadata values are accepted

**Where:** `src/crossref2wikidata.rs:56-61` (`should_add_string`).

`""`, `"0"`, and uppercase `"N/A"` pass. Current test
`should_add_string_accepts_empty_string` asserts the bug.

**Fix:** trim; reject empty, `"0"`, `n/a`/`n/a-n/a` case-insensitively,
and values with no alphanumeric character. Apply the same rule to any
adapter that adds free-text metadata.

**Tests:** empty, whitespace, `0`, `N/A`, `n/a-n/a`, punctuation-only,
valid issue/page strings.

---

### P0-6 — author matching is too permissive for same-name people

**Where:** `src/wikidata_papers.rs:159-235`
(`update_author_statements`, `update_author_name_statement`);
`src/generic_author_info/mod.rs` (`compare`, `find_best_match`).

A name-only match (score ≥ `SCORE_MATCH_MIN`) is enough. A different
`P1545` list number adds zero points instead of blocking the match. On a
paper with two “John Smith”s and one ORCID “John Smith”, the wrong
`P2093` can be replaced (and the other removed as “already used”).

`update_author_name_statement` replaces *all* `P2093` statements with the
given name, even if the name string occurs more than once.

**Fix:**
1. Count normalized `P2093` names on the item. If a name occurs more
   than once, require a matching `P1545` on both sides; otherwise leave
   the `P2093` untouched.
2. If both sides have a list number and they differ, do not match.
3. `update_author_name_statement` must only act when exactly one `P2093`
   with that name string exists.
4. Do not remove a duplicate `P2093` just because a `P50` with the same
   name exists when the name is ambiguous.
5. Prefer external-ID evidence (ORCID for the DOI) over name-only.

**Tests:** two same-name `P2093`s with one candidate; different list
numbers; same list numbers; unique name; duplicate name in ANS path.

---

### P0-7 — new author items are created from bare names

**Where:** `src/author_name_string.rs:410-440` (`create_new_author`);
`src/generic_author_info/mod.rs:277-321` (`get_or_create_author_item`).

- `create_new_author` creates a human (`P31=Q5`, `P106=researcher`)
  whenever search returns no result. That creates items for
  organizations, for names missing from the search index, and for people
  who already exist under another label.
- `get_or_create_author_item` creates from *any* external ID
  (Semantic Scholar, etc.), not just ORCID.

**Fix:**
1. Do not create author items from names by default. Add an explicit
   opt-in (CLI flag / config) for the `ans` command; default is
   suggestion-only.
2. When creation is enabled, only create from ORCID (unique external ID).
   For other IDs, only enrich an existing item.
3. Add an organization-name guard; never create a `Q5` for a name that
   looks like a group/consortium/initiative. Skip it instead.
4. “Search returned nothing” is not evidence of non-existence; log and
   leave `P2093`.

**Tests:** empty search default → no creation; opt-in + organization →
no human; opt-in + human name → creation; non-ORCID external ID → no
creation.

---

### P0-8 — `amend_author_item` edits beyond the requested fields

**Where:** `src/generic_author_info/mod.rs:226-275`.

It unconditionally pushes a `"researcher"` description and adds
`P31=Q5` / `P106=researcher`. On an existing item this can add a second
description, duplicate an existing occupation, or mislabel a non-human.

**Fix:** split creation from enrichment:
- `initialize_author_item` (new item only): label, description,
  `P31=Q5`, `P106=researcher`, external IDs.
- `amend_author_item` (existing item): only the requested external IDs
  and a missing English label; never descriptions, `P31`, or `P106`.

**Tests:** new item gets the creation fields; existing item with a
different description/occupation is unchanged apart from external IDs.

---

### P0-9 — PubMed titles are always tagged as English

**Where:** `src/pubmed2wikidata.rs:228-238` (`get_work_titles`).

Every title becomes `LocaleString::new("en", title)`, including German
and French articles. That mislabels the item label and `P1476@en`.

**Fix:** use the article language. Be conservative for now: only emit a
title for `eng`/`en`; for other languages, leave the title to another
adapter (Crossref) or skip it. Keep `P407` as the correct language item.

**Tests:** `eng` → title; `ger`/`fre` → no title; missing language →
no title (or explicit fallback only if desired).

---

### P0-10 — no edit tags / edit-group attribution

**Where:** `src/wikidata_papers.rs:483-540` (`apply_diff_for_item`);
`src/generic_author_info/mod.rs:606-640` (`update_author_item`).

`EntityDiff::apply_diff` supports a summary but no `tags`. SourceMD
needs (`sourcemd`) tags for EditGroups/reverts and attribution to the
requesting user (old issue #25).

**Fix:** either add `tags` support upstream in `wikibase`, or perform
the final `wbeditentity` ourselves with `tags`, `baserevid`, and
`assert=user`. Include batch ID, command ID, and user in the summary.

**Tests:** diff/post payload contains the tag and summary.

---

## P1 — important, but not an immediate bad-edit gate

- **`sourcemd_bot` has three unimplemented actions:**
  `ADD_METADATA_FROM_ORCID_TO_AUTHOR` is short-circuited; `EDIT_PAPER_FOR_ORCID_AUTHOR`
  and `CREATE_BOOK_FROM_ISBN` return `Ok(false)`
  (`src/sourcemd_bot.rs:80-89`). Implement only with preview/review.
- **`ADD_AUTHOR_TO_PUBLICATION` is mapped to `process_paper`**
  (`src/sourcemd_bot.rs:74-76`), which does not implement the old
  “match ORCID authors to existing `P50` authors and add `P496`” step.
  This is a feature gap, not a safety bug.
- **PubMed page (`P304`) is not extracted.** Crossref sets it; PubMed
  does not.
- **No structured dry-run.** `WikidataPapers::set_testing(true)` prints a
  diff; the web layer needs a serialisable proposal, not stdout.
- **No per-action property whitelist.** The adapters add whatever they
  know. A web action needs an allowlist (e.g. no `P921`, no `P1433`
  creation, no `P734`).
- **`get_items_for_ids` returns a `Vec` with no provenance**, so callers
  cannot tell which identifier matched which item.
- **`GenericAuthorInfo::deduplicate` is O(n²)** and author merging is the
  highest-risk area; keep the safety tests before optimising.

## P2 — architecture / cleanup

- `sourcemd_config::get_next_batch` deliberately excludes batches with
  modes other than `CREATE_PAPER_BY_ID`/`ADD_AUTHOR_TO_PUBLICATION`; the
  PHP runner still processes those. Remove the split only after all modes
  are ported.
- `WikidataStringCache` has a single `get` for all properties. Separate
  “unique identifier” lookups from “first reasonable match” lookups
  (topics, labels) so the safe behaviour is the default.
- `apply_diff_for_item` serialises writes behind `mw_api.write()` because
  `wikibase::EntityDiff::apply_diff` needs `&mut Api` for the CSRF token.
  Upstream split would allow concurrent edits.
- `SourceMDbot::process_author_metadata` builds a `GenericAuthorInfo`
  with only a Q-id and does not fetch ORCID data; it is effectively a
  no-op (or a `P106` addition) while short-circuited.

## P3 — polish

- `should_add_string_accepts_empty_string` test encodes the bug; replace.
- `P1433` has no test at all.
- `AuthorNameString::create_new_author` has no organization test.
- `update_author_statements` has no same-name/ambiguous-list-number test.
- `WikidataStringCache::search` is `pub` in tests only; decide whether
  the typed lookup should be the public API.
- Log ambiguous/multiple lookups at `warn!` with property, key and
  candidates, so operators can find data conflicts.
