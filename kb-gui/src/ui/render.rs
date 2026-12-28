//! Formatted Markdown render pass (PLAN-GUI §7, G3).
//!
//! Walks the IR produced by `md::parse` and emits egui widgets:
//!
//! | IR block        | Rendered as                                |
//! |-----------------|--------------------------------------------|
//! | `Heading`       | Sized rich text (H1 largest → H6 smallest) |
//! | `Paragraph`     | Rich text, wraps at pane width             |
//! | `CodeBlock`     | Framed monospace panel, language caption   |
//! | `List`/`Item`   | Bullet / number + inline text, indented    |
//! | `BlockQuote`    | Left bar + indented children               |
//! | `Table`         | `egui::Grid`, header row bold              |
//! | `Rule`          | Horizontal separator                       |
//! | `Html`          | Weak monospace `[html] …`                  |
//!
//! Inline rich text is built directly into a `LayoutJob` by recursing the
//! inline tree (so nested wrappers compose). Styling maps to `TextFormat`:
//! strong → `strong_text_color`, emphasis → italics, strikethrough →
//! strikethrough stroke, link → `hyperlink_color` + underline, code →
//! monospace + `code_bg_color`, image → weak placeholder glyph (real
//! textures need a registered image loader — tracked as a follow-up).
//!
//! The pass is *pure*: `&Doc` + `&mut egui::Ui` in, pixels out. The live
//! call site is `preview.rs` → `paint_doc`.

use std::sync::Arc;

use eframe::egui;
use eframe::egui::text::LayoutJob;

use super::md::{self, Align, Block, Doc, Inline};

/// Paint the whole document with a link-click handler (PLAN-GUI §6.16).
///
/// `handler` receives each clicked link's href; `true` means the click was
/// handled internally (e.g. resolved to a corpus page and `open_page` was
/// called), `false` falls back to the system browser via `ui.ctx().open_url`.
#[allow(dead_code)] // read-only whole-doc entry point, kept for tests/future fallback
pub fn paint_doc_with<H: FnMut(&str) -> bool + ?Sized>(
    ui: &mut egui::Ui,
    doc: &Doc,
    handler: &mut H,
) {
    for &idx in &doc.root {
        paint_block_impl(ui, doc, idx, handler);
    }
}

/// Paint a single arena block with a link-click handler. Used by the WYSIWYG
/// pass (G4), which paints splicable blocks as editable widgets and falls
/// back to this for the non-splicable ones (list / quote / table / …).
pub fn paint_single_with<H: FnMut(&str) -> bool + ?Sized>(
    ui: &mut egui::Ui,
    doc: &Doc,
    idx: usize,
    handler: &mut H,
) {
    paint_block_impl(ui, doc, idx, handler);
}

/// Paint a single arena block (and recurse into containers).
fn paint_block_impl<H: FnMut(&str) -> bool + ?Sized>(
    ui: &mut egui::Ui,
    doc: &Doc,
    idx: usize,
    handler: &mut H,
) {
    let Some(block) = doc.blocks.get(idx) else {
        return;
    };
    match block {
        Block::Heading { level, inlines } => {
            paint_spacing_by_level(ui, *level);
            paint_inline_row(ui, inlines, heading_size(*level), handler);
            ui.add_space(6.0);
        }
        Block::Paragraph { inlines } => {
            paint_inline_row(ui, inlines, 0.0, handler);
            ui.add_space(8.0);
        }
        Block::Code { lang, text } => paint_code_block(ui, lang, text),
        Block::List {
            items,
            ordered,
            start,
        } => {
            paint_list(ui, doc, *ordered, *start, items, handler);
        }
        Block::ListItem { .. } => {
            paint_list_item(ui, doc, idx, None, handler);
        }
        Block::Quote { children } => {
            ui.indent("kb-blockquote", |ui| {
                for &c in children {
                    paint_block_impl(ui, doc, c, handler);
                }
            });
            ui.add_space(8.0);
        }
        Block::Table {
            aligns,
            header,
            rows,
        } => paint_table(ui, aligns, header, rows),
        Block::Rule => {
            ui.add_space(6.0);
            ui.separator();
            ui.add_space(6.0);
        }
        Block::Html { text } => {
            ui.add(
                egui::Label::new(egui::RichText::new(format!("[html] {}", text.trim())).weak())
                    .wrap(),
            );
            ui.add_space(6.0);
        }
    }
}

fn paint_spacing_by_level(ui: &mut egui::Ui, level: u8) {
    let before = match level {
        1 => 10.0,
        2 => 8.0,
        _ => 6.0,
    };
    ui.add_space(before);
}

pub(crate) fn heading_size(level: u8) -> f32 {
    match level {
        1 => 30.0,
        2 => 25.0,
        3 => 21.0,
        4 => 19.0,
        5 => 16.5,
        _ => 15.0,
    }
}

// ---------------------------------------------------------------------------
// Inline rich text
// ---------------------------------------------------------------------------

/// A per-call styling palette derived from the active `Visuals`.
#[derive(Clone)]
struct Ink {
    base_font: egui::FontId,
    color: egui::Color32,
    strong: egui::Color32,
    code_bg: egui::Color32,
    weak: egui::Color32,
}

impl Ink {
    fn new(ui: &egui::Ui, size: f32) -> Self {
        let visuals = ui.visuals();
        let base_font = if size > 0.0 {
            egui::FontId::proportional(size)
        } else {
            egui::FontSelection::Default.resolve(ui.style())
        };
        Self {
            base_font,
            color: visuals.text_color(),
            strong: visuals.strong_text_color(),
            code_bg: visuals.code_bg_color,
            weak: visuals.weak_text_color(),
        }
    }
}

/// Build wrapping `Label`s for an inline list. Splits the list at
/// **top-level** `Inline::Link` boundaries: non-link runs are emitted as a
/// single wrapping `Label` (preserving rich text styling within the run),
/// and each link is rendered as a clickable `ui.link` widget. On click, the
/// `handler` is invoked with the href; if it returns `false`, the call
/// falls through to the system browser via `ui.ctx().open_url`.
///
/// Links nested inside `Strong` / `Emphasis` / `Strikethrough` wrappers are
/// *not* split out (matches the historical renderer); they remain styled
/// text inside the parent run.
pub(crate) fn paint_inline_row<H: FnMut(&str) -> bool + ?Sized>(
    ui: &mut egui::Ui,
    inlines: &[Inline],
    size: f32,
    handler: &mut H,
) {
    if inlines.is_empty() {
        return;
    }
    let ink = Ink::new(ui, size);
    let mut job = LayoutJob {
        wrap: Default::default(),
        break_on_newline: true,
        ..Default::default()
    };
    for i in inlines {
        if let Inline::Link { href, label } = i {
            flush_job(ui, &mut job);
            let label_text = md::flat_text(label);
            if label_text.is_empty() {
                continue;
            }
            let rich = egui::RichText::new(label_text).font(ink.base_font.clone());
            let resp = ui.link(rich);
            if resp.clicked() {
                let handled = (handler)(href);
                if !handled {
                    ui.ctx().open_url(egui::OpenUrl::new_tab(href));
                }
            }
        } else {
            append_inlines(&mut job, std::slice::from_ref(i), &ink, Wrap::default());
        }
    }
    flush_job(ui, &mut job);
}

/// Flush an accumulated `LayoutJob` into a wrapping `Label`.
fn flush_job(ui: &mut egui::Ui, job: &mut LayoutJob) {
    if job.text.is_empty() {
        return;
    }
    let mut taken = core::mem::take(job);
    taken.wrap.max_width = ui.available_width();
    ui.add(egui::Label::new(egui::WidgetText::LayoutJob(Arc::new(taken))).wrap());
}

/// Flags for wrapper styling to apply to the leaves inside it. Simple
/// copyable flags so the recursion below doesn't juggle closure params.
#[derive(Clone, Copy, Default)]
struct Wrap {
    bold: bool,
    italics: bool,
    strike: bool,
}

/// Recursively append inline fragments to `job`. Any `wr` flags active on
/// entry (from enclosing wrappers) are OR'd into every leaf's format.
fn append_inlines(job: &mut LayoutJob, inlines: &[Inline], ink: &Ink, wr: Wrap) {
    for i in inlines {
        match i {
            Inline::Text(t) => {
                let mut f = egui::TextFormat::simple(ink.base_font.clone(), ink.color);
                apply(&mut f, ink, wr);
                job.append(t, 0.0, f);
            }
            Inline::Code(c) => {
                let mut f = egui::TextFormat {
                    font_id: egui::FontId::monospace(ink.base_font.size.max(12.0)),
                    color: ink.color,
                    background: ink.code_bg,
                    expand_bg: 1.0,
                    ..Default::default()
                };
                apply(&mut f, ink, wr);
                job.append(&format!(" {c} "), 0.0, f);
            }
            Inline::Link { label, .. } => {
                // Nested inside a wrapper → render as styled text (not a
                // separate clickable widget; those are only at top level).
                for l in label {
                    let mut f = egui::TextFormat::simple(ink.base_font.clone(), ink.color);
                    f.underline = egui::Stroke::new(1.0, ink.color);
                    apply(&mut f, ink, wr);
                    job.append(&md::flat_text(std::slice::from_ref(l)), 0.0, f);
                }
            }
            Inline::Image { alt, .. } => {
                let mut f = egui::TextFormat::simple(ink.base_font.clone(), ink.weak);
                apply(&mut f, ink, wr);
                job.append(&format!(" [img: {alt}] "), 0.0, f);
            }
            Inline::Strong(inner) => append_inlines(job, inner, ink, with(wr, true, false, false)),
            Inline::Emphasis(inner) => {
                append_inlines(job, inner, ink, with(wr, false, true, false))
            }
            Inline::Strikethrough(inner) => {
                append_inlines(job, inner, ink, with(wr, false, false, true))
            }
            Inline::Break(hard) => {
                // Hard break → newline; soft break → space so a paragraph's
                // hard-wrapped source lines reflow as one continuous block.
                // (ASCII art is a non-splicable code block and never reaches
                // this inline path, so collapsing soft breaks is safe here.)
                let mut f = egui::TextFormat::simple(ink.base_font.clone(), ink.color);
                apply(&mut f, ink, wr);
                job.append(if *hard { "\n" } else { " " }, 0.0, f);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Blocks (non-inline)
// ---------------------------------------------------------------------------

fn with(wr: Wrap, bold: bool, italics: bool, strike: bool) -> Wrap {
    Wrap {
        bold: wr.bold || bold,
        italics: wr.italics || italics,
        strike: wr.strike || strike,
    }
}

/// Compose wrapper styling into a leaf's format. `bold` recolors to the
/// strong color; the other flags are font attributes.
fn apply(f: &mut egui::TextFormat, ink: &Ink, wr: Wrap) {
    if wr.bold {
        f.color = ink.strong;
    }
    if wr.italics {
        f.italics = true;
    }
    if wr.strike {
        f.strikethrough = egui::Stroke::new(1.0, f.color);
    }
}

pub(crate) fn paint_code_block(ui: &mut egui::Ui, lang: &Option<String>, text: &str) {
    let visuals = ui.visuals();
    let (code_bg, text_color, weak_color) = (
        visuals.code_bg_color,
        visuals.text_color(),
        visuals.weak_text_color(),
    );
    if let Some(lang) = lang {
        ui.add(egui::Label::new(
            egui::RichText::new(lang.clone()).color(weak_color),
        ));
        ui.add_space(2.0);
    }
    let frame = egui::Frame::new()
        .fill(code_bg)
        .inner_margin(egui::Margin::same(6))
        .corner_radius(4);
    frame.show(ui, |ui| {
        // Let the tinted panel span the full content column even when the
        // code lines are short; otherwise the background stops at the
        // longest line and looks like a floating, truncated box.
        ui.set_min_width(ui.available_width());
        // Never wrap code: a wrapped line destroys ASCII art / box diagrams
        // (alignment, column positions). Extend instead and scroll
        // horizontally when a line is wider than the pane.
        egui::ScrollArea::horizontal()
            .auto_shrink([false, true])
            .show(ui, |ui| {
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(text.to_string())
                            .monospace()
                            .color(text_color),
                    )
                    .wrap_mode(egui::TextWrapMode::Extend),
                );
            });
    });
    ui.add_space(10.0);
}

fn paint_list<H: FnMut(&str) -> bool + ?Sized>(
    ui: &mut egui::Ui,
    doc: &Doc,
    ordered: bool,
    start: u64,
    items: &[usize],
    handler: &mut H,
) {
    for (i, &item_idx) in items.iter().enumerate() {
        paint_list_item(
            ui,
            doc,
            item_idx,
            if ordered {
                Some(start + i as u64)
            } else {
                None
            },
            handler,
        );
    }
}

fn paint_list_item<H: FnMut(&str) -> bool + ?Sized>(
    ui: &mut egui::Ui,
    doc: &Doc,
    idx: usize,
    number: Option<u64>,
    handler: &mut H,
) {
    let Some(block) = doc.blocks.get(idx) else {
        return;
    };
    let Block::ListItem {
        task,
        inlines,
        children,
    } = block
    else {
        return;
    };
    let marker = match (task, number) {
        (Some(c), _) if *c == 'x' || *c == 'X' => "☑".to_string(),
        (Some(c), _) if md::is_special_marker(*c) => format!("[{c}] "),
        (Some(_), _) => "☐".to_string(),
        (None, Some(n)) => format!("{n}. "),
        (None, None) => "• ".to_string(),
    };
    ui.horizontal_wrapped(|ui| {
        ui.add(egui::Label::new(egui::RichText::new(marker).weak()));
        if !inlines.is_empty() {
            paint_inline_row(ui, inlines, 0.0, handler);
        } else if let Some(first_para) = children.iter().find_map(|&c| match &doc.blocks[c] {
            Block::Paragraph { inlines } => Some(inlines),
            _ => None,
        }) {
            paint_inline_row(ui, first_para, 0.0, handler);
        }
    });
    ui.add_space(2.0);
    for &c in children {
        if matches!(doc.blocks[c], Block::Paragraph { .. }) {
            continue;
        }
        ui.indent("kb-list-item-nested", |ui| {
            paint_block_impl(ui, doc, c, handler);
        });
    }
    ui.add_space(4.0);
}

/// The outcome of one paint pass of a *checklist* (a list with ≥1 task item,
/// painted by [`paint_checklist`]): which (if any) item received a
/// checkbox-click (the task should toggle) and/or a text-click (the user
/// wants to edit the list). `toggled` is the 0-based item index; an item
/// with a non-GFM marker (`[i]`, `[?]`, `[-]`, `[~]`) is non-clickable —
/// the caller will NOT receive it as `toggled`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[allow(dead_code)]
pub struct ChecklistInteraction {
    /// 0-based item index the user clicked the checkbox on, or `None`.
    pub toggled: Option<usize>,
    /// `true` if the user *single*-clicked the item's text (select; the
    /// caller decides what "select" means for a checklist).
    pub edit_requested: bool,
    /// `true` if the user *double*-clicked the item's text (enter edit mode).
    /// C0: double-click is the action that opens the editor.
    pub dbl_edit_requested: bool,
}

/// Paint a top-level `Block::List` as a **checklist**: toggleable checkboxes
/// (GFM `[ ]`/`[x]`/`[X]`) plus display-only framed glyphs for the non-GFM
/// markers (`[i]`, `[?]`, `[-]`, `[~]` per B1). The caller inspects the
/// returned [`ChecklistInteraction`] and decides whether to toggle an item or
/// enter edit mode.
///
/// Unlike the generic `paint_list_item` fallback (which paints checkboxes as
/// weak text labels), this pass registers real click targets on each
/// item-rect, so the WYSIWYG layer can distinguish "user clicked a
/// checkbox" from "user clicked the item to edit it".
#[allow(dead_code)]
pub fn paint_checklist<H: FnMut(&str) -> bool + ?Sized>(
    ui: &mut egui::Ui,
    doc: &Doc,
    list_idx: usize,
    handler: &mut H,
) -> ChecklistInteraction {
    let mut out = ChecklistInteraction::default();
    let Some(Block::List { items, .. }) = doc.blocks.get(list_idx) else {
        return out;
    };
    for (i, &item_idx) in items.iter().enumerate() {
        let Some(Block::ListItem { task, inlines, .. }) = doc.blocks.get(item_idx) else {
            continue;
        };
        // Weak framed glyph: GFM `[ ]/x/X` → ☐/☑; non-GFM special marker
        // (`i`/`?`/`-`/`~`) → framed char `[c]`; plain → bullet `•`.
        let box_glyph = match task {
            Some('x') | Some('X') => "☑".to_string(),
            Some(' ') => "☐".to_string(),
            Some(c) if md::is_special_marker(*c) => format!("[{c}]"),
            Some(_) => "☐".to_string(),
            None => "•".to_string(),
        };
        // Paint the box glyph in its own scope (to capture a tight rect for
        // the toggle hit-target) alongside the item's *rich* inline text.
        let mut box_rect: Option<egui::Rect> = None;
        let item_scope = ui.scope(|ui| {
            ui.horizontal_wrapped(|ui| {
                let b = ui.scope(|ui| {
                    ui.add(egui::Label::new(egui::RichText::new(box_glyph).weak()));
                });
                box_rect = Some(b.response.rect);
                if !inlines.is_empty() {
                    paint_inline_row(ui, inlines, 0.0, handler);
                }
            });
        });
        let item_rect = item_scope.response.rect;

        // Item-text click target = "enter edit mode". Registered BEFORE the
        // box target (below); the box is registered last, so on the (only)
        // point where the two hit-targets overlap — the box's leading-edge
        // sub-rect — the box wins the egui same-rect tie-break (last painted
        // = topmost). Clicks on the rest of the row (text area) hit the item.
        let item_clickable = ui.interact(
            item_rect,
            ui.make_persistent_id(("checklist_item", list_idx, i)),
            egui::Sense::click(),
        );
        // C0: single-click selects, double-click opens the editor. Detect
        // both on the same hit-target; a double-click is always also a
        // click, so check `double_clicked` first and only mark the
        // single-click flag when it's NOT a double.
        if item_clickable.double_clicked() {
            out.dbl_edit_requested = true;
        } else if item_clickable.clicked() {
            out.edit_requested = true;
        }
        if item_clickable.hovered() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }
        // Toggle target (GFM markers only — special markers are display-only
        // per B1). Registered AFTER the item target so it wins the overlap.
        if matches!(task, Some(' ') | Some('x') | Some('X')) {
            if let Some(br) = box_rect {
                let box_clickable = ui.interact(
                    br,
                    ui.make_persistent_id(("checklist_box", list_idx, i)),
                    egui::Sense::click(),
                );
                if box_clickable.clicked() {
                    out.toggled = Some(i);
                    // The box-clickable and the item-clickable both register
                    // a click on the same point (egui `Ui::interact` does not
                    // exclusive-claim a rect). Suppress the redundant
                    // `edit_requested` / `dbl_edit_requested` so the commit
                    // layer toggles the marker and does NOT also repoint the
                    // WYSIWYG edit target.
                    out.edit_requested = false;
                    out.dbl_edit_requested = false;
                }
                if box_clickable.hovered() {
                    ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                }
            }
        }
        ui.add_space(2.0);
    }
    out
}

fn paint_table(
    ui: &mut egui::Ui,
    aligns: &[Align],
    header: &[Vec<Inline>],
    rows: &[Vec<Vec<Inline>>],
) {
    let ncols = header
        .len()
        .max(rows.iter().map(|r| r.len()).max().unwrap_or(0));
    if ncols == 0 {
        return;
    }
    // Fixed-width columns that fit the pane so long cells word-wrap instead of
    // pushing the table off-screen. Widths are proportional to each column's
    // average content length (so a narrow "Rank" stays narrow and the long
    // "Description" gets the space).
    let spacing = 14.0;
    let avail = ui.available_width();
    let mut weights = vec![1.0f32; ncols];
    for (ci, w) in weights.iter_mut().enumerate() {
        let mut total = 0usize;
        let mut count = 0usize;
        let mut maxlen = 0usize;
        let mut add = |cell: Option<&Vec<Inline>>| {
            if let Some(c) = cell {
                let len = md::flat_text(c).chars().count();
                total += len;
                maxlen = maxlen.max(len);
                count += 1;
            }
        };
        add(header.get(ci));
        for row in rows {
            add(row.get(ci));
        }
        // Blend average and longest content so one long cell still gets room
        // while mostly-short columns stay narrow.
        let avg = if count > 0 {
            total as f32 / count as f32
        } else {
            6.0
        };
        *w = ((avg + maxlen as f32) * 0.5).max(6.0);
    }
    let weight_sum: f32 = weights.iter().sum::<f32>().max(1.0);
    let avail_cols = (avail - spacing * (ncols as f32 - 1.0)).max(0.0);
    let widths: Vec<f32> = weights
        .iter()
        .map(|w| (avail_cols * w / weight_sum).max(40.0))
        .collect();

    let paint_row = |ui: &mut egui::Ui, cells: &[Vec<Inline>], header: bool| {
        ui.horizontal_top(|ui| {
            ui.spacing_mut().item_spacing.x = spacing;
            for (ci, &w) in widths.iter().enumerate() {
                let cell: &[Inline] = cells.get(ci).map(|c| c.as_slice()).unwrap_or(&[]);
                ui.allocate_ui_with_layout(
                    egui::vec2(w, 0.0),
                    egui::Layout::top_down(egui::Align::Min),
                    |ui| {
                        ui.set_width(w);
                        align_cell(ui, aligns, ci, cell, header);
                    },
                );
            }
        });
    };

    paint_row(ui, header, true);
    ui.add_space(4.0);
    ui.separator();
    for row in rows {
        paint_row(ui, row, false);
    }
    ui.add_space(10.0);
}

fn align_cell(ui: &mut egui::Ui, aligns: &[Align], ci: usize, cell: &[Inline], header: bool) {
    let flat = md::flat_text(cell);
    let visuals = ui.visuals();
    let rt = if header {
        egui::RichText::new(flat)
            .strong()
            .color(visuals.strong_text_color())
    } else {
        egui::RichText::new(flat).color(visuals.text_color())
    };
    let label = match aligns.get(ci).copied().unwrap_or(Align::None) {
        Align::None | Align::Left => egui::Label::new(rt),
        Align::Center => egui::Label::new(rt).halign(egui::Align::Center),
        Align::Right => egui::Label::new(rt).halign(egui::Align::Max),
    };
    ui.add(label.wrap());
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::md;

    /// A no-op handler for tests (every click falls through to the browser).
    fn no_link() -> impl FnMut(&str) -> bool {
        move |_: &str| false
    }

    #[test]
    fn paint_full_fixture_does_not_panic() {
        let body = "# top\n\npara **bold** and `code` and [link](https://x)\n\n> quote line 1\n> quote line 2\n\n- tight a\n- *emphasis* item\n\n1. ordered one\n2. ordered two\n   - nested under two\n\n```rust\nfn main() {}\n```\n\n| c1 | c2 |\n|---|---:|\n| a | 9 |\n\n---\n\n`<raw html>`\n";
        let doc = md::parse(body);
        let mut h = no_link();
        egui::__run_test_ui(|ui| {
            ui.vertical(|ui| {
                paint_doc_with(ui, &doc, &mut h);
            });
        });
    }

    #[test]
    fn paint_list_with_nested_items() {
        let doc = md::parse("- an *em* and `code`\n- second\n  - nested");
        let mut h = no_link();
        egui::__run_test_ui(|ui| {
            ui.vertical(|ui| {
                paint_doc_with(ui, &doc, &mut h);
            });
        });
    }

    #[test]
    fn paint_quote_with_nested_list() {
        let doc = md::parse("> - item one\n> - item two\n>   - sub under two\n");
        let mut h = no_link();
        egui::__run_test_ui(|ui| {
            ui.vertical(|ui| {
                paint_doc_with(ui, &doc, &mut h);
            });
        });
    }

    #[test]
    fn soft_breaks_become_spaces_hard_breaks_stay_newlines() {
        let doc = md::parse("first line\nsecond line\nthird line");
        let Block::Paragraph { inlines } = &doc.blocks[doc.root[0]] else {
            panic!("expected a paragraph");
        };
        egui::__run_test_ui(|ui| {
            let ink = Ink::new(ui, 0.0);
            let mut job = LayoutJob {
                break_on_newline: true,
                ..Default::default()
            };
            append_inlines(&mut job, inlines, &ink, Wrap::default());
            assert_eq!(job.text, "first line second line third line");
        });

        let doc = md::parse("alpha  \nbeta");
        let Block::Paragraph { inlines } = &doc.blocks[doc.root[0]] else {
            panic!("expected a paragraph");
        };
        egui::__run_test_ui(|ui| {
            let ink = Ink::new(ui, 0.0);
            let mut job = LayoutJob {
                break_on_newline: true,
                ..Default::default()
            };
            append_inlines(&mut job, inlines, &ink, Wrap::default());
            assert_eq!(job.text, "alpha\nbeta");
        });
    }

    #[test]
    fn paint_checklist_gfm_and_non_gfm() {
        let doc = md::parse("- [ ] a\n- [x] b\n- [i] c\n- [?] d\n- [-] e\n- [~] f\n- [X] g");
        let mut h = no_link();
        egui::__run_test_ui(|ui| {
            ui.vertical(|ui| {
                let list_idx = doc.root[0];
                let out = paint_checklist(ui, &doc, list_idx, &mut h);
                assert_eq!(out, ChecklistInteraction::default());
            });
        });
    }
}
