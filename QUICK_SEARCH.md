# `kb quick-search` (aliases `kb qs` / `kb section search`) — page→section quick lookup

> **Status: IMPLEMENTED.** This is the design for the shipping verb,
> `kb/cli/qs.rs`. The schema (the `sections` table, the `*`-row, the
> identity scheme, `SectionAddr`) is locked and live in
> `kb-db/src/migrate.rs` / `kb-db/src/index.rs`; what this doc now locks
> is the **two-stage page-first query model** that was chosen over the
> earlier section-first model.

## One-paragraph summary

`kb qs` is a *fast lookup*, not a ranked search. It asks one question —
*which **section** is *this* —* and returns that section's `own_body`.
It does that with a **two-stage pipeline**:

1. **Stage 1 = page search.** The full query (content terms **and** every
   `type:` / `language:` / `tag:` / `Null` / gate-phrase filter) runs
   against the `pages` FTS index via the *existing* `kb search` code path
   (`search_rows`). Result: a ranked set of **pages**.
2. **Stage 2 = section select (per page).** For each stage-1 page we strip
   the page's own **identity words** (its display id, title, and gate
   tokens) from the query's positive content terms. The *residual* terms
   — the words that are *not* the page's identity — are matched against
   `sections.title` **only** (a title FTS, no body FTS, no `fts_score`).
   A title hit selects that section; a miss (or an empty residual) falls
   back to the page's **title section** — its first heading, or the `*`
   preamble when the page has no heading.

A **single** candidate → the section's `own_body` verbatim. **N > 1** →
a deterministic narrowing list. **0** → empty. `--force` takes the first.
`--json` returns a full-record envelope for the consumer above.

## Why page-first, not section-first (the pivot)

The original draft of this design put the content FTS over the `sections`
index and ranked by `fts_score`. That was **rebuilt** into the model above.
The reason: a *quick lookup* is a **two-part** problem —

- **"which page?"** — an identity problem (type, tag, gate, slug);
- **"which section of that page?"** — a *structural* problem (the page is
  known; pick its one relevant heading).

The section-first model collapsed both into one ranked FTS pass, which
meant a section whose tokens happened to be dense could be found *through
the wrong page* (a gate the page didn't satisfy), and it needed a `score`
to rank across pages — machinery a "just show me the section" answer
doesn't need. The page-first model splits the two concerns so each uses
the tool already built for it:

| concern              | page-first (now)                                   | section-first (old, discarded)          |
|----------------------|----------------------------------------------------|-----------------------------------------|
| *which page*         | `kb search` over `pages` FTS (gates/filters intact)| same, but the *section* row had to carry |
|                      |                                                    | the page's gate text — double bookkeeping|
| *which section*      | identity-strip → `sections.title` FTS, else fallback| `fts_score` over `(title, own_body)` —  |
|                      |                                                    | a ranked cross-page pass                 |
| wrong-page discovery | **impossible** — a section is only reachable through a page its gate already passed | possible — a section row can match |
| `score` in the result| **none** (deterministic ordinal order)             | required, and exposed in JSON           |
| body FTS in the pick | none — titles only                                 | yes (dense body could outrank a good title) |

Both models share the *schema*; only the query path differs. The page-first
path is strictly simpler to reason about and has no scoring to tune, so it
won.

## The two stages, precisely

### Stage 1 — page search (reuses `kb search` unchanged)

`cmd_qs` calls `search_rows(db, query, limit)` — the exact function the
`kb search` verb uses — and receives `(pages, missing_tag)`. That means:

- **every filter** (`type:` / `language:` / `tag:` / `Null`) runs over
  `pages`, exactly as in `kb search`;
- **gate phrases** (`search_required_phrase`) run over `pages`, exactly as
  in `kb search`;
- **OR / NOT content tokens** run over the `pages` FTS columns;
- the result is a **page list**, ranked and `LIMIT`-ed by the existing
  search renderer.

There is no separate qs SQL for stage 1. *This* is the "leverage the
normal search" principle at the code level: `qs` does not re-implement the
page query, it *calls* it. `search_rows` is unchanged — `qs` is a consumer,
not a rival.

### Stage 2 — identity strip + section-title match (the new code)

For **each** stage-1 page:

1. **Build the identity set** (`tokenize_identity`): the page's display-id
   slug (the part after the last `:`; the `type` prefix is grammar, not
   identity), the page title's tokens, and the page's gate-phrase tokens.
   All lowercased.
2. **Strip identity from the query's positive terms**
   (`strip_page_identity_terms`): a content term is *dropped* when
   **every piece** of it (split on non-alphanumerics) is either an identity
   token or a stopword (`a an the is are of to in on and or it its`). A
   term with ≥1 non-identity, non-stopword piece is **kept** as residual.
   (So `"self attention"` keeps, if `attention` is not the page's identity;
   a bare `attention` on the "Attention" page drops, leaving an empty
   residual → fallback.)
3. **Match the residual against `sections.title`**
   (`section_title_matches`): `fts_match(sections.title, residual)` for
   this page, ordered by `ordinal`. No body column, no score.
4. **Select**:
   - residual non-empty **and** ≥1 title match → those section(s);
   - residual empty **or** zero title matches → the **title section**
     (`pick_title_section`): the first `level > 0` row; else the `*`
     preamble.
5. Fetch the winning section's full body span (`get_section`) and push it
   to the candidate list.

Candidates are deduped and sorted by **(page display id, section ordinal)**
— deterministic, no score in sight.

**Gate words are never re-matched against section titles.** They were
already applied page-level in stage 1; re-issuing them in stage 2 would
poison section selection (a page's gate phrase could coincidentally match
a section title the user didn't ask for). The strip in step 2 handles this:
gate tokens are *part of the identity set* and are dropped from the
residual.

## The schema (unchanged from the locked draft)

`SCHEMA_VERSION: "2" → "3"`. One new table, `sections`, mirroring the
`pages` shape (`kb-db/src/migrate.rs`), plus its FTS index:

```sql
CREATE TABLE sections (
    page_uuid   TEXT    NOT NULL,   -- pages.uuid (no FK pragma; page-GC
                                     -- deletes sections explicitly)
    ref         TEXT    NOT NULL,   -- canonical ONLY: dotted number (1, 1.2)
                                     -- or the '*' sentinel (page-level row)
    ordinal     INTEGER NOT NULL,   -- document order, 0-based ('*' = 0)
    level       INTEGER NOT NULL,   -- 0 = the '*' row, else 1..=6 ATX level
    title       TEXT    NOT NULL,   -- heading text; pages.title for '*'
    own_body    TEXT    NOT NULL,   -- span, subsections EXCLUDED
    full_body   TEXT,               -- span, subsections INCLUDED ('*' == own)
    own_end_line INTEGER,           -- GUI position hint
    mtime_ns    INTEGER NOT NULL,
    own_hash    TEXT    NOT NULL,   -- etag(ref \0 title \0 own_body)
    PRIMARY KEY (page_uuid, ref)
);
CREATE INDEX idx_sections_page    ON sections (page_uuid);
CREATE INDEX idx_sections_ordinal ON sections (page_uuid, ordinal);
CREATE INDEX idx_sections_fts     ON sections (title);  -- title FTS only
```

Note the FTS index is now over **`title` only** — the page-first model's
stage 2 matches titles, never bodies, so the old two-column
`(title, own_body)` index is no longer needed.

### The page-level row — the `*` preamble

`kb_core::section` emits a row per ATX heading (H1 included). The one span
it cannot own is the **preamble** — body before the first heading — and a
heading-less page has *no* rows at all. Fix: **every page contributes one
extra `*` row** whose `own_body` is *only the preamble* (or the whole
body when `preamble_end == 0`):

- `ref = '*'`, `level = 0`, `ordinal = 0`;
- `title = pages.title`; `full_body = own_body` (the preamble is flat);
- `own_end_line` = first-heading line, or last body line when heading-less.

The `*` row is what stage-2's **fallback** lands on when a page has no
heading — `pick_title_section` returns it. It is *not* ranked against
anything; it simply is the degenerate "the whole page is the section"
answer.

### Identity: the `(page_uuid, ref)` pair

A section's identity is the pair **`(page_uuid, ref)`** — no stored section
uuid. `page_uuid` is globally unique; `ref` is unique within a page; the
pair is therefore globally addressable without a new hash. **No stability
promise**: `ref` is a display/numbering address that renumbers when a
heading is inserted above it and dies with the page on GC; the consumer
re-resolves by `(page, ref)` every call and never persists a raw `ref`
across refreshes. The JSON surfaces `uuid` (page), `uuid_short`, `id`, and
`title` — the *canonical* page-identity names shared by `search` / `tag` /
`browse` / `resolve` — plus the `qs`-specific `ref` / `section_title` /
body span. `own_hash` (index-time etag) is deliberately **not** surfaced;
an `if_unchanged` etag must come from `kb show`.

### `SectionAddr` — one shared section-address format

Links and quick-search speak the same section-address language; this makes
it one type:

```
SectionAddr { page: PageId, ref: Option<SectionRef> }
  PageId      = page_uuid | type:slug | abs_path
  SectionRef  = "*"                  // page-level row (preamble)
              | <dotted number>      // canonical 1, 1.2, ...
              | <title path>         // "A > B" — resolution input ONLY
  Canonical   = "*" | <dotted number>   // the ONE form the DB stores
```

`Doc::resolve` (the dotted → title-path → exact → substring ladder) is the
single home the links gate, `kb show <ref>`, and the `qs` fallback all
call.

### Reconcile contract

On build (`kb-db/src/index.rs`), after the `upsert_page`, the page's body
is parsed into a section tree and one `upsert_section` is written per
heading **plus** one for the `*` row, all in a single transaction
(`DELETE … WHERE page_uuid = ?` then re-insert) so a readers can never see
a half-updated set. On GC, `DELETE FROM sections WHERE page_uuid = ?`
(no `ON DELETE CASCADE` — kb-db never sets the `foreign_keys` pragma).
A live DB whose `pages` predate the `sections` table is covered by
`backfill_sections` in `Db::migrate`.

## The verb

**Canonical: `kb quick-search <query>`** (clap `QuickSearch`). Aliases:
`kb qs` (`#[command(alias = "qs")]`) and the `section search` subverb. All
three dispatch to `cmd_qs`. **Grammar unchanged** — the same
`search_grammar` as `kb search`: bare words, `~` OR, `-` NOT, `key:value`
filters, quoted phrases. Filter/gate semantics are inherited wholesale from
stage 1.

### Flags (the minimal set)

| flag       | effect                                                          |
|------------|-----------------------------------------------------------------|
| `--json`   | emit the full-record envelope; default is the human shapes      |
| `--force`  | take the first candidate (skip the ambiguity check)            |
| `--limit N`| cap **stage 1's** page `LIMIT` (default 20)                    |
| `--full`   | return `full_body` (incl. subsections) instead of `own_body`   |

`--limit` caps the *page* list from stage 1, not a display cap. There is no
`--top` / `--max-preview-lines` / `--byte-limit`: the *return* is never
truncated to a preview — the consuming software does that.

### Output shapes

**Single (human):** the section's `own_body` (or `full_body` under
`--full`), and nothing else. No page handle, no `§` — the *where* is the
job of the normal `kb search` or the `--json` envelope.

**Ambiguous (N > 1):** a deterministic narrowing list (by page display id,
then section ordinal) that points at how to fetch each (a `kb show <page>
<ref>` hint) plus the `--force` hint.

**Empty:** a clean, exit-0 "no section matched" message, not an I/O error.

### `--json` envelope

```
{
  "status": "single" | "ambiguous" | "empty",
  "query": "<original query, verbatim>",

  "match": {                       // populated iff status == "single"
    "uuid": "…",                   // full 16-hex page identity
    "uuid_short": "…",             // shortest-unique prefix
    "id": "wiki:don",              // type:slug display id
    "title": "…",
    "ref": "1.3",                  // canonical dotted number; '*' for the
                                    // page-level (preamble) row
    "level": 2,                    // 0 for '*', else 1..=6
    "section_title": "…",
    "own_body": "…",
    "full_body": "…",
    "own_end_line": 124
  } | null,

  "candidates": [                  // populated iff status == "ambiguous"
    { "uuid": "…", "uuid_short": "…", "id": "wiki:don", "title": "…",
      "ref": "1.3", "level": 2, "ordinal": 5, "section_title": "…" },
    { … }
  ],

  "hint": "<page> <ref>" | null    // copy-pasteable kb show target;
                                    // for the '*' ref, ref is omitted
}
```

There is **no `score` field** — the page-first model has no ranking to
expose. `own_hash` is deliberately absent (an etag is a `kb show` concern).

## What this verb is *not*

- **Not a substitute for `kb search`.** `kb search` is page-level and
  correct for "which pages mention this?". `kb qs` is section-level and
  correct for "which section *is* this?" — and it *reuses* `kb search` for
  stage 1.
- **Not a `section:<name>` filter on the grammar.** "find the §Install
  section anywhere" is a grammar-level filter, a separate verb.
- **Not a ranked search.** There is no `score`; the output order is
  deterministic (page id, then ordinal), which is a feature, not an
  omission.
- **Not the MCP verb yet / not a GUI.** The verb emits text (or JSON); the
  hover box is the consumer that reads the envelope.

## Decisions, resolved (closed)

**A — page-first, not section-first.** The query model is the two-stage
pipeline above. The `sections` FTS index is title-only. There is no
`fts_score` anywhere in the qs path. *(The original section-first /
`fts_score` design is retired.)*

**B — No typo tolerance.** Stage 2 is exact FTS prefix matching against
titles; there is no fuzzy / Levenshtein fallthrough in the page-first path.

**C — The `*`-row is the whole-page fallback, not a ranked row.** It is the
degenerate "the page *is* the section" answer (a page with no heading, or a
residual that matches no title). It is `ordinal 0`, returned by
`pick_title_section`, never ranked against anything.

**D — Identity is `(page_uuid, ref)`; no stored section uuid; canonical
refs only.** See above.

**E — `SectionAddr` is the one shared address format** for links + qs.

## Build-owned (done)

- `sections` DDL + `backfill_sections` migration (`KB` schema `2 → 3`).
- Stage-1 reuse of `search_rows`; stage-2 `tokenize_identity` /
  `strip_page_identity_terms` / `section_title_matches` / `pick_title_section`
  / `get_section` in `kb/cli/qs.rs`.
- `QsRow` carries the canonical page-identity names; no `score`.
- 13 unit tests (stage-2 helpers, pure) + 7 e2e tests (`kb-user/tests/qs_cli.rs`)
  + the T3/T4 Python harness all green.
