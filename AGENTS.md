# CLAUDE.md

Working notes for Claude when collaborating on this repository.

## Project at a glance

- **Name:** `papers` (Rust crate + binary)
- **Purpose:** Create and update Wikidata items for scientific publications and their authors, using third-party sources (CrossRef, ORCID, PubMed, PubMedCentral, Semantic Scholar, OpenAlex, DataCite, arXiv, EuropePMC).
- **Entry point binary:** `src/bin/main.rs`. Subcommands: `papers`, `ans`, `authors`, `bot` (see `README.md`).
- **Library layout:** one source module per upstream provider (`*2wikidata.rs`), plus shared modules (`scientific_publication_adapter.rs`, `generic_author_info.rs`, `wikidata_papers.rs`, `wikidata_string_cache.rs`, `wikidata_interaction.rs`, `identifiers.rs`, `author_name_string.rs`, `sourcemd_*`).
- **External services:** Wikidata API (via `wikibase`), MySQL (the `bot` subcommand), and the upstream providers above. A `bot.ini` (gitignored) holds credentials.
- **Toolchain:** Rust edition 2021. Built with `cargo build --release`. Tests via `cargo test`. CI/linting hint: `.trunk/` is present in the tree.

## Hard rules

- **Do not add the Claude attribution to commit messages.** No `Co-Authored-By: Claude …` line.
- **`git commit` is pre-authorized; `git push` is not.** When work is complete and the diff is reviewable, you may run `git add <specific files>` + `git commit` without asking — this is durable authorization. **Never `git push`, `git push --force`, or otherwise publish commits to a remote without an explicit per-action request from the user.** Same for any other remote-publishing action (PR creation, branch deletion on origin, etc.). Use sensible commit groupings for larger changes.
- **`audits/`, `CLAUDE.md`, and `.claude/` are all gitignored.** Don't try to git-add them; treat audit files as durable scratch.
- Always keep **code readability and long-term maintenance** in mind.
- Adhere to **SOLID and DRY principles**.
- Use **best practices** and **language standards** (idiomatic Rust, `clippy` clean, `rustfmt`-formatted).
- **Keep the code simple** and elegant.
- **Write tests** where it makes sense.
- **Aim to keep code small** where possible.
- **Warn me if you think what I ask of you is a bad idea.** Or just window dressing, with no improvement of functionality, UX, or code readability. Be honest.

## House style notes

- Errors should flow through `anyhow::Result` (already a dependency). Prefer `?` over `unwrap()`/`expect()` outside of tests and truly-infallible call sites.
- Network and DB calls are `async`; this is a `tokio` project. Don't introduce blocking I/O in async contexts.
- Provider modules implement the `scientific_publication_adapter` trait — keep new sources consistent with that shape.
- `test_data/` holds fixtures used by unit tests; `wiremock` (dev dep) is used for HTTP stubs.

## When in doubt

- Read `README.md` for user-facing behavior.
- Read `audits/STATUS.md` (if present) for the current backlog of code-health issues.
