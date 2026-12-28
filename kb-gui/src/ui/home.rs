//! Home (PLAN-GUI §6.13): the launch screen when a path is *not* the
//! launch target and at least one root exists.
//!
//! Layout: a centred `kb` heading, a search field that live-fires as you
//! type (results shown inline below the field), and a tight row of action
//! buttons (Open existing page, Create new, Open Markdown file).
//!
//! Auto-open: *Enter* on the field arms the auto-open; the next single-hit
//! result (Home only, not Cmd+K) opens. Multi-hit results leave the list
//! open. Typing alone never auto-opens — re-querying disarms the flag.
//!
//! The `in-flight` + `q_match` machinery lives in `app.rs`
//! (`home_search_query` / `home_search_pending` / `home_enter_open` +
//! `tick_home_search`); this module is pure paint + intent routing.

use eframe::egui;

use crate::app::App;

/// Paint the Home screen.
pub fn paint(ui: &mut egui::Ui, app: &mut App) {
    // Snapshot everything we render from up front (all immutable reads), so
    // the mutable calls below (`state_mut`, `open_page`) don't fight a still
    // -live borrow.
    let query = app.state().search.query.clone();
    let searching = app.home_search_pending();
    let rows: Vec<crate::state::SearchHit> = app.state().search.rows.clone();
    let has_results = !rows.is_empty();
    // A modal over the shell owns keyboard focus; the Home field must not
    // steal it while any of these is open.
    let modal_open = app.state().search.open
        || app.state().settings_open
        || app.state().create_open
        || app.state().conflict_diff_open
        || app.state().convert_open;

    // --- Header block (title + search field + action row) ---------------
    // Vertically centre it while there are no results yet (the "launch
    // screen" look). Once results exist we top-align so the list has room
    // to scroll. `est` is a rough height of the block below.
    let _t_header = std::time::Instant::now();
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
        // live `Cmd::Search`. Results land in `state.search.rows`.
        let width = ui.available_width().min(560.0);
        let mut local = query.clone();
        let resp = ui.add_sized(
            egui::vec2(width, 40.0),
            egui::TextEdit::singleline(&mut local)
                .id_salt("home_search")
                .hint_text("type a query, page title, tag, or uuid — Enter to open")
                .desired_width(width),
        );
        // Canonical egui pattern: a focused single-line field surrenders
        // focus on Enter-*press*, so detect the run on `lost_focus` + the
        // Enter press. Explicit Enter arms the single-hit auto-open (the
        // fold consumes it on the next landing); if the current result is
        // already exactly one hit, open it in-frame so the keystroke feels
        // immediate. Multi-hit results simply keep the list visible.
        if resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
            app.state_mut().search.query = local;
            app.set_home_enter_open(true);
            if app.state().search.rows.len() == 1 {
                if let Some(abs) = app.state().search.rows.first().map(|h| h.abs_path.clone()) {
                    app.open_page(&abs);
                }
            }
            return;
        }
        // Keep the Home search field focused (and re-focus it after the
        // results reflow moves it / after an earlier search surrendered
        // focus). A stable `id_salt` makes the id survive that reflow; the
        // explicit request makes "click the field to type again" reliable.
        // Modals above the shell own focus, so leave them alone.
        if !modal_open && !resp.has_focus() {
            resp.request_focus();
        }
        // Live-update the shared query so `tick_home_search` and the Cmd+K
        // overlay both see the current text.
        app.state_mut().search.query = local;

        // Action row — tight spacing. `ui.horizontal_centered` left-aligns a
        // multi-widget group AND reserves the full remaining panel height,
        // which strands the buttons bottom-left and pushes the list down; so
        // we use a measure-and-place centered row (same pattern as
        // `welcome::centered_row`) that centers the *group* as a unit and
        // claims only the row's own height.
        ui.add_space(8.0);
        let (b1, b2, b3) = centered_row3(
            ui,
            || egui::Button::new("Open existing page…"),
            || egui::Button::new("Create new page…"),
            || egui::Button::new("Open Markdown file…"),
        );
        if b1.clicked() {
            let abs = app.state().pages.first().map(|p| p.abs_path.clone());
            if let Some(abs) = abs {
                app.open_page(&abs);
            }
        }
        if b2.clicked() {
            app.open_create_note();
        }
        if b3.clicked() {
            crate::ui::welcome::picker_open_file(app);
        }
    });
    if crate::phase_profile_enabled() {
        crate::record_phase_us("home:header_block", _t_header.elapsed().as_micros());
    }

    // --- Results / placeholders -----------------------------------------
    ui.add_space(14.0);
    if has_results {
        let _t_rows = std::time::Instant::now();
        if rows.len() == 1 {
            ui.weak("1 match");
        } else {
            ui.weak(format!("{} matches", rows.len()));
        }
        ui.add_space(4.0);
        // Fill the remaining panel height (post-header) instead of a fixed
        // 360 px cap — on a short/tall window the old clamp either wasted
        // the vertical space the list could use or stranded rows below the
        // visible area.
        let _ = paint_results(ui, app, &rows);
        if crate::phase_profile_enabled() {
            crate::record_phase_us("home:result_rows", _t_rows.elapsed().as_micros());
        }
    } else if searching {
        ui.weak("Searching…");
    } else if !query.trim().is_empty() {
        ui.weak("No matching pages");
    }
}

/// Paint the Home results list at the full width of the central panel.
///
/// `ScrollArea` defaults to `auto_shrink([true, true])`, which shrinks the
/// horizontal viewport to the widest row text. On Home that puts the vertical
/// scrollbar in the middle of the panel instead of at its right edge. Keep the
/// horizontal axis unshrunk so the list fills the available width.
fn paint_results(
    ui: &mut egui::Ui,
    app: &mut App,
    rows: &[crate::state::SearchHit],
) -> egui::scroll_area::ScrollAreaOutput<()> {
    egui::ScrollArea::vertical()
        .id_salt("home_results")
        .auto_shrink([false, false])
        .max_height(ui.available_height())
        .show(ui, |ui| {
            for hit in rows {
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
        })
}

/// Lay out a three-item row (left-to-right) with the *group* centered
/// horizontally in the surrounding container, at natural height.
///
/// Generalizes `welcome::centered_row` (two-item) to three. egui has no
/// "center a *group* of widgets along the main axis" helper — a scope's
/// children always start from the container's left edge (which is why
/// single-widget lines center but a visible `ui.horizontal` scope does not)
/// and `ui.horizontal_centered` additionally reserves the full remaining
/// height — so we measure each item's size in an invisible probe scope and
/// `ui.place` the real widgets into hand-computed, centered rects. The row's
/// slot is claimed in the parent so the cursor advances past exactly the
/// row height — no leftover space reserved.
fn centered_row3<W: egui::Widget>(
    ui: &mut egui::Ui,
    make_first: impl Fn() -> W,
    make_second: impl Fn() -> W,
    make_third: impl Fn() -> W,
) -> (egui::Response, egui::Response, egui::Response) {
    let (s1, s2, s3) = ui
        .scope_builder(
            egui::UiBuilder::new()
                .layout(egui::Layout::top_down(egui::Align::Min))
                .invisible(),
            |probe| {
                let r1 = probe.add(make_first()).rect;
                let r2 = probe.add(make_second()).rect;
                let r3 = probe.add(make_third()).rect;
                (r1.size(), r2.size(), r3.size())
            },
        )
        .inner;
    let gap = ui.spacing().item_spacing.x;
    let row_w = s1.x + gap + s2.x + gap + s3.x;
    let slot_left = ui.cursor().left() + (ui.available_width() - row_w).max(0.0) / 2.0;
    let slot_top = ui.cursor().top();
    let slot_h = s1.y.max(s2.y).max(s3.y);
    // Claim the row's bounding box in the parent so the cursor advances
    // past exactly the row height — no leftover space reserved.
    ui.advance_cursor_after_rect(egui::Rect::from_min_size(
        egui::pos2(ui.cursor().left(), slot_top),
        egui::vec2(ui.available_width(), slot_h),
    ));
    // Left-anchor each item so the group stays contiguous; center each item
    // vertically around the slot mid-line so taller/shorter items align.
    let cy = slot_top + slot_h / 2.0;
    let rect1 = egui::Rect::from_min_size(egui::pos2(slot_left, cy - s1.y / 2.0), s1);
    let rect2 = egui::Rect::from_min_size(egui::pos2(slot_left + s1.x + gap, cy - s2.y / 2.0), s2);
    let rect3 = egui::Rect::from_min_size(
        egui::pos2(slot_left + s1.x + gap + s2.x + gap, cy - s3.y / 2.0),
        s3,
    );
    (
        ui.place(rect1, make_first()),
        ui.place(rect2, make_second()),
        ui.place(rect3, make_third()),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{LaunchRoute, SearchHit, ThemeChoice};

    fn hit(i: usize) -> SearchHit {
        SearchHit {
            abs_path: format!("/r/page-{i}.md"),
            id: format!("note:page-{i}"),
            type_: "note".into(),
            title: Some(format!("Page {i}")),
            description: None,
            rel_path: format!("page-{i}.md"),
            gates: String::new(),
            uuid: String::new(),
            uuid_short: String::new(),
            score: None,
        }
    }

    #[test]
    fn results_scroll_area_fills_available_width() {
        let mut app = App::new(None, LaunchRoute::Home, ThemeChoice::Dark);
        let rows: Vec<SearchHit> = (0..20).map(hit).collect();
        let ctx = egui::Context::default();
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(900.0, 600.0));
        let mut list_width = 0.0;
        let output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    let out = paint_results(ui, &mut app, &rows);
                    list_width = out.inner_rect.width();
                });
            },
        );
        output.drop_without_applying_deltas();
        assert!(
            list_width > 700.0,
            "Home results should fill the panel width, got {list_width}"
        );
    }
}
