# `papers` issue list from the SourceMD rewrite audit

**Source:** audit of `sourcemd` (PHP) against this crate, 2026-12-03.  
**Context:** these are defects/risks found while deciding whether the
SourceMD web tool can be rebuilt on `papers`. They are ordered by
bad-edit potential. Add a test for each fix.

The rule that governs all of these:

> Do not make bad Wikidata edits. When in doubt, do not add the statement,
> or even offer it as a choice.

## Fix status (updated 2026-12-03)

| Issue | Status |
|---|---|
| P0-1 empty `P1433` | **Fixed**: journal is resolved in `WikidataPapers`; requires a unique ISSN match, and all sources must agree |
| P0-2 cache first-of-many / error caching | **Fixed**: typed `Lookup`; `Multiple`/`Error` are not cached and not treated as “not found” |
| P0-3 first-item wins | **Fixed**: `ItemResolution` refuses ambiguity/conflict/unavailable |
| P0-4 DOI validation | **Fixed**: syntax + canonicalisation, all-ranks lookup before creation, DOI-proxy redirect refusal |
| P0-5 empty/zero metadata | **Fixed**: `should_add_string` rejects empty/`0`/`n/a`/punctuation-only |
| P0-6 same-name authors | **Fixed**: duplicate names require matching `P1545`; differing list numbers never match without external-ID evidence; ANS path refuses ambiguous names; large author lists only allow external-ID-backed replacements |
| P0-7 author creation from names | **Fixed**: name-only creation disabled; creation requires ORCID; organisation-like names are refused. PubMed collective names are used for `P2093`, and authors with no usable name are skipped |
| P0-8 `amend_author_item` over-edit | **Fixed**: split into `initialize_author_item` (new) and `amend_author_item` (external IDs + missing label only) |
| P0-9 PubMed title language | **Fixed**: titles are emitted only for explicit `eng`/`en`; missing/other languages are skipped |
| P0-10 edit tags | **Fixed**: configurable tags + `assert=user`; every existing-item edit sends `baserevid`; the summary names the batch, command, and requesting user. Creating the `sourcemd` tag on-wiki remains operational work |

---

## P0 — remaining work

None. P0-10's code changes are complete:

- `SourceMDbot::new_wdp` applies tags from `SOURCE_MD_EDIT_TAGS` (comma
  separated), so the tag is configuration, not a hard-coded default.
- `wikidata_interaction::latest_revision` reads `prop=revisions` before an
  existing-item edit, and `build_edit_params` sends it as `baserevid`. A
  failed lookup aborts the edit. New items (`new=item`) have no revision.
- The edit summary now names the batch, the command's serial number, and the
  batch's requesting user.

**Operational remainder:** a `sourcemd` change tag must be created/approved
on Wikidata *before* it is configured. Until then, leave
`SOURCE_MD_EDIT_TAGS` unset; an unknown tag makes MediaWiki reject the edit
(safe, but noisy).

**Tests:** `edit_params_existing_item_carries_baserevid`,
`edit_params_existing_item_without_tags`, and
`edit_params_new_item_with_tags` cover the payload.

---

## P1 — important, but not an immediate bad-edit gate

- **`sourcemd_bot` has three unimplemented actions:**
  `ADD_METADATA_FROM_ORCID_TO_AUTHOR` is short-circuited; `EDIT_PAPER_FOR_ORCID_AUTHOR`
  and `CREATE_BOOK_FROM_ISBN` return `Ok(false)`
  (`src/sourcemd_bot.rs`). Implement only with preview/review.
- **`ADD_AUTHOR_TO_PUBLICATION` is mapped to `process_paper`**
  (`src/sourcemd_bot.rs`), which does not implement the old
  “match ORCID authors to existing `P50` authors and add `P496`” step.
  This is a feature gap, not a safety bug.
- **PubMed page (`P304`): fixed.** The PubMed adapter's `get_page` reads
  `article.pagination` (`MedlinePgn`), and the default update path now adds
  `P304` when absent.
- **Structured dry-run: fixed.** `WikidataPapers::preview_from_ids` /
  `preview_from_q` return a `Preview` with the resolution, proposed diff and
  claim count without writing or creating author items. The `papers` CLI
  exposes it as `--dry-run`.
- **No per-action property whitelist.** The adapters add whatever they
  know. A web action needs an allowlist (e.g. no `P921`, no `P1433`
  creation, no `P734`).
- **`GenericAuthorInfo::deduplicate` is O(n²)** and author merging is the
  highest-risk area; keep the safety tests before optimising. Same-name
  authors at different `P1545` positions are now deliberately **not**
  merged.

## P2 — architecture / cleanup

- `sourcemd_config::get_next_batch` deliberately excludes batches with
  modes other than `CREATE_PAPER_BY_ID`/`ADD_AUTHOR_TO_PUBLICATION`; the
  PHP runner still processes those. Remove the split only after all modes
  are ported.
- `WikidataStringCache::lookup` is now the typed, safe public API, but
  free-text searches (topics, labels) still go through
  `search_wikibase`. Consider a separate “first reasonable match” API so
  the safe behaviour is the default everywhere.
- `apply_diff_for_item` serialises writes behind `mw_api.write()` because
  the CSRF-token call needs `&mut Api`. Upstream split would allow
  concurrent edits.
- `SourceMDbot::process_author_metadata` builds a `GenericAuthorInfo`
  with only a Q-id and does not fetch ORCID data; it is effectively a
  no-op (or a `P106` addition) while short-circuited.

## P3 — polish (resolved)

- `should_add_string_accepts_empty_string` was replaced with rejection
  tests.
- `P1433` now has unique/ambiguous/disagreement tests.
- Organisation-name detection has unit and `get_or_create_author_item`
  tests.
- `update_author_statements` has same-name, differing-list-number, and
  missing-list-number tests.
- `WikidataStringCache::search` is private; the typed `lookup` is the
  public API.
- Ambiguous/multiple lookups are logged at `warn!` with property, key and
  candidates.
