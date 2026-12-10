//! kb-gui — native egui desktop client for `kb` (PLAN-GUI.md).
//!
//! G0: eframe window, built-in themes, the three-pane shell painting in the
//! first frame with skeleton content and NO database work, a DB worker thread
//! behind `Cmd`/`Evt` channels spawned after frame 1, argv launch routing, and
//! a `--startup-report` / `KB_GUI_TRACE_STARTUP` first-frame timer.

use std::path::PathBuf;
use std::time::Instant;

use std::sync::{Mutex, OnceLock};

use clap::Parser;

mod app;
mod data;
mod preferences;
mod state;
mod theme;
mod ui;

use crate::state::ViewMode;

/// The time of process entry — the anchor for the first-frame budget
/// (PLAN-GUI §3.4: the budget is measured from process spawn, not from when
/// the event loop starts handing us frames). Evaluated on the first touch.
fn process_start() -> Instant {
    static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    *START.get_or_init(Instant::now)
}

/// Per-frame app-side cost in microseconds. One entry per `App::ui` call
/// (worker recv + tick_home_search + shortcuts + paint; the `request_repaint`
/// and `max_frames` bookkeeping are deliberately excluded).
///
/// The static is a `OnceLock<Mutex<Vec<u128>>>` so the app can `push` into
/// it without holding the lock across a paint (a `Mutex` is fine for this
/// — the push is a single word into a `Vec`; the lock is held for nanoseconds).
static FRAME_TIMES: OnceLock<Mutex<Vec<u128>>> = OnceLock::new();

/// Record one frame's app-side cost. When `KB_GUI_SLOW_MS` is set and the
/// frame exceeds the threshold, prints the current phase breakdown so the
/// user can see where the slow frame went *live on stderr*.
pub(crate) fn record_frame_us(us: u128) {
    {
        let mut v = FRAME_TIMES.get_or_init(Default::default).lock().unwrap();
        v.push(us);
    }
    if PHASE_TIMINGS.get().is_none() {
        return;
    }
    let Some(threshold_ms) = slow_ms_env() else {
        return;
    };
    let threshold_us = threshold_ms as u128 * 1_000;
    if us >= threshold_us {
        eprintln!("[kb-gui] SLOW FRAME: {}us (>= {}ms)", us, threshold_ms);
        // Print the phase breakdown *directly to stderr* (the report
        // function writes to stdout to satisfy the benchmark test that
        // greps the child's output).
        if let Some(m) = PHASE_TIMINGS.get().map(|m| m.lock().unwrap()) {
            for (name, (total_us, count)) in m.iter() {
                let avg_us = total_us / (*count as u128).max(1);
                eprintln!("[kb-gui] phase {name}: total={total_us}us calls={count} avg={avg_us}us");
            }
        }
    }
    // Reset the per-frame phase window unconditionally (each frame has its
    // own cost; we don't want to leak into the next). The `--frame-times`
    // report at shutdown reads the cumulative `FRAME_TIMES` for the whole
    // session, so the per-frame reset here doesn't lose anything.
    PHASE_TIMINGS.get().unwrap().lock().unwrap().clear();
}

/// If `KB_GUI_SLOW_MS` is set to an integer >= 1, treat it as the
/// per-frame threshold (in milliseconds) above which `record_frame_us`
/// prints the current phase breakdown to stderr and clears it.
///
/// Read once per process (the env doesn't change under us) and cached in a
/// static — `record_frame_us` is on the hot path.
fn slow_ms_env() -> Option<u64> {
    static SLOW_MS: OnceLock<Option<u64>> = OnceLock::new();
    *SLOW_MS.get_or_init(|| {
        std::env::var_os("KB_GUI_SLOW_MS")
            .and_then(|o| o.to_str().map(str::to_owned))
            .and_then(|s| s.parse::<u64>().ok())
            .filter(|n| *n > 0)
    })
}

/// `(frames, min_us, p50_us, p95_us, max_us)` for the recorded frames.
pub(crate) fn frame_stats() -> Option<(usize, u128, u128, u128, u128)> {
    let v = FRAME_TIMES.get()?;
    let mut sorted = v.lock().unwrap().clone();
    if sorted.is_empty() {
        return None;
    }
    sorted.sort_unstable();
    let n = sorted.len();
    let p50_idx = ((n as f64) * 0.50) as usize;
    let p95_idx = ((n as f64) * 0.95) as usize;
    Some((
        n,
        sorted[0],
        sorted[p50_idx],
        sorted[p95_idx],
        sorted[n - 1],
    ))
}

/// Per-phase cost accumulator: total micros + call count, keyed by a stable
/// phase name. The paint path records each hot sub-phase here so
/// `print_phase_report` can show where the frame budget goes. The static is
/// an `OnceLock<Mutex<...>>` (the app thread pushes a couple of numbers per
/// frame — the lock is held for nanoseconds).
static PHASE_TIMINGS: OnceLock<Mutex<std::collections::BTreeMap<String, (u128, u64)>>> =
    OnceLock::new();

/// Record one occurrence of a named paint phase (e.g. `"md::parse"`,
/// `"corpus clone ×N"`). No-op when profiling is off *for that call site*
/// (the sites gate on `phase_profile_enabled` before constructing the
/// string, so this is only called for the benchmarked runs).
pub(crate) fn record_phase_us(name: &str, us: u128) {
    let mut m = PHASE_TIMINGS.get_or_init(Default::default).lock().unwrap();
    let e = m.entry(name.to_owned()).or_default();
    e.0 += us;
    e.1 += 1;
}

/// The `--frame-times` flag doubles as the phase-profile switch (the
/// benchmark enables both the whole-frame and the per-phase views).
pub(crate) fn phase_profile_enabled() -> bool {
    PHASE_TIMINGS.get().is_some()
}

/// Armed by `main` when `--frame-times` is set, flipping `phase_profile_enabled`
/// to `true` for the run.
pub(crate) fn arm_phase_profile() {
    let _ = PHASE_TIMINGS.get_or_init(Default::default);
}

/// Print the per-phase breakdown: for each phase, total micros, call count,
/// and average. The benchmark test reads the whole stdout and greps these
/// lines to attribute the frame budget.
pub(crate) fn print_phase_report() {
    let Some(m) = PHASE_TIMINGS.get() else {
        return;
    };
    let m = m.lock().unwrap();
    if m.is_empty() {
        return;
    }
    for (name, (total_us, count)) in m.iter() {
        let avg_us = total_us / *count as u128;
        println!("[kb-gui] phase {name}: total={total_us}us calls={count} avg={avg_us}us");
    }
}

/// Print a one-line report of the recorded frame costs. The format
/// `frames=N min=...us p50=...us p95=...us max=...us` is what the
/// `kb-gui/tests/fps_benchmark.rs` test parses against.
pub(crate) fn print_frame_report() {
    match frame_stats() {
        Some((n, min_us, p50_us, p95_us, max_us)) => {
            let p50_fps = 1_000_000.0 / p50_us as f64;
            let p95_fps = 1_000_000.0 / p95_us as f64;
            println!(
                "[kb-gui] frame_stats frames={n} min={min_us}us p50={p50_us}us p95={p95_us}us max={max_us}us  (p50={p50_fps:.1}fps  p95={p95_fps:.1}fps)"
            );
        }
        None => println!("[kb-gui] frame_stats: no frames recorded"),
    }
}

/// kb-gui — a native keyboard-first desktop client for the kb knowledge base.
#[derive(Debug, Parser)]
#[command(
    name = "kb-gui",
    version,
    about = "kb knowledge base, desktop edition (egui, native, no webview)."
)]
struct Args {
    /// Database file to open. Default: `~/.local/share/knowledgebase/kb.db`
    /// (the same DB the `kb` CLI uses).
    #[arg(long)]
    db: Option<PathBuf>,

    /// Theme: `dark` (default), `light`, or `system`.
    #[arg(long, value_name = "dark|light|system", default_value = "dark")]
    theme: String,

    /// Print the spawn→first-frame timing at exit (also `KB_GUI_TRACE_STARTUP=1`).
    #[arg(long)]
    startup_report: bool,

    /// Quit after this many frames (0 = run until the window is closed). Used
    /// by the headless smoke test to get a deterministic first-frame run.
    #[arg(long, default_value_t = 0)]
    max_frames: u32,

    /// A Markdown page to open after the shell appears (`file` or
    /// `file#Section`). Optional — without it, the app lands on Home.
    page: Option<String>,

    /// Print a per-frame app-side cost summary (frames / min / p50 / p95 / max)
    /// to stdout at exit. Combined with `--max-frames N`, this gives a
    /// headless deterministic frame measurement for the open file.
    #[arg(long)]
    frame_times: bool,

    /// Force the launched page into a specific view: `formatted` (the
    /// WYSIWYG block editor — the heavy render path) or `raw` (the monospace
    /// source view). Without it, corpus pages open `Raw` and out-of-corpus
    /// files open `Formatted` (the historical default). Used to benchmark a
    /// specific render path.
    #[arg(long, value_name = "formatted|raw")]
    view: Option<String>,
}

/// Route an argv page spec into a [`state::LaunchRoute`] (PLAN-GUI §3.4:
/// "a path argument loads asynchronously; the shell appears first, then the
/// file"). `file.md#Section` splits on the first `#`.
fn route_from_arg(page: Option<String>) -> state::LaunchRoute {
    match page {
        None => state::LaunchRoute::Home,
        Some(spec) => match spec.split_once('#') {
            Some((file, section)) => state::LaunchRoute::OpenSection {
                file: file.to_string(),
                section: section.to_string(),
            },
            None => state::LaunchRoute::OpenFile(spec),
        },
    }
}

/// Whether the first-frame timing print is requested (flag or env).
fn trace_startup() -> bool {
    std::env::var_os("KB_GUI_TRACE_STARTUP")
        .map(|v| !v.is_empty() && v != "0")
        .unwrap_or(false)
}

/// The recorded spawn→first-paint time in milliseconds (the single source of
/// truth the `--startup-report` / smoke test reads). A module-level shared
/// static so `record_first_frame` and `first_frame_ms` see the same
/// `OnceLock` (two same-named statics in two function bodies are NOT the
/// same variable).
fn ms_static() -> &'static std::sync::OnceLock<u64> {
    static MS: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    &MS
}

/// The recorded spawn→first-paint time in milliseconds, or `None` if frame 1
/// has not painted yet. Public so the startup test (and `--startup-report`)
/// can read a single source of truth instead of re-anchoring the clock.
pub(crate) fn first_frame_ms() -> Option<u64> {
    ms_static().get().copied()
}

/// Called exactly once, on the first frame that actually paints the shell.
/// Prints the budget verdict when `--startup-report` / `KB_GUI_TRACE_STARTUP`
/// is on; records the value into the process-global the tests read.
pub(crate) fn record_first_frame() {
    let ms = process_start().elapsed().as_millis() as u64;
    if ms_static().get().is_some() {
        return; // already recorded
    }
    let _ = ms_static().set(ms);
    let report = state::StartupReport::new(ms);
    if trace_startup() {
        eprintln!("[kb-gui] {}", report.line());
    }
}

pub fn main() {
    let args = Args::parse();
    let want_report = args.startup_report || trace_startup();
    // Arm the phase profile when the user wants frame stats OR explicitly
    // opted into the slow-frame logger (via `KB_GUI_SLOW_MS`).
    if args.frame_times || std::env::var_os("KB_GUI_SLOW_MS").is_some() {
        crate::arm_phase_profile();
    }

    let theme = match args.theme.as_str() {
        "light" => state::ThemeChoice::Light,
        "system" => state::ThemeChoice::System,
        _ => state::ThemeChoice::Dark,
    };

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1200.0, 800.0])
            .with_min_inner_size([900.0, 600.0]),
        ..Default::default()
    };

    let launch = route_from_arg(args.page);
    let max_frames = args.max_frames;
    let launch_view: Option<ViewMode> = match args.view.as_deref() {
        None => None,
        Some("formatted") => Some(ViewMode::Formatted),
        Some("raw") => Some(ViewMode::Raw),
        Some(other) => {
            eprintln!("kb-gui: unknown --view {other:?} (use `formatted` or `raw`)");
            std::process::exit(2);
        }
    };
    // Resolve the theme *once* so frame 1 and the steady-state app agree
    // (PLAN-GUI §11.3: no theme flicker between the `CreationContext` and
    // the first `update`).
    let resolved_theme = app::App::theme_for(theme);
    let result = eframe::run_native(
        "kb",
        options,
        Box::new(move |cc| {
            // Zero-cost when `EGUI_INSPECTION` is unset; `EGUI_INSPECTION=1`
            // enables the TCP wire server on 127.0.0.1:5719 for dev
            // (tree read / event injection / screenshots — see
            // ~/egui-inspection-instructions.md).
            let _ =
                egui_inspection::attach_from_env(&cc.egui_ctx, Some(env!("CARGO_PKG_NAME").into()));
            crate::theme::apply(&cc.egui_ctx, &resolved_theme);
            let mut app = app::App::new(args.db.clone(), launch.clone(), theme);
            app.set_max_frames(max_frames);
            if let Some(m) = launch_view {
                app.state_mut().launch_view = Some(m);
            }
            Ok(Box::new(app))
        }),
    );

    if let Err(e) = result {
        eprintln!("kb-gui: {e}");
        std::process::exit(1);
    }

    if want_report {
        match first_frame_ms() {
            Some(ms) => eprintln!("[kb-gui] {}", state::StartupReport::new(ms).line()),
            None => eprintln!("[kb-gui] first frame never painted (window closed early?)"),
        }
    }

    if args.frame_times {
        print_frame_report();
        print_phase_report();
    }
}
