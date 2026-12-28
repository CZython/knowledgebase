//! The search overlay (PLAN-GUI §6.8 / §6.9): a centred modal box over the
//! shell, opened with `Cmd/Ctrl+K` (or a click on the 🔎 button).
//!
//! G1 wires the functional surface:
//! - A single-line input bound to `SearchView::query`; `Enter` runs the
//!   query through the worker (`run_search`) and the results paint in the
//!   box below the input.
//! - A scope chip (when the rail selection is a gate term) —
//!   `in <gate>` — rendered next to the input.
//! - The results list (cursor-walkable with `↑`/`↓`; `Enter` opens the
//!   top hit). Each row: `type:slug` + (optional) description, and a muted
//!   `rel_path` line.
//! - `Esc` / clicking the backdrop closes the overlay.
//!
//! The overlay paints only when `SearchView::open` is `true`; it is a no-op
//! otherwise, so `ui/mod.rs` can call it unconditionally.

use eframe::egui;

use crate::app::App;
use crate::state::CollectionKey;

/// Paint the overlay when it is open (no-op otherwise). Called last in the
/// paint pass so it renders *over* the shell.
pub fn paint_if_open(app: &mut App, ui: &mut egui::Ui) {
    if !app.state().search.open {
        return;
    }
    // Only treat clicks outside the box as backdrop clicks after it has been
    // open for at least one frame. Otherwise the very click on the 🔎 button
    // that opened the overlay would immediately count as "outside" and close
    // it again on the same frame.
    let was_open_id = egui::Id::unique("kb_search_overlay_was_open");
    let was_open = ui
        .ctx()
        .data(|d| d.get_temp::<bool>(was_open_id).unwrap_or(false));
    let mut open = true;
    let mut close_requested = false;
    let window = egui::Window::new("Search")
        .open(&mut open)
        .collapsible(false)
        .resizable(false)
        .min_width(560.0)
        .show(ui.ctx(), |ui| {
            close_requested = paint_box(ui, app);
        });
    // The title-bar close button (enabled by `.open`) flips `open` to false;
    // a click on the backdrop outside the window also closes the overlay.
    if let Some(w) = window {
        if was_open {
            let rect = w.response.rect;
            let clicked_outside = ui.input(|i| {
                i.pointer.any_click()
                    && i.pointer
                        .interact_pos()
                        .is_some_and(|pos| !rect.contains(pos))
            });
            close_requested |= clicked_outside;
        }
    }
    if (!open || close_requested) && app.state().search.open {
        app.toggle_search(None);
    }
    ui.ctx()
        .data_mut(|d| d.insert_temp(was_open_id, app.state().search.open));
}

/// Paint the overlay contents. Returns `true` when the overlay should close.
fn paint_box(ui: &mut egui::Ui, app: &mut App) -> bool {
    // Escape closes the overlay (the plan's "Esc closes").
    if ui.input(|i| i.key_pressed(egui::Key::Escape)) {
        return true;
    }

    // The query field. We paint a *local* copy each frame (egui wants an
    // owned `&mut String`), and write it back into the shared state only
    // when it actually changed.
    let mut query = app.state().search.query.clone();
    let resp = ui.add(
        egui::TextEdit::singleline(&mut query)
            .hint_text("query, tag:, or uuid — Enter to search")
            .desired_width(ui.available_width()),
    );
    // Hand the input focus on the first paint after opening (one-shot). egui
    // does not auto-focus the first widget of a freshly opened Window, so
    // without this the user would have to click the field before typing.
    // One-shot (not every frame): re-requesting focus *after* the TextEdit's
    // own `surrender_focus(Enter)` re-asserts it and masks `lost_focus`, so
    // the Enter-run guard below could never fire.
    {
        let search = &mut app.state_mut().search;
        if search.focus_next {
            search.focus_next = false;
            resp.request_focus();
        }
    }
    if resp.changed() {
        app.state_mut().search.query = query.clone();
    }

    // Scope chip: present when the rail selection is a gate term.
    if let CollectionKey::Term(gate) = &app.state().collection {
        ui.weak(format!("  (scoping: in {gate})"));
    }

    // Enter runs the search. Use egui's canonical pattern (see the `TextEdit`
    // doc comment): a focused *single-line* field surrenders focus on
    // Enter-press, so the run is detected on `lost_focus && key_pressed(Enter)`.
    // The prior `key_released && has_focus` guard never fired, because by the
    // release frame `has_focus` had already read `false` after the surrender.
    // The early `return` also keeps the results-list `Enter` below from firing
    // on the same frame.
    if resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
        app.run_search();
        return false;
    }

    // Results.
    let rows: Vec<crate::state::SearchHit> = app.state().search.rows.clone();
    let cursor = app.state().search.cursor;

    ui.add_space(8.0);

    if rows.is_empty() {
        if app.state().search.query.trim().is_empty() {
            ui.weak("type a query and press Enter…");
        } else {
            ui.weak("no matching pages");
        }
        return false;
    }

    ui.weak(format!("{} result(s)", rows.len()));
    ui.add_space(4.0);

    let mut hit_clicked = false;
    egui::ScrollArea::vertical()
        .id_salt("search_results")
        .auto_shrink([false, false])
        .max_height(360.0)
        .show(ui, |ui| {
            for (i, hit) in rows.iter().enumerate() {
                let is_cursor = i == cursor;
                let title = hit.title.clone().unwrap_or_else(|| hit.id.clone());
                let sub = format!("{} · {}", hit.type_, hit.rel_path);

                // Cursor-walk with the arrows. Mutating the cursor here
                // does not re-fire the search (the query is unchanged).
                let resp = ui
                    .selectable_label(is_cursor, format!("▤ {title}"))
                    .on_hover_text(&sub);

                if resp.clicked() {
                    open_hit(app, hit);
                    hit_clicked = true;
                    break;
                }
                ui.weak(sub.clone());
                if !hit.gates.is_empty() {
                    ui.weak(format!("  in {}", hit.gates));
                }
                ui.add_space(4.0);
            }
        });
    if hit_clicked {
        return true;
    }

    // Arrow-key cursor navigation.
    if ui.input(|i| i.key_pressed(egui::Key::ArrowDown)) {
        if cursor + 1 < rows.len() {
            app.state_mut().search.cursor = cursor + 1;
        }
    } else if ui.input(|i| i.key_pressed(egui::Key::ArrowUp)) && cursor > 0 {
        app.state_mut().search.cursor = cursor - 1;
    }
    // Enter on the list (field not focused) opens the cursor row. The field
    // is genuinely unfocused here, so no focus-surrender timing to contend
    // with. Using `key_pressed` (not `key_released`) keeps a slow Enter tap
    // (release in the frame after the search fired) from immediately opening
    // the top row.
    if !resp.has_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
        if let Some(hit) = rows.get(cursor) {
            open_hit(app, hit);
            return true;
        }
    }
    false
}

/// Open the clicked / cursor search hit: navigate into the page. The
/// caller closes the overlay after the paint pass.
fn open_hit(app: &mut App, hit: &crate::state::SearchHit) {
    let abs = hit.abs_path.clone();
    app.open_page(&abs);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{LaunchRoute, ThemeChoice};

    fn run_frame(ctx: &egui::Context, app: &mut App, events: Vec<egui::Event>) {
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1000.0, 700.0),
            )),
            events,
            ..Default::default()
        };
        ctx.run_ui(input, |ui| {
            paint_if_open(app, ui);
        })
        .drop_without_applying_deltas();
    }

    #[test]
    fn escape_closes_search_overlay() {
        let mut app = App::new(None, LaunchRoute::Home, ThemeChoice::Dark);
        app.open_search(None);
        let ctx = egui::Context::default();

        run_frame(&ctx, &mut app, vec![]);
        assert!(app.state().search.open);

        run_frame(
            &ctx,
            &mut app,
            vec![egui::Event::Key {
                key: egui::Key::Escape,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::default(),
            }],
        );
        assert!(!app.state().search.open);
    }
}
