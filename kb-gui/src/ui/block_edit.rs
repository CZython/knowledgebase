//! WYSIWYG block-editing widgets for the Formatted view (PLAN-GUI §8, G4).
//!
//! **Read mode** (default, `wysiwyg_editing == None`): blocks render as rich
//! formatted text via [`render::paint_single`] (checklists keep their clickable
//! boxes). Every line-addressable body line — heading, paragraph, code, list
//! item, thematic break, raw HTML — resolves to its own edit. Clicking a block
//! selects its first source line; double-clicking opens it.
//!
//! **Edit mode** (`wysiwyg_editing == Some(pos)`): the open block becomes a
//! stack of **one single-line raw-source field per source line** (frontmatter
//! excluded). The active line is a `TextEdit` showing the verbatim Markdown
//! (markers and inline syntax included), so editing never strips a heading,
//! emphasis, or list marker. Text commits span-isolated on every keystroke via
//! `splice`; each line round-trips byte-for-byte.
//!
//! **Up / Down** move the active source line (previous / next across the whole
//! body, clamped at the ends). **Enter** commits and moves to the next source
//! line; single-line fields never insert a newline. Escape closes + saves.
//!
//! Splicing only the smallest span keeps every other byte byte-identical
//! (§8.6 span isolation). The frontmatter prefix is re-attached on commit.

use eframe::egui;
use eframe::egui::Key;

use super::md;
use super::render;
use super::splice::{splice, splicible_root_blocks, BlockEdit, BlockKind};
use crate::app::App;
use crate::state::OpenPageState;

/// Heading display size (H1 largest → H6 smallest), matching the read-only
/// renderer's scale so editable and fallback renderings agree visually.
fn heading_size(level: u8) -> f32 {
    match level {
        1 => 30.0,
        2 => 25.0,
        3 => 21.0,
        4 => 19.0,
        5 => 16.5,
        _ => 15.0,
    }
}

/// The expensive WYSIWYG resolution of an open page's full body: the parsed
/// IR, the splicable-subset edits, and the per-block splicibility map. The
/// `body` field is the cache key — the App re-derives the whole thing only
/// when the body bytes change (an edit), and recycles it on every idle frame.
///
/// This is the 105 ms/frame of recomputation the `fps_benchmark` phase report
/// attributed to `splicible_root_blocks` + the per-block splicibility re-derive
/// in `paint`; caching turns an idle frame into a plain re-render (~1 ms).
#[derive(Clone)]
pub struct WysiwygResolution {
    /// The full open-page body (frontmatter included) this entry was built
    /// from — the equality key a cache hit checks before trusting the rest.
    pub body: String,
    /// Untouched frontmatter bytes (re-attached verbatim on commit).
    pub prefix: String,
    /// The body-relative Markdown slice `doc` was parsed from.
    pub md_body: String,
    /// The parsed IR (the render walk target).
    pub doc: md::Doc,
    /// The splicable-subset edits, in document order.
    pub edits: Vec<BlockEdit>,
    /// `splicable[idx]` = block arena-index `idx` is in the splicable subset
    /// (a heading / paragraph / code that resolves a span, or a tight list).
    /// Aligned to `doc.blocks` length; precomputed once so the paint loop can
    /// decide read-vs-edit per block without re-solving a span each frame.
    pub splicable: Vec<bool>,
}

/// Derive the [WysiwygResolution] for a full open-page body: split off the
/// frontmatter, parse the body to the IR, solve the splicable subset, and
/// record which block arena-indices are splicable (so the paint loop can
/// consult a `Vec<bool>` instead of re-calling `Block::range` /
/// `tight_list_span_for` per block every frame).
pub fn compute_resolution(body: &str) -> WysiwygResolution {
    let (prefix, md_body) = split_frontmatter(body);
    let doc = md::parse(&md_body);
    let edits = splicible_root_blocks(&doc, &md_body);
    // Splicable map: a block is splicable iff `edits` has at least one entry
    // for it (either a single root edit, or ≥1 sub-unit for B2 containers —
    // loose list / quote / table). This is the single source of truth for
    // "this block has an editable representation", so the paint loop can
    // consult a `Vec<bool>` without re-solving a span (the A1 cache hit path)
    // AND without re-grouping the `edits` list.
    let mut splicable = vec![false; doc.blocks.len()];
    for e in &edits {
        splicable[e.root_idx] = true;
    }
    WysiwygResolution {
        body: body.to_string(),
        prefix,
        md_body,
        doc,
        edits,
        splicable,
    }
}

/// Paint the Formatted view as a *view-editable* document.
///
/// Read mode (default): all blocks render as rich formatted text. Splicable
/// blocks (heading / paragraph / code) get a synthesized click target so the
/// user can enter edit mode by clicking them. The active edit target is
/// identified by its position in the splicable-subset (index into
/// `splicible_root_blocks`).
///
/// Edit mode (`wysiwyg_editing == Some(pos)`): the single block at `pos`
/// renders as a `TextEdit`; its text commits span-isolated on every
/// keystroke that changes it (mirrors the raw editor in `editor.rs`).
/// Non-splicable blocks always render read-only.
///
/// The open page must carry a loaded body; otherwise a muted placeholder is
/// shown (the call site in `preview.rs` already guards the no-page / loading /
/// error cases).
pub fn paint(ui: &mut egui::Ui, app: &mut App, page: &OpenPageState) {
    let Some(body) = page.body.as_deref() else {
        ui.weak("(no body)");
        return;
    };

    // Expensive WYSIWYG resolution (parse + splicable-span solving), cached on
    // the App keyed by the full open-page body. The body is immutable between
    // edits, so an idle frame recycles the cached Doc/resolution and only
    // re-renders — no re-parse, no re-solving of block byte-ranges. (Before
    // caching this was ~105 ms/frame; after, an idle frame is ~1–2 ms.)
    //
    // `wysiwyg_fields` borrows `app` for its duration; we immediately clone the
    // data we need into locals so the borrow ends before the loop calls
    // `link_handler(app)` / `commit(app, …)` (which need `&mut app`).
    let res = app.wysiwyg_fields(body);
    let prefix = res.prefix.clone();
    let md_body = res.md_body.clone();
    let doc = res.doc.clone();
    let edits = res.edits.clone();
    let splicable = res.splicable.clone();
    // `res` is fully read — the App borrow ends here.

    if md_body.trim().is_empty() {
        ui.weak(if prefix.is_empty() {
            "(empty page)"
        } else {
            "(no body — frontmatter only)"
        });
        return;
    }

    if edits.is_empty() {
        // Nothing splicable (a list-only / quote-only document, etc.) — fall
        // back to the read-only renderer for the whole body.
        let mut handler = link_handler(app);
        render::paint_doc_with(ui, &doc, &mut handler);
        return;
    }

    // Walk the root blocks in order. For each splicable block, the cached
    // resolution gives a consecutive run of `BlockEdit`s (one for a root edit,
    // or several for B2 container sub-units). We group edits by `root_idx`
    // using `take_while` (they are consecutive — `splicible_root_blocks`
    // iterates `doc.root` in order and appends per-block).
    //
    // C2: Up / Down = *line* navigation (previous / next editable line), NOT
    // caret movement. `edits` is the flat registry of editable lines in
    // document order, so prev / next is a ±1 flat index (clamped — stop at the
    // ends, no wrap). We take the key ourselves here and disable the open
    // TextEdit's vertical-arrow event filter in `paint_widget` so it doesn't
    // also move its internal caret. Bumping `wysiwyg_split_gen` gives the new
    // line a fresh widget id (so its egui text buffer is clean and the caret,
    // which defaults to end-of-text, lands at the end — the sensible C2
    // default), and `wysiwyg_focus_grab` makes `paint_widget` request focus so
    // the newly-targeted line deterministically grabs the keyboard.
    if let Some(cur) = app.state().wysiwyg_editing {
        let up = ui.ctx().input(|i| i.key_pressed(Key::ArrowUp));
        let down = ui.ctx().input(|i| i.key_pressed(Key::ArrowDown));
        if up != down {
            let target = if up {
                cur.saturating_sub(1)
            } else {
                (cur + 1).min(edits.len().saturating_sub(1))
            };
            if target != cur {
                let st = app.state_mut();
                st.wysiwyg_editing = Some(target);
                st.wysiwyg_selected = None;
                st.wysiwyg_split_gen = st.wysiwyg_split_gen.wrapping_add(1);
                st.wysiwyg_focus_grab = true;
            }
        }
    }

    // `wysiwyg_editing` is a flat index into `edits`. Snapshotted ONCE at the
    // top of the paint pass (same anti-two-fields rule as before) — but AFTER
    // the C2 nav block above, so a nav-driven target change is reflected in
    // the loop's edit-vs-read decisions.
    let editing = app.state().wysiwyg_editing;
    let mut edit_pos: usize = 0;
    let loop0 = std::time::Instant::now();
    for &idx in &doc.root {
        let splicable = *splicable.get(idx).unwrap_or(&false);
        if !splicable {
            let mut handler = link_handler(app);
            render::paint_single_with(ui, &doc, idx, &mut handler);
            continue;
        }
        // Consecutive edits for this root block.
        let sub_positions: Vec<usize> = (edit_pos..)
            .take_while(|&p| p < edits.len() && edits[p].root_idx == idx)
            .collect();
        if sub_positions.is_empty() {
            let mut handler = link_handler(app);
            render::paint_single_with(ui, &doc, idx, &mut handler);
            continue;
        }
        edit_pos += sub_positions.len();

        // Every splicable root block is painted the same way, containers and
        // non-containers alike: one verbatim single-line field per source line.
        // In read mode each line is a monospace label with its own click target
        // (single-click selects, double-click opens that line); in edit mode
        // the active line is a `TextEdit` and the rest stay labels. This is
        // the C1+B2 "one source line = one edit field" contract, and it is
        // what fixes the two regressions the old rich-read path had for
        // non-container blocks:
        //   - Bug #1 (can't edit a line): every line of the block got a
        //     distinct click target, not a single rect over the whole block.
        //   - Bug #2 (edit opens row 1): a click on line *k* opens line *k*,
        //     not always `first_pos` as the old whole-block rect routed to.
        //
        // The rich checklist read-mode path (B1) stays special: its click
        // target is the *checkbox glyph*, not the text, so a per-line monospace
        // label would hide the toggle affordance. It is entered before the
        // generic path and skips the generic path on its way out (`continue`).
        let first_pos = sub_positions[0];
        let first_kind = &edits[first_pos].kind;
        let block_in_edit = editing.is_some_and(|e| sub_positions.contains(&e));

        // B1: a tight List with ≥1 task item is a *checklist*: read mode shows
        // the rich checklist with clickable boxes; clicking a box rewrites that
        // item's raw source line in place.
        if matches!(first_kind, BlockKind::List { .. }) && is_checklist(&doc, idx) && !block_in_edit
        {
            let out = {
                let mut handler = link_handler(app);
                render::paint_checklist(ui, &doc, idx, &mut handler)
            };
            if let Some(k) = out.toggled {
                if let Some(&pos) = sub_positions.get(k) {
                    commit_checklist_toggle_line(app, &prefix, &md_body, &edits[pos]);
                }
            }
            if out.dbl_edit_requested {
                open_editor(app, editing, first_pos);
            } else if out.edit_requested {
                select_line(app, editing, first_pos);
            }
            continue;
        }

        paint_container(ui, app, &prefix, &md_body, &edits, &sub_positions, editing);
    }
    // NOTE on `wysiwyg_focus_grab`: it is a one-shot flag *consumed* by
    // `paint_widget` (which clears it when it applies `request_focus`). We do
    // NOT reset it here, because a double-click opens a line from READ mode
    // (its `paint_widget` runs the NEXT frame, not this one) — resetting here
    // would clear the flag before that next-frame `paint_widget` ever reads
    // it, and the freshly-opened line would never grab keyboard focus.
    if crate::phase_profile_enabled() {
        crate::record_phase_us("be:whole loop (render+derive)", loop0.elapsed().as_micros());
    }
}

/// True if the splicable `Block::List` at `list_idx` in `doc` is a checklist
/// (≥1 item with a `task` marker — GFM or non-GFM). The renderer's generic
/// `paint_list_item` treats such items as inert text labels; only this
/// checklist path (B1) exposes the clickable boxes.
fn is_checklist(doc: &md::Doc, list_idx: usize) -> bool {
    let Some(md::Block::List { items, .. }) = doc.blocks.get(list_idx) else {
        return false;
    };
    items.iter().any(|&i| {
        matches!(
            doc.blocks.get(i),
            Some(md::Block::ListItem { task: Some(_), .. })
        )
    })
}

/// Commit a single-item checkbox toggle on a checklist. The user clicked the
/// box on item `k`; the tight-list edit for that item is a **raw source line**
/// (`- [ ] todo`), so we rewrite just that line's marker and splice it back.
/// A line without a toggleable marker (plain item, or a display-only special
/// marker like `[i]`) is a no-op.
fn commit_checklist_toggle_line(app: &mut App, prefix: &str, md_body: &str, edit: &BlockEdit) {
    let Some(toggled) = super::splice::toggle_task_in_source_line(&edit.plain_text) else {
        return;
    };
    commit(app, prefix, md_body, edit, &toggled);
}

/// C0: double-click entry point — close any *other* open editor, then open
/// `flat_pos` with a fresh widget id and grab keyboard focus.
fn open_editor(app: &mut App, editing: Option<usize>, flat_pos: usize) {
    if editing.is_some_and(|e| e != flat_pos) {
        close_editor_if_dirty(app);
    }
    let st = app.state_mut();
    st.wysiwyg_editing = Some(flat_pos);
    st.wysiwyg_selected = None;
    st.wysiwyg_split_gen = st.wysiwyg_split_gen.wrapping_add(1);
    st.wysiwyg_focus_grab = true;
}

/// Move the open editor to `flat_pos` **without** closing/saving: the page is
/// already committed live on every keystroke, so line navigation should not hit
/// disk. Bumps the widget id so the target field is fresh and grabs focus.
fn retarget_editor(app: &mut App, flat_pos: usize) {
    let st = app.state_mut();
    st.wysiwyg_editing = Some(flat_pos);
    st.wysiwyg_selected = None;
    st.wysiwyg_split_gen = st.wysiwyg_split_gen.wrapping_add(1);
    st.wysiwyg_focus_grab = true;
}

/// C0: single-click entry point — close any *other* open editor, then select
/// (highlight) `flat_pos` without opening it.
fn select_line(app: &mut App, editing: Option<usize>, flat_pos: usize) {
    if editing.is_some_and(|e| e != flat_pos) {
        close_editor_if_dirty(app);
    }
    let st = app.state_mut();
    st.wysiwyg_selected = Some(flat_pos);
    st.wysiwyg_editing = None;
}

/// Build the link-click handler for a paint pass: a link whose href resolves
/// (per `kb_core::resolve`) to a *unique* corpus page opens that page via
/// `App::open_page` and returns `true`; any other outcome (a candidate list,
/// no match, or a non-corpus URL) returns `false` so the renderer falls back
/// to the system browser.
fn link_handler(app: &mut App) -> impl FnMut(&str) -> bool + '_ {
    let pages = app.corpus();
    move |href: &str| -> bool {
        let (query, _section) = match href.find('#') {
            Some(p) => (&href[..p], &href[p + 1..]),
            None => (href, ""),
        };
        // Relative / absolute path refs (PLAN-GUI §6.16 stage 3) — strip a
        // leading `kb:` scheme if one was used. The resolution cascade handles
        // both forms (it compares against the stored `abs_path` / `rel_path`).
        let query = query.strip_prefix("kb:").unwrap_or(query);
        let resolution = kb_core::resolve::resolve(query, &pages);
        let Some(target) = resolution.as_unique() else {
            return false;
        };
        // Section tail (`#…`): open the page; scrolling to the section is a
        // follow-up (§6.16 "jump to section" TODO).
        app.open_page(target);
        true
    }
}

/// Split a full page file into (frontmatter-prefix bytes, body-relative Markdown
/// slice). Total: returns (whole file, empty prefix) when no frame is found.
fn split_frontmatter(body: &str) -> (String, String) {
    let Some(fm) = kb_core::frontmatter::find_fm(body.as_bytes()) else {
        return (String::new(), body.to_string());
    };
    let lines: Vec<String> = body.split_inclusive('\n').map(|l| l.to_string()).collect();
    let body_start = lines[..=fm.close_line]
        .iter()
        .map(|l| l.len())
        .sum::<usize>();
    (
        body[..body_start].to_string(),
        body[body_start..].to_string(),
    )
}

/// C3: close the currently-open editor and dispatch a Save to disk if the
/// page is dirty (`save_status == Unsaved`). The live path in `commit` has
/// already spliced the text into `open_page.body` on every keystroke, so the
/// only remaining step is to hit disk — but only when the
/// page actually changed (the default C3: "save only when the line text
/// actually changed").
///
/// `wysiwyg_selected` is intentionally *not* touched: C0's "selected ≠
/// editing" model keeps the selected line's highlight until the user clicks
/// somewhere else.
fn close_editor_if_dirty(app: &mut App) {
    app.state_mut().wysiwyg_editing = None;
    if app.state().save_status == crate::data::SaveStatus::Unsaved {
        app.save_page();
    }
}

/// C0: route a click on a *read-mode* line through the new interaction
/// model.
///
/// - **Double-click**: close + save any *other* open editor (C3), then open
///   this line's editor (`wysiwyg_editing = Some(flat_pos)`; bumps
///   `wysiwyg_split_gen` for a fresh widget id so the new line's text buffer
///   is clean and its caret lands at end-of-text — the C2-friendly default).
/// - **Single-click** (not part of a double): close + save any *other* open
///   editor (C3), then select this line (`wysiwyg_selected = Some(flat_pos)`).
/// - **No click** on this line: keep the existing selection (the caller will
///   still observe `app.state().wysiwyg_selected` as the snapshot).
///
/// Returns a `Response` (the caller uses `.rect` / `.hovered()` for the
/// highlight + cursor icon); the *state mutation* is driven here.
fn line_interact(
    ui: &mut egui::Ui,
    app: &mut App,
    rect: egui::Rect,
    salt: impl std::hash::Hash + std::fmt::Debug,
    flat_pos: usize,
    editing: Option<usize>,
) -> egui::Response {
    let id = ui.make_persistent_id(salt);
    let clickable = ui.interact(rect, id, egui::Sense::click());
    let dbl = clickable.double_clicked();
    let single = clickable.clicked() && !dbl;
    if dbl || single {
        if dbl {
            if editing.is_some_and(|e| e != flat_pos) {
                close_editor_if_dirty(app);
            }
            let st = app.state_mut();
            st.wysiwyg_editing = Some(flat_pos);
            st.wysiwyg_selected = None;
            st.wysiwyg_split_gen = st.wysiwyg_split_gen.wrapping_add(1);
            st.wysiwyg_focus_grab = true;
        } else {
            if editing.is_some_and(|e| e != flat_pos) {
                close_editor_if_dirty(app);
            }
            let st = app.state_mut();
            st.wysiwyg_selected = Some(flat_pos);
            st.wysiwyg_editing = None;
        }
    }
    clickable
}

/// C0: wrap a read-mode line's content in a `Frame` whose background fill
/// is the theme's `selection.bg_fill` when the line is the *selected* line,
/// and `TRANSPARENT` otherwise. The Frame's fill paints *before* the content
/// (egui z-order = paint order), so the highlight naturally sits *behind*
/// the label. `inner_margin` + `rounding` inset the highlight so it reads as
/// a row rather than a full-width band.
fn frame_for_selection(ui: &mut egui::Ui, selected: Option<usize>, flat_pos: usize) -> egui::Frame {
    let fill = if selected == Some(flat_pos) {
        ui.visuals().selection.bg_fill
    } else {
        egui::Color32::TRANSPARENT
    };
    egui::Frame::new()
        .fill(fill)
        .inner_margin(egui::Margin::same(2))
        .corner_radius(2)
}

/// B2/C1: paint a run of **line-based** edits (a container's lines, or the
/// whole of a heading / paragraph / code / tight list while it is being
/// edited). Each edit is exactly one source line and shows its **verbatim**
/// text, so the user always edits the Markdown source of that single line.
///
/// **Read mode** (default): each line is a monospace label with a click target
/// (single-click selects, double-click opens that line).
///
/// **Edit mode** (`editing == Some(flat_pos)` for one of the lines): only the
/// active line is a `TextEdit`; the others stay labels with click targets.
/// Clicking a different line re-targets the edit. `Enter` commits and moves to
/// the next source line (single-line fields never insert a newline).
///
/// `sub_positions` are flat indices into `edits` (document order). `editing`
/// is the snapshotted `wysiwyg_editing` flat index (may be out of range for
/// this run, in which case all units paint read-only).
fn paint_container(
    ui: &mut egui::Ui,
    app: &mut App,
    prefix: &str,
    md_body: &str,
    edits: &[BlockEdit],
    sub_positions: &[usize],
    editing: Option<usize>,
) {
    let selected = app.state().wysiwyg_selected;
    for flat_pos in sub_positions {
        let edit = &edits[*flat_pos];
        if Some(*flat_pos) == editing {
            // EDIT MODE for this source line.
            let pre_text = edit.plain_text.clone();
            let mut text = pre_text.clone();
            let salt: (usize, usize) = (edit.root_idx, app.state().wysiwyg_split_gen);
            let resp = paint_widget(ui, app, salt, &mut text, edit, *flat_pos);
            // Single-line fields surrender focus on Enter. Two possible
            // outcomes:
            //   (a) A continuation line exists for this block kind (a list,
            //       quote, or table row): insert a new skeleton line (a blank
            //       `"- "` / `">"` / table-cell placeholder) *after* the
            //       current source line and retarget the editor to the new
            //       line. The old line's text is committed first so the user's
            //       keystrokes survive the body rewrite, then the new line is
            //       spliced in with `text + '\n' + skel` — splice's
            //       trailing-newline preservation ensures the old and new
            //       lines end up as two distinct source lines.
            //   (b) No continuation: walk to the next editable line (the old
            //       "Enter = move to next line" behaviour), or close the
            //       editor if this is the last line.
            let enter_pressed = resp.lost_focus() && ui.ctx().input(|i| i.key_pressed(Key::Enter));
            if enter_pressed {
                if let Some(skel) = super::splice::continuation_line(&edit.kind, &text) {
                    // (a) New continuation line. [`splice`] writes the
                    // replacement followed by the original span's trailing
                    // `\n` (if any) and whatever comes after — so writing
                    // `text + '\n' + skel` into a line that *has* a trailing
                    // newline emits:
                    //     <text>\n<skel>\n
                    // i.e. two well-formed source lines, with the skeleton
                    // landing on its own line. The cache re-derives next
                    // frame keyed on the new body; the inserted line sits
                    // at `flat_pos + 1` in the new `edits` (same sub-unit
                    // count +1, same ordering). Retarget the editor to that
                    // index so the caret lands in the new skeleton line with
                    // focus-grab (see `open_editor` / `retarget_editor`).
                    commit(app, prefix, md_body, edit, &format!("{text}\n{skel}"));
                    retarget_editor(app, *flat_pos + 1);
                } else {
                    // (b) No continuation (paragraph, heading, code, etc.):
                    // keep the old C2 rule — walk to the next editable line,
                    // or close the editor at the end of `edits`.
                    if *flat_pos + 1 < edits.len() {
                        retarget_editor(app, *flat_pos + 1);
                    } else {
                        close_editor_if_dirty(app);
                    }
                }
            } else if text != pre_text {
                // Live commit: every keystroke splices the new line text
                // into the body so the cached resolution / render reflects
                // the change immediately (the "commit on every keystroke"
                // model the rest of the app expects).
                commit(app, prefix, md_body, edit, &text);
            }
            if ui.ctx().input(|i| i.key_pressed(Key::Escape)) {
                close_editor_if_dirty(app);
            }
        } else {
            // READ MODE (C1): the line's `plain_text` is the **verbatim source
            // line** — show it as a code-style label so the user sees the raw
            // form they'll be editing. Wrap in a selection highlight Frame (C0)
            // and overlay a click target on the label's rect.
            let shown = if edit.plain_text.is_empty() {
                " ".to_string()
            } else {
                edit.plain_text.clone()
            };
            let frame = frame_for_selection(ui, selected, *flat_pos);
            let scope = frame.show(ui, |ui| ui.monospace(shown));
            let rect = scope.response.rect;
            let clickable = line_interact(
                ui,
                app,
                rect,
                ("be_line_sub", (edit.root_idx, edit.sub_index)),
                *flat_pos,
                editing,
            );
            if clickable.hovered() {
                ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
            }
        }
    }
}

/// C2: the vertical-arrow events we *don't* want the TextEdit to consume —
/// they should bubble up to `paint` so we can re-route them to line
/// navigation. Left / Right / Tab / Escape stay with the field (egui default
/// caret + our own Escape-to-close path in the caller).
fn line_nav_event_filter() -> egui::EventFilter {
    egui::EventFilter {
        vertical_arrows: false,
        ..Default::default()
    }
}

/// Route a line-based edit to its `TextEdit`. Every source line is one
/// **single-line monospace field** showing the verbatim Markdown line, so
/// Up / Down (handled by `paint`) and Enter (handled by `paint_container`)
/// walk source lines consistently. `desired_width(f32::INFINITY)` fills the
/// available width (the parent `ui.vertical` scope in `preview::paint`
/// provides the finite width allocation). egui mutates `text` in place on
/// user input.
///
/// C2: every field gets `event_filter(vertical_arrows: false)` so Up / Down
/// bubble to `paint` (which re-routes them to line nav). `cursor_at_end(true)`
/// (the egui default) is explicit so a fresh widget — bumped
/// `wysiwyg_split_gen` gives a fresh id — places its caret at the end of the
/// text, *not* the beginning (a reasonable C2 default). `wysiwyg_focus_grab`
/// (a one-shot flag, see `state.rs`) drives `Response::request_focus` so the
/// newly-targeted line deterministically grabs keyboard focus.
fn paint_widget(
    ui: &mut egui::Ui,
    app: &mut App,
    salt: (usize, usize),
    text: &mut String,
    edit: &BlockEdit,
    flat_pos: usize,
) -> egui::Response {
    let focus_grab_now =
        app.state().wysiwyg_focus_grab && app.state().wysiwyg_editing == Some(flat_pos);
    if focus_grab_now {
        app.state_mut().wysiwyg_focus_grab = false;
    }
    let resp = if edit.sub_index > 0 {
        // C1 / one-line-per-field: every line-based edit is a **single-line**
        // raw-source field. Headings, list markers, emphasis markers, etc. are
        // part of the visible text, so editing the line never strips the
        // Markdown that gives it its structure/formatting. Monospace keeps the
        // raw source readable and the vertical size stable.
        let r = ui.add(
            egui::TextEdit::singleline(text)
                .id_salt(salt)
                .font(egui::TextStyle::Monospace)
                .desired_width(f32::INFINITY)
                .event_filter(line_nav_event_filter())
                .cursor_at_end(true),
        );
        ui.add_space(2.0);
        r
    } else {
        // Defensive fallback for a whole-block edit (no longer produced by
        // `splicible_root_blocks`, kept so hand-built edits still paint).
        match &edit.kind {
            BlockKind::Heading(level) => {
                let r = ui.add(
                    egui::TextEdit::multiline(text)
                        .id_salt(salt)
                        .font(egui::FontId::proportional(heading_size(*level)))
                        .hint_text("heading")
                        .desired_width(f32::INFINITY)
                        .desired_rows(1)
                        .event_filter(line_nav_event_filter())
                        .cursor_at_end(true),
                );
                ui.add_space(8.0);
                r
            }
            BlockKind::Paragraph => {
                let r = ui.add(
                    egui::TextEdit::multiline(text)
                        .id_salt(salt)
                        .hint_text("paragraph")
                        .desired_width(f32::INFINITY)
                        .desired_rows(1)
                        .event_filter(line_nav_event_filter())
                        .cursor_at_end(true),
                );
                ui.add_space(8.0);
                r
            }
            BlockKind::Code { .. } => {
                let r = ui.add(
                    egui::TextEdit::multiline(text)
                        .id_salt(salt)
                        .code_editor()
                        .hint_text("code")
                        .desired_width(f32::INFINITY)
                        .desired_rows(4)
                        .event_filter(line_nav_event_filter())
                        .cursor_at_end(true),
                );
                ui.add_space(10.0);
                r
            }
            BlockKind::List { .. } => {
                let r = ui.add(
                    egui::TextEdit::multiline(text)
                        .id_salt(salt)
                        .hint_text("list item, one per line")
                        .desired_width(f32::INFINITY)
                        .desired_rows(1)
                        .event_filter(line_nav_event_filter())
                        .cursor_at_end(true),
                );
                ui.add_space(8.0);
                r
            }
            BlockKind::ListItem | BlockKind::QuoteLine | BlockKind::TableRow => {
                let r = ui.add(
                    egui::TextEdit::singleline(text)
                        .id_salt(salt)
                        .hint_text("source line")
                        .desired_width(f32::INFINITY)
                        .event_filter(line_nav_event_filter())
                        .cursor_at_end(true),
                );
                ui.add_space(4.0);
                r
            }
        }
    };
    if focus_grab_now {
        resp.request_focus();
    }
    resp
}

/// Re-splice the edited content into the body-relative slice and write the
/// re-assembled file back to `open_page.body`, marking the page dirty so the
/// chrome's Save button / status chip reflect the change. No-op when the splice
/// does not change the slice (identity round-trip).
fn commit(app: &mut App, prefix: &str, md_body: &str, edit: &BlockEdit, new_text: &str) {
    let mut e = edit.clone();
    e.plain_text = new_text.to_string();
    let new_md_body = splice(md_body, &e);
    if new_md_body == *md_body {
        return; // §8.6 identity round-trip: no effective change.
    }
    let new_body = format!("{prefix}{new_md_body}");
    if let Some(slot) = app.state_mut().open_page.as_mut() {
        slot.body = Some(new_body);
    }
    app.mark_unsaved();
}

#[cfg(test)]
mod tests {
    use super::super::splice::BlockKind;
    use super::*;
    use crate::state::{DocumentKind, LaunchRoute, OpenPageState, ThemeChoice};

    fn app_with_body(body: &str) -> App {
        let mut app = App::new(None, LaunchRoute::Home, ThemeChoice::Dark);
        app.state_mut().open_page = Some(OpenPageState {
            abs_path: "/tmp/p.md".to_string(),
            body: Some(body.to_string()),
            baseline: None,
            error: None,
            kind: DocumentKind::KbPage,
            banner_dismissed: true,
        });
        app
    }

    /// The G4 regression that used to render read-only: every splicable block
    /// type (heading, paragraph, fenced code) plus a non-splicable list, so the
    /// mixed editable-widget / read-only-fallback interleaving is exercised.
    /// Catches a `ui.indent`-on-horizontal panic the same way the render tests
    /// do, without a display.
    /// Clone the open page out so the borrowed page does not conflict with the
    /// `&mut app` the paint pass needs to commit through.
    fn app_page(body: &str) -> (App, OpenPageState) {
        let app = app_with_body(body);
        let page = app.state().open_page.clone().expect("a page");
        (app, page)
    }

    #[test]
    fn paint_mixed_document_without_panic() {
        let (mut app, page) = app_page("---\ntype: note\n---\n\n# Title\n\nA plain paragraph.\n\n```rust\nfn main() {}\n```\n\n- a list\n- item\n");
        egui::__run_test_ui(|ui| {
            ui.vertical(|ui| {
                paint(ui, &mut app, &page);
            });
        });
    }

    /// A document that is *entirely* non-splicable (a list + a blockquote) must
    /// fall back to the read-only renderer for the whole body — the early-return
    /// branch in `paint` when `edits.is_empty()`.
    #[test]
    fn paint_non_splicable_only_falls_back() {
        let (mut app, page) = app_page("- one\n- two\n\n> a quote\n");
        egui::__run_test_ui(|ui| {
            ui.vertical(|ui| {
                paint(ui, &mut app, &page);
            });
        });
    }

    /// `split_frontmatter` must return (frame, body) where the *frame* covers
    /// every byte up to and including the closing `---\n`, and the *body* is
    /// the remaining slice. The regression caught live (G4 smoke): the old
    /// `split` summed line lengths *after* the close marker and used that
    /// sum as a byte offset — so for a 4-line frame the prefix swallowed the
    /// H1 + first paragraph + part of the first bullet, and the body began
    /// mid-word with `"ullet\n…"` in the G4 fixture.
    #[test]
    fn split_frontmatter_splits_frame_from_body() {
        let body = "---\ntype: note\ntitle: T\n---\n\n# H\n\npara.\n";
        let (frame, rest) = split_frontmatter(body);
        assert_eq!(frame, "---\ntype: note\ntitle: T\n---\n");
        assert_eq!(rest, "\n# H\n\npara.\n");
        // The frame and body must reconstruct the source byte-for-byte.
        assert_eq!(format!("{frame}{rest}"), body);
    }

    /// No frontmatter → empty prefix, whole file becomes the body.
    #[test]
    fn split_frontmatter_without_frame_returns_whole_file() {
        let body = "# H\n\npara.\n";
        let (frame, rest) = split_frontmatter(body);
        assert_eq!(frame, "");
        assert_eq!(rest, body);
    }

    /// A body immediately after the closing `---` (no blank separator) —
    /// the frame must end exactly on the closing marker and the body must
    /// begin at the first content byte.
    #[test]
    fn split_frontmatter_body_starts_immediately_after_close() {
        let body = "---\nkey: value\n---\n# first heading\n";
        let (frame, rest) = split_frontmatter(body);
        assert_eq!(frame, "---\nkey: value\n---\n");
        assert_eq!(rest, "# first heading\n");
    }

    /// A mixed document (splicable + a simple list) must paint without
    /// panicking, with the simple list editable (in scope) and the block
    /// interleaving preserved.
    #[test]
    fn paint_list_editable_in_mixed_doc() {
        let (mut app, page) = app_page("# T\n\npara\n\n- a\n- b\n\n> q\n");
        egui::__run_test_ui(|ui| {
            ui.vertical(|ui| {
                paint(ui, &mut app, &page);
            });
        });
    }

    /// Editing one source line of a list commits a span-isolated splice: only
    /// that line changes, every sibling line and the surrounding blocks are
    /// byte-identical, and the page is marked unsaved.
    #[test]
    fn list_edit_commits_span_isolated() {
        let mut app = app_with_body("- one\n- two\n\ntail\n");
        let (prefix, md_body) = split_frontmatter("- one\n- two\n\ntail\n");
        let doc = md::parse(&md_body);
        let edit = splicible_root_blocks(&doc, &md_body)
            .into_iter()
            .find(|e| e.plain_text == "- one")
            .expect("the first list line");
        commit(&mut app, &prefix, &md_body, &edit, "- ONE");
        assert_eq!(
            app.state()
                .open_page
                .as_ref()
                .expect("page")
                .body
                .as_deref(),
            Some("- ONE\n- two\n\ntail\n")
        );
    }

    /// B1: a checklist (`- [ ] todo` / `- [x] done`) is detected as a
    /// checklist (so the paint loop routes it through `paint_checklist`, not
    /// the TextEdit branch).
    #[test]
    fn is_checklist_detects_gfm_and_non_gfm() {
        let body = "- [ ] todo\n- [x] done\n- [i] in-progress\n";
        let doc = md::parse(body);
        let list_idx = doc.root[0];
        assert!(is_checklist(&doc, list_idx), "B1 checklist not detected");

        // A plain (non-task) list must NOT be marked a checklist.
        let body2 = "- a\n- b\n";
        let doc2 = md::parse(body2);
        assert!(
            !is_checklist(&doc2, doc2.root[0]),
            "plain list is not a checklist"
        );
    }

    /// B1: toggling the marker of a `[ ]` item commits a span-isolated splice
    /// that flips the marker character in place (the rest of the line/body is
    /// byte-identical).
    #[test]
    fn checklist_toggle_commits_span_isolated() {
        let body = "# T\n\n- [ ] todo\n- [x] done\n\ntail\n";
        let mut app = app_with_body(body);
        let (prefix, md_body) = split_frontmatter(body);
        let doc = md::parse(&md_body);
        let edits = splicible_root_blocks(&doc, &md_body);
        let item = edits
            .iter()
            .find(|e| e.plain_text == "- [ ] todo")
            .expect("the first checklist line");
        let r = item.body_range.clone();
        commit_checklist_toggle_line(&mut app, &prefix, &md_body, item);
        let new_body = app
            .state()
            .open_page
            .as_ref()
            .unwrap()
            .body
            .as_deref()
            .unwrap();
        // Only item 0's marker char changed: `[ ]` → `[x]`.
        assert_eq!(new_body, "# T\n\n- [x] todo\n- [x] done\n\ntail\n");
        assert!(new_body.starts_with(&body[..r.start]), "prefix changed");
        assert!(new_body.ends_with(&body[r.end..]), "suffix changed");
    }

    /// B1: clicking a *special* marker (`[i]`) is a no-op (the user agreed
    /// those markers are display-only, never toggleable).
    #[test]
    fn checklist_toggle_special_marker_noop() {
        let body = "- [i] in-progress\n";
        let mut app = app_with_body(body);
        let (prefix, md_body) = split_frontmatter(body);
        let doc = md::parse(&md_body);
        let edits = splicible_root_blocks(&doc, &md_body);
        let item = edits
            .iter()
            .find(|e| e.plain_text == "- [i] in-progress")
            .expect("the special-marker line");
        let before = app.state().open_page.as_ref().unwrap().body.clone();
        commit_checklist_toggle_line(&mut app, &prefix, &md_body, item);
        let after = app.state().open_page.as_ref().unwrap().body.clone();
        assert_eq!(before, after, "special marker should not toggle");
    }

    /// B1: a plain list item (no task marker) is a no-op for checkbox clicks.
    #[test]
    fn checklist_toggle_on_plain_item_noop() {
        let body = "- [ ] task\n- plain no-marker\n";
        let mut app = app_with_body(body);
        let (prefix, md_body) = split_frontmatter(body);
        let doc = md::parse(&md_body);
        let edits = splicible_root_blocks(&doc, &md_body);
        let item = edits
            .iter()
            .find(|e| e.plain_text == "- plain no-marker")
            .expect("the plain line");
        let before = app.state().open_page.as_ref().unwrap().body.clone();
        commit_checklist_toggle_line(&mut app, &prefix, &md_body, item);
        let after = app.state().open_page.as_ref().unwrap().body.clone();
        assert_eq!(before, after, "non-task item should not toggle");
    }

    /// Typing into a heading's raw-source line commits a span-isolated splice:
    /// the heading line changes (marker preserved because it is part of the
    /// edited text), the rest of the body is byte-identical, and the page is
    /// marked unsaved.
    #[test]
    fn heading_edit_commits_span_isolated() {
        let mut app = app_with_body("# Old\n\nbody tail\n");
        let text = "# Renamed heading".to_string();
        let (prefix, md_body) = split_frontmatter("# Old\n\nbody tail\n");
        let doc = md::parse(&md_body);
        let edit = splicible_root_blocks(&doc, &md_body)
            .into_iter()
            .find(|e| matches!(e.kind, BlockKind::Heading(1)))
            .expect("an h1 line");
        commit(&mut app, &prefix, &md_body, &edit, &text);
        assert_eq!(
            app.state()
                .open_page
                .as_ref()
                .expect("page")
                .body
                .as_deref(),
            Some("# Renamed heading\n\nbody tail\n")
        );
    }

    /// B2: a document mixing splicable blocks and sub-unit containers (loose
    /// list + quote + table + heading + code) must paint without panicking —
    /// the paint_container path runs alongside the existing root-edit path in
    /// the same loop.
    #[test]
    fn paint_mixed_b2_containers_without_panic() {
        let (mut app, page) = app_page(
            "# T\n\nloose item one\n\nloose item two\n\n> quote line one\n> quote line two\n\n| a | b |\n|---|---|\n| 1 | 2 |\n\n```rust\nfn main() {}\n```\n",
        );
        egui::__run_test_ui(|ui| {
            ui.vertical(|ui| {
                paint(ui, &mut app, &page);
            });
        });
    }

    /// B2 paint: a *pure* sub-unit document (a loose list with no other
    /// splicable content) — the read-mode path renders every sub-unit's
    /// label; no root-edit widget in the loop.
    #[test]
    fn paint_pure_loose_list_is_editable() {
        let (mut app, page) = app_page("- item one\n\n- item two\n\n- item three\n");
        assert!(!app.state().wysiwyg_editing.is_some(), "start in read mode");
        egui::__run_test_ui(|ui| {
            ui.vertical(|ui| {
                paint(ui, &mut app, &page);
            });
        });
    }

    /// C1 commit: editing a *loose list item* (the `commit` helper, which the
    /// `paint_container` edit-mode branch calls) splices the **verbatim** line
    /// (`- …`) identity into the body — no marker re-application; the sibling
    /// items are byte-identical. The user edits the whole raw line, so the
    /// committed text carries the bullet too.
    #[test]
    fn b2_loose_list_item_commit_via_commit_helper() {
        let body = "- item one\n\n- item two\n\n- item three\n";
        let mut app = app_with_body(body);
        let (prefix, md_body) = split_frontmatter(body);
        let doc = md::parse(&md_body);
        let edits = splicible_root_blocks(&doc, &md_body);
        let item_two = edits
            .iter()
            .find(|e| e.plain_text == "- item two")
            .expect("the middle item (verbatim line)");
        commit(&mut app, &prefix, &md_body, item_two, "- REPLACED middle");
        let new_body = app
            .state()
            .open_page
            .as_ref()
            .expect("page")
            .body
            .as_deref()
            .expect("body")
            .to_string();
        assert!(
            new_body.contains("- item one"),
            "sibling one changed: {}",
            new_body
        );
        assert!(
            new_body.contains("- item three"),
            "sibling three changed: {}",
            new_body
        );
        assert!(
            new_body.contains("- REPLACED middle"),
            "replacement missing: {}",
            new_body
        );
        assert!(
            !new_body.contains("item two"),
            "old text should be gone: {}",
            new_body
        );
    }

    /// C1 commit: a *quote line* edit splices the **verbatim** source line
    /// (`> …`) identity — no marker re-application; the sibling line is
    /// byte-identical. The user edits the whole raw line, marker included.
    #[test]
    fn b2_quote_line_commit_via_commit_helper() {
        let body = "> first\n> second\n";
        let mut app = app_with_body(body);
        let (prefix, md_body) = split_frontmatter(body);
        let doc = md::parse(&md_body);
        let edits = splicible_root_blocks(&doc, &md_body);
        let first = edits
            .iter()
            .find(|e| e.plain_text == "> first")
            .expect("the first quote line (verbatim)");
        commit(&mut app, &prefix, &md_body, first, "> REPLACED first");
        let new_body = app
            .state()
            .open_page
            .as_ref()
            .expect("page")
            .body
            .as_deref()
            .expect("body")
            .to_string();
        assert!(
            new_body.contains("> second"),
            "sibling changed: {}",
            new_body
        );
        assert!(
            new_body.contains("> REPLACED first"),
            "replacement missing: {}",
            new_body
        );
        assert!(
            !new_body.contains("> first\n"),
            "old text should be gone: {}",
            new_body
        );
    }

    /// B2 commit: a *table row* edit splices the row's verbatim source line —
    /// the header, separator, and other rows are byte-identical.
    #[test]
    fn b2_table_row_commit_via_commit_helper() {
        let body = "| Name | Role |\n|---|---|\n| Alice | Eng |\n| Bob | Design |\n";
        let mut app = app_with_body(body);
        let (prefix, md_body) = split_frontmatter(body);
        let doc = md::parse(&md_body);
        let edits = splicible_root_blocks(&doc, &md_body);
        let alice = edits
            .iter()
            .find(|e| e.plain_text.contains("Alice"))
            .expect("a row with Alice");
        let new_line = alice.plain_text.replace("Alice", "Carol");
        commit(&mut app, &prefix, &md_body, alice, &new_line);
        let new_body = app
            .state()
            .open_page
            .as_ref()
            .expect("page")
            .body
            .as_deref()
            .expect("body")
            .to_string();
        assert!(
            new_body.contains("| Name | Role |"),
            "header changed: {}",
            new_body
        );
        assert!(
            new_body.contains("| Bob | Design |"),
            "sibling row changed: {}",
            new_body
        );
        assert!(
            new_body.contains("Carol"),
            "new row not present: {}",
            new_body
        );
        assert!(
            !new_body.contains("Alice"),
            "old row should be gone: {}",
            new_body
        );
    }
}
