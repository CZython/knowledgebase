# kb-gui e2e Rust test — live development notes

This is a live working note. Update in place as the test develops. Do NOT
delete when the test passes — it records the GUI bugs we found along the way
and the protocol-level facts that any future e2e work needs.

## Test file

- Path: `kb-gui/tests/e2e_inspection.rs` (~703 lines).
- Self-skips when `EGUI_INSPECTION`-driven handshake cannot be reached, or
  when no X display can be launched (plain `ubuntu-latest` CI).
- Uses `Xvfb` on `:150`, an `EGUI_INSPECTION=127.0.0.1:<port>` handshake,
  `cargo test -p kb-gui --test e2e_inspection`.

## GUI bugs found / fixed during this development

### BUG 1 (FIXED): `Evt::Created` handler does not set `selected_page`

- File: `kb-gui/src/app.rs:1300-1306`.
- Symptom: after clicking Create, the worker sends `Cmd::OpenPage`; the
  worker then loads the page and emits `Evt::Page`. But the `Evt::Page` fold
  (app.rs:1224) checks `selected_page == Some(abs_path)` — which is `None`,
  because `Evt::Created` never called `self.open_page(&abs_path)`. The fold
  falls into the `_ =>` branch (app.rs:1237-1245), which sets `open_page =
  Some(...)` but never sets `selected_page`. Render then sees
  `selected_page == None` → paints Home. The page exists in the DB but is
  never shown.
- Fix: replace `worker.send(data::Cmd::OpenPage(abs_path));` in the
  `Evt::Created` arm with a call to `self.open_page(&abs_path)` (which sets
  both `selected_page` and `open_page`, then sends the Cmd — exactly the
  pattern the Home row at home.rs:95-97 uses).

### BUG 2 (FIXED): task lists (checklists) are splicable in WYSIWYG

- Was: `splicible_root_blocks` skipped any list item whose `task` field is
  `Some`, so a checklist rendered read-only. Consequence: WYSIWYG could not
  add / remove / toggle items.
- Fix: `BlockKind::List` now carries `tasks: Vec<bool>` (per-item checkbox
  state). `tight_list_span_for` recovers the per-item task state from each
  `Block::ListItem` and only returns `None` for genuinely *complex* lists
  (loose / nested / code), not for checklists. `serialize_block` re-emits
  `"- [ ] "` / `"- [x] "` per line from `tasks` (unchecked default for lines
  added beyond the original count). `tasks` is empty for a plain list so its
  serialization is byte-identical to the pre-checklist behaviour.
- Verified: unit tests `task_lists_roundtrip` + `list_edit_spans_isolated_
  and_appends_items` (splice.rs), and the live e2e step "Raw-seed checklist →
  switch back to WYSIWYG → click list → add item → save" (e2e_inspection.rs).

### BUG 3 (FIXED): "Enter → new line / new block" affordance in WYSIWYG

- **WYSIWYG is the PREFERRED editor; Raw is only the escape hatch.** (User
  spec, 2026-11-27.) So "add a line" / "add a block" must work in WYSIWYG —
  not be deferred to the Raw editor.
- Fix: headings render as a *multiline* `TextEdit` (so Enter inserts `\n`
  instead of losing focus); `commit_block` + `splice::split_paragraph` split
  at the first newline (before-part stays, after-part becomes a new
  paragraph), bumping `wysiwyg_split_gen` to reset the field buffer. List /
   code keep newline = new-item / new-line semantics (a multiline plain field).
  Covered by unit tests `split_paragraph_*` (splice.rs) + `list_edit_*`.

### BUG 4 (FIXED, test-side): WYSIWYG heading click hit the wrong node

- The page title appears in **four** nodes when a note is open:
  - header tab: `Label` x0~138 y0~4 (value `E2E-…`)
  - outline pane: `Label` x0~1069 y0~69 (value `1  E2E-…`) — a *numbered* row
  - Recent row: `Label`/`TextRun` x0~386 y0~776 (value `· E2E-….md`)
  - **center document heading**: `Label`+`TextRun` x0~308 y0~63 (value `E2E-…` exactly, no `1` prefix, no `.md` suffix)
- `find_node` returns the **first DFS** match, so a filter of `value.contains(title) && x0>303` grabbed the **outline-pane** row (x0~1069, value `1  E2E-…`) — non-splicable — and the click never entered edit mode.
- Fix (test-side, e2e_inspection.rs): pin the center heading by **exact** value
  (`v == title`) + `x0>303 && x1<900 && y0>45`. That uniquely selects the
  center document heading. (Exact match rejects the `1  ` outline prefix, the
  `· ….md` recent suffix, and the header tab via the y/bounds window.)
- The click pattern: a **single-batch** `ApplyEvents` (Move + down + up) works
  just as well as the 3-phase pattern here — no two-frame trick needed for a
  plain (non-modifier) click.

### BUG 5 (FIXED, test-side): Raw editor focus clicked below the viewport

- The Raw editor (`editor.rs:163-166`) uses `desired_rows(80)` + `desired_width(∞)`,
  so the `MultilineTextInput` rect is **~1214px tall** (bounds y0~76, y1~1290)
  even though the viewport is only 800px tall. Clicking `y1-10` ≈ y1280 is
  **outside the window** → the focus click missed → the caret never moved →
  the typed marker was dropped.
- Fix (test-side): click the **visible top region** (`y0+20`) to focus, then
  `Ctrl+End` to move the caret to document end, then type. Verified: `RAW-RUST-MRK`
  persisted to disk.

## Baseline state

- **The e2e test PASSES**: `cargo test -p kb-gui --test e2e_inspection -- --nocapture`
  → `1 passed; 0 failed` (~260s; it is now longer because it also drives the
  BUG-2 checklist round-trip). Verified flow: seed → GUI → Create dialog →
  type title → Create → auto-open (BUG 1) → **click center heading → WYSIWYG
  edit mode → type marker1 → Ctrl+S → marker1 on disk** → **Raw: Ctrl+E →
  Ctrl+End → seed a checklist (`- [ ]` / `- [x]`) → Ctrl+S → on disk** →
  **WYSIWYG: Ctrl+E back → click a checklist item → add a new item → Ctrl+S →
  the new item on disk (BUG 2)** → **Raw: Ctrl+E → Ctrl+End → type marker2 →
  Ctrl+S → marker2 on disk**.
- **GUI child stderr is drained** (e2e_inspection.rs `spawn_gui`): the child's
  stdout/stderr are now `Stdio::null()` (not `piped()`-and-never-read), so the
  pipe buffer can't fill and block the GUI mid-test. The error-deadline branch
  no longer peeks `child.stderr` (there's no reader to hang on).
- **111 unit tests pass** (`splice::tests`, `block_edit::tests`, `render::tests`,
  `data::tests`, `md::tests`, …) + **0 clippy warnings** (`cargo clippy -p kb-gui
  --all-targets`).
- **Headless CI self-skip verified**: with `DISPLAY` unset the test finishes
  ~2s and reports `ok` (no X display → handshake unreachable → soft skip).

## Protocol / mechanics facts (for the e2e harness)

### egui_inspection wire protocol

- Handshake: 8 bytes = `b"eins"` + `u32 BE PROTOCOL_VERSION` (version = 1).
- Frame: 1-byte tag + N bytes bincode payload (length not encoded separately,
  because egui_inspection uses a fixed message-size bound).
- `Client::apply_events(events)` injects a batch of `egui::Event`s in the
  next frame. `Client::request_tree()` returns the current
  `egui::accesskit::TreeUpdate`.
- `Client::screenshot()` returns a PNG byte stream (used for `--nocapture`
  diagnostics).

### Shortcut delivery (CRITICAL)

- `i.modifiers` at paint time reflects the **last** `ModifiersChanged` event
  in the frame batch. Sending `[mods-down, key, key-up, mods-up]` in one
  `ApplyEvents` batch means the mods are cleared before the app reads them,
  so `ctrl_or_cmd(...)` is `false` and the shortcut is silently dropped.
- The test's `Client::shortcut(key, shift)` method (e2e_inspection.rs)
  sends the correct two-frame pattern:
  - Frame A: `ModifiersChanged(ctrl)`, `Key{ key, pressed: true }`,
    `Key{ key, pressed: false }` → `settle(16)` (one frame render).
  - Frame B: `ModifiersChanged(none)`.
- Verified working: `Key::S`, `Key::E`, `Key::N`, `Key::R`, `Key::K`,
  `Key::F` (with or without shift).

### WYSIWYG rendering (Formatted view)

- **Read mode** — each splicable block is a `Label` (role `Label`) or
  `TextRun` (role `TextRun`) with the block's *plain* text as `value`.
  A click on the block rect (`ui.interact` with `Sense::click`,
  block_edit.rs:157-163) enters edit mode for that block.
- **Edit mode** — the block is a `TextEdit`. Headings are `multiline`
  (`MultilineTextInput` role; BUG 3 made them multiline so Enter inserts a
  `\n` and splits instead of losing focus). Paragraphs are `multiline` with
  `desired_rows(1)`. Code fences are `multiline` with `desired_rows(4)`.
  Lists (plain *and* checklists, BUG 2) are `multiline` — one plain-text
  item per line, no checkbox glyph in the field (checkbox state comes from
  the IR `tasks` and is re-emitted by `serialize_block` on commit).
- **Read-mode list/checklist rendering** (render.rs `paint_list_item`):
  each item is a `horizontal_wrapped` row — first a **weak `Label`** with
  the marker glyph (`☑` checked / `☐` unchecked / `• ` / `N. `), then the
  inline row (`Label`/`TextRun` carrying the item text). So to locate a
  checklist item node from the test, match on `Label`/`TextRun` whose
  `value` contains the item text (the glyph is a separate weak `Label`).
- Edit-mode fields DO use `id_salt` — `paint_widget` salts each `TextEdit`
  with `(block_idx, wysiwyg_split_gen)` (block_edit.rs), and a split bumps
  `wysiwyg_split_gen` so the field's `id` changes → egui gives it a fresh
  buffer (so a just-consumed `\n` is not re-inserted). To drive a specific
  field from the test, match on `role == TextInput`/`MultilineTextInput` +
  its `value()` content (the salt is internal to the app).
- Splice semantics (`kb-gui/src/ui/splice.rs`):
  - **Identity round-trip**: splicing a block back with its *own* plain
    content is a no-op on the body.
  - **Span isolation**: editing one block never touches bytes outside its
    `body_range`. So a WYSIWYG edit is safe to assert on disk by reading
    the file and comparing the *specific region* the user edited.
  - Inline markers (`**bold**`, `*em*`, `` `code` ``, `[link](url)`,
    `~~strike~~`) are *stripped* from `plain_text` for the read view.
    Typing *raw* markdown markers in the field (e.g. `[link](url)`)
    *does* survive — `serialize_block` returns the field content verbatim
    for a paragraph, so on the next re-parse the paragraph's inlines
    include the link. This is how to add a link from WYSIWYG.
   - A newline in a **heading / paragraph** field = BLOCK SPLIT (BUG 3):
     `commit_block` → `split_paragraph` keeps the before-part in the block
     and makes the after-part a NEW paragraph (so it is *not* a soft break).
     A newline in a **list / code** field = a new item / new line within the
     block (the multiline field's natural semantics).
- Frontmatter is re-attached verbatim on commit (block_edit.rs:53, 253).
  The `commit` helper splits the body at the FM frame, splices the
  body-relative slice, and re-prepends the frame bytes.

### Raw editor

- `editor.rs` uses `egui::TextEdit::multiline` with `desired_rows(...)`.
  The role is `MultilineTextInput` (`egui_accesskit::Role::MultilineTextInput`).
- Cursor navigation via `egui::Key::End` (move to end of line) and
  `egui::Key::Ctrl+End` (move to end of document). The test should use
  `c.shortcut(egui::Key::End, true)` for "move to document end".
- Word wrap: egui's `TextEdit::multiline` does not word-wrap by default
  (the `wrap` flag is off). Long lines extend past the right edge and are
  *visually clipped*. To assert line numbering in the test, the test should
  read the file on disk and count newlines (not the GUI layout).
- To verify word-wrap *rendering* from the test, the test should compare
  the `MultilineTextInput` node's `bounds().width()` (the widget width is
  the *available* width, not the *content* width). egui does not expose
  the content width via accesskit — but a **visual** check is possible via
  `Client::screenshot()` and pixel comparison, or by reading the on-disk
  text and asserting the *source* contains the wrapped lines.

### `Save` path

- `mark_unsaved` (app.rs:586-593): sets `save_status = Unsaved`.
- `save_page` (app.rs:599-634): dispatches `Cmd::Save { abs_path,
  expected_disk, new_bytes, force }` to the worker. `save_status` is
  set to `Saving` on dispatch and `Saved` on `Evt::Saved` arrival
  (app.rs:1256 fold handler — need to verify it sets it; grep shows the
  `Evt::Saved { abs_path }` arm at app.rs:1256).
- The worker does conflict guard → atomic write → single-page reindex.
  The reindex emits `Evt::Corpus` again, which the `Corpus` fold handler
  (app.rs:1133-1188) reconciles the selection. **After this reconciliation,
  if the open page is still in the corpus, `open_page` is preserved**
  (app.rs:1145-1163) — so a `Save` does NOT close the open page. Good.
- `save_status == Saved` after a successful save is the test's
  "save reached disk" signal. The test should wait for this *and*
  read the file from disk to verify the bytes.

### `Create new page…` flow

- Dialog in `ui/create.rs`. Title field: `TextEdit::singleline` with
  `id_salt("kb.create.title")` (create.rs:78 — need to confirm the id_salt
  string). First `TextInput` in the dialog DFS is the title.
- "Create" button is **disabled** when `create_title` is empty:
  `add_enabled(!app.state().create_title.trim().is_empty(), ...)`
  (create.rs:104-108). So the test must type the title *first*, then
  click Create.
- Dialog title field: the test must scope the field search to the dialog
  subtree (the Home screen also has a `TextInput` search box at x≈308).
- On submit, the worker scaffolds + writes + indexes the file and answers
  with `Evt::Created` (or `Evt::Warn` on failure). The `Created` handler
  auto-opens the page (BUG 1 above, now fixed).

### `--page` launch route (proven)

- `route_from_arg` (main.rs:62-73): `--page <file>` → `LaunchRoute::OpenFile`.
- `apply_launch_route` (app.rs — called from the `Evt::Corpus` fold at
  app.rs:1188): fires *after* the corpus is loaded, so the page list is in
  `state.pages`. The route then opens the page via `self.open_page(&abs)`.
- This path **bypasses** the Home screen and the auto-open bug entirely.
  So for a more deterministic test, the test can seed the corpus with the
  page (using `kb_db::Db::open` + `add_root` + `refresh`), then launch the
  GUI with `--page <abs_path>` and the page opens directly. No Create
  dialog, no Recent-row click, no BUG-1 auto-open race.

## Current test flow (before the planned WYSIWYG/Raw expansion)

1. **Seed** — create a corpus directory under `/tmp/opencode/kb-e2e-<pid>/corpus/`,
   add a page with `type: wiki` frontmatter (gating field for indexing),
   run `db.add_root` + `db.refresh` (verify `summary.indexed >= 1`).
2. **Launch GUI** — `EGUI_INSPECTION=127.0.0.1:<free_port> DISPLAY=:150
   cargo run -p kb-gui --release -- --db <db> --page <seed_page>`.
   Use `--page` so the seed page opens reliably (bypasses BUG 1 for the
   WYSIWYG/Raw test steps).
3. **Handshake** — TCP connect, read 8-byte handshake, request a tree.
4. **Wait for first paint** — the window must exist and a tree must return.
5. **Create a NEW page** (this exercises the Create dialog → `Evt::Created`
   → auto-open path — BUG 1):
   a. Click the "Create new page…" button (Home, home.rs:54).
   b. Wait for the dialog. Scope field search to the dialog subtree.
   c. Find the title `TextInput` (first `TextInput` in DFS).
   d. Type `E2E-Rust-<pid>`. Verify the field's `value()` contains the title.
   e. Click "Create" (now enabled).
   f. Wait for `Evt::Created` → auto-open (fixed by BUG 1) to render.
6. **WYSIWYG** (Formatted view) on the newly-opened page:
   a. (TODO) Create a new paragraph block to separate the heading from the body.
   b. (TODO) Remove a checklist line.
   c. (TODO) Add a new checklist line.
   d. (TODO) Add a link.
   e. Save (Ctrl+S) and verify on disk.
7. **Raw** (switch to Raw via Ctrl+E or the Raw button):
   a. (TODO) Add a very long line + many lines; verify line numbering and
      word wrap in the GUI.
   b. Save (Ctrl+S) and verify on disk.

## Known pitfalls

1. **`wait_for_tree` timeout**: the default 30s is generous but the test
   runs ~130s total. Each `settle(16)` is one 16 ms sleep. The test is CPU-bound
   on frame pumping — a slow machine (CI) may need the settles lengthened.
2. **Stale LSP diagnostics**: the file reports `ERROR [44:20]` and
   `ERROR [689:31]` on every edit even when the file is shorter. The LSP is
   caching a prior, longer version. Ignore; trust `cargo build`.
3. **Xvfb window size**: the eframe viewport is 1200×800 (main.rs:126) but
   the Xvfb screen is 1280×800 (e2e_inspection.rs:77). The 80 px margin is
   the window decorations. The Recent row is at y≈808 in the test's tree
   dump — *below* the 800 px viewport. So a `click_at` on that row *misses*
   (the hit-test fails because the rect is outside the window). **Use a
   larger Xvfb** (e.g., `1280x1024x24`) OR use `--page` to skip the Recent
   row entirely. Recommended: use `--page` for the WYSIWYG/Raw test and keep
   the Xvfb at 1280×1024 to be safe.
4. **`Client::shortcut`** is the **only** way to send a modifier key. Do
   NOT send a `ModifiersChanged` event in the same batch as the key.
5. **`type: wiki` frontmatter** (or `note` / `label`) is required for the
   page to be indexed. A page *without* a `type:` line is skipped by
   `refresh` (kb-db/src/refresh.rs) and never appears in `state.pages`.
6. **`Db::open` does not auto-migrate**. Call `db.migrate()` before
   `add_root` / `refresh` in the test's seed step.

## Next concrete steps (in order) — resolved plan

1. ✅ **BUG 1 fixed** (app.rs:1300): `Evt::Created` now calls
   `self.open_page(&abs_path)` so `selected_page` is set and the created
   page actually renders (verified: "page open in Formatted view").
2. ✅ **Heading-target scoping fixed**: `find_node` returns the FIRST DFS
   match — the header *tab* (x0~138) wins over the center document heading
   (x0~308). The test now scopes to `bounds.x0 > 303` + below the 45px
   chrome so it clicks the *splicable* center-pane heading. (This is why the
   3-phase click "worked" but did nothing — it hit the non-splicable tab.)
3. **Xvfb → 1280×1024** (e2e_inspection.rs:77) — headroom so the Recent row
   (y≈808) and tall docs are inside the viewport.
 4. ✅ **BUG 3 implemented** — WYSIWYG Enter→new-block: `splice::split_
    paragraph` + `commit_block` (block_edit.rs) split at the first `\n`;
    headings are a multiline `TextEdit`; list/code keep new-item / new-line
    semantics. Unit tests `split_paragraph_*`.
 5. ✅ **BUG 2 implemented** — checklists splicable: `BlockKind::List {
    tasks }` + `tight_list_span_for` recovers per-item state + `serialize_
    block` re-emits `- [ ]` / `- [x]`. Unit tests `task_lists_roundtrip`.
 6. ✅ **Link resolution** — `render::paint_inline_row` splits top-level
    links into clickable `ui.link`; `block_edit::link_handler` resolves
    `kb:` / corpus targets via `kb_core::resolve` and opens the page (or
    falls back to the system browser). Wikilinks are pre-passed through
    `md::rewrite_wikilinks` before pulldown. Unit tests `md::tests` +
    `render::tests`.
 7. ✅ **e2e checklist step** — drives the full BUG-2 round-trip live:
    Raw-seed a checklist → WYSIWYG click → add item → save → assert on disk
    (see "Test flow (current)").
 8. ✅ **Re-run** `cargo test -p kb-gui --test e2e_inspection -- --nocapture`
    → PASS (workspace `cargo test --workspace` still self-skips on headless
    CI). Remaining e2e TODOs: (a) Enter-in-heading → new paragraph block,
    (b) *remove* a checklist item (edit still add-only), (c) link click → open.

## Test flow (current — WYSIWYG-preferred, Raw only to seed/append)

1. **Seed** — `corpus/seed.md` with `type: wiki`; `db.migrate` + `add_root`
   + `refresh`; assert `summary.indexed >= 1`.
2. **Launch** — `EGUI_INSPECTION=127.0.0.1:<port> DISPLAY=:150 kb-gui --db
   <db>` (no `--page`; we'll create fresh); child stdout/stderr = `Stdio::null()`.
3. **Create** — Ctrl+N → dialog → type title → Create. Verify file on disk.
   Wait auto-open (BUG 1) to render Formatted.
4. **WYSIWYG** (Formatted) on the created page — click center heading →
   `TextInput` → type marker1 → Ctrl+S → assert marker1 on disk.
5. **Checklist round-trip (BUG 2)** — Raw (Ctrl+E) → Ctrl+End → seed
   `- [ ] item-one` / `- [x] item-two` → Ctrl+S → assert seeded on disk.
   Back to WYSIWYG (Ctrl+E) → click a checklist item (read-mode marker +
   text) → `TextInput` (multiline) → move to end → add `item-three` on a new
   line → Ctrl+S → assert `item-three` on disk. This proves checklists are
   splicable (were read-only before BUG 2).
6. **Raw (append)** — Ctrl+E → `MultilineTextInput` → Ctrl+End → append a
   long marker2 → Ctrl+S → assert marker2 on disk.
7. Final disk assertions: marker1 + checklist item-three + marker2 all present.

*(Still TODO in the e2e, covered only by unit tests: Enter-in-heading → new
paragraph block; removing a checklist item; clicking a rendered link to open.)*

## WYSIWYG design spec (from user, 2026-11-27)

- **Enter = new line / new block throughout WYSIWYG edit mode.** Raw mode is
  ONLY the escape-hatch fallback (used if a WYSIWYG edit fails due to a bug),
  never the preferred path.
- **List-aware Enter continuation** (extensible):
  - `1. prev line` + Enter → new line prefilled `2.` (ordered auto-increments).
  - `- prev line` + Enter → new line prefilled `- ` (unordered reuses bullet).
  - Indentation must be preserved (nested lists keep their depth).
  - Checklists must work too (`- [ ] item` + Enter → `- [ ] ` new unchecked item).
- **Links**: use the *already-existing* kb-core link system. Resolve the link
  text; render it **clickable if (and only if) the target resolves** to a page.
  (Existing link syntax: `[[slug]]`, `[[type:slug]]`, `[ /path.md ]`,
  `[ label ]( [ title ] )`, etc. — see the `kb` MCP link-syntax notes and
  kb-core/src/links.rs.)
- *(Test coverage for each of these lives in the "Test flow" + "Next concrete
  steps" sections above; don't duplicate it here.)*

## Open design questions (resolved)

- [RESOLVED] "Create a new block" belongs in WYSIWYG (not Raw). Enter creates
  a new block; Raw is the fallback.
- [RESOLVED] "Add a link": reuse kb-core; clickable iff the target resolves.

## File map (quick reference)

| File | Purpose |
|------|---------|
| `kb-gui/tests/e2e_inspection.rs` | The test. |
| `kb-gui/src/app.rs` | App state, event fold, save/create/open flows. |
| `kb-gui/src/ui/block_edit.rs` | WYSIWYG form: paint + commit. |
| `kb-gui/src/ui/splice.rs` | WYSIWYG splice (splicable blocks, serialize, splice). |
| `kb-gui/src/ui/editor.rs` | Raw editor (`MultilineTextInput`). |
| `kb-gui/src/ui/create.rs` | Create-dialog (title field, Create button). |
| `kb-gui/src/ui/home.rs` | Home screen (search, action row, Recent list). |
| `kb-gui/src/ui/md.rs` | Markdown parser (`Block::ListItem { task, ... }`). |
| `kb-gui/src/ui/render.rs` | Read-only WYSIWYG renderer (heading, paragraph, link, list, code). |
| `kb-gui/src/data/mod.rs` | DB worker loop, `Cmd`/`Evt` channels. |
| `kb-gui/src/main.rs` | argv routing, eframe launch, `EGUI_INSPECTION` attach. |
| `kb-db/src/lib.rs` | `Db::open` / `migrate` / `add_root`. |
| `kb-db/src/refresh.rs` | `refresh` (the `type:` gating field). |
| `kb-core/src/frontmatter.rs` | Frontmatter parse (the `type` field). |
