# Papers

**Papers** is a Rust crate and binary to create and update Wikidata items about scientific publications, and their authors, from third-party sources.

## Install

- [Install Rust](https://www.rust-lang.org/tools/install)
- Clone this repo and `cd` into it
- Create a `bot.ini` file with a `[user]` section, and values for `user`(name) and `pass`(word) on Wikidata, preferably a bot user
- Run with `cargo run --release -- COMMAND`

## Sources

Currently, these sources are used by Papers:

- CrossRef
- ORCID
- PubMed
- PubMedCentral
- Semantic Scholar

## Commands

Available commands are:

### `papers`

Processes `STDIN` as publication IDs (eg DOIs), one per line. It will update or create the respective Wikidata items. Example:

```
echo '10.2147/JMDH.S446508' | cargo run --release -- papers
```

Add `--dry-run` to print the proposed `wbeditentity` diff as JSON instead of
writing:
```
echo '10.2147/JMDH.S446508' | cargo run --release -- --dry-run papers
```

### `ans` (author name string, P2093)

Processes `STDIN` as author QIDs, one per line. Gets all P50 and P2093 co-authors for each author.
For each P2093 co-author on at least 2 papers, it will change it to P50 only when the
name identifies exactly one candidate; ambiguous names are left as P2093.

It does **not** create author items from names. A missing search hit is not evidence
that the person does not exist, and name-only creation produced organizations and
namesake duplicates. Author items are created only from a unique external identifier
(in practice, ORCID) by the `authors` command.

```
echo 'Q13520818' | cargo run --release -- ans
```

### `authors`

Processes `STDIN` as author IDs (eg ORCID), one per line. It will update or create the respective Wikidata items. Example:

```
echo '0000-0001-5916-0947' | cargo run --release -- authors
```

### `bot`

Runs a bot processing command batches in a database. Requires additional setup, not intended to be an end user functionality at this point.

Edits can be tagged with `SOURCE_MD_EDIT_TAGS` (comma-separated, e.g.
`sourcemd`). The tag must already exist on Wikidata; with no value, edits use
the summary only.
