//! Home (PLAN-GUI §6.13): the launch screen when a path is *not* the
//! launch target and at least one root exists.
//!
//! Layout: a centred `kb` heading, a search field that live-fires as you
//! type (results shown inline below the field; a single hit auto-opens —
//! see `App::fold_event`'s `Evt::SearchResults` rule), and a tight row of
//! action buttons (Open existing page, Create new, Open Markdown file).
//!
//! The `in-flight` + `q_match` machinery lives in `app.rs`
//! (`home_search_in_flight` + `tick_home_search`); this module is pure
//! paint + intent routing.

use eframe::egui;

use crate::app::App;

/// Paint the Home screen.
pub fn paint(ui: &mut egui::Ui, app: &mut App) {
    // Snapshot everything we render from up front (all immutable reads), so
    // the mutable calls below (`state_mut`, `open_page`) don't fight a still
    // -live borrow.
    let query = app.state().search.query.clone();
    let searching = app.home_search_in_flight().is_some();
    let rows: Vec<crate::state::SearchHit> = app.state().search.rows.clone();
    let has_results = !rows.is_empty();

    // --- Header block (title + search field + action row) ---------------
    // Vertically centre it while there are no results yet (the "launch
    // screen" look). Once results exist we top-align so the list has room
    // to scroll. `est` is a rough height of the block below.
    if !has_results {
        let est = 140.0; // heading + field + action row + gaps
        let avail = ui.available_height();
        if avail - est > 0.0 {
            ui.add_space((avail - est) / 2.0);
        }
    }

    ui.vertical_centered(|ui| {
        ui.heading("kb");
        ui.add_space(10.0);

        // The search field. Bound to the shared query; `tick_home_search`
        // (run every frame from `App::ui`) turns the current text into a
        // live `Cmd::Search`. A single-row result auto-opens in the fold.
        let width = ui.available_width().min(560.0);
        let mut local = query.clone();
        let resp = ui.add_sized(
            egui::vec2(width, 40.0),
            egui::TextEdit::singleline(&mut local)
                .hint_text("type a query, page title, tag, or uuid…")
                .desired_width(width),
        );
        // Canonical egui pattern: a focused single-line field surrenders
        // focus on Enter-*press*, so detect the run on `lost_focus` + the
        // Enter press. An explicit Enter opens the top hit if one is ready.
        if resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
            app.state_mut().search.query = local;
            if let Some(abs) = app.state().search.rows.first().map(|h| h.abs_path.clone()) {
                app.open_page(&abs);
            }
            return;
        }
        // Live-update the shared query so `tick_home_search` and the Cmd+K
        // overlay both see the current text.
        app.state_mut().search.query = local;

        // Action row — tight spacing (the plan: "buttons close under the
        // input, not stranded far below").
        ui.add_space(8.0);
        ui.horizontal_centered(|ui| {
            if ui.button("Open existing page…").clicked() {
                let abs = app
                    .state()
                    .pages
                    .first()
                    .map(|p| p.abs_path.clone());
                if let Some(abs) = abs {
                    app.open_page(&abs);
                }
            }
            ui.add_space(4.0);
            if ui.button("Create new page…").clicked() {
                app.open_create_note();
            }
            ui.add_space(4.0);
            if ui.button("Open Markdown file…").clicked() {
                crate::ui::welcome::picker_open_file(app);
            }
        });
    });

    // --- Results / placeholders -----------------------------------------
    ui.add_space(14.0);
    if has_results {
        if rows.len() == 1 {
            ui.weak("1 match");
        } else {
            ui.weak(format!("{} matches", rows.len()));
        }
        ui.add_space(4.0);
        egui::ScrollArea::vertical().max_height(360.0).show(ui, |ui| {
            for hit in &rows {
                let title = hit.title.clone().unwrap_or_else(|| hit.id.clone());
                let resp = ui
                    .selectable_label(false, format!("▤ {title}"))
                    .on_hover_text(&hit.rel_path);
                if resp.clicked() {
                    app.open_page(&hit.abs_path);
                    return;
                }
                ui.weak(hit.rel_path.clone());
                ui.add_space(3.0);
            }
        });
    } else if searching {
        ui.weak("Searching…");
    } else if !query.trim().is_empty() {
        ui.weak("No matching pages");
    }
}
