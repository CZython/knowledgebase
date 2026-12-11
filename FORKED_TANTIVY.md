# Forked dependencies: `tantivy` + `tantivy-query-grammar`

`kb`'s full-text search runs on Turso's native FTS, which is backed by
[Tantivy](https://github.com/quickwit-oss/tantivy). Two search behaviours
this project depends on are broken in the published crates and have no
merged upstream fix, so the workspace consumes a **local fork** via
`[patch.crates-io]` in the root `Cargo.toml`.

The root `Cargo.toml` pins `turso = "0.9.0-pre.5"` (features `["fts"]`),
which resolves `tantivy` **0.26.2** and `tantivy-query-grammar` **0.26.0**
in `Cargo.lock`. Both are patched.

## Why a fork

| Symptom in `kb` | Root cause | Upstream |
|-----------------|------------|----------|
| Prefix-as-you-type results are **non-monotonic** — adding a character can return *more* hits. | The query grammar's `word()` rule swallows a trailing `*` on an undelimited term, so `data*` is parsed as the literal `data`. Turso then drops a single-term prefix entirely. | [tursodatabase/turso#8167](https://github.com/tursodatabase/turso/issues/8167) (open); [PR #10782](https://github.com/tursodatabase/turso/pull/10782) (closed-as-stale, never merged); [PR #8359](https://github.com/tursodatabase/turso/pull/8359) (closed as stale) |
| `kb search 'DoN -glossary'` panics in debug builds. | With a phrase under `MustNot` (`Exclude`), `PhraseScorer::seek_danger` is asked to seek backwards; its `debug_assert!(target >= self.doc())` fires. | [quickwit-oss/tantivy#3193](https://github.com/quickwit-oss/tantivy/issues/3193) (open); [#3247](https://github.com/quickwit-oss/tantivy/issues/3247) (open); [PR #3194](https://github.com/quickwit-oss/tantivy/pull/3194) (open); [PR #3251](https://github.com/quickwit-oss/tantivy/pull/3251) (open) |

No released Turso has working single-term prefix search — its own docs
advertise `data*` but the `*` is silently ignored (#8167). The Tantivy
`seek_danger` assertion bugs are open with unmerged fix PRs. Until either
lands upstream, this project carries the fixes itself.

## The fork

The patched sources are **vendored in this repository** under `vendor/`
(branch `kb-fixes` of the fork), so a plain `git clone` + `cargo build`
needs no external checkout:

```
vendor/
├── tantivy/                    # 0.26.2
└── tantivy-query-grammar/      # 0.26.0
```

They are wired in the root `Cargo.toml`, and kept out of the workspace
membership (`exclude = ["vendor"]`) so only the patched code is consumed,
not the fork's own examples/tests:

```toml
[workspace]
exclude = ["vendor"]

[patch.crates-io]
tantivy = { path = "vendor/tantivy" }
tantivy-query-grammar = { path = "vendor/tantivy-query-grammar" }
```

Both vendored crates are MIT-licensed (their `LICENSE` files are kept
alongside the source). To build without the fork, remove the
`[patch.crates-io]` block and accept the two upstream bugs above.

## What the fork changes

1. **`tantivy-query-grammar/src/query_grammar.rs`** — add
   `take_prefix_star()`, which strips one trailing unescaped `*` from an
   undelimited term (respecting `\*`) and sets `prefix = true`. Applied in
   `term_or_phrase` and `term_or_phrase_infallible`, so `word()` no longer
   swallows the `*`.
2. **`tantivy/src/query/query_parser/query_parser.rs`** —
   `generate_literals_for_str` now lowers a **single-term prefix** to
   `LogicalLiteral::Phrase { terms: [(0, term)], prefix: true }` instead of
   returning `PhrasePrefixRequiresAtLeastTwoTerms`. A one-term
   `PhrasePrefixQuery` becomes an `InvertedIndexRangeWeight` range scan and
   needs no positions.
3. **`tantivy/src/query/phrase_query/phrase_scorer.rs`** — `seek_danger`
   replaces the `debug_assert!` with a guard: if `target < self.doc()`,
   return `SeekLowerBound(self.doc())`. Models upstream PR #3251.
4. **`tantivy/src/query/range_query/fast_field_range_doc_set.rs`** —
   `is_last_seek_distance_large` adds `new_seek < last_seek_pos ||` to the
   condition, avoiding an unsigned underflow. From upstream PR #3194.

## Verification

- `cd vendor/tantivy-query-grammar && cargo test` — 53 passing.
- `kb-db` tests cover single-term prefix monotonicity and the `-term`
  no-panic path; run `cargo test -p kb-db`.

When the upstream PRs merge and ship in a release, drop the
`[patch.crates-io]` block, bump the pinned versions, and delete this file.
