# WYSIWYG (Formatted view) — problems & required fixes

Live problem list for the `kb-gui` Formatted (WYSIWYG) editor. This is the
working backlog for the `perf/wysiwyg-resolution-cache` line of work; each
item has its acceptance criteria so the next session can verify it.

Cross-refs: `TODO.md` (T1 / G4), `PLAN-GUI.md` §8 (WYSIWYG editing model).
Status legend: `[ ]` not started · `[~]` in progress · `[x]` done.

> **Branch rule (user directive):** every fix/feature lands on a branch
> *other than* `dev` and `main`. The work in this file lives on
> `perf/wysiwyg-resolution-cache`.

---

## A. Per-frame cost (idle render was 105 ms ⇒ target ≤ 8.33 ms)

- [x] A1 — Cache WYSIWYG resolution (O(n²) per-frame root cause)
  - Root cause: `splicible_root_blocks` + the per-block splicibility
    re-derive in the paint loop re-solved every block byte-range every frame
    (~52 ms + ~52 ms = ~105 ms/frame).
  - Fix: `WysiwygResolution` struct in `ui/block_edit.rs`, cached on `App`
    (`wysiwyg_cache`, keyed by the full open-page body); `wysiwyg_fields()`
    returns a cloned value; `paint()` clones the 5 fields into locals so the
    borrow ends before `&mut app` calls; the loop reads `splicable[idx]`
    (O(1) bool) instead of re-solving.
- [x] A2 — `tests/fps_benchmark.rs` green: p50=1132 µs, p95=1346 µs
  (budget 8333 µs). Was 105 ms before caching (~93× improvement).
- [x] A3 — `tests/interaction_latency.rs` green: keystroke→visible
  p50=33 ms, p95=34 ms (budget 50 ms). Key finding: a focused `TextEdit`
  never goes idle (blinking cursor), so `Settle(N)` always burns its full N
  frames (~300 ms) — that is an *inspection* artifact, not user cost. Timing
  to the `Done` reply (the frame with the keystroke already painted) is the
  honest measure.
- [x] A4 — Remove (or gate behind `phase_profile_enabled()`) the transient
  phase-profiling timers in `block_edit` / `md` / `app`. Verified: every
  `record_phase_us` call site (block_edit.rs:274, md.rs:171–211, app.rs:242,
  271–272) is already gated behind `phase_profile_enabled()`; all five
  `main.rs` helpers (`record_phase_us`, `phase_profile_enabled`,
  `arm_phase_profile`, `print_phase_report`, `PHASE_TIMINGS`) have live
  callers (armed via `--frame-times` at main.rs:235, printed at :300), so
  none are dead — nothing to drop.
- [x] A5 — Fixed the clippy `redundant_locals` at `fps_benchmark.rs:240`
  (removed the `let line = line;` identity rebind; the comment moved onto its
  own line). Same commit also applied `cargo fmt`, which reflowed ~15
  multi-line expressions across `main.rs`, `block_edit.rs`,
  `fps_benchmark.rs`, `interaction_latency.rs` — this is what was failing the
  CI `cargo fmt --check` gate on PR #32.

---

## B. List editing in the Formatted view (current gaps)

Today (see `ui/splice.rs:135` `tight_list_span_for`, `ui/block_edit.rs:371`,
`splice.rs:324` `serialize_block`):

- **Bullet / numbered (tight):** ✅ whole list = one multiline `TextEdit`
  showing marker-stripped item text, one item per line; Enter adds a line;
  arrows navigate lines; markers (`-*` / `1.`) regenerated on save. Works.
- **Checklist:** ⚠️ item text edits, but there is *no* clickable checkbox —
  checked/unchecked is only round-tripped verbatim; boxes cannot be toggled
  in place. **Fix required (B1).**
- **Loose / nested lists, or any list item containing a paragraph or code
  block:** ⚠️ *not* splicable → rendered **read-only** (no editing). **Fix
  required (B2 — "all lines editable").**

### B1 — Checklist: clickable checkboxes (+ special-case markers)

- [x] Render each checklist item with a **real, clickable checkbox** whose
  checked state is editable in place and persists on save.
- [x] **Special-case markers** `[…]` where the single character is one of
  `i  ?  -  ~` (e.g. `- [i] note`, `- [?] open question`, `- [-] deleted`,
  `- [~] deprecated`): render the box **containing that character** (not a
  checked/empty box) and make it **not clickable** (read-only glyph).
- [x] **Click rule (decided):** only `i ? - ~` are non-clickable glyphs.
  The GFM-standard ` ` / `x` / `X` stay a **clickable** checkbox toggling
  checked/unchecked. **Any other** single character defaults to a *plain*
  (empty) box that still toggles — we do not invent a new "is that your
  marker?" path for unrecognized characters.
- [x] **Model change:** `md.rs` `Block::ListItem { task: Option<bool> }` and
  `splice.rs` `tasks: Vec<bool>` (and the `[x]`/`[ ]` emit at
  `serialize_block:361-378`) must carry the *actual* marker text, not just a
  bool, so `[i]`/`[?]`/`[-]`/`[~]` round-trip verbatim.
- [x] New unit tests in `splice.rs`: round-trip each of `[ ] [x] [i] [?] [-]
  [~]`; toggling a normal box; a special marker never toggles.

### B2 — All lines editable (close the read-only gap)

- [x] Every top-level line/block in the Formatted view is editable
  (headings, paragraphs, code, **loose list items**, **nested list items**,
  blockquotes, table rows) — no more "falls back read-only" path for content
  the user can see and expect to edit.
- [x] Where a block is a *container* (loose list, blockquote, table), decide
  the editable unit: **per item/row** (recommended, matches the new
  double-click model below) vs. whole-container. Record the decision in the
  item when done. Decision: **per item/row** — a loose/nested list yields one
  sub-unit per list item, a blockquote one per non-blank quoted line, a table
  one per row (see `splice.rs` `sub_units_*` helpers).

---

## C. Edit interaction model (rework on top of B2)

Current model (`ui/block_edit.rs:269`): *single-click* a rendered block → it
becomes a `TextEdit`; commit fires **on every keystroke** (span-isolated);
`Esc` exits. The requested model below replaces this for line-level editing.

- [x] C0 — Click semantics (all decided):
  - **no line open in editing** → **single click** on a line *selects* it
    (highlights it; no editing), mirroring the current single-click
    highlighting. **Double-click** opens the editor for that line.
  - **a line is open in editing** + single click **on a different line** →
    close the open editor, commit + save it, and select (highlight) the
    newly-clicked line (it does *not* immediately open its editor — a second
    double-click does).
  - **a line is open in editing** + single click **on that same open line** →
    move the text cursor to the mouse position (egui default; does not
    re-open / re-select).
- [x] C1 — The editor is a single-line `TextEdit` that shows the **raw,
  unformatted** text of the line (the Markdown source of that block/line,
  markers and inline syntax included — *not* the marker-stripped plain text
  the current `flat_text()` path emits).
  - Consequence: for lists, `serialize_block` must re-add the list marker
    (`-*` / `1.`) on save since the edited text is the raw *line* content;
    reconcile with the existing marker-stripped `plain_text` path so the two
    don't double-mark or lose the marker.
- [x] C2 — **Up / Down arrow keys switch the active editor to the previous /
  next editable line** (decided: Up = previous line, Down = next line; they are
  *line* navigation, **not** caret movement). Moving to a new line opens its
  editor with its raw text and **focuses the caret at the end** (sensible
  default — record if we want otherwise). **Stop at the ends** (decided: Up on
  first / Down on last does nothing, no wrap). Requires every line editable
  (B2).
  - **Left / Right** are the ordinary egui caret within the open line — *no*
    special behavior needed (egui already does this). Do not hijack them for
    line switching.
- [x] C3 — On **close**, the edited line must end up persisted. Two steps:
  (a) splice the line's final text into the in-memory page body (today's
  `commit_block`, span-isolated — commit-on-keystroke already does this
  live), then (b) dispatch the **Save** to disk. Outside-click (C0) and `Esc`
  both close → both should leave a saved state. Decide + record: does close
  *always* save to disk, or only when the body changed (skip a no-op save)?
  (Default: save only when the line text actually changed.)
- [x] C4 — e2e coverage in `tests/e2e_inspection.rs` (or a new test file):
  double-click a line → type → Up/Down to the next line → type → click
  outside → assert both edits persisted to disk. (Test: `e2e_c4_edit_navigation`.)
- [x] C5 — **One source line = one edit field**, for every body line except
  frontmatter (heading / paragraph / code / tight-list item / thematic break /
  raw HTML). Each field is a **single-line** `TextEdit` showing the verbatim
  Markdown line, so markers (`#`, `-`, `**`, backticks, …) are visible and
  preserved on commit. In a mixed-content block, entering edit mode turns the
  whole block into a stack of those raw line fields; Up/Down walks source lines
  across block boundaries and Enter moves to the next line. This replaces the
  old per-block multiline fields (headings/paragraphs/code/tight lists), which
  broke the line-by-line arrow behaviour. (`splice::line_edits_in_range`.)

---

## D. Live-Home-search dispatch (done; needs the e2e)

- [x] D1 — `tick_home_search` dispatches only when the live text differs from
  `home_search_query`; the sentinel is kept after the result lands (so an idle
  frame cannot re-fire the same SQL), and both it and `home_search_pending`
  drop on leaving Home / when the text is cleared.
- [x] D2 — `fold_event` `Evt::SearchResults` ignores results whose query no
  longer matches the live text, and **never writes the result query back into
  `state.search.query`** (that rollback made Home lose typed characters). It
  only auto-opens a single-row result when
  `on_home && q_match && single && home_enter_open && !search.open`;
  `q_match` is `home_search_query == Some(query)`, so the Cmd+K overlay
  (focus-driven Enter-to-open) is not double-opened. `home_enter_open`
  (added `fix/home-autoopen-enter-gate`) is armed only by the Home field's
  Enter handler and consumed once in the fold, so typing alone never
  auto-opens and a multi-row result keeps the list visible.
- [x] D3 — **Two-sequential-search e2e:** type query A (lands N results),
  immediately type query B; assert the UI shows B's rows, that A's stale
  single-row result did *not* auto-open, and that B's single-row result
  opens only after **Enter**.
  (Reproduces the "premature auto-open / stale re-fire" regressions.)
  (Test: `e2e_d3_search_auto_open` — Phase A's multi-result query shows rows
  with no auto-open; Phase B's single-result query opens on Enter. Phases
  run in fresh GUI sessions since the reflowed results state leaves the Home
  search field unable to re-gain focus after a prior search.)

---

## E. WYSIWYG line-editing regressions (#1 / #2 / #3)

Three related read/edit-mode bugs in the Formatted view, fixed together
(same root-cause area: the read-mode click routing and the Enter path):

- [x] E1 (#1) — "can't edit a line". Root cause: in `block_edit::paint`,
  non-container splicable blocks in read mode were rich-rendered as *one*
  block with a single `line_interact` target over the block's whole rect, so
  every click resolved to the line's `first_pos` and only line 1 was
  reachable. Fix: non-container blocks now route through `paint_container`
  (like the container path already did), so each source line gets its own
  verbatim monospace label + individual click target; double-clicking line *k*
  opens line *k*.
- [x] E2 (#2) — "edit always opens row 1". Same root cause / same fix as E1:
  per-line click targets mean the clicked line is the line that opens, not the
  block's first line. (Re-verify with `e2e_c4_edit_navigation`, which doubles
  into a line and asserts the opened editor shows that line's text — the
  regression that used to land on `first_pos` regardless of the click's
  source line.)
- [x] E3 (#3) — "Enter inserts a new row of matching type". Root cause: the
  read/edit-mode Enter path in `paint_container` only retargeted to the *next
  existing* editable line (or closed) — it never created a new line. Fix: on
  Enter, if the open line's block kind has a continuation skeleton (list item,
  quote line, table row) the Edit-mode path commits the current text **plus a
  new skeleton line** (`splice::continuation_line` → `list_skeleton` /
  `quote_skeleton`): bullet `"- "` (or `"- [ ] "` for a task — new tasks are
  always *unchecked*), ordered `"{n+1}. "`, quote `">"` (depth preserved).
  Retargets the editor to the inserted line. Paragraphs / headings / code have
  no skeleton and keep the old walk-to-next / close behaviour.
  - Pure helpers `list_skeleton`, `quote_skeleton`, `continuation_line` live
    in `splice.rs` with unit tests (`list_skeleton_*`, `quote_skeleton_*`,
    `continuation_line_*`, `splice_emits_two_lines_from_a_skeleton_commit`).

- [~] E4 — e2e for E3: the stale comment in `e2e_inspection.rs` (near
  "BUG 3 (Enter = new-block split)") claims 4 `split_paragraph_*` unit tests
  cover this; those tests do **not** exist (the `split_paragraph` symbol is
  gone). Re-point that comment at the F3 helpers/tests above, and add a GUI e2e
  (open a list line, Enter, assert a new empty list line appears and the caret
  is in it) when the focus-after-retarget path is verified live.

---

## F. Definition of done (full gate, every change)

```sh
cargo build --release -p kb-gui
cargo clippy -p kb-gui --all-targets          # 0 new warnings
cargo test --release -p kb-gui                # unit + e2e_inspection
                                              # + fps_benchmark + interaction_latency
```

Land on a non-`dev`/non-`main` branch; keep the WYSIWYG unit tests green
(`splice.rs` 28 tests, `md.rs` list tests, `block_edit.rs` split-commit
tests) as items land.
