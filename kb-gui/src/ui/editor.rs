//! The raw Markdown editor (PLAN-GUI §6.5 / G2).
//!
//! A full-height `TextEdit::multiline` (code_editor / monospace) whose
//! line-number gutter is a **custom extended TextEdit** (G4 "LineNumberedEditor").
//! The gutter is toggleable at runtime via a "line numbers" checkbox in the
//! header. Persisted in `AppState::show_line_numbers`.
//!
//! The gutter is *guaranteed* to be row-aligned with the code by
//! construction: instead of pre-laying-out the body at a guessed wrap
//! width, we paint the numbers from the **galley the `TextEdit` itself
//! returned** (`TextEditOutput::galley` / `galley_pos`). That galley is
//! the one being painted, already at the real wrap width, so each gutter
//! number can be placed at the first visual row of its source line (a
//! soft-wrapped line contributes several visual rows; only the last one
//! `ends_with_newline`). Because the y coordinate is derived from
//! `galley_pos`, the numbers follow the text through **scrolling** too.
//! That is exactly what "line numbers = source lines, even with word
//! wrap" means.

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
    let gutter_stroke = ui.visuals().widgets.noninteractive.bg_stroke;

    let pending_target = app.state().scroll_sync_pending;
    let mut new_anchor: Option<usize> = None;
    let mut scroll_applied = false;

    // The ONE vertical (and horizontal, for very long lines) scroll area.
    // `auto_shrink(false)` so it never "shrinks to fit" and hides lines.
    egui::ScrollArea::both()
        .id_salt("kb-editor-scroll")
        .auto_shrink(false)
        .show(ui, |ui_inner| {
            ui_inner.set_min_size(ui_inner.available_size());
            ui_inner.horizontal_top(|ui_row| {
                // Reserve the gutter column BEFORE the TextEdit so the
                // TextEdit wraps in the remaining width. Only the column's
                // x range is needed here; the numbers are painted *after*
                // the TextEdit, using the exact galley it laid out (see
                // below), so they cannot drift from the painted text.
                let gutter_rect = if line_numbers_on {
                    let h = line_count as f32 * line_height;
                    Some(
                        ui_row
                            .allocate_response(Vec2::new(gutter_width, h), Sense::hover())
                            .rect,
                    )
                } else {
                    None
                };

                // ---- The TextEdit ----------------------------------------
                // `.code_editor()` = monospace + focus lock. It wraps at
                // the row's remaining width; the outer `ScrollArea::both`
                // handles scrolling. `desired_rows(80)` gives it a stable
                // minimum height.
                let out = egui::TextEdit::multiline(&mut text)
                    .code_editor()
                    .desired_width(f32::INFINITY)
                    .desired_rows(80)
                    .show(ui_row);

                let ends_with_newline: Vec<bool> = out
                    .galley
                    .rows
                    .iter()
                    .map(|r| r.ends_with_newline)
                    .collect();
                let map = source_line_first_row(&ends_with_newline, line_count);

                // ---- Scroll sync (Raw ↔ Formatted) ----------------------
                // Anchor = byte offset in the full body (which includes
                // frontmatter). Applying the pending target scrolls to the
                // target source line; otherwise record the line at the top
                // of the viewport for the next toggle.
                let clip_top = ui_row.clip_rect().top();
                if let Some(byte) = pending_target {
                    let line = super::scroll_sync::line_for_byte(&text, byte)
                        .min(line_count.saturating_sub(1));
                    let row_idx = map.get(line).copied().unwrap_or(0);
                    let (y, h) = out
                        .galley
                        .rows
                        .get(row_idx)
                        .map(|r| (out.galley_pos.y + r.pos.y, r.size.y.max(1.0)))
                        .unwrap_or((out.galley_pos.y, line_height));
                    let rect = egui::Rect::from_min_size(
                        Pos2::new(
                            ui_row.clip_rect().left(),
                            y + ui_row.spacing().item_spacing.y,
                        ),
                        Vec2::new(1.0, h),
                    );
                    ui_row.scroll_to_rect_animation(
                        rect,
                        Some(egui::Align::TOP),
                        egui::style::ScrollAnimation::none(),
                    );
                    scroll_applied = true;
                    new_anchor = Some(byte);
                } else {
                    let top_row = out
                        .galley
                        .rows
                        .iter()
                        .enumerate()
                        .find(|(_, r)| out.galley_pos.y + r.pos.y + r.size.y > clip_top + 0.5)
                        .map(|(i, _)| i)
                        .unwrap_or(0);
                    let source_line = ends_with_newline[..top_row].iter().filter(|&&b| b).count();
                    new_anchor = Some(super::scroll_sync::line_start_byte(&text, source_line));
                }

                // ---- Line numbers ----------------------------------------
                // Paint from `out.galley` / `out.galley_pos`: the galley
                // the TextEdit *actually* painted, at the real wrap width.
                // `galley_pos` is a screen coordinate (it includes the
                // ScrollArea's current offset), so the numbers scroll with
                // the text. `source_line_first_row` maps each source line to
                // its first visual row, so wrapped lines keep one number.
                if let Some(gutter_rect) = gutter_rect {
                    let painter = ui_row.painter();
                    let x_right = gutter_rect.max.x - GUTTER_RIGHT_PAD + 1.0;

                    for (i, row_idx) in map.iter().enumerate() {
                        let y_center = out
                            .galley
                            .rows
                            .get(*row_idx)
                            .map(|r| out.galley_pos.y + r.pos.y + r.row.size.y / 2.0)
                            .unwrap_or(
                                out.galley_pos.y + i as f32 * line_height + line_height / 2.0,
                            );
                        painter.text(
                            Pos2::new(x_right, y_center),
                            Align2::RIGHT_CENTER,
                            (i + 1).to_string(),
                            font_id.clone(),
                            weak_text_color,
                        );
                    }

                    // Vertical separator: span the whole painted text, not
                    // just the (possibly shorter) gutter allocation.
                    let bottom = out.response.response.rect.max.y.max(gutter_rect.max.y);
                    painter.vline(
                        gutter_rect.max.x - 1.0,
                        gutter_rect.min.y..=bottom,
                        gutter_stroke,
                    );
                }
            });
        });

    if let Some(anchor) = new_anchor {
        app.state_mut().scroll_anchor = anchor;
    }
    if scroll_applied {
        app.state_mut().scroll_sync_pending = None;
    }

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

    /// Lay out `text` exactly like the editor's `TextEdit` does (monospace,
    /// `keep_trailing_whitespace`, no explicit line-height override — the
    /// real widget lays each line out with the default row height).
    fn layout_galley(text: &str, wrap_width: f32) -> std::sync::Arc<egui::Galley> {
        let ctx = egui::Context::default();
        let mut galley = None;
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::Vec2::new(800.0, 600.0),
            )),
            ..Default::default()
        };
        ctx.run_ui(input, |ui| {
            let font_id = egui::TextStyle::Monospace.resolve(ui.style());
            let mut job = egui::text::LayoutJob::simple(
                text.to_owned(),
                font_id,
                egui::Color32::WHITE,
                wrap_width,
            );
            job.keep_trailing_whitespace = true;
            galley = Some(ui.fonts_mut(|f| f.layout_job(job)));
        })
        .drop_without_applying_deltas();
        galley.expect("the UI pass should have laid out the text")
    }

    fn row_text(galley: &egui::Galley, row: usize) -> String {
        galley.rows[row].row.glyphs.iter().map(|g| g.chr).collect()
    }

    /// Short text, no wrapping: every source line gets a number and the
    /// numbers sit on consecutive visual rows.
    #[test]
    fn short_text_gutter_tracks_each_line() {
        let galley = layout_galley("alpha\nbeta\ngamma", 10_000.0);
        let ends: Vec<bool> = galley.rows.iter().map(|r| r.ends_with_newline).collect();
        let map = source_line_first_row(&ends, 3);
        assert_eq!(map, [0, 1, 2], "one number per source line");
        assert_eq!(row_text(&galley, map[0]), "alpha");
        assert_eq!(row_text(&galley, map[1]), "beta");
        assert_eq!(row_text(&galley, map[2]), "gamma");
    }

    /// Long text with word wrap: the first source line wraps into several
    /// visual rows, but the following numbers must still land on the first
    /// visual row of *their* source line (not drift by the wrap count).
    #[test]
    fn wrapped_text_gutter_marks_first_row_of_each_source_line() {
        let text = "one two three four five six seven eight nine ten\nalpha\nbeta";
        let galley = layout_galley(text, 70.0);
        let ends: Vec<bool> = galley.rows.iter().map(|r| r.ends_with_newline).collect();
        let map = source_line_first_row(&ends, 3);

        assert_eq!(map.len(), 3);
        assert!(
            map[1] > 1,
            "the long first line should wrap to more than one visual row"
        );
        assert!(
            map[1] > map[0] && map[2] > map[1],
            "numbers must stay in source-line order"
        );
        assert_eq!(row_text(&galley, map[1]), "alpha");
        assert_eq!(row_text(&galley, map[2]), "beta");
    }
}
