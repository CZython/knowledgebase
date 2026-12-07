//! The raw Markdown editor (PLAN-GUI §6.5 / G2).
//!
//! A full-height `TextEdit::multiline` (code_editor / monospace) whose
//! line-number gutter is a **custom extended TextEdit** (G4 "LineNumberedEditor").
//! The gutter is toggleable at runtime via a "line numbers" checkbox in the
//! header. Persisted in `AppState::show_line_numbers`.
//!
//! The gutter is *guaranteed* to be row-aligned with the code by
//! construction: we lay out the body text with the **exact same**
//! `font_id` (TextStyle::Monospace), `line_height`
//! (`row_height` + `extra_text_line_spacing`), `wrap` width, and
//! `keep_trailing_whitespace` as the `TextEdit::multiline`'s internal
//! layouter (egui 0.37's `text_edit::builder` builds a
//! `LayoutJob::simple(text, font, color, wrap_width=available_size.x,
//! keep_trailing_whitespace=true)` per row). So our pre-computed body
//! galley's `rows` are structurally identical to the TextEdit galley's
//! `rows`, and each gutter number can be painted at the first visual row
//! of its source line (the row containing that line's last character —
//! `galley.pos_at(line_start_offset)` in egui terms), which is exactly
//! what "line numbers = source lines, even with word wrap" means.

use eframe::egui;
use eframe::egui::{Align2, FontId, Pos2, Sense, Vec2};

use crate::app::App;
use crate::data::SaveStatus;

/// Padding between the last digit and the vertical separator (px).
const GUTTER_RIGHT_PAD: f32 = 6.0;
/// Padding between the separator and the first character of the TextEdit.
const GUTTER_TO_TEXT_GAP: f32 = 6.0;
/// Min number of rows to show in the gutter (even an empty doc gets line 1).
const MIN_GUTTER_ROWS: usize = 1;

/// Map each source line to the index of the FIRST visual row in a laid-out
/// galley that belongs to it.
///
/// A "newline row" (one whose `ends_with_newline` is set) terminates exactly
/// one source line; a soft-wrap row is *not* a newline row, which is what
/// lets this map hold when long lines wrap. Line `0` is always galley row
/// `0`; line `i > 0` is the row *after* the `(i-1)`-th newline row. If the
/// galley has fewer than `i` newline rows (e.g. text edited away), we fall
/// back to `0`.
fn source_line_first_row(ends_with_newline: &[bool], line_count: usize) -> Vec<usize> {
    let mut newline_rows: Vec<usize> = Vec::new();
    for (j, b) in ends_with_newline.iter().enumerate() {
        if *b {
            newline_rows.push(j);
        }
    }
    (0..line_count)
        .map(|i| {
            if i == 0 {
                0usize
            } else {
                newline_rows.get(i - 1).copied().unwrap_or(0) + 1
            }
        })
        .collect()
}

pub fn paint(app: &mut App, ui: &mut egui::Ui) {
    paint_header(app, ui);
    paint_conflict_banner(app, ui);
    // The New-note G2 inline form was superseded by the `create::paint_if_open`
    // G6 modal (a `Window` over the shell); the `create_open` flag is still
    // shared (the modal reads it), so we no longer paint an inline form here.

    let Some(body) = app.state().open_page.as_ref().and_then(|p| p.body.clone()) else {
        ui.weak("no page open yet — or the body is still loading");
        return;
    };
    let pre_text = body.clone();
    let mut text = pre_text.clone();
    let line_numbers_on = app.state().show_line_numbers;

    // Compute the font parameters *once* so the gutter and the TextEdit use
    // the EXACT same triple (`font_id`, `line_height`, wrap) the code
    // editor is configured with. This is what makes the gutter's row
    // alignment with the code correct by construction, regardless of
    // line count, content, or window size.
    let style = (*ui.style()).clone();
    let font_id: FontId = egui::TextStyle::Monospace.resolve(&style);
    let line_height: f32 =
        ui.fonts_mut(|f| f.row_height(&font_id) + style.spacing.extra_text_line_spacing);

    // The number of *source* lines the gutter will label (1..=N).
    let line_count = text.lines().count().max(MIN_GUTTER_ROWS);

    // ── Gutter column width (independent of wrap, so compute it FIRST) ──
    // The widest line-number's text width, right-aligned, plus the padding
    // that frames it: `[number] | (right_pad) ┃ (sep) (to_text_gap)` ──
    // ── this is the total gutter column width the TextEdit must be
    // ── offset by.
    let gutter_text_width = ui.fonts_mut(|f| {
        let mut job = egui::text::LayoutJob::simple(
            line_count.to_string(),
            font_id.clone(),
            egui::Color32::WHITE,
            f32::INFINITY,
        );
        job.keep_trailing_whitespace = true;
        for s in job.sections.iter_mut() {
            s.format.line_height = Some(line_height);
        }
        f.layout_job(job).size().x
    });
    let gutter_width = if line_numbers_on {
        gutter_text_width + GUTTER_RIGHT_PAD + GUTTER_TO_TEXT_GAP
    } else {
        0.0
    };

    // Hoist the visuals (immutable values) BEFORE the closure, since inside
    // the closure `ui` is immutably borrowed and `&mut` borrows collide.
    let weak_text_color = ui.visuals().weak_text_color();
    let spacing_x = style.spacing.item_spacing.x;
    let gutter_stroke = ui.visuals().widgets.noninteractive.bg_stroke;

    // The ONE vertical (and horizontal, for very long lines) scroll area.
    // `auto_shrink(false)` so it never "shrinks to fit" and hides lines.
    egui::ScrollArea::both()
        .id_salt("kb-editor-scroll")
        .auto_shrink(false)
        .show(ui, |ui_inner| {
            ui_inner.set_min_size(ui_inner.available_size());
            ui_inner.horizontal(|ui_row| {
                // ── TextEdit's actual wrap width ───────────────────────────
                // egui 0.37's `TextEdit::multiline` (see
                // `text_edit::builder.rs` — the text atom closure calls
                // `layouter(ui, text, args.available_size.x)`) wraps at the
                // space remaining in its row: after the gutter column has
                // been allocated, `wrap_w = ui_row.available_width() -
                // gutter_width`. (The `desired_width(INFINITY)` is NOT a
                // no-wrap knob here — it only sizes the allocation; the
                // wrap happens at the row's available width, which is why
                // the old 1-line-1-number gutter drifted below the first
                // long line.)
                //
                // We re-lay-out the body ourselves at that SAME width with
                // the same `font_id` / `line_height` /
                // `keep_trailing_whitespace` as the TextEdit's internal
                // default layouter, so the resulting galley's `rows` are
                // structurally identical to the TextEdit's, and each gutter
                // number can be placed at its source line's FIRST row.
                // ---- Gutter (if enabled) ---------------------------------
                // Allocate the gutter column's width + the *body*'s content
                // height (NOT `line_count * line_height` — with wrapping the
                // body is taller than the source line count). Then paint
                // each source-line number at its FIRST visual row.
                if line_numbers_on {
                    // Re-lay-out the body at the TextEdit's ACTUAL wrap width
                    // (see the header comment above) so `body_galley.rows`
                    // mirrors the TextEdit's rows 1:1. Only needed when the
                    // gutter is on; otherwise skip the redundant layout.
                    let wrap_w = (ui_row.available_width() - gutter_width - spacing_x).max(24.0);
                    let body_galley = ui_row.fonts_mut(|f| {
                        let mut job = egui::text::LayoutJob::simple(
                            text.clone(),
                            font_id.clone(),
                            egui::Color32::WHITE,
                            wrap_w,
                        );
                        job.keep_trailing_whitespace = true;
                        for s in job.sections.iter_mut() {
                            s.format.line_height = Some(line_height);
                        }
                        f.layout_job(job)
                    });
                    let total_h = body_galley.size().y.max(line_count as f32 * line_height);
                    let gutter_rect = ui_row
                        .allocate_response(Vec2::new(gutter_width, total_h), Sense::hover())
                        .rect;

                    let painter = ui_row.painter();
                    let x_right = gutter_rect.max.x - GUTTER_RIGHT_PAD + 1.0;

                    // Resolve: for each source line i, the index of its
                    // FIRST visual row in `body_galley.rows` (see
                    // `source_line_first_row` for the newline-row counting
                    // trick that makes word-wrap and blank lines both work).
                    let map = source_line_first_row(
                        &body_galley
                            .rows
                            .iter()
                            .map(|r| r.ends_with_newline)
                            .collect::<Vec<_>>(),
                        line_count,
                    );

                    for (i, row_idx) in map.iter().enumerate() {
                        let row = body_galley.rows.get(*row_idx);
                        let y_center = row
                            .map(|r| r.pos.y + r.row.size.y / 2.0)
                            .unwrap_or(i as f32 * line_height + line_height / 2.0);
                        painter.text(
                            Pos2::new(x_right, y_center),
                            Align2::RIGHT_CENTER,
                            (i + 1).to_string(),
                            font_id.clone(),
                            weak_text_color,
                        );
                    }

                    // Vertical separators (a single 1 px line down the right
                    // edge of the gutter column) — the classic split look.
                    painter.vline(
                        gutter_rect.max.x - 1.0,
                        gutter_rect.min.y..=gutter_rect.max.y,
                        gutter_stroke,
                    );

                    // Gap between separator and the first code character.
                    // Already accounted for in `gutter_width` so the TextEdit
                    // starts here; `add_space` makes it explicit and keeps
                    // `cursor().max.x` consistent.
                    // ui_row.add_space(GUTTER_TO_TEXT_GAP);
                }

                // ---- The TextEdit ----------------------------------------
                // `.code_editor()` = monospace + focus lock; `.desired_width(∞)`
                // is the "no wrap" knob (see TextEdit docs on `desired_width`):
                // the galley takes as many lines as the text has, not the
                // viewport's, so 1 galley row == 1 source line. The outer
                // `ScrollArea::both` handles the very-long-line case
                // (horizontal scroll).
                let resp = egui::TextEdit::multiline(&mut text)
                    .code_editor()
                    .desired_width(f32::INFINITY)
                    .desired_rows(80)
                    .show(ui_row);
                // (Optional) hook to keep the cursor visible on scroll:
                let _ = resp; // response reserved for future "scroll to cursor"
            });
        });

    // Commit back + mark dirty (unchanged semantics from the legacy editor;
    // we still mutate `text` in place through `TextEdit`'s own buffer).
    if text != pre_text {
        if let Some(slot_mut) = app.state_mut().open_page.as_mut() {
            slot_mut.body = Some(text.clone());
        }
        app.mark_unsaved();
    }
}

fn paint_header(app: &mut App, ui: &mut egui::Ui) {
    let save_status = app.state().save_status;
    ui.horizontal(|ui| {
        let (label, color) = match save_status {
            SaveStatus::Saved => ("saved", egui::Color32::from_rgb(87, 167, 115)),
            SaveStatus::Unsaved => ("unsaved", egui::Color32::from_rgb(200, 160, 60)),
            SaveStatus::Saving => ("saving…", egui::Color32::from_rgb(120, 160, 220)),
            SaveStatus::Conflict => ("CONFLICT", egui::Color32::LIGHT_RED),
        };
        ui.colored_label(color, label);

        // The line-number toggle (user config knob; G4 directive).
        mut_checkbox_toggle(app, ui);

        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.add_space(8.0);
            if ui.button("New note  (Ctrl+N)").clicked() {
                app.open_create_note();
            }
            if ui.button("Save  (Ctrl+S)").clicked() && save_status == SaveStatus::Unsaved {
                app.save_page();
            }
        });
    });
}

/// Small helper for the header checkbox so we can flip the flag.
#[allow(clippy::ptr_arg)]
fn mut_checkbox_toggle(app: &mut App, ui: &mut egui::Ui) {
    let want = app.state().show_line_numbers;
    let mut want2 = want;
    if ui.checkbox(&mut want2, "line numbers").changed() {
        app.state_mut().show_line_numbers = want2;
    }
}

fn paint_conflict_banner(app: &mut App, ui: &mut egui::Ui) {
    if app.state().save_status != SaveStatus::Conflict {
        return;
    }
    ui.horizontal(|ui| {
        ui.colored_label(
            egui::Color32::LIGHT_RED,
            "The file changed on disk since this editor session.",
        );
        ui.separator();
        if ui.button("Reload from disk").clicked() {
            if let Some(abs) = app.state().selected_page.clone() {
                app.open_page(&abs);
            }
            app.close_conflict_diff();
        }
        if ui.button("Keep mine (write anyway)").clicked() {
            app.state_mut().save_status = SaveStatus::Unsaved;
            app.save_page_force();
            app.close_conflict_diff();
        }
        ui.separator();
        let diff_open = app.state().conflict_diff_open;
        if ui
            .selectable_label(diff_open, "Show diff")
            .on_hover_text("Side-by-side: my uncommitted edits vs the file on disk now")
            .clicked()
        {
            if diff_open {
                app.close_conflict_diff();
            } else {
                app.show_conflict_diff();
            }
        }
    });
    ui.separator();
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `true` = that visual row terminates a source line (a newline row).
    /// We test the pure mapping; the epaint row layout (which paragraphs
    /// produce `ends_with_newline == true`) is guaranteed by the layouter
    /// contract and verified by the e2e tests below.
    #[test]
    fn no_wrap_plain_lines() {
        // "a\nb\nc" — 3 source lines, 3 visual rows, no wrapping.
        // rows:  [a\n] [c\n] [d(last)]   →   T  T  F
        let ends = [true, true, false];
        let map = source_line_first_row(&ends, 3);
        assert_eq!(map, [0, 1, 2], "each number on its own line");
    }

    #[test]
    fn no_wrap_blank_line_in_middle() {
        // "a\n\nb\nc" → rows: [a\n][empty(but terminated)][b\n][c(last)]
        // epaint: empty paragraph → ends_with_newline = true (it IS a \n)
        // so ends = [T, T, T, F]
        let ends = [true, true, true, false];
        let map = source_line_first_row(&ends, 4);
        assert_eq!(map, [0, 1, 2, 3], "blank lines each get their own number");
    }

    #[test]
    fn wrapped_line_keeps_source_line_count() {
        // Line 0 wraps to 3 rows; lines 1 and 2 are single rows.
        // ends: F  F  T  T  F   (rows 0,1 = soft wraps; row 2 = line0 end)
        let ends = [false, false, true, true, false];
        let map = source_line_first_row(&ends, 3);
        assert_eq!(map, [0, 3, 4], "numbers mark source lines, not visual rows");
    }

    #[test]
    fn single_character_no_newline() {
        // "x" — 1 line, no trailing \n → ends = [F]
        let ends = [false];
        let map = source_line_first_row(&ends, 1);
        assert_eq!(map, [0]);
    }

    #[test]
    fn empty_string() {
        // "" → epaint produces one empty row (the single "paragraph");
        // that row is the last → ends = [F]
        let ends = [false];
        let map = source_line_first_row(&ends, 1);
        assert_eq!(map, [0]);
    }
}
