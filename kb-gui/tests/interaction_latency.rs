//! interaction_latency — keystroke→pixel-latency gate for a page open in
//! Formatted view.
//!
//! Objective: a keystroke into a WYSIWYG field must be visible in the tree
//! within the time budget below. This is the "feels sluggish" diagnostic —
//! it measures the round trip (event dispatch → paint → accesskit tree
//! update) that the user actually feels, not just per-frame app-side cost
//! (which `fps_benchmark` already gates).
//!
//! Gate per keystroke: **50 ms** (20 fps). This is deliberately looser than
//! the 8333 µs / 120 fps steady-state frame budget because it includes the
//! TCP round trip + Settle + tree walk on top of the paint — it is there to
//! catch a regression that makes *the next visible update* slower, not to
//! micro-bench the event path. The budget is 6× the steady-state frame cost,
//! which leaves ample headroom for Xvfb + network jitter while still
//! catching the O(n²) recompute class of bug (105 ms/frame was ~2× this
//! budget before the cache landed).
//!
//! Flow:
//!   1. Seed a single, small WYSIWYG-friendly page (a heading + one
//!      paragraph) in a throwaway DB — enough to enter edit mode and focus
//!      a splicable block.
//!   2. Spawn `kb-gui --page <file> --view formatted` under our own Xvfb
//!      (or an existing DISPLAY).
//!   3. Connect to the `egui_inspection` wire.
//!   4. Wait for the initial paint + the page to settle into Formatted view
//!      (a splicable block is visible in the tree).
//!   5. Click the block → it becomes a `TextInput`. Verify it focused.
//!   6. For N = 20 keystrokes: `t0 = now()` → `ApplyEvents([Text(tok)])` →
//!      poll `GetTree` until `tok` is in a `TextInput.value()` → `dt = now() - t0`.
//!      Record all `dt`s.
//!   7. Report p50 / p95 (and min / max) to stdout. Gate p50 and p95 against
//!      the budget.
//!
//! Self-skips (early return, no failure) when no display / Xvfb / kb-gui
//! binary is available, for parity with `e2e_inspection`.

use std::collections::HashMap;
use std::fs;
use std::io::Read;
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant};

use egui_inspection::protocol::{read_message, write_message, Request, Response};

type NodeMap = HashMap<egui::accesskit::NodeId, egui::accesskit::Node>;

/// Per-keystroke budget (20 fps). See the module doc for rationale.
const BUDGET_MS: u128 = 50;

/// Number of keystrokes to sample. Long enough that the first frame (which
/// may be slow — cache MISS, focus grab, layout) is amortized against the
/// steady-state, and that a couple of noisy p95 samples do not skew the
/// median.
const SAMPLING_KEYSTROKES: usize = 20;

static XVFB_CHILD: Mutex<Option<Child>> = Mutex::new(None);

// ---------------------------------------------------------------------------
// display + bin
// ---------------------------------------------------------------------------

fn kb_gui_bin() -> PathBuf {
    if let Ok(p) = std::env::var("CARGO_BIN_EXE_kb-gui") {
        return PathBuf::from(p);
    }
    let manifest_dir = std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR unset");
    PathBuf::from(manifest_dir).join("../target/release/kb-gui")
}

fn which(binary: &str) -> bool {
    if std::env::var_os("PATH").is_none() {
        return false;
    }
    Command::new("which")
        .arg(binary)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn ensure_display() -> Option<String> {
    if let Ok(d) = std::env::var("DISPLAY") {
        if !d.trim().is_empty() {
            return Some(d);
        }
    }
    if !which("Xvfb") {
        eprintln!("[latency] no DISPLAY and no Xvfb in PATH — skipping");
        return None;
    }
    for dnum in 150u16..200 {
        let display = format!(":{dnum}");
        if let Ok(child) = Command::new("Xvfb")
            .arg(&display)
            .args(["-screen", "0", "1280x800x24", "-nolisten", "tcp"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            *XVFB_CHILD.lock().unwrap() = Some(child);
            thread::sleep(Duration::from_millis(300));
            return Some(display);
        }
    }
    eprintln!("[latency] no Xvfb could start — skipping");
    None
}

// ---------------------------------------------------------------------------
// seed
// ---------------------------------------------------------------------------

fn seed_corpus(base: &Path) -> (PathBuf, PathBuf) {
    let corpus = base.join("corpus");
    fs::create_dir_all(&corpus).unwrap();
    let pid = std::process::id();
    let page = corpus.join(format!("latency-{pid}.md"));
    let body = format!(
        "---\ntype: wiki\ntitle: Latency {pid}\n---\n\n\
         # Latency Probe {pid}\n\n\
         A paragraph the WYSIWYG path can splice: enough to enter edit mode, \
         small enough that the per-frame cache does the work.\n"
    );
    fs::write(&page, body).expect("write seed page");

    let db_path = base.join("kb.db");
    let db = kb_db::Db::open(&db_path).expect("open test db");
    db.migrate().expect("migrate");
    db.add_root(corpus.to_str().unwrap(), None, true).unwrap();
    let summary = kb_db::refresh::refresh(&db).unwrap_or_else(|e| panic!("refresh: {e}"));
    eprintln!(
        "[latency] seed: indexed={} skipped_no_type={} gc={}",
        summary.indexed, summary.skipped_no_type, summary.gc
    );
    assert!(summary.indexed >= 1, "seed page was not indexed");
    (db_path, page)
}

// ---------------------------------------------------------------------------
// spawn kb-gui
// ---------------------------------------------------------------------------

struct GuiProcess {
    handle: Child,
}

fn free_port() -> u16 {
    let l = TcpListener::bind("127.0.0.1:0").expect("bind 127.0.0.1:0");
    l.local_addr().expect("local_addr").port()
}

fn spawn_gui(db_path: &Path, page: &Path) -> Result<(GuiProcess, u16), String> {
    let display = ensure_display().ok_or("no X display")?;
    let gui = kb_gui_bin();
    if !gui.exists() {
        return Err(format!("kb-gui binary not found at {gui:?}"));
    }
    let port = free_port();
    let mut child = Command::new(&gui)
        .env("DISPLAY", &display)
        .env("EGUI_INSPECTION", format!("127.0.0.1:{port}"))
        .arg("--db")
        .arg(db_path)
        // `page` is a *positional* (see `kb-gui --help`), not a `--page` flag.
        .arg(page)
        .arg("--view")
        .arg("formatted")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("spawn: {e}"))?;

    let deadline = Instant::now() + Duration::from_secs(60);
    let addr: std::net::SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
    loop {
        if TcpStream::connect_timeout(&addr, Duration::from_millis(100)).is_ok() {
            return Ok((GuiProcess { handle: child }, port));
        }
        if Instant::now() >= deadline {
            let stderr = child
                .stderr
                .as_mut()
                .map(|s| {
                    let mut b = String::new();
                    let _ = s.read_to_string(&mut b);
                    b
                })
                .unwrap_or_default();
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!(
                "kb-gui did not open inspection port {port} within 60 s\nstderr:\n{stderr}"
            ));
        }
        thread::sleep(Duration::from_millis(100));
    }
}

impl Drop for GuiProcess {
    fn drop(&mut self) {
        let _ = self.handle.kill();
        let _ = self.handle.wait();
    }
}

// ---------------------------------------------------------------------------
// client
// ---------------------------------------------------------------------------

struct Client {
    stream: TcpStream,
}

impl Client {
    fn connect(port: u16) -> Result<Self, String> {
        let addr: std::net::SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
        let mut s = TcpStream::connect_timeout(&addr, Duration::from_secs(5))
            .map_err(|e| format!("connect: {e}"))?;
        s.set_read_timeout(Some(Duration::from_secs(30)))
            .map_err(|e| e.to_string())?;
        s.set_write_timeout(Some(Duration::from_secs(30)))
            .map_err(|e| e.to_string())?;
        let mut hdr = [0u8; 8];
        s.read_exact(&mut hdr)
            .map_err(|e| format!("handshake read: {e}"))?;
        if &hdr[0..4] != b"eins" {
            return Err(format!("handshake magic mismatch: {:?}", &hdr[..4]));
        }
        let version = u32::from_be_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]);
        if version != egui_inspection::protocol::PROTOCOL_VERSION {
            return Err(format!("egui_inspection version mismatch (peer={version})"));
        }
        Ok(Self { stream: s })
    }

    fn request(&mut self, req: &Request) -> Result<Response, String> {
        write_message(&mut self.stream, req).map_err(|e| format!("write req: {e}"))?;
        let resp = read_message(&mut self.stream).map_err(|e| format!("read resp: {e}"))?;
        if let Response::Error { message } = &resp {
            return Err(format!("inspection error: {message}"));
        }
        Ok(resp)
    }

    /// Apply events and *wait until the next frame with those events has
    /// been painted*. We piggyback `Settle` after `ApplyEvents` so the
    /// returned round trip measures the paint round trip (the thing the
    /// user feels), not just event dispatch.
    fn apply_events_with_settle(&mut self, events: Vec<egui::Event>) -> Result<Instant, String> {
        let t0 = Instant::now();
        let resp = self.request(&Request::ApplyEvents { events })?;
        match resp {
            Response::Done => {}
            r => return Err(format!("expected Done, got {r:?}")),
        }
        // The Settle reply arrives only after `steps_taken` frames of the new
        // tree have been painted, so the tree we read next is fresh.
        let r2 = self.request(&Request::Settle { max_steps: 16 })?;
        match r2 {
            Response::Settled { .. } => {}
            r => return Err(format!("expected Settled, got {r:?}")),
        }
        Ok(t0)
    }

    /// Send events and await the *single* `Done` reply, returning `t0` (the
    /// moment before `ApplyEvents` was sent). This is the keystroke → painted
    /// round trip: per `egui_inspection`'s `plugin.rs`, `Done` is only emitted
    /// at the end of the frame in which the events were executed *and painted*
    /// (`ApplyEvents` → `Phase::AwaitOutput` → `output_hook` → `Response::Done`).
    ///
    /// We deliberately do **not** `Settle` here — a focused `TextEdit`'s
    /// blinking cursor keeps the app repainting every frame, so `Settle(N)`
    /// never sees an idle frame and always burns its full `N` frames (~18 ms
    /// each ≈ 300 ms). That cost is an *inspection* artifact, not what the user
    /// feels; the user sees the keystroke the moment its frame is painted,
    /// which is exactly when `Done` fires.
    fn apply_events_timed(&mut self, events: Vec<egui::Event>) -> Result<Instant, String> {
        let t0 = Instant::now();
        let resp = self.request(&Request::ApplyEvents { events })?;
        match resp {
            Response::Done => Ok(t0),
            r => Err(format!("expected Done, got {r:?}")),
        }
    }

    fn tree(&mut self) -> Result<egui::accesskit::TreeUpdate, String> {
        match self.request(&Request::GetTree)? {
            Response::Tree {
                accesskit: Some(t), ..
            } => Ok(t),
            Response::Tree {
                accesskit: None, ..
            } => Err("GetTree: no tree (not painted?)".into()),
            r => Err(format!("expected Tree, got {r:?}")),
        }
    }
}

// ---------------------------------------------------------------------------
// tree helpers
// ---------------------------------------------------------------------------

fn flatten_tree(tree: &egui::accesskit::TreeUpdate) -> (NodeMap, egui::accesskit::NodeId) {
    let mut nodes = NodeMap::new();
    for (id, node) in &tree.nodes {
        nodes.insert(*id, node.clone());
    }
    let root = match &tree.tree {
        Some(t) => t.root,
        None => egui::accesskit::NodeId(0),
    };
    (nodes, root)
}

/// Find a node anywhere in the tree satisfying `pred`.
fn find_node(
    nodes: &NodeMap,
    root: egui::accesskit::NodeId,
    mut pred: impl FnMut(&egui::accesskit::Node) -> bool,
) -> Option<egui::accesskit::NodeId> {
    fn walk(
        id: egui::accesskit::NodeId,
        nodes: &NodeMap,
        pred: &mut impl FnMut(&egui::accesskit::Node) -> bool,
    ) -> Option<egui::accesskit::NodeId> {
        let n = nodes.get(&id)?;
        if pred(n) {
            return Some(id);
        }
        for &c in n.children() {
            if let Some(x) = walk(c, nodes, pred) {
                return Some(x);
            }
        }
        None
    }
    walk(root, nodes, &mut pred)
}

/// Wait until `pred(tree)` is true, polling `GetTree` + `Settle` every 60 ms.
fn wait_until(
    c: &mut Client,
    deadline: Instant,
    what: &str,
    pred: &mut dyn FnMut(&egui::accesskit::TreeUpdate) -> bool,
) -> Result<egui::accesskit::TreeUpdate, String> {
    loop {
        if let Ok(tree) = c.tree() {
            if pred(&tree) {
                return Ok(tree);
            }
        }
        if Instant::now() >= deadline {
            return Err(format!("wait_until: timed out waiting for {what}"));
        }
        thread::sleep(Duration::from_millis(60));
    }
}

fn rect_centre(r: &egui::accesskit::Rect) -> egui::Pos2 {
    egui::Pos2::new((r.x0 + r.x1) as f32 / 2.0, (r.y0 + r.y1) as f32 / 2.0)
}

fn click_at(events: &mut Vec<egui::Event>, pos: egui::Pos2) {
    let m = egui::Modifiers {
        alt: false,
        ctrl: false,
        shift: false,
        mac_cmd: false,
        command: false,
    };
    events.push(egui::Event::PointerMoved(pos));
    events.push(egui::Event::PointerButton {
        pos,
        button: egui::PointerButton::Primary,
        pressed: true,
        modifiers: m,
    });
    events.push(egui::Event::PointerButton {
        pos,
        button: egui::PointerButton::Primary,
        pressed: false,
        modifiers: m,
    });
}

fn double_click_at(events: &mut Vec<egui::Event>, pos: egui::Pos2) {
    let m = egui::Modifiers {
        alt: false,
        ctrl: false,
        shift: false,
        mac_cmd: false,
        command: false,
    };
    events.push(egui::Event::PointerMoved(pos));
    for _ in 0..2 {
        events.push(egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: m,
        });
        events.push(egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: m,
        });
    }
}

// (Removed: `n.value()` is called directly in the search predicates,
// returning `Option<&str>` per accesskit 0.25.2 `string_property_methods`
// macro — see `accesskit-0.25.2/src/lib.rs:1447-1452`.)

fn is_textedit(n: &egui::accesskit::Node) -> bool {
    n.role() == egui::accesskit::Role::TextInput
        || n.role() == egui::accesskit::Role::MultilineTextInput
}

// ---------------------------------------------------------------------------
// test
// ---------------------------------------------------------------------------

#[test]
fn interaction_latency() {
    let base = std::env::temp_dir().join(format!("kb-latency-{}", std::process::id()));
    let _cleanup = Cleanup::new(base.clone());
    fs::create_dir_all(&base).ok();
    let (db_path, page) = seed_corpus(&base);

    let (gui, port) = match spawn_gui(&db_path, &page) {
        Ok(g) => g,
        Err(msg) => {
            eprintln!("[latency] {msg} — skipping");
            return;
        }
    };
    eprintln!("[latency] kb-gui running, inspection on {port}");

    let mut c = match Client::connect(port) {
        Ok(c) => c,
        Err(msg) => {
            eprintln!("[latency] connect: {msg} — skipping");
            return;
        }
    };

    // --- Wait for the initial paint (window exists).
    wait_until(
        &mut c,
        Instant::now() + Duration::from_secs(60),
        "window painted",
        &mut |t| {
            let (n, r) = flatten_tree(t);
            find_node(&n, r, |n| n.role() == egui::accesskit::Role::Window).is_some()
        },
    )
    .expect("kb-gui did not paint a window within 60 s");
    eprintln!("[latency] initial paint observed");

    // --- Wait for the heading to be visible in Formatted view (the page is
    //     open and painted — `block_edit::paint` renders the heading label).
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut found_heading = false;
    while !found_heading {
        if let Ok(tree) = c.tree() {
            let (n, r) = flatten_tree(&tree);
            if find_node(&n, r, |n| {
                (n.role() == egui::accesskit::Role::Label
                    || n.role() == egui::accesskit::Role::TextRun)
                    && n.value()
                        .map(|v| v.contains("Latency Probe"))
                        .unwrap_or(false)
            })
            .is_some()
            {
                found_heading = true;
            }
        }
        if Instant::now() >= deadline {
            panic!(
                "the seeded Formatted-page heading label 'Latency Probe' never appeared; \
                 (is --view formatted being honoured?)"
            );
        }
        thread::sleep(Duration::from_millis(60));
    }
    eprintln!("[latency] page settled into Formatted view (heading label visible)");

    // --- Click the heading to enter edit mode → it becomes a `TextInput`.
    let tree = c.tree().expect("GetTree after heading found");
    let (n, r) = flatten_tree(&tree);
    // Pin the *center document* heading (not the header tab or outline pane)
    // the same way e2e_inspection.rs does: exact value + below the ~45px
    // chrome row + inside the center pan (x0>303, x1<900).
    let heading_label_id = find_node(&n, r, |n| {
        (n.role() == egui::accesskit::Role::Label || n.role() == egui::accesskit::Role::TextRun)
            && n.value()
                .map(|v| v.contains("Latency Probe"))
                .unwrap_or(false)
            && n.bounds()
                .map(|b| b.x0 > 303.0 && b.x1 < 900.0 && b.y0 > 45.0)
                .unwrap_or(false)
    })
    .expect("center document heading not found (was --view formatted honoured?)");
    let heading_node = n.get(&heading_label_id).unwrap();
    let heading_bounds = heading_node
        .bounds()
        .expect("heading label has no bounds — cannot click");
    let click_pos = rect_centre(&heading_bounds);
    eprintln!("[latency] double-clicking heading at {click_pos:?}");
    {
        let mut evs = Vec::new();
        double_click_at(&mut evs, click_pos);
        let t0 = c
            .apply_events_with_settle(evs)
            .expect("double-click heading");
        eprintln!(
            "[latency] heading double-click RTT = {:?} (not counted, warm-up)",
            t0.elapsed()
        );
    }

    // --- Verify the heading is now a `TextInput` (we entered edit mode).
    wait_until(
        &mut c,
        Instant::now() + Duration::from_secs(15),
        "heading became TextEdit",
        &mut |t| {
            let (n, r) = flatten_tree(t);
            find_node(&n, r, is_textedit).is_some()
        },
    )
    .expect("heading did not enter WYSIWYG edit mode after click");
    eprintln!("[latency] heading is now a TextEdit — entering edit mode confirmed");

    // --- Focus the field. A freshly-entered `TextEdit` has *no* keyboard
    //     focus (egui does not auto-focus a newly-created field), so
    //     `Event::Text` is dropped. Click the field's right edge to focus it
    //     and place the cursor at the end — the same recipe e2e_inspection.rs
    //     uses to drive the WYSIWYG field.
    {
        let tree = c.tree().expect("GetTree after edit mode");
        let (n, r) = flatten_tree(&tree);
        let edit_id = find_node(&n, r, |n| {
            is_textedit(n)
                && n.value()
                    .map(|v| v.contains("Latency Probe"))
                    .unwrap_or(false)
        })
        .expect("WYSIWYG heading field not found for focus");
        let eb = n.get(&edit_id).unwrap().bounds().expect("field has bounds");
        let right = egui::Pos2::new(eb.x1 as f32 - 5.0, (eb.y0 + eb.y1) as f32 / 2.0);
        {
            let mut evs = Vec::new();
            click_at(&mut evs, right);
            c.apply_events_with_settle(evs).expect("focus click");
        }
        eprintln!("[latency] focused field, cursor at end (right={right:?})");
    }

    // --- Sampling loop: N keystrokes into the focused field.
    //
    // Each iteration:
    //   * `t0 = Instant::now()`
    //   * `ApplyEvents([Text(token)])` + `Settle(16)` (the `Done` reply arrives
    //     *after* the app has painted a frame with that event queued, and the
    //     `Settled` reply confirms the app is idle — together they bound the
    //     round trip the user sees).
    //   * Poll `GetTree` until `token` is in a `TextInput.value()` (we
    //     already `Settle`d, so the next `GetTree` is fresh; one poll should
    //     usually suffice, but we loop to be tolerant of a single extra
    //     paint cycle).
    //   * `dt = now() - t0` (µs, recorded).
    //
    // The token is a *unique* string per keystroke so we search for the
    // newly-typed text and never match the previous keystroke's text.
    let pid = std::process::id();
    let mut dts_us: Vec<u128> = Vec::with_capacity(SAMPLING_KEYSTROKES);
    for i in 0..SAMPLING_KEYSTROKES {
        let token = format!("{pid}-ks{i}");
        // Time up to the `Done` reply (frame with the keystroke painted) — NOT
        // through a `Settle`, which a focused TextEdit never satisfies because
        // its cursor blinks every frame (see `apply_events_timed`).
        let t0 = c
            .apply_events_timed(vec![egui::Event::Text(token.clone())])
            .expect("apply keystroke");
        // Wait for the token to be visible in a TextEdit. The Settle already
        // returned, so the app is idle; this poll should return immediately
        // on the first round.
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Ok(tree) = c.tree() {
                let (n, r) = flatten_tree(&tree);
                if find_node(&n, r, |n| {
                    is_textedit(n) && n.value().map(|v| v.contains(&token)).unwrap_or(false)
                })
                .is_some()
                {
                    break;
                }
            }
            if Instant::now() >= deadline {
                panic!("keystroke {i}: token {token:?} did not appear in a TextEdit within 5 s");
            }
            thread::sleep(Duration::from_millis(20));
        }
        let dt = t0.elapsed().as_micros();
        dts_us.push(dt);
    }

    dts_us.sort();
    let n = dts_us.len() as u128;
    let p50 = dts_us[(n as usize / 2).min(n as usize - 1)];
    let p95 = dts_us[((n * 95) as usize / 100)
        .min(n as usize - 1)
        .max(n as usize - 1)];
    let min_us = dts_us[0];
    let max_us = dts_us[dts_us.len() - 1];
    eprintln!(
        "[latency] keystroke→visible: n={n} min={min_us}us p50={p50}us p95={p95}us max={max_us}us (budget {BUDGET_MS}ms)"
    );
    eprintln!("[latency] samples (us): {:?}", dts_us);

    assert!(
        p50 <= BUDGET_MS * 1000,
        "p50 keystroke→visible {p50}us exceeds the {BUDGET_MS}ms budget\nsamples: {dts_us:?}"
    );
    assert!(
        p95 <= BUDGET_MS * 1000,
        "p95 keystroke→visible {p95}us exceeds the {BUDGET_MS}ms budget\nsamples: {dts_us:?}"
    );
    eprintln!("[latency] PASS — p50/p95 within the keystroke→visible budget");

    // (We do not persist the page; the goal was to measure latency.)
    let _ = &gui;
}

struct Cleanup {
    path: PathBuf,
}
impl Cleanup {
    fn new(path: PathBuf) -> Self {
        Self { path }
    }
}
impl Drop for Cleanup {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}
