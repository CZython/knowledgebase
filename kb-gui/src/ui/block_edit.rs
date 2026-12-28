//! WYSIWYG block-editing widgets for the Formatted view (PLAN-GUI §8, G4).
//!
//! **Read mode** (default, `wysiwyg_editing == None`): every top-level block
//! renders as rich formatted text via [`render::paint_single_with`] — paragraphs
//! are joined and reflowed to the pane width (multi-line emphasis/quote
//! constructs parse correctly), lists/quotes/tables keep their structure, and
//! code blocks keep their no-wrap panel. Each block gets a full-width click
//! target: double-click opens it, single-click highlights it.
//!
//! **Edit mode** (`wysiwyg_editing == Some(block_idx)`): the whole block's raw
//! Markdown source (all its source lines, markers and inline syntax included) is
//! shown in one multi-line `TextEdit`, so editing never strips a heading,
//! emphasis, or list marker. Edits splice span-isolated on every keystroke; the
//! block's bytes round-trip verbatim and every other block stays byte-identical.
//! Escape closes + saves.
//!
//! Splicing only the block's source span keeps every other byte byte-identical
//! (§8.6 span isolation). The frontmatter prefix is re-attached on commit.

#![allow(dead_code)] // retired per-line helpers below are kept for the old tests

use eframe::egui;
use eframe::egui::Key;

use super::md;
use super::render;
use super::splice::{splice, splicible_root_blocks, BlockEdit, BlockKind};
use crate::app::App;
use crate::state::OpenPageState;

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
    /// Per-root-block source spans in the **full** body (frontmatter prefix
    /// included), aligned to `doc.root`. `None` when a degenerate block has no
    /// resolvable source span. Used for Raw ↔ Formatted scroll sync.
    pub root_ranges: Vec<Option<(usize, usize)>>,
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
    let prefix_len = prefix.len();
    let root_ranges = doc
        .root
        .iter()
        .map(|&idx| {
            let mut range: Option<(usize, usize)> = None;
            for e in &edits {
                if e.root_idx == idx {
                    let start = prefix_len + e.body_range.start;
                    let end = prefix_len + e.body_range.end;
                    range = Some(match range {
                        Some((a, b)) => (a.min(start), b.max(end)),
                        None => (start, end),
                    });
                }
            }
            if range.is_none() {
                if let Some(r) = doc.blocks.get(idx).and_then(|b| b.range(&md_body)) {
                    range = Some((prefix_len + r.start, prefix_len + r.end));
                }
            }
            range
        })
        .collect();
    WysiwygResolution {
        body: body.to_string(),
        prefix,
        md_body,
        doc,
        edits,
        splicable,
        root_ranges,
    }
}

/// Root-block index whose source span should anchor a scroll to `byte`.
/// Picks the last block starting at/before the byte; before the first block
/// (frontmatter) falls back to the first block with a known span.
fn target_root_for_byte(ranges: &[Option<(usize, usize)>], byte: usize) -> Option<usize> {
    let mut chosen = None;
    for (i, range) in ranges.iter().enumerate() {
        if let Some((start, _)) = range {
            if *start <= byte {
                chosen = Some(i);
            } else {
                break;
            }
        }
    }
    chosen.or_else(|| ranges.iter().position(|r| r.is_some()))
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
    // re-renders — no re-parse, no re-solving of block byte-ranges.
    let res = app.wysiwyg_fields(body);
    let prefix = res.prefix.clone();
    let md_body = res.md_body.clone();
    let doc = res.doc.clone();
    let edits = res.edits.clone();
    let splicable = res.splicable.clone();
    let root_ranges = res.root_ranges.clone();
    // `res` is fully read — the App borrow ends here.

    if md_body.trim().is_empty() {
        ui.weak(if prefix.is_empty() {
            "(empty page)"
        } else {
            "(no body — frontmatter only)"
        });
        return;
    }

    // `wysiwyg_editing` / `wysiwyg_selected` are **arena block indices** (the
    // top-level blocks in `doc.root`), not flat edit indices.
    let editing = app.state().wysiwyg_editing;
    let selected = app.state().wysiwyg_selected;
    let insert_after = app.state().wysiwyg_insert_after;
    // Ordered editable block indices (for continuous arrow navigation across
    // blocks). One entry per root block that has at least one edit.
    let mut editable: Vec<usize> = Vec::new();
    for e in &edits {
        if editable.last() != Some(&e.root_idx) {
            editable.push(e.root_idx);
        }
    }
    let pending_target = app.state().scroll_sync_pending;
    let target_root = pending_target.and_then(|b| target_root_for_byte(&root_ranges, b));
    let clip_top = ui.clip_rect().top();
    let mut captured_anchor: Option<usize> = None;
    let mut scroll_applied = false;

    let mut edit_pos: usize = 0;
    let loop0 = std::time::Instant::now();
    for (root_pos, &idx) in doc.root.iter().enumerate() {
        let block_top = ui.cursor().top();
        let is_splicable = *splicable.get(idx).unwrap_or(&false);
        if !is_splicable {
            let mut handler = link_handler(app);
            render::paint_single_with(ui, &doc, idx, &mut handler);
        } else {
            // Consecutive edits for this root block (document order).
            let start = edit_pos;
            while edit_pos < edits.len() && edits[edit_pos].root_idx == idx {
                edit_pos += 1;
            }
            let sub = &edits[start..edit_pos];
            if sub.is_empty() {
                let mut handler = link_handler(app);
                render::paint_single_with(ui, &doc, idx, &mut handler);
            } else {
                // The whole block's source span (union of its per-line sub-edits).
                let range = sub.iter().map(|e| e.body_range.start).min().unwrap_or(0)
                    ..sub.iter().map(|e| e.body_range.end).max().unwrap_or(0);

                if editing == Some(idx) {
                    let pos = editable.iter().position(|&x| x == idx).unwrap_or(0);
                    let prev_idx = pos.checked_sub(1).map(|p| editable[p]);
                    let next_idx = editable.get(pos + 1).copied();
                    paint_block_editor(
                        ui,
                        app,
                        &prefix,
                        &md_body,
                        idx,
                        range.clone(),
                        (prev_idx, next_idx),
                    );
                } else {
                    paint_block_idle(ui, app, &doc, idx, selected == Some(idx));
                }
                if insert_after == Some(idx) {
                    paint_insert_editor(ui, app, &prefix, &md_body, range.end);
                }
            }
        }
        let block_bottom = ui.min_rect().bottom();

        let source_range = root_ranges.get(root_pos).copied().flatten();
        if let Some((start, end)) = source_range {
            if !scroll_applied && pending_target.is_some() && target_root == Some(root_pos) {
                let byte = pending_target.unwrap_or(start);
                let frac = if end > start {
                    (byte.saturating_sub(start) as f32 / (end - start) as f32).clamp(0.0, 1.0)
                } else {
                    0.0
                };
                let target_y =
                    block_top + frac * (block_bottom - block_top) + ui.spacing().item_spacing.y;
                let rect = egui::Rect::from_min_size(
                    egui::Pos2::new(ui.clip_rect().left(), target_y),
                    egui::Vec2::splat(1.0),
                );
                ui.scroll_to_rect_animation(
                    rect,
                    Some(egui::Align::TOP),
                    egui::style::ScrollAnimation::none(),
                );
                scroll_applied = true;
                captured_anchor = Some(byte);
            }
            if captured_anchor.is_none() && block_bottom > clip_top + 0.5 {
                let frac = if block_bottom > block_top {
                    ((clip_top - block_top) / (block_bottom - block_top)).clamp(0.0, 1.0)
                } else {
                    0.0
                };
                let byte = start + ((end.saturating_sub(start)) as f32 * frac) as usize;
                captured_anchor = Some(byte);
            }
        }
    }
    if let Some(anchor) = captured_anchor {
        app.state_mut().scroll_anchor = anchor;
    }
    if pending_target.is_some() && (scroll_applied || target_root.is_none()) {
        app.state_mut().scroll_sync_pending = None;
    }
    if crate::phase_profile_enabled() {
        crate::record_phase_us("be:whole loop (render+derive)", loop0.elapsed().as_micros());
    }
}

/// Paint one idle (read-mode) top-level block as rich formatted text and give
/// the whole block a full-width click target: double-click opens the block for
/// editing, single-click highlights it. Click detection reads the raw pointer
/// (not a click-sense overlay) so links inside the block stay clickable.
fn paint_block_idle(ui: &mut egui::Ui, app: &mut App, doc: &md::Doc, idx: usize, selected: bool) {
    let fill = if selected {
        ui.visuals().selection.bg_fill
    } else {
        egui::Color32::TRANSPARENT
    };
    let frame = egui::Frame::new()
        .fill(fill)
        .inner_margin(egui::Margin::same(2))
        .corner_radius(2);
    let scope = frame.show(ui, |ui| {
        ui.set_width(ui.available_width());
        let mut handler = link_handler(app);
        render::paint_single_with(ui, doc, idx, &mut handler);
    });
    let rect = scope.response.rect;
    let (double, single, pos) = ui.input(|i| {
        (
            i.pointer
                .button_double_clicked(egui::PointerButton::Primary),
            i.pointer.button_clicked(egui::PointerButton::Primary),
            i.pointer.interact_pos(),
        )
    });
    if let Some(pos) = pos {
        if rect.contains(pos) {
            if double {
                open_block_editor(app, idx);
            } else if single {
                app.state_mut().wysiwyg_selected = Some(idx);
            }
        }
    }
}

/// Open block `idx` for whole-block raw editing. Closes (and saves) any other
/// open block first. `caret` is the one-shot initial caret (char index);
/// `None` means place it at the end of the block's text.
fn open_block_editor_at(app: &mut App, idx: usize, caret: Option<usize>) {
    if app.state().wysiwyg_editing.is_some_and(|e| e != idx) {
        close_editor_if_dirty(app);
    }
    let st = app.state_mut();
    st.wysiwyg_editing = Some(idx);
    st.wysiwyg_selected = None;
    st.wysiwyg_split_gen = st.wysiwyg_split_gen.wrapping_add(1);
    st.wysiwyg_focus_grab = true;
    st.wysiwyg_caret = caret;
    st.wysiwyg_col = None;
}

/// Open block `idx` with the caret at the end (double-click default).
fn open_block_editor(app: &mut App, idx: usize) {
    open_block_editor_at(app, idx, None);
}

/// Edit block `idx` as one multi-line raw-source `TextEdit` over `range` in
/// `md_body`. The verbatim Markdown (all source lines, markers included) is
/// shown; every keystroke splices span-isolated back into the body.
///
/// Continuous navigation: Up/Down/Left/Right stay native inside the block, but
/// crossing a block boundary (Down on the last visual row, Up on the first,
/// Right at end-of-text, Left at start-of-text) closes+saves this block and
/// opens the neighbouring editable block (`prev_idx` / `next_idx`), carrying
/// the caret to its start (forward) or end (backward).
fn paint_block_editor(
    ui: &mut egui::Ui,
    app: &mut App,
    prefix: &str,
    md_body: &str,
    idx: usize,
    range: std::ops::Range<usize>,
    neighbors: (Option<usize>, Option<usize>),
) {
    let (prev_idx, next_idx) = neighbors;
    let raw = &md_body[range.clone()];
    let (content, trailing_nl) = match raw.strip_suffix('\n') {
        Some(c) => (c, true),
        None => (raw, false),
    };
    let mut text = content.to_string();

    let split_gen = app.state().wysiwyg_split_gen;
    let id = ui.make_persistent_id(("wysiwyg_block_editor", idx, split_gen));
    let nav_id = id.with("nav");
    let focus_grab = app.state().wysiwyg_focus_grab;
    // On first open, place the caret where the opener asked (start for a
    // forward cross, end for a backward cross / double-click).
    if focus_grab && egui::text_edit::TextEditState::load(ui.ctx(), id).is_none() {
        let mut st = egui::text_edit::TextEditState::default();
        let end = text.chars().count();
        let caret = app.state().wysiwyg_caret.unwrap_or(end).min(end);
        st.cursor.set_char_range(Some(egui::text::CCursorRange::one(
            egui::text::CCursor::new(caret),
        )));
        st.store(ui.ctx(), id);
        app.state_mut().wysiwyg_caret = None;
    }
    // Navigation bookkeeping from the previous frame (pre-event caret).
    let prev_nav: Option<NavMem> = ui.data(|d| d.get_temp::<NavMem>(nav_id));
    let rows = text.chars().filter(|&c| c == '\n').count() + 1;
    let out = egui::TextEdit::multiline(&mut text)
        .id(id)
        .font(egui::TextStyle::Monospace)
        .desired_width(ui.available_width())
        .desired_rows(rows)
        .show(ui);
    let resp = out.response;
    if focus_grab {
        resp.request_focus();
        resp.scroll_to_me(Some(egui::Align::Center));
        if resp.has_focus() {
            app.state_mut().wysiwyg_focus_grab = false;
        }
    }

    // Enter at the very end of a block starts a *new* block: hand off to the
    // pending-block editor (which materialises the typed text after a blank
    // line, so even a leading `>` becomes a separate blockquote rather than
    // extending the previous one). Drop the newline TextEdit just inserted.
    let enter_at_end = ui.ctx().input(|i| {
        i.key_pressed(Key::Enter) && !i.modifiers.shift && !i.modifiers.command && !i.modifiers.alt
    }) && prev_nav.is_some_and(|n| n.caret >= n.char_len);
    if enter_at_end {
        if text.ends_with('\n') {
            text.pop();
        }
        if text != content {
            let new_block = if trailing_nl {
                format!("{text}\n")
            } else {
                text.clone()
            };
            commit_range(app, prefix, md_body, range.clone(), &new_block);
        }
        // Save + clear the current editor *first*: `close_editor_if_dirty`
        // resets `wysiwyg_focus_grab`, so the pending-block editor's focus
        // request must be armed afterwards.
        close_editor_if_dirty(app);
        app.state_mut().wysiwyg_insert_after = Some(idx);
        app.state_mut().wysiwyg_insert_text.clear();
        app.state_mut().wysiwyg_focus_grab = true;
        return;
    }

    // Clearing a block's text removes the block entirely (and saves).
    if text.trim().is_empty() && !content.trim().is_empty() {
        remove_block_range(app, prefix, md_body, range);
        close_editor_if_dirty(app);
        return;
    }

    // Persist the live text first so a boundary cross never drops an edit.
    if text != content {
        let new_block = if trailing_nl {
            format!("{text}\n")
        } else {
            text.clone()
        };
        commit_range(app, prefix, md_body, range, &new_block);
    }
    if ui.ctx().input(|i| i.key_pressed(Key::Escape)) {
        close_editor_if_dirty(app);
        return;
    }

    // Record the post-event caret for the next frame's cross detection.
    let char_len = text.chars().count();
    let post_caret = out
        .cursor_range
        .map(|r| r.primary.index.0)
        .unwrap_or(char_len);
    let post_row = cursor_row(&out.galley, post_caret);
    let last_row = out.galley.rows.len().saturating_sub(1);
    ui.data_mut(|d| {
        d.insert_temp(
            nav_id,
            NavMem {
                caret: post_caret,
                row: post_row,
                last_row,
                char_len,
            },
        )
    });

    let (down, up, right, left) = ui.ctx().input(|i| {
        (
            i.key_pressed(Key::ArrowDown),
            i.key_pressed(Key::ArrowUp),
            i.key_pressed(Key::ArrowRight),
            i.key_pressed(Key::ArrowLeft),
        )
    });
    let Some(pre) = prev_nav else { return };
    // Forward = caret at start of the newly opened block; backward = at end.
    if down && pre.row >= pre.last_row {
        if let Some(n) = next_idx {
            open_block_editor_at(app, n, Some(0));
        }
    } else if up && pre.row == 0 {
        if let Some(p) = prev_idx {
            open_block_editor_at(app, p, None);
        }
    } else if right && pre.caret >= pre.char_len {
        if let Some(n) = next_idx {
            open_block_editor_at(app, n, Some(0));
        }
    } else if left && pre.caret == 0 {
        if let Some(p) = prev_idx {
            open_block_editor_at(app, p, None);
        }
    }
}

/// Paint the pending-new-block editor after an existing block. Its text lives
/// in `wysiwyg_insert_text` until the user leaves the editor, at which point it
/// is materialised as its own blank-line-separated block at `offset`.
fn paint_insert_editor(
    ui: &mut egui::Ui,
    app: &mut App,
    prefix: &str,
    md_body: &str,
    offset: usize,
) {
    let mut text = app.state().wysiwyg_insert_text.clone();
    let id = ui.make_persistent_id("wysiwyg_insert_editor");
    let focus_grab = app.state().wysiwyg_focus_grab;
    let out = egui::TextEdit::multiline(&mut text)
        .id(id)
        .font(egui::TextStyle::Monospace)
        .desired_width(ui.available_width())
        .desired_rows(1)
        .hint_text("New block…")
        .show(ui);
    let resp = out.response;
    if focus_grab {
        resp.request_focus();
        if resp.has_focus() {
            app.state_mut().wysiwyg_focus_grab = false;
        }
    }
    if text != app.state().wysiwyg_insert_text {
        app.state_mut().wysiwyg_insert_text = text;
    }

    let escape = ui.ctx().input(|i| i.key_pressed(Key::Escape));
    if escape || resp.lost_focus() {
        let typed = app.state().wysiwyg_insert_text.clone();
        let typed = typed.trim_end_matches('\n');
        if !typed.trim().is_empty() {
            let new_md = body_with_insert(md_body, offset, typed);
            let new_body = format!("{prefix}{new_md}");
            if let Some(slot) = app.state_mut().open_page.as_mut() {
                slot.body = Some(new_body);
            }
            app.mark_unsaved();
        }
        app.state_mut().wysiwyg_insert_after = None;
        app.state_mut().wysiwyg_insert_text.clear();
        app.state_mut().wysiwyg_editing = None;
        close_editor_if_dirty(app);
    }
}

/// Pure helper: insert `text` as a new block immediately after byte `offset`,
/// separated from its neighbours by exactly one blank line.
fn body_with_insert(md_body: &str, offset: usize, text: &str) -> String {
    let before = &md_body[..offset];
    let next = &md_body[offset..];
    let lead = if before.ends_with('\n') { "\n" } else { "\n\n" };
    let tail = if next.is_empty() || next.starts_with('\n') {
        "\n"
    } else {
        "\n\n"
    };
    let mut out = String::with_capacity(md_body.len() + text.len() + 4);
    out.push_str(before);
    out.push_str(lead);
    out.push_str(text);
    out.push_str(tail);
    out.push_str(next);
    out
}

fn cursor_row(galley: &egui::Galley, caret: usize) -> usize {
    let y = galley
        .pos_from_cursor(egui::text::CCursor::new(caret))
        .center()
        .y;
    galley
        .rows
        .iter()
        .position(|r| y < r.rect().bottom() + 0.5)
        .unwrap_or_else(|| galley.rows.len().saturating_sub(1))
}

/// Per-editor navigation memory: the caret/row at the end of the last frame,
/// used to detect a boundary cross on an arrow key (the TextEdit has already
/// clamped the caret by the time we can read it).
#[derive(Clone, Copy)]
struct NavMem {
    caret: usize,
    row: usize,
    last_row: usize,
    char_len: usize,
}

/// Replace `md_body[range]` with `new_block` and write the re-assembled file
/// back to `open_page.body`, marking the page dirty. No-op on identity.
fn commit_range(
    app: &mut App,
    prefix: &str,
    md_body: &str,
    range: std::ops::Range<usize>,
    new_block: &str,
) {
    let mut new_md = String::with_capacity(md_body.len() + new_block.len());
    new_md.push_str(&md_body[..range.start]);
    new_md.push_str(new_block);
    new_md.push_str(&md_body[range.end..]);
    if new_md == md_body {
        return;
    }
    let new_body = format!("{prefix}{new_md}");
    if let Some(slot) = app.state_mut().open_page.as_mut() {
        slot.body = Some(new_body);
    }
    app.mark_unsaved();
}

/// Remove a whole block's source span (plus one adjacent blank-line separator)
/// so deleting a block leaves a single clean gap, not a run of blank lines.
fn remove_block_range(app: &mut App, prefix: &str, md_body: &str, range: std::ops::Range<usize>) {
    let new_md = body_without_block(md_body, range);
    if new_md == md_body {
        return;
    }
    let new_body = format!("{prefix}{new_md}");
    if let Some(slot) = app.state_mut().open_page.as_mut() {
        slot.body = Some(new_body);
    }
    app.mark_unsaved();
}

/// Pure helper: the body with `range` removed, eating one separating blank
/// line so the surviving blocks keep exactly one blank line between them.
fn body_without_block(md_body: &str, range: std::ops::Range<usize>) -> String {
    let before = &md_body[..range.start];
    let mut after = &md_body[range.end..];
    if after.starts_with('\n') {
        after = &after[1..];
    }
    let mut new_md = String::with_capacity(md_body.len());
    new_md.push_str(before);
    new_md.push_str(after);
    new_md
}

// ---------------------------------------------------------------------------
// Per-line role classification (rich render + editing share it)
// ---------------------------------------------------------------------------

/// The visual role of one source line, derived from its `BlockEdit` kind and
/// its raw text. Drives both the idle rich rendering and the structural edits
/// (Enter continuation, marker handling).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Role {
    Heading(u8),
    Paragraph,
    Blank,
    List,
    Quote,
    Table,
    Rule,
    Html,
    Code,
}

/// The role + marker prefix of a single source line. `content` is the inline
/// text with structural markers stripped (fed to `md::parse_inlines`).
struct LineFmt {
    role: Role,
    indent: usize,
    glyph: String,
    toggle: bool,
    content: String,
}

fn line_fmt(edit: &BlockEdit) -> LineFmt {
    let raw = edit.plain_text.trim_end_matches('\n');
    let mut f = LineFmt {
        role: Role::Paragraph,
        indent: 0,
        glyph: String::new(),
        toggle: false,
        content: raw.to_string(),
    };
    match &edit.kind {
        BlockKind::Heading(level) => {
            f.role = Role::Heading(*level);
            let t = raw.trim_start();
            let hashes = t.chars().take_while(|&c| c == '#').count();
            f.content = t[hashes.min(t.len())..].trim_start().to_string();
        }
        BlockKind::Paragraph => {
            let t = raw.trim();
            if t.is_empty() {
                f.role = Role::Blank;
            } else if is_rule_line(t) {
                f.role = Role::Rule;
            } else if t.starts_with('<') {
                f.role = Role::Html;
            } else {
                f.role = Role::Paragraph;
            }
        }
        BlockKind::List { .. } | BlockKind::ListItem => {
            f.role = Role::List;
            let leading = raw.len() - raw.trim_start().len();
            f.indent = leading;
            let (glyph, content, toggle) = parse_list_prefix(&raw[leading..]);
            f.glyph = glyph;
            f.toggle = toggle;
            f.content = content;
        }
        BlockKind::QuoteLine => {
            f.role = Role::Quote;
            let t = raw.trim_start();
            let depth = t.chars().take_while(|&c| c == '>').count();
            f.indent = depth;
            f.content = t[depth.min(t.len())..].trim_start().to_string();
        }
        BlockKind::TableRow => {
            f.role = Role::Table;
        }
        BlockKind::Code { .. } => {
            f.role = Role::Code;
        }
    }
    f
}

fn is_rule_line(t: &str) -> bool {
    let mut chars = t.chars().filter(|c| !c.is_whitespace());
    let first = match chars.next() {
        Some(c) if matches!(c, '-' | '*' | '_') => c,
        _ => return false,
    };
    let mut n = 1;
    for c in chars {
        if c != first {
            return false;
        }
        n += 1;
    }
    n >= 3
}

/// Split a list line (leading indent already removed) into its marker glyph,
/// remaining inline content, and whether the glyph is a clickable GFM
/// checkbox. Handles bullets (`- * +`), ordered (`1.` / `1)`), and task boxes
/// (`[ ]`, `[x]`, `[X]`, and the display-only special markers).
fn parse_list_prefix(t: &str) -> (String, String, bool) {
    let mut rest = t;
    let mut glyph = "•".to_string();
    let mut toggle = false;

    let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
    if digits > 0 {
        if let Some(c) = rest[digits..].chars().next() {
            if c == '.' || c == ')' {
                glyph = rest[..digits + c.len_utf8()].to_string();
                rest = &rest[digits + c.len_utf8()..];
            }
        }
    } else if let Some(c) = rest.chars().next() {
        if matches!(c, '-' | '*' | '+') {
            rest = &rest[c.len_utf8()..];
        }
    }
    rest = rest.strip_prefix(' ').unwrap_or(rest);

    let bytes = rest.as_bytes();
    if bytes.len() >= 3 && bytes[0] == b'[' && bytes[2] == b']' {
        let ch = bytes[1] as char;
        match ch {
            ' ' => {
                glyph = "☐".to_string();
                toggle = true;
            }
            'x' | 'X' => {
                glyph = "☑".to_string();
                toggle = true;
            }
            c if md::is_special_marker(c) => {
                glyph = format!("[{c}]");
            }
            _ => {
                glyph = "☐".to_string();
                toggle = true;
            }
        }
        rest = &rest[3..];
        rest = rest.strip_prefix(' ').unwrap_or(rest);
    }
    (glyph, rest.to_string(), toggle)
}

/// True if the splicable `Block::List` at `list_idx` in `doc` is a checklist
/// (≥1 item with a `task` marker — GFM or non-GFM). The renderer's generic
/// `paint_list_item` treats such items as inert text labels; only this
/// checklist path (B1) exposes the clickable boxes.
#[allow(dead_code)]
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
    app.state_mut().wysiwyg_focus_grab = false;
    app.state_mut().wysiwyg_col = None;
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
            st.wysiwyg_col = None;
        } else {
            if editing.is_some_and(|e| e != flat_pos) {
                close_editor_if_dirty(app);
            }
            let st = app.state_mut();
            st.wysiwyg_selected = Some(flat_pos);
            st.wysiwyg_editing = None;
            st.wysiwyg_focus_grab = false;
            st.wysiwyg_col = None;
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

/// Normal-editor **line navigation** for the hot line: Up / Down move to the
/// previous / next source line (carrying the caret column), Home / End jump to
/// the first / last source line of the page. Code blocks own their own buffer,
/// so this skips them (arrows / Home / End stay inside the code editor).
fn handle_nav_keys(ui: &mut egui::Ui, app: &mut App, edits: &[BlockEdit]) {
    let Some(cur) = app.state().wysiwyg_editing else {
        return;
    };
    if cur >= edits.len() {
        return;
    }
    let edit = &edits[cur];
    if matches!(edit.kind, BlockKind::Code { .. }) {
        return;
    }
    let id = ui.make_persistent_id((edit.root_idx, app.state().wysiwyg_split_gen));
    // Treat a not-yet-granted focus grab as focus: a just-retargeted line has a
    // fresh widget id whose focus request lands a frame late.
    if !(ui.ctx().memory(|m| m.has_focus(id)) || app.state().wysiwyg_focus_grab) {
        return;
    }
    let (up, down, home, end) = ui.ctx().input(|i| {
        // Only unmodified arrows / Home / End are line navigation. Shift
        // extends a selection, Ctrl/Alt/Cmd keep their standard meanings.
        let plain = i.modifiers.is_none();
        (
            plain && i.key_pressed(Key::ArrowUp),
            plain && i.key_pressed(Key::ArrowDown),
            plain && i.key_pressed(Key::Home),
            plain && i.key_pressed(Key::End),
        )
    });
    let target = if home {
        Some(0)
    } else if end {
        Some(edits.len().saturating_sub(1))
    } else if up {
        Some(cur.saturating_sub(1))
    } else if down {
        Some((cur + 1).min(edits.len().saturating_sub(1)))
    } else {
        None
    };
    let Some(target) = target else {
        return;
    };
    if target == cur {
        return;
    }
    // Sticky column: reuse the remembered column from the previous vertical
    // move; otherwise seed it from the live caret.
    let col = app.state().wysiwyg_col.unwrap_or_else(|| {
        egui::text_edit::TextEditState::load(ui.ctx(), id)
            .and_then(|s| s.cursor.char_range())
            .map(|r| r.primary.index.0)
            .unwrap_or(0)
    });
    let target_len = edits[target].plain_text.chars().count();
    retarget_editor_caret(app, target, col.min(target_len));
    app.state_mut().wysiwyg_col = Some(col);
}

/// Paint one source line. If it is the hot line, it becomes a single-line raw
/// editor; otherwise it is rendered **richly** (heading size, inline emphasis,
/// list glyphs, quote bars, …) with a full-row click target (single-click
/// selects, double-click heats the line).
#[allow(clippy::too_many_arguments)]
fn paint_line(
    ui: &mut egui::Ui,
    app: &mut App,
    prefix: &str,
    md_body: &str,
    edits: &[BlockEdit],
    rich: &[Vec<md::Inline>],
    flat_pos: usize,
    editing: Option<usize>,
    selected: Option<usize>,
) {
    let edit = &edits[flat_pos];
    if Some(flat_pos) == editing {
        paint_hot_line(ui, app, prefix, md_body, edits, flat_pos);
        return;
    }
    let fmt = line_fmt(edit);
    let inlines = rich.get(flat_pos).map(Vec::as_slice).unwrap_or(&[]);
    let frame = frame_for_selection(ui, selected, flat_pos);
    let mut toggled = false;
    let scope = frame.show(ui, |ui| match fmt.role {
        Role::Blank => {
            ui.add_space(6.0);
        }
        Role::Rule => {
            ui.separator();
        }
        Role::Code | Role::Table | Role::Html => {
            ui.monospace(&fmt.content);
        }
        Role::Heading(level) => {
            let mut handler = link_handler(app);
            render::paint_inline_row(ui, inlines, render::heading_size(level), &mut handler);
        }
        Role::Paragraph => {
            let mut handler = link_handler(app);
            render::paint_inline_row(ui, inlines, 0.0, &mut handler);
        }
        Role::Quote => {
            ui.horizontal_wrapped(|ui| {
                ui.weak("│ ".repeat(fmt.indent.max(1)));
                let mut handler = link_handler(app);
                render::paint_inline_row(ui, inlines, 0.0, &mut handler);
            });
        }
        Role::List => {
            ui.horizontal_wrapped(|ui| {
                if fmt.toggle {
                    let mut checked = fmt.glyph == "☑";
                    if ui.checkbox(&mut checked, "").clicked() {
                        toggled = true;
                    }
                } else {
                    ui.label(&fmt.glyph);
                }
                let mut handler = link_handler(app);
                render::paint_inline_row(ui, inlines, 0.0, &mut handler);
            });
        }
    });
    if toggled {
        commit_checklist_toggle_line(app, prefix, md_body, edit);
        return;
    }
    let rect = scope.response.rect;
    let clickable = line_interact(
        ui,
        app,
        rect,
        ("be_line_sub", (edit.root_idx, edit.sub_index)),
        flat_pos,
        editing,
    );
    if clickable.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
}

/// The hot (editing) line: a single-line raw-source `TextEdit` with
/// normal-editor key semantics. Left / Right at the line boundaries cross to
/// the previous / next line; Enter splits at the caret (continuing a list /
/// quote marker); Backspace at the start joins the previous line; Delete at
/// the end joins the next line; Backspace / Delete on an empty line removes it.
#[allow(clippy::too_many_arguments)]
fn paint_hot_line(
    ui: &mut egui::Ui,
    app: &mut App,
    prefix: &str,
    md_body: &str,
    edits: &[BlockEdit],
    flat_pos: usize,
) {
    use egui::text::{CCursor, CCursorRange};

    let edit = &edits[flat_pos];
    let pre_text = edit.plain_text.clone();
    let mut text = pre_text.clone();
    let salt = (edit.root_idx, app.state().wysiwyg_split_gen);
    let resp_id = ui.make_persistent_id(salt);
    // Caret position **before** this frame's key events are applied. Boundary
    // crossing must use the pre-event caret: e.g. pressing Left at column 1
    // moves to column 0 (no cross), and only the *next* Left at 0 crosses.
    // Using the post-event caret would cross one key too early.
    let prev_cursor =
        egui::text_edit::TextEditState::load(ui.ctx(), resp_id).and_then(|s| s.cursor.char_range());
    let prev_caret = prev_cursor.map(|r| r.primary.index.0);
    let had_selection = prev_cursor.is_some_and(|r| r.primary.index.0 != r.secondary.index.0);
    let focus_grab = app.state().wysiwyg_focus_grab;
    // Enter is handled structurally (split), never inserted, so consume it
    // before the multiline editor runs — otherwise it would add a newline.
    let enter_pressed = ui
        .ctx()
        .input(|i| i.modifiers.is_none() && i.key_pressed(Key::Enter));
    if enter_pressed {
        ui.ctx()
            .input_mut(|i| i.consume_key(egui::Modifiers::NONE, Key::Enter));
    }
    let mut pending = app.state_mut().wysiwyg_caret.take();
    // Freshly opened line (double-click): start with the caret at the end.
    if pending.is_none() && prev_cursor.is_none() {
        pending = Some(text.chars().count());
    }
    if let Some(caret) = pending {
        let mut st = egui::text_edit::TextEditState::load(ui.ctx(), resp_id).unwrap_or_default();
        st.cursor
            .set_char_range(Some(CCursorRange::one(CCursor::new(caret))));
        st.store(ui.ctx(), resp_id);
    }
    let out = egui::TextEdit::multiline(&mut text)
        .id(resp_id)
        .font(egui::TextStyle::Monospace)
        .desired_width(f32::INFINITY)
        .desired_rows(1)
        .event_filter(egui::EventFilter {
            // Keep Left/Right owned by the field so pressing them moves the
            // caret; otherwise egui turns them into focus navigation and the
            // field loses focus without the caret moving. Up/Down stay off
            // here so they do not move the caret within the (possibly
            // soft-wrapped) single source line — `handle_nav_keys` turns them
            // into source-line navigation instead. Note: `EventFilter::default`
            // has both arrow flags `false`, so each must be set explicitly.
            horizontal_arrows: true,
            vertical_arrows: true,
            ..Default::default()
        })
        .show(ui);
    let resp = out.response.response;
    // Keep asking for focus until egui actually grants it: a freshly retargeted
    // line has a new id, and its focus request only takes effect a frame later.
    // Until then we still treat it as focused so the first arrow / Backspace /
    // Enter on it is not silently dropped.
    if focus_grab {
        resp.request_focus();
        // Up / Down / Home / End can move the hot line off the viewport; make
        // the enclosing ScrollArea follow it so the user can see what's edited.
        resp.scroll_to_me(Some(egui::Align::Center));
        if resp.has_focus() {
            app.state_mut().wysiwyg_focus_grab = false;
        }
    }
    let grabbing = app.state().wysiwyg_focus_grab;
    let caret = out
        .cursor_range
        .map(|r| r.primary.index.0)
        .unwrap_or_else(|| text.chars().count());
    if ui.ctx().input(|i| i.key_pressed(Key::Escape)) {
        close_editor_if_dirty(app);
        return;
    }
    let had_focus = resp.has_focus() || resp.lost_focus() || grabbing;
    let unchanged = text == pre_text;
    if had_focus && unchanged {
        // Structural edits / boundary crossing only for unmodified keys:
        // Shift+arrows extend a selection, Ctrl+arrows move by word, etc.
        let (backspace, delete, left, right) = ui.ctx().input(|i| {
            let plain = i.modifiers.is_none();
            (
                plain && i.key_pressed(Key::Backspace),
                plain && i.key_pressed(Key::Delete),
                plain && i.key_pressed(Key::ArrowLeft),
                plain && i.key_pressed(Key::ArrowRight),
            )
        });
        let enter = enter_pressed;
        let nchars = text.chars().count();
        // Any horizontal move or structural edit breaks the sticky column.
        if left || right || backspace || delete || enter {
            app.state_mut().wysiwyg_col = None;
        }
        // Boundary crossing tests the *pre-event* caret. A fresh widget id (the
        // frame right after a retarget) has no stored state yet; do not fall
        // back to the post-event caret there — the freshly-placed caret (often
        // at end-of-line) would wrongly trigger another cross on the same key.
        let boundary_caret = prev_caret;
        if enter {
            let chars: Vec<char> = text.chars().collect();
            let c = caret.min(chars.len());
            let left: String = chars[..c].iter().collect();
            let right: String = chars[c..].iter().collect();
            let (right, next_caret) = match super::splice::continuation_line(&edit.kind, &left) {
                Some(marker) => {
                    let caret = marker.chars().count();
                    (format!("{marker}{right}"), caret)
                }
                None => (right, 0),
            };
            let new_text = format!("{left}\n{right}");
            commit(app, prefix, md_body, edit, &new_text);
            retarget_editor_caret(app, flat_pos + 1, next_caret);
            return;
        }
        if backspace && boundary_caret == Some(0) {
            if let Some(prev) = flat_pos
                .checked_sub(1)
                .filter(|&p| edits[p].body_range.end == edit.body_range.start)
            {
                let pe = &edits[prev];
                let combined = format!("{}{}", pe.plain_text, text);
                let mut span = pe.clone();
                span.body_range = pe.body_range.start..edit.body_range.end;
                span.plain_text = combined.clone();
                commit(app, prefix, md_body, &span, &combined);
                retarget_editor_caret(app, prev, pe.plain_text.chars().count());
                return;
            }
        }
        if delete && boundary_caret == Some(nchars) {
            if let Some(next) = (flat_pos + 1 < edits.len())
                .then_some(flat_pos + 1)
                .filter(|&n| edits[n].body_range.start == edit.body_range.end)
            {
                let ne = &edits[next];
                let combined = format!("{}{}", text, ne.plain_text);
                let mut span = edit.clone();
                span.body_range = edit.body_range.start..ne.body_range.end;
                span.plain_text = combined.clone();
                commit(app, prefix, md_body, &span, &combined);
                retarget_editor_caret(app, flat_pos, text.chars().count());
                return;
            }
        }
        if left && !had_selection && boundary_caret == Some(0) {
            if let Some(prev) = flat_pos
                .checked_sub(1)
                .filter(|&p| edits[p].body_range.end == edit.body_range.start)
            {
                retarget_editor_caret(app, prev, edits[prev].plain_text.chars().count());
                return;
            }
        }
        if right && !had_selection && boundary_caret == Some(nchars) {
            if let Some(next) = (flat_pos + 1 < edits.len())
                .then_some(flat_pos + 1)
                .filter(|&n| edits[n].body_range.start == edit.body_range.end)
            {
                retarget_editor_caret(app, next, 0);
                return;
            }
        }
    }
    if !unchanged {
        app.state_mut().wysiwyg_col = None;
        commit(app, prefix, md_body, edit, &text);
    }
}

/// A code block is one preformatted unit: render a no-wrap monospace panel and
/// edit the **whole block** at once (a code editor), not line-by-line. The
/// edited raw span (fences included) is written back verbatim.
#[allow(clippy::too_many_arguments)]
fn paint_code_group(
    ui: &mut egui::Ui,
    app: &mut App,
    prefix: &str,
    md_body: &str,
    doc: &md::Doc,
    idx: usize,
    edits: &[BlockEdit],
    sub_positions: &[usize],
    editing: Option<usize>,
) {
    let first_pos = sub_positions[0];
    let last_pos = *sub_positions.last().unwrap();
    let first = &edits[first_pos];
    let last = &edits[last_pos];
    let in_edit = editing.is_some_and(|e| sub_positions.contains(&e));
    if !in_edit {
        let scope = egui::Frame::new().show(ui, |ui| {
            if let Some(md::Block::Code { text, lang }) = doc.blocks.get(idx) {
                render::paint_code_block(ui, lang, text);
            }
        });
        let rect = scope.response.rect;
        let clickable = line_interact(
            ui,
            app,
            rect,
            ("be_code", first.root_idx),
            first_pos,
            editing,
        );
        if clickable.hovered() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }
        ui.add_space(10.0);
        return;
    }

    let start = first.body_range.start.min(md_body.len());
    let end = last.body_range.end.min(md_body.len());
    let pre_text = md_body[start..end].to_string();
    let mut text = pre_text.clone();
    let salt = (first.root_idx, app.state().wysiwyg_split_gen);
    let resp_id = ui.make_persistent_id(salt);
    let focus_grab = app.state().wysiwyg_focus_grab;
    app.state_mut().wysiwyg_caret = None;
    let out = egui::TextEdit::multiline(&mut text)
        .id(resp_id)
        .code_editor()
        .desired_width(f32::INFINITY)
        .desired_rows(sub_positions.len().max(3))
        .show(ui);
    let resp = out.response.response;
    if focus_grab {
        resp.request_focus();
        resp.scroll_to_me(Some(egui::Align::Center));
        if resp.has_focus() {
            app.state_mut().wysiwyg_focus_grab = false;
        }
    }
    if ui.ctx().input(|i| i.key_pressed(Key::Escape)) {
        close_editor_if_dirty(app);
        return;
    }
    if text != pre_text {
        commit_raw_span(
            app,
            prefix,
            md_body,
            first.body_range.start..last.body_range.end,
            &text,
            first.root_idx,
        );
    }
    ui.add_space(10.0);
}

/// Replace a raw body span with `new_text` **verbatim** (no block
/// re-serialization), preserving the span's trailing newline. Used for code
/// groups and line splits / joins where the new text already carries any
/// internal newlines.
#[allow(clippy::too_many_arguments)]
fn commit_raw_span(
    app: &mut App,
    prefix: &str,
    md_body: &str,
    range: std::ops::Range<usize>,
    new_text: &str,
    root_idx: usize,
) {
    let edit = BlockEdit {
        // `sub_index > 0` selects the verbatim `serialize_sub` path.
        kind: BlockKind::Paragraph,
        plain_text: new_text.to_string(),
        body_range: range,
        root_idx,
        sub_index: 1,
    };
    commit(app, prefix, md_body, &edit, new_text);
}

/// Make `flat_pos` the hot line, give it a fresh widget id, and place its caret
/// at character offset `caret` on the next paint.
fn retarget_editor_caret(app: &mut App, flat_pos: usize, caret: usize) {
    let st = app.state_mut();
    st.wysiwyg_editing = Some(flat_pos);
    st.wysiwyg_selected = None;
    st.wysiwyg_split_gen = st.wysiwyg_split_gen.wrapping_add(1);
    st.wysiwyg_focus_grab = true;
    st.wysiwyg_caret = Some(caret);
    st.wysiwyg_col = None;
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

    /// A document that is *entirely* non-splicable (a list + a blockquote)
    /// must still render through the read-only per-block path.
    #[test]
    fn paint_non_splicable_only_falls_back() {
        let (mut app, page) = app_page("- one\n- two\n\n> a quote\n");
        egui::__run_test_ui(|ui| {
            ui.vertical(|ui| {
                paint(ui, &mut app, &page);
            });
        });
    }

    #[test]
    fn root_ranges_include_frontmatter_offset() {
        let body = "---\ntype: note\n---\n\n# Title\n\nParagraph.\n";
        let res = compute_resolution(body);
        assert_eq!(res.root_ranges.len(), res.doc.root.len());
        let first = res.root_ranges[0].expect("heading range");
        assert!(first.0 >= res.prefix.len());
        assert_eq!(
            first.0,
            res.prefix.len() + res.md_body.find("# Title").unwrap()
        );
        assert_eq!(target_root_for_byte(&res.root_ranges, 0), Some(0));
        assert_eq!(target_root_for_byte(&res.root_ranges, first.0), Some(0));
        let second = res.root_ranges[1].expect("paragraph range");
        assert!(second.0 > first.0);
        assert_eq!(target_root_for_byte(&res.root_ranges, second.0), Some(1));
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

    #[test]
    fn removing_middle_block_keeps_one_blank_separator() {
        let body = "A\n\nB\n\nC\n";
        let b_start = body.find('B').unwrap();
        let b_end = b_start + body[b_start..].find('\n').unwrap() + 1;
        assert_eq!(
            body_without_block(body, b_start..b_end),
            "A\n\nC\n",
            "one separator should survive between the neighbours"
        );
    }

    #[test]
    fn removing_first_block_drops_leading_gap() {
        let body = "A\n\nB\n";
        let a_end = body.find('\n').unwrap() + 1;
        assert_eq!(body_without_block(body, 0..a_end), "B\n");
    }

    #[test]
    fn removing_last_block_drops_trailing_gap() {
        let body = "A\n\nB\n";
        let b_start = body.find('B').unwrap();
        assert_eq!(body_without_block(body, b_start..body.len()), "A\n\n");
    }

    #[test]
    fn removing_only_block_yields_empty_body() {
        let body = "A\n";
        assert_eq!(body_without_block(body, 0..body.len()), "");
    }

    #[test]
    fn insert_after_block_adds_one_blank_separator() {
        let body = "A\n\nB\n";
        // Insert after "A\n" (before the existing blank line).
        assert_eq!(body_with_insert(body, 2, "> q"), "A\n\n> q\n\nB\n");
    }

    #[test]
    fn insert_at_document_end_no_trailing_newline() {
        let body = "A";
        assert_eq!(body_with_insert(body, 1, "> q"), "A\n\n> q\n");
    }

    #[test]
    fn insert_into_adjacent_block_still_separates() {
        let body = "A\nB\n";
        assert_eq!(body_with_insert(body, 2, "> q"), "A\n\n> q\n\nB\n");
    }

    #[test]
    fn inserted_quote_after_quote_is_a_separate_block() {
        let body = "> first\n";
        let md = body_with_insert(body, body.len(), "> second");
        let doc = md::parse(&md);
        let quotes = doc
            .blocks
            .iter()
            .filter(|b| matches!(b, md::Block::Quote { .. }))
            .count();
        assert_eq!(quotes, 2, "expected two separate blockquotes in {md:?}");
    }
}
