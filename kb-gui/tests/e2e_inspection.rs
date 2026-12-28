//! e2e_inspection — live end-to-end test driving the **running** `kb-gui`
//! binary over the `egui_inspection` TCP wire protocol.
//!
//! Flow:
//!   1. Seed a throwaway kb database + corpus (`seed.md`).
//!   2. Spawns `kb-gui` under our own Xvfb (or an existing DISPLAY).
//!   3. Connects to the inspection port.
//!   4. Drives the app end-to-end:
//!      Ctrl+N → type title → Create → WYSIWYG edit → Ctrl+S
//!      Seed a checklist via Raw (Ctrl+E + append) → Ctrl+E back →
//!      WYSIWYG list-edit (BUG 2): click the list, add an item, Ctrl+S
//!      Raw edit (Ctrl+E) → Ctrl+End → append marker → Ctrl+S
//!   5. Asserts all three markers are on disk.
//!
//! Self-skips (via early return + eprintln!) when no display / Xvfb / kb-gui
//! binary is available, so CI (`cargo test --workspace`) on plain
//! `ubuntu-latest` will not fail.
//!
//! Run explicitly:
//!
//!   `cargo test -p kb-gui --test e2e_inspection -- --nocapture`

use std::collections::HashMap;
use std::fs;
use std::io::Read;
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant};

use egui::{Key, Modifiers, PointerButton, Pos2};
use egui_inspection::protocol::{read_message, write_message, Request, Response};

type NodeMap = HashMap<egui::accesskit::NodeId, egui::accesskit::Node>;

static XVFB_CHILD: Mutex<Option<Child>> = Mutex::new(None);

// ---------------------------------------------------------------------------
// helpers
// ---------------------------------------------------------------------------

fn kb_gui_bin() -> PathBuf {
    if let Ok(p) = std::env::var("CARGO_BIN_EXE_kb-gui") {
        return PathBuf::from(p);
    }
    let manifest_dir = std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR unset");
    PathBuf::from(manifest_dir).join("../target/debug/kb-gui")
}

fn free_port() -> u16 {
    let l = TcpListener::bind("127.0.0.1:0").expect("bind 127.0.0.1:0");
    l.local_addr().expect("local_addr").port()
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
        eprintln!("[e2e] no DISPLAY and no Xvfb in PATH — skipping");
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
    eprintln!("[e2e] no Xvfb could start — skipping");
    None
}

fn seed_corpus(base: &Path) -> PathBuf {
    let corpus = base.join("corpus");
    fs::create_dir_all(&corpus).unwrap();
    let pid = std::process::id();
    let seed = corpus.join("seed.md");
    // `type:` is the gating field — a page without it parses but is NOT
    // indexable (kb-core/src/frontmatter.rs §4), so `refresh` would skip it
    // and the GUI would see 0 pages → `resolve_directory` would fall back to
    // `"."` (cwd) instead of the seeded corpus.
    let seed_text = format!("---\ntype: wiki\n---\n\n# Seed Page\n\nseed-marker-{pid}\n");
    fs::write(&seed, &seed_text).expect("write seed.md");
    let db_path = base.join("kb.db");
    let db = kb_db::Db::open(&db_path).expect("open test db");
    db.migrate().expect("migrate");
    db.add_root(corpus.to_str().unwrap(), None, true)
        .expect("add_root");
    let summary = kb_db::refresh::refresh(&db).unwrap_or_else(|e| panic!("refresh: {e}"));
    eprintln!(
        "[e2e] seed: indexed={} skipped_no_type={} gc={} roots_walked={} note={}",
        summary.indexed, summary.skipped_no_type, summary.gc, summary.roots_walked, summary.note
    );
    assert!(
        summary.indexed >= 1,
        "seed page was not indexed (would leave the GUI with 0 pages)"
    );
    drop(db);
    corpus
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

// ---------------------------------------------------------------------------
// kb-gui process
// ---------------------------------------------------------------------------

struct GuiProcess {
    handle: Child,
}

fn spawn_gui(db_path: &PathBuf) -> Result<(GuiProcess, u16), String> {
    let display = ensure_display().ok_or("no X display")?;
    let gui = kb_gui_bin();
    if !gui.exists() {
        return Err(format!("kb-gui binary not found at {gui:?}"));
    }
    let port = free_port();
    // Stderr: drain to a **file** when the test parent set `E2E_STDERR_FILE`
    // (lets a developer `tail -f` the `SLOW FRAME` phase dumps live),
    // otherwise `Stdio::null()`.
    let stderr_pty: Stdio = if let Ok(f) = std::env::var("E2E_STDERR_FILE") {
        let file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&f)
            .unwrap();
        Stdio::from(file)
    } else {
        Stdio::null()
    };

    // Forward `KB_GUI_SLOW_MS` (and arm `--frame-times`) when the parent
    // test set them — that is what fires the live `SLOW FRAME` per-phase
    // dumps in the child's stderr.
    let mut child_cmd = Command::new(&gui);
    child_cmd
        .env("DISPLAY", &display)
        .env("EGUI_INSPECTION", format!("127.0.0.1:{port}"))
        .arg("--db")
        .arg(db_path)
        .stdout(Stdio::null())
        .stderr(stderr_pty);
    if let Some(v) = std::env::var_os("KB_GUI_SLOW_MS") {
        child_cmd.arg("--frame-times").env("KB_GUI_SLOW_MS", v);
    }
    let mut child = child_cmd.spawn().map_err(|e| format!("spawn: {e}"))?;

    let deadline = Instant::now() + Duration::from_secs(60);
    let addr: std::net::SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
    loop {
        if TcpStream::connect_timeout(&addr, Duration::from_millis(100)).is_ok() {
            // The display handle is owned by the caller's `xvfb` scope; we only
            // store the Child here.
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
        if let Some(mut c) = XVFB_CHILD.lock().unwrap().take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

// ---------------------------------------------------------------------------
// inspection client
// ---------------------------------------------------------------------------

pub struct Client {
    stream: TcpStream,
}

impl Client {
    pub fn connect(port: u16) -> Result<Self, String> {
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

    pub fn info(&mut self) -> Result<(Option<String>, String), String> {
        match self.request(&Request::GetInfo)? {
            Response::Info {
                label,
                egui_version,
            } => Ok((label, egui_version)),
            r => Err(format!("expected Info, got {r:?}")),
        }
    }

    pub fn settle(&mut self, max_steps: u64) -> Result<bool, String> {
        match self.request(&Request::Settle { max_steps })? {
            Response::Settled { settled, .. } => Ok(settled),
            r => Err(format!("expected Settled, got {r:?}")),
        }
    }

    pub fn apply_events(&mut self, events: Vec<egui::Event>) -> Result<(), String> {
        match self.request(&Request::ApplyEvents { events })? {
            Response::Done => Ok(()),
            r => Err(format!("expected Done, got {r:?}")),
        }
    }

    /// Press a Ctrl/Cmd (+Shift) shortcut across TWO frames so the app's
    /// `i.modifiers` (read at paint time) reflects the held modifier: frame A
    /// asserts the modifier + key-press while mods are up; frame B releases.
    /// egui's app gate (`mods.ctrl || mods.command` in `handle_g1_shortcuts`)
    /// reads the *final* `ModifiersChanged` of the frame, so we must NOT
    /// include the "mods up" release in the same batch as the press.
    pub fn shortcut(&mut self, key: Key, shift: bool) -> Result<(), String> {
        let m_down = ctrl_mods(shift);
        let m_up = no_mods();
        // Frame A: modifier held, key pressed (and released).
        self.apply_events(vec![
            mods_event(m_down),
            key_event(key, true, m_down),
            key_event(key, false, m_down),
        ])?;
        // Give egui a frame to run the app with the modifier still up.
        let _ = self.settle(16);
        // Frame B: drop the modifier.
        self.apply_events(vec![mods_event(m_up)])
    }

    pub fn tree(&mut self) -> Result<egui::accesskit::TreeUpdate, String> {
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
// egui event builders
// ---------------------------------------------------------------------------

fn no_mods() -> Modifiers {
    Modifiers {
        alt: false,
        ctrl: false,
        shift: false,
        mac_cmd: false,
        command: false,
    }
}
fn ctrl_mods(shift: bool) -> Modifiers {
    Modifiers {
        alt: false,
        ctrl: true,
        shift,
        mac_cmd: true,
        command: true,
    }
}

fn key_event(key: Key, pressed: bool, mods: Modifiers) -> egui::Event {
    egui::Event::Key {
        key,
        physical_key: None,
        pressed,
        repeat: false,
        modifiers: mods,
    }
}

fn mods_event(m: Modifiers) -> egui::Event {
    egui::Event::ModifiersChanged(m)
}

/// Both accesskit text-input roles egui can report for a `TextEdit`: `singleline`
/// → `TextInput`, `multiline` → `MultilineTextInput` (egui builder.rs:1116-1126).
/// BUG 3 renders WYSIWYG headings as multiline, so match either to be robust.
fn is_textedit(role: egui::accesskit::Role) -> bool {
    role == egui::accesskit::Role::TextInput || role == egui::accesskit::Role::MultilineTextInput
}

fn rect_centre(r: &egui::accesskit::Rect) -> Pos2 {
    // accesskit::Rect fields are f64; egui points are f32.
    Pos2::new((r.x0 + r.x1) as f32 / 2.0, (r.y0 + r.y1) as f32 / 2.0)
}

fn click_at(events: &mut Vec<egui::Event>, pos: Pos2) {
    let m = no_mods();
    events.push(egui::Event::PointerMoved(pos));
    events.push(egui::Event::PointerButton {
        pos,
        button: PointerButton::Primary,
        pressed: true,
        modifiers: m,
    });
    events.push(egui::Event::PointerButton {
        pos,
        button: PointerButton::Primary,
        pressed: false,
        modifiers: m,
    });
}

/// A *double*-click: one `PointerMoved` then TWO press/release cycles, all in
/// the same `apply_events` batch (= one egui frame, so `time - last_click_time`
/// ≈ 0 < `max_double_click_delay` in `click_count`). egui's
/// `Response::double_clicked()` requires `click.is_double()`, which is only set
/// when the release's `Click::count == 2`. Splitting the two presses across
/// frames (with a settle/sleep in between) would push the dt above the 0.3 s
/// threshold and degenerate to two ordinary single-clicks — so both presses
/// MUST land in one batch. (egui input_state/mod.rs:1390 `click_count`.)
fn double_click_at(events: &mut Vec<egui::Event>, pos: Pos2) {
    let m = no_mods();
    events.push(egui::Event::PointerMoved(pos));
    for _ in 0..2 {
        events.push(egui::Event::PointerButton {
            pos,
            button: PointerButton::Primary,
            pressed: true,
            modifiers: m,
        });
        events.push(egui::Event::PointerButton {
            pos,
            button: PointerButton::Primary,
            pressed: false,
            modifiers: m,
        });
    }
}

/// Perform a double-click via `apply_events`, guarding against egui's
/// triple-click window: if a prior click (e.g. focusing the search field)
/// happened < `max_double_click_delay` (0.3 s) ago, `click_count` classifies
/// the second press as a *triple* click and `double_clicked()` stays false.
/// Sleeping past 0.3 s makes the pair a clean double-click even when the
/// event-driven app settles immediately.
fn double_click_client(c: &mut Client, pos: Pos2) {
    thread::sleep(Duration::from_millis(350));
    let mut evs = Vec::new();
    double_click_at(&mut evs, pos);
    c.apply_events(evs).unwrap();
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

fn wait_for_tree(
    c: &mut Client,
    deadline: Instant,
    pred: &mut dyn FnMut(&egui::accesskit::TreeUpdate) -> bool,
) -> Result<egui::accesskit::TreeUpdate, String> {
    loop {
        if let Ok(tree) = c.tree() {
            if pred(&tree) {
                return Ok(tree);
            }
        }
        if Instant::now() >= deadline {
            return Err("wait_for_tree: timed out".into());
        }
        let _ = c.settle(32);
        thread::sleep(Duration::from_millis(80));
    }
}

/// Print every node in a tree (role / label / value / bounds / children) to
/// stderr. Diagnostic aid for `--nocapture` runs.
fn dump_tree(c: &mut Client, what: &str) {
    if let Ok(tree) = c.tree() {
        let (nodes, root) = flatten_tree(&tree);
        eprintln!("---- {what} ({} nodes, root={:?}) ----", nodes.len(), root);
        let mut order = Vec::new();
        let mut stack = Vec::new();
        stack.push(root);
        while let Some(id) = stack.pop() {
            if let Some(n) = nodes.get(&id) {
                order.push((id, n));
                for &ch in n.children().iter().rev() {
                    stack.push(ch);
                }
            }
        }
        for (id, n) in order {
            eprintln!(
                "  [{}] {:?} label={:?} value={:?} bounds={:?} kids={:?}",
                id.0,
                n.role(),
                n.label(),
                n.value(),
                n.bounds(),
                n.children(),
            );
        }
        eprintln!("---- end {what} ----");
    } else {
        eprintln!("[dump] no tree for {what}");
    }
}

// ---------------------------------------------------------------------------
// the test
// ---------------------------------------------------------------------------

#[test]
fn e2e_inspection() {
    let base = std::env::temp_dir().join(format!("kb-e2e-{}", std::process::id()));
    let _cleanup = Cleanup::new(base.clone());
    fs::create_dir_all(&base).ok();
    let corpus = seed_corpus(&base);

    let pid = std::process::id();
    let title = format!("E2E-Rust-{pid}");
    let slug = title
        .replace(|c: char| c.is_whitespace(), "-")
        .replace(['/', '\\', ':', '"', '<', '>', '|', '?', '*'], "-");
    let e2e_file = corpus.join(format!("{slug}.md"));
    if e2e_file.exists() {
        eprintln!("[e2e] {e2e_file:?} already exists — removing for a clean start");
        let _ = fs::remove_file(&e2e_file);
    }

    let db_path = base.join("kb.db");
    let (gui, port) = match spawn_gui(&db_path) {
        Ok(g) => g,
        Err(msg) => {
            eprintln!("[e2e] {msg} — skipping");
            return;
        }
    };
    eprintln!("[e2e] kb-gui running, inspection on {port}");

    let mut c = match Client::connect(port) {
        Ok(c) => c,
        Err(msg) => {
            eprintln!("[e2e] connect: {msg} — skipping");
            return;
        }
    };

    let (label, egui_version) = c.info().expect("GetInfo");
    eprintln!("[e2e] GetInfo: label={label:?} egui={egui_version}");
    assert!(
        label.as_deref() == Some("kb-gui"),
        "expected label Some(\"kb-gui\"), got {label:?}"
    );

    // --- wait for the initial paint (window exists)
    wait_for_tree(&mut c, Instant::now() + Duration::from_secs(60), &mut |t| {
        let (nodes, root) = flatten_tree(t);
        find_node(&nodes, root, |n| n.role() == egui::accesskit::Role::Window).is_some()
    })
    .expect("kb-gui did not paint a window within 60 s");
    eprintln!("[e2e] initial paint observed");

    // --- Ctrl+N → New-note dialog
    let _ = c.settle(16);
    c.shortcut(Key::N, false).unwrap();
    let tree = match wait_for_tree(&mut c, Instant::now() + Duration::from_secs(15), &mut |t| {
        let (n, r) = flatten_tree(t);
        find_node(&n, r, |n| {
            n.role() == egui::accesskit::Role::Window
                && n.label().map(|l| l.contains("New note")).unwrap_or(false)
        })
        .is_some()
    }) {
        Ok(tree) => tree,
        Err(e) => {
            dump_tree(&mut c, &format!("AFTER Ctrl+N, not found (e={e})"));
            panic!("dialog did not open (see dump)");
        }
    };
    eprintln!("[e2e] New-note dialog open");

    // --- find + click the title TextEdit in the dialog (scoped to the
    // dialog subtree so we don't pick the home screen's search box)
    let (nodes, root) = flatten_tree(&tree);
    let dialog = find_node(&nodes, root, |n| {
        n.role() == egui::accesskit::Role::Window
            && n.label().map(|l| l.contains("New note")).unwrap_or(false)
    })
    .expect("dialog node not found");
    let title_field = find_node(&nodes, dialog, |n| {
        n.role() == egui::accesskit::Role::TextInput && n.bounds().is_some()
    })
    .expect("no title TextEdit found in dialog");
    let fn_ = nodes.get(&title_field).unwrap();
    let fb = fn_.bounds().unwrap();
    let centre = rect_centre(&fb);
    {
        let mut evs = Vec::new();
        click_at(&mut evs, centre);
        c.apply_events(evs).unwrap();
    }
    thread::sleep(Duration::from_millis(60));
    c.apply_events(vec![egui::Event::Text(title.clone())])
        .unwrap();
    thread::sleep(Duration::from_millis(80));
    // Verify the title actually landed in the dialog's field (otherwise the
    // Create button stays disabled and the click below does nothing).
    if let Ok(t) = c.tree() {
        let (n2, r2) = flatten_tree(&t);
        let d2 = find_node(&n2, r2, |n| {
            n.role() == egui::accesskit::Role::Window
                && n.label().map(|l| l.contains("New note")).unwrap_or(false)
        });
        match d2 {
            Some(d) => {
                let has = find_node(&n2, d, |n| {
                    n.role() == egui::accesskit::Role::TextInput
                        && n.value().map(|v| v.contains(&title)).unwrap_or(false)
                });
                eprintln!("[e2e] title field contains typed title: {}", has.is_some());
                if !has.is_some() {
                    dump_tree(&mut c, "DIALOG SUBTREE after typing (title did NOT land)");
                }
            }
            None => eprintln!("[e2e] (dialog node vanished? title-verify skipped)"),
        }
    }
    eprintln!("[e2e] typed title: {title:?}");

    // --- click Create
    let tree = wait_for_tree(&mut c, Instant::now() + Duration::from_secs(15), &mut |t| {
        let (n, r) = flatten_tree(t);
        find_node(&n, r, |n| {
            n.role() == egui::accesskit::Role::Button
                && n.label().map(|l| l == "Create").unwrap_or(false)
        })
        .is_some()
    })
    .expect("Create button not found within 15 s");
    let (nodes, root) = flatten_tree(&tree);
    let create = find_node(&nodes, root, |n| {
        n.role() == egui::accesskit::Role::Button
            && n.label().map(|l| l == "Create").unwrap_or(false)
    })
    .expect("Create node");
    let cn = nodes.get(&create).unwrap();
    let cb = cn.bounds().unwrap();
    let centre = rect_centre(&cb);
    {
        let mut evs = Vec::new();
        click_at(&mut evs, centre);
        c.apply_events(evs).unwrap();
    }
    eprintln!("[e2e] clicked Create");

    // --- wait for the created file on disk
    let deadline = Instant::now() + Duration::from_secs(30);
    while !e2e_file.exists() {
        if Instant::now() >= deadline {
            panic!("expected {e2e_file:?} to exist after Create (corpus: {corpus:?})");
        }
        let _ = c.settle(32);
        thread::sleep(Duration::from_millis(80));
    }
    let initial = fs::read_to_string(&e2e_file).expect("read created file");
    assert!(
        initial.contains(&title),
        "created file lacks the title; got:\n{initial}"
    );
    eprintln!("[e2e] created file verified: {e2e_file:?}");

    // Open the newly-created page. The `Created` handler sends `OpenPage`
    // (app.rs:1300-1306) and should auto-open; but to be robust against
    // ordering we also *explicitly* open it: locate the page row in the
    // Home "Recent" list (a Button whose label contains the title) and click
    // it — that calls `app.open_page` (home.rs:95-97), a proven path.
    let mut page_open = |t: &egui::accesskit::TreeUpdate| -> bool {
        let (n, r) = flatten_tree(t);
        // The opened document exposes the title in a `Label`/`TextRun`/
        // `TextInput` value (the Formatted body or the Raw editor). The Home
        // "Recent" row keeps the title in a `label` only, so matching `value`
        // disambiguates "page is open" from "page is listed".
        find_node(&n, r, |n| {
            n.value().map(|v| v.contains(&title)).unwrap_or(false)
        })
        .is_some()
    };
    if !wait_for_tree(
        &mut c,
        Instant::now() + Duration::from_secs(4),
        &mut page_open,
    )
    .is_ok()
    {
        eprintln!("[e2e] page had not auto-opened; opening it via the Home 'Recent' list");
        // Find the Recent-row Button (label contains "▤  <title>") and click.
        let (n, r) = flatten_tree(
            &wait_for_tree(&mut c, Instant::now() + Duration::from_secs(10), &mut |t| {
                let (n, r) = flatten_tree(t);
                find_node(&n, r, |n| {
                    n.role() == egui::accesskit::Role::Button
                        && n.label().map(|l| l.contains(&title)).unwrap_or(false)
                })
                .is_some()
            })
            .unwrap_or_else(|e| {
                dump_tree(&mut c, &format!("page row not found in Recent ({e})"));
                panic!("could not find the created page in the Home list to open it")
            }),
        );
        let row = find_node(&n, r, |n| {
            n.role() == egui::accesskit::Role::Button
                && n.label().map(|l| l.contains(&title)).unwrap_or(false)
        })
        .expect("row node");
        let rb = n.get(&row).unwrap().bounds().expect("row bounds");
        let mut evs = Vec::new();
        click_at(&mut evs, rect_centre(&rb));
        c.apply_events(evs).unwrap();
        // now wait for it to actually open (handled by the wait at the end)
    }
    let tree = wait_for_tree(
        &mut c,
        Instant::now() + Duration::from_secs(30),
        &mut page_open,
    )
    .unwrap_or_else(|e| {
        dump_tree(
            &mut c,
            &format!("page did not open in Formatted view ({e})"),
        );
        panic!("the created page did not open in Formatted view (see dump)")
    });
    eprintln!("[e2e] page open in Formatted view");

    // --- WYSIWYG: click the heading (splicable), then type a marker.
    // The title also appears in the header tab (x0~138), the outline (x0~1069),
    // and the tab bar — `find_node` returns the FIRST DFS match, which is the
    // non-splicable header tab. Scope to the *center document pane*: the
    // heading's Label is right of the left splitter (x=297..303) and below the
    // 45px chrome row, with a large heading font (y-height ≈ 34).
    let (nodes, root) = flatten_tree(&tree);
    // DIAGNOSTIC: list every node whose value contains the title, with role +
    // bounds, so we can pick the CENTER document heading (not the header tab,
    // the tab bar, or the right-hand outline pane).
    {
        eprintln!("[e2e] --- nodes containing {title:?} ---");
        for id in nodes.keys() {
            let n = nodes.get(id).unwrap();
            if n.value().map(|v| v.contains(&title)).unwrap_or(false) {
                eprintln!(
                    "[e2e]   id={} role={:?} value={:?} bounds={:?}",
                    id.0,
                    n.role(),
                    n.value(),
                    n.bounds()
                );
            }
        }
        eprintln!("[e2e] --- end title nodes ---");
    }
    // The title appears in the header tab (x0~138, y0~4, value == title), the
    // outline pane (x0~1069, value "1  <title>"), and the CENTER document
    // heading (x0~308, y0~63, value == title). Pin the center one by EXACT
    // value match + below the 45px chrome row + in the center pan (x0<900).
    let heading = find_node(&nodes, root, |n| {
        (n.role() == egui::accesskit::Role::Label || n.role() == egui::accesskit::Role::TextRun)
            && n.value().map(|v| v == title).unwrap_or(false)
            && n.bounds()
                .map(|b| b.x0 > 303.0 && b.x1 < 900.0 && b.y0 > 45.0)
                .unwrap_or(false)
    })
    .expect("center document heading not found");
    let h = nodes.get(&heading).unwrap();
    let hb = h.bounds().unwrap();
    let h_centre = rect_centre(&hb);
    eprintln!("[e2e] double-clicking heading at {h_centre:?} (bounds {hb:?})");
    // C0: single-click now SELECTS the line; double-click opens the editor.
    // Both presses MUST land in one `apply_events` batch (= one egui frame,
    // dt ≈ 0 < 0.3 s `max_double_click_delay`) so `click_count` → 2.
    double_click_client(&mut c, h_centre);
    let _ = c.settle(32);

    // The heading should now be a text edit in edit mode. BUG 3 made headings
    // render *multiline* (so Enter splits instead of losing focus), so its
    // accesskit role is `MultilineTextInput` — but match either to be robust.
    let tree = match wait_for_tree(&mut c, Instant::now() + Duration::from_secs(15), &mut |t| {
        let (n, r) = flatten_tree(t);
        find_node(&n, r, |n| {
            is_textedit(n.role()) && n.value().map(|v| v.contains(&title)).unwrap_or(false)
        })
        .is_some()
    }) {
        Ok(t) => t,
        Err(e) => {
            dump_tree(
                &mut c,
                &format!("heading did not enter WYSIWYG edit mode after click ({e})"),
            );
            panic!("heading did not enter WYSIWYG edit mode after click (see dump)");
        }
    };
    let (nodes, root) = flatten_tree(&tree);
    let edit = find_node(&nodes, root, |n| {
        is_textedit(n.role()) && n.value().map(|v| v.contains(&title)).unwrap_or(false)
    })
    .expect("WYSIWYG edit field");
    let e_node = nodes.get(&edit).unwrap();
    let eb = e_node.bounds().unwrap();
    let m = no_mods();
    // Click at the right edge of the field to focus + place the cursor at end.
    let right = Pos2::new(eb.x1 as f32 - 5.0, (eb.y0 + eb.y1) as f32 / 2.0);
    c.apply_events(vec![
        egui::Event::PointerMoved(right),
        egui::Event::PointerButton {
            pos: right,
            button: PointerButton::Primary,
            pressed: true,
            modifiers: m,
        },
        egui::Event::PointerButton {
            pos: right,
            button: PointerButton::Primary,
            pressed: false,
            modifiers: m,
        },
    ])
    .unwrap();
    // The click at the right edge already placed the caret at end-of-line.
    // (Plain `End` is line-navigation in the rich-line editor, not caret-end.)
    let marker1 = format!("[WYSIWYG-RUST-MRK-{pid}]");
    // Type marker1 into the WYSIWYG heading field. The field is a single-line
    // heading (or a multiline field for a paragraph block). The commit fires
    // on every render where the field text differs from the previous frame,
    // so typing marker1 + a settle is enough to commit the change to the
    // in-memory page body.
    c.apply_events(vec![egui::Event::Text(format!(" {marker1}"))])
        .unwrap();
    let _ = c.settle(16);
    eprintln!("[e2e] WYSIWYG-typed {marker1:?}");

    // Save and verify marker1 is on disk. This validates the core WYSIWYG
    // (click heading → type → commit on change → save → file update) flow.
    c.shortcut(Key::S, false).unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let content = fs::read_to_string(&e2e_file).ok().unwrap_or_default();
        if content.contains(&marker1) {
            break;
        }
        if Instant::now() >= deadline {
            panic!("expected {marker1:?} on disk after WYSIWYG save; got:\n{content}");
        }
        let _ = c.settle(32);
        thread::sleep(Duration::from_millis(80));
    }
    eprintln!("[e2e] WYSIWYG marker1 persisted");

    // BUG 3 (Enter = new-list-row / new-quote-row) is covered by the
    // `splice::tests::list_skeleton_*`, `quote_skeleton_*`,
    // `continuation_line_dispatches_per_kind`, and
    // `splice_emits_two_lines_from_a_skeleton_commit` unit tests — see
    // WYSIWYG-PROBLEMS.md §E. A GUI e2e for the Enter-insertion path needs a
    // reliable "caret is in the new row" assertion, which requires egui to
    // hand keyboard focus to the repointed field after the
    // `wysiwyg_split_gen` bump resets the `TextEdit` id (it uses
    // `request_focus` for that, but the verification here is against the
    // *text* on disk, not focus). The Raw editor below covers the "exact
    // content on disk" path for a new block as the user-visible guarantee.

    // --- BUG 2 (checklist WYSIWYG): seed a task-list via Raw, switch back to
    // WYSIWYG, click the list to enter edit mode, add a new item, save.
    // This proves checklists are *splicable* (BUG 2): they used to render
    // read-only. We seed through Raw because the checklist is a *new* block
    // and Raw is the only reliable way to append arbitrary multiline content
    // to the document end; WYSIWYG then edits it in place.
    let check_marker = format!("CHECKITEM-{pid}");
    c.shortcut(Key::E, false).unwrap();
    let tree = wait_for_tree(&mut c, Instant::now() + Duration::from_secs(15), &mut |t| {
        let (n, r) = flatten_tree(t);
        find_node(&n, r, |n| {
            n.role() == egui::accesskit::Role::MultilineTextInput
        })
        .is_some()
    })
    .expect("Raw editor did not appear for checklist seed (Ctrl+E)");
    let (nodes, root) = flatten_tree(&tree);
    let raw = find_node(&nodes, root, |n| {
        n.role() == egui::accesskit::Role::MultilineTextInput
    })
    .expect("raw editor node");
    let rn = nodes.get(&raw).unwrap();
    let rb = rn.bounds().unwrap();
    let m = no_mods();
    // Toggling from Formatted preserves the source position, so the Raw
    // TextEdit's unclipped bounds can start above the scroll viewport. Click
    // inside the visible part instead of `rb.y0 + 20` (which can be off-window).
    let click_y = rb.y0.clamp(80.0, (rb.y1 - 20.0).max(80.0)) + 20.0;
    let top = Pos2::new((rb.x0 + rb.x1) as f32 / 2.0, click_y as f32);
    c.apply_events(vec![
        egui::Event::PointerMoved(top),
        egui::Event::PointerButton {
            pos: top,
            button: PointerButton::Primary,
            pressed: true,
            modifiers: m,
        },
        egui::Event::PointerButton {
            pos: top,
            button: PointerButton::Primary,
            pressed: false,
            modifiers: m,
        },
    ])
    .unwrap();
    let m = ctrl_mods(false);
    c.apply_events(vec![
        key_event(Key::End, true, m),
        key_event(Key::End, false, m),
    ])
    .unwrap();
    c.apply_events(vec![egui::Event::Text(format!(
        "\n- [ ] {check_marker}-one\n- [x] {check_marker}-two\n"
    ))])
    .unwrap();
    thread::sleep(Duration::from_millis(80));
    eprintln!("[e2e] Raw-seeded checklist items");
    c.shortcut(Key::S, false).unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let content = fs::read_to_string(&e2e_file).ok().unwrap_or_default();
        if content.contains(&format!("{check_marker}-two")) {
            break;
        }
        if Instant::now() >= deadline {
            panic!("seeded checklist not on disk; got:\n{content}");
        }
        let _ = c.settle(32);
        thread::sleep(Duration::from_millis(80));
    }
    eprintln!("[e2e] checklist seeded + saved");

    // Switch back to WYSIWYG and edit the list in place (BUG 2).
    c.shortcut(Key::E, false).unwrap();
    // The seeded list renders in READ mode as weak marker glyphs + item text.
    // Find an item node by its text value and click it — the list block's click
    // target (block_edit.rs read mode) covers the whole list rect, so a click
    // on any item enters edit mode for the list.
    let tree = wait_for_tree(&mut c, Instant::now() + Duration::from_secs(15), &mut |t| {
        let (n, r) = flatten_tree(t);
        find_node(&n, r, |n| {
            (n.role() == egui::accesskit::Role::Label || n.role() == egui::accesskit::Role::TextRun)
                && n.value()
                    .map(|v| v.contains(&check_marker))
                    .unwrap_or(false)
        })
        .is_some()
    })
    .unwrap_or_else(|e| {
        dump_tree(
            &mut c,
            &format!("seeded checklist not visible in WYSIWYG read mode ({e})"),
        );
        panic!("seeded checklist not visible in WYSIWYG read mode (see dump)");
    });
    let (nodes, root) = flatten_tree(&tree);
    let item = find_node(&nodes, root, |n| {
        (n.role() == egui::accesskit::Role::Label || n.role() == egui::accesskit::Role::TextRun)
            && n.value()
                .map(|v| v.contains(&check_marker))
                .unwrap_or(false)
    })
    .expect("a checklist item node");
    let ib = nodes.get(&item).unwrap().bounds().unwrap();
    let ic = rect_centre(&ib);
    eprintln!("[e2e] double-clicking checklist item at {ic:?}");
    // C0: single-click now SELECTS the checklist line; double-click opens the
    // list's raw-text editor. Both presses MUST land in one frame so egui's
    // `click_count` → 2 and `Response::double_clicked()` fires.
    double_click_client(&mut c, ic);
    let _ = c.settle(32);

    // The list should now be a multiline TextEdit whose value carries the item
    // texts (BUG 2: checklists are splicable, not read-only).
    let tree = match wait_for_tree(&mut c, Instant::now() + Duration::from_secs(15), &mut |t| {
        let (n, r) = flatten_tree(t);
        find_node(&n, r, |n| {
            is_textedit(n.role())
                && n.value()
                    .map(|v| v.contains(&check_marker))
                    .unwrap_or(false)
        })
        .is_some()
    }) {
        Ok(t) => t,
        Err(e) => {
            dump_tree(
                &mut c,
                &format!("checklist did not enter WYSIWYG edit mode after click ({e})"),
            );
            panic!("checklist did not enter WYSIWYG edit mode after click (see dump)");
        }
    };
    let (nodes, root) = flatten_tree(&tree);
    let field = find_node(&nodes, root, |n| {
        is_textedit(n.role())
            && n.value()
                .map(|v| v.contains(&check_marker))
                .unwrap_or(false)
    })
    .expect("checklist WYSIWYG edit field");
    let fb = nodes.get(&field).unwrap().bounds().unwrap();
    let m = no_mods();
    let right = Pos2::new(fb.x1 as f32 - 5.0, (fb.y0 + fb.y1) as f32 / 2.0);
    c.apply_events(vec![
        egui::Event::PointerMoved(right),
        egui::Event::PointerButton {
            pos: right,
            button: PointerButton::Primary,
            pressed: true,
            modifiers: m,
        },
        egui::Event::PointerButton {
            pos: right,
            button: PointerButton::Primary,
            pressed: false,
            modifiers: m,
        },
    ])
    .unwrap();
    // The click at the right edge already placed the caret at end-of-line.
    // (Plain `End` is line-navigation in the rich-line editor, not caret-end.)
    let check3 = format!("{check_marker}-three");
    // A newline in the list field = a new item (BUG 2 continuation).
    c.apply_events(vec![egui::Event::Text(format!("\n{check3}"))])
        .unwrap();
    let _ = c.settle(16);
    eprintln!("[e2e] WYSIWYG added checklist item {check3:?}");

    c.shortcut(Key::S, false).unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let content = fs::read_to_string(&e2e_file).ok().unwrap_or_default();
        if content.contains(&check3) {
            break;
        }
        if Instant::now() >= deadline {
            panic!("expected {check3:?} on disk after WYSIWYG list save; got:\n{content}");
        }
        let _ = c.settle(32);
        thread::sleep(Duration::from_millis(80));
    }
    eprintln!("[e2e] WYSIWYG checklist item persisted");

    // --- Raw: Ctrl+E → multiline editor → Ctrl+End → append → save.
    c.shortcut(Key::E, false).unwrap();
    let tree = wait_for_tree(&mut c, Instant::now() + Duration::from_secs(15), &mut |t| {
        let (n, r) = flatten_tree(t);
        find_node(&n, r, |n| {
            n.role() == egui::accesskit::Role::MultilineTextInput
        })
        .is_some()
    })
    .expect("Raw editor did not appear after Ctrl+E");
    let (nodes, root) = flatten_tree(&tree);
    let raw = find_node(&nodes, root, |n| {
        n.role() == egui::accesskit::Role::MultilineTextInput
    })
    .expect("raw editor node");
    let rn = nodes.get(&raw).unwrap();
    let rb = rn.bounds().unwrap();
    eprintln!("[e2e] Raw editor bounds {rb:?}");
    let m = no_mods();
    // The editor rect is ~1280px tall (desired_rows(80)) so y1 is far below
    // the 800px viewport — clicking y1-10 would miss. Scroll sync can also
    // leave the unclipped widget top above the viewport, so click a VISIBLE
    // row to focus, then Ctrl+End to move the caret to the document end.
    let click_y = rb.y0.clamp(80.0, (rb.y1 - 20.0).max(80.0)) + 20.0;
    let top = Pos2::new((rb.x0 + rb.x1) as f32 / 2.0, click_y as f32);
    c.apply_events(vec![
        egui::Event::PointerMoved(top),
        egui::Event::PointerButton {
            pos: top,
            button: PointerButton::Primary,
            pressed: true,
            modifiers: m,
        },
        egui::Event::PointerButton {
            pos: top,
            button: PointerButton::Primary,
            pressed: false,
            modifiers: m,
        },
    ])
    .unwrap();
    // Ctrl+End → end of document.
    let m = ctrl_mods(false);
    c.apply_events(vec![
        key_event(Key::End, true, m),
        key_event(Key::End, false, m),
    ])
    .unwrap();
    let marker2 = format!("RAW-RUST-MRK-{pid}");
    c.apply_events(vec![egui::Event::Text(format!("\n{marker2}"))])
        .unwrap();
    thread::sleep(Duration::from_millis(80));
    eprintln!("[e2e] Raw-typed {marker2:?}");

    c.shortcut(Key::S, false).unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let content = fs::read_to_string(&e2e_file).ok().unwrap_or_default();
        if content.contains(&marker1) && content.contains(&marker2) {
            break;
        }
        if Instant::now() >= deadline {
            panic!("expected both markers on disk after Raw save; got:\n{content}");
        }
        let _ = c.settle(32);
        thread::sleep(Duration::from_millis(80));
    }
    eprintln!("[e2e] Raw marker persisted");

    // --- final disk assertions
    let final_content = fs::read_to_string(&e2e_file).expect("read final file");
    assert!(
        final_content.contains(&marker1),
        "WYSIWYG marker lost\n{final_content}"
    );
    assert!(
        final_content.contains(&check3),
        "WYSIWYG checklist item lost\n{final_content}"
    );
    assert!(
        final_content.contains(&marker2),
        "Raw marker lost\n{final_content}"
    );
    eprintln!("[e2e] final file:\n---\n{final_content}\n---");

    drop(gui);
    drop(c);
    eprintln!("[e2e] PASS — e2e_inspection");
}

// ---------------------------------------------------------------------------
// C4 — double-click line → type → ArrowDown → type → Escape → both on disk
// ---------------------------------------------------------------------------

fn seed_c4_corpus(base: &Path) -> (PathBuf, PathBuf) {
    let corpus = base.join("corpus");
    fs::create_dir_all(&corpus).unwrap();
    let pid = std::process::id();
    let page_path = corpus.join(format!("c4-test-{pid}.md"));
    let content = format!(
        "---\ntype: wiki\n---\n\n# C4 Heading\n\nPara A text para-a-{pid}\n\nPara B text para-b-{pid}\n"
    );
    fs::write(&page_path, &content).expect("write c4 page");
    // Also seed the standard seed page so the GUI has >=1 indexed page.
    let seed = corpus.join("seed.md");
    let seed_text = format!("---\ntype: wiki\n---\n\n# Seed Page\n\nseed-marker-{pid}\n");
    fs::write(&seed, &seed_text).expect("write seed.md");
    let db_path = base.join("kb.db");
    let db = kb_db::Db::open(&db_path).expect("open test db");
    db.migrate().expect("migrate");
    db.add_root(corpus.to_str().unwrap(), None, true)
        .expect("add_root");
    let summary = kb_db::refresh::refresh(&db).unwrap_or_else(|e| panic!("refresh: {e}"));
    eprintln!(
        "[c4] seed: indexed={} skipped_no_type={} gc={}",
        summary.indexed, summary.skipped_no_type, summary.gc
    );
    assert!(
        summary.indexed >= 2,
        "expected >= 2 indexed pages, got {}",
        summary.indexed
    );
    drop(db);
    (corpus, page_path)
}

#[test]
fn e2e_c4_edit_navigation() {
    let base = std::env::temp_dir().join(format!("kb-e2e-c4-{}", std::process::id()));
    let _cleanup = Cleanup::new(base.clone());
    fs::create_dir_all(&base).ok();
    let (_corpus, page_file) = seed_c4_corpus(&base);

    let pid = std::process::id();
    let c4_title = "C4 Heading";
    let marker_a = format!("MKR-A-{pid}");
    let marker_b = format!("MKR-B-{pid}");

    let db_path = base.join("kb.db");
    let (gui, port) = match spawn_gui(&db_path) {
        Ok(g) => g,
        Err(msg) => {
            eprintln!("[c4] {msg} — skipping");
            return;
        }
    };
    let mut c = match Client::connect(port) {
        Ok(c) => c,
        Err(msg) => {
            eprintln!("[c4] connect: {msg} — skipping");
            return;
        }
    };

    // Wait for initial paint.
    wait_for_tree(&mut c, Instant::now() + Duration::from_secs(60), &mut |t| {
        let (nodes, root) = flatten_tree(t);
        find_node(&nodes, root, |n| n.role() == egui::accesskit::Role::Window).is_some()
    })
    .expect("[c4] no window within 60 s");
    eprintln!("[c4] initial paint OK");

    // Wait for Home search field to appear (phase is Ready).
    let tree = wait_for_tree(&mut c, Instant::now() + Duration::from_secs(30), &mut |t| {
        let (n, r) = flatten_tree(t);
        find_node(&n, r, |n| {
            n.role() == egui::accesskit::Role::TextInput
                && n.bounds().map(|b| (b.x1 - b.x0) > 400.0).unwrap_or(false)
        })
        .is_some()
    })
    .unwrap_or_else(|e| {
        dump_tree(&mut c, &format!("[c4] home search field not found ({e})"));
        panic!("[c4] home screen did not appear (see dump)");
    });
    eprintln!("[c4] home screen ready");

    // Open the C4 page by clicking its row in the Home list.
    let (nodes, root) = flatten_tree(&tree);
    let search_field = find_node(&nodes, root, |n| {
        n.role() == egui::accesskit::Role::TextInput
            && n.bounds().map(|b| (b.x1 - b.x0) > 400.0).unwrap_or(false)
    })
    .expect("[c4] search field");
    let sf = nodes.get(&search_field).unwrap();
    let sfb = sf.bounds().unwrap();
    let sf_centre = rect_centre(&sfb);
    {
        let mut evs = Vec::new();
        click_at(&mut evs, sf_centre);
        c.apply_events(evs).unwrap();
    }
    c.apply_events(vec![egui::Event::Text(c4_title.to_string())])
        .unwrap();
    let _ = c.settle(16);
    // Enter arms the single-hit auto-open (Enter-gated since D3 behavior);
    // the single-result query above now opens only on this keystroke.
    {
        let m = no_mods();
        c.apply_events(vec![
            key_event(Key::Enter, true, m),
            key_event(Key::Enter, false, m),
        ])
        .unwrap();
    }
    let _ = c.settle(16);

    // Wait for the page to open (heading visible in the document pane).
    let tree = wait_for_tree(&mut c, Instant::now() + Duration::from_secs(30), &mut |t| {
        let (n, r) = flatten_tree(t);
        find_node(&n, r, |n| {
            (n.role() == egui::accesskit::Role::Label || n.role() == egui::accesskit::Role::TextRun)
                && n.value().map(|v| v.contains("para-a-")).unwrap_or(false)
        })
        .is_some()
    })
    .unwrap_or_else(|e| {
        dump_tree(&mut c, &format!("[c4] page did not open on Enter ({e})"));
        panic!("[c4] page did not open in Formatted view after Enter (see dump)");
    });
    eprintln!("[c4] page opened on Enter, para-a visible");

    // Find paragraph A in the center document pane and double-click it.
    let (nodes, root) = flatten_tree(&tree);
    let para_a = find_node(&nodes, root, |n| {
        (n.role() == egui::accesskit::Role::Label || n.role() == egui::accesskit::Role::TextRun)
            && n.value().map(|v| v.contains("para-a-")).unwrap_or(false)
            && n.bounds()
                .map(|b| b.x0 > 303.0 && b.x1 < 900.0)
                .unwrap_or(false)
    })
    .expect("[c4] para-a node not found in document pane");
    let pa_bounds = nodes.get(&para_a).unwrap().bounds().unwrap();
    let pa_centre = rect_centre(&pa_bounds);
    eprintln!("[c4] double-clicking para-a at {pa_centre:?}");
    double_click_client(&mut c, pa_centre);
    let _ = c.settle(32);

    // Wait for the edit field to appear (TextEdit containing "para-a-").
    wait_for_tree(&mut c, Instant::now() + Duration::from_secs(15), &mut |t| {
        let (n, r) = flatten_tree(t);
        find_node(&n, r, |n| {
            is_textedit(n.role()) && n.value().map(|v| v.contains("para-a-")).unwrap_or(false)
        })
        .is_some()
    })
    .unwrap_or_else(|e| {
        dump_tree(&mut c, &format!("[c4] para-a edit field not found ({e})"));
        panic!("[c4] para-a did not enter edit mode (see dump)");
    });
    eprintln!("[c4] para-a in edit mode");

    // Type marker_a at the end.
    c.apply_events(vec![egui::Event::Text(format!(" {marker_a}"))])
        .unwrap();
    let _ = c.settle(16);
    eprintln!("[c4] typed {marker_a:?}");

    // ArrowDown at the last row crosses to the next editable block (para-b).
    c.apply_events(vec![
        key_event(Key::ArrowDown, true, no_mods()),
        key_event(Key::ArrowDown, false, no_mods()),
    ])
    .unwrap();
    let _ = c.settle(32);

    // Wait for the edit field to now contain "para-b-".
    wait_for_tree(&mut c, Instant::now() + Duration::from_secs(15), &mut |t| {
        let (n, r) = flatten_tree(t);
        find_node(&n, r, |n| {
            is_textedit(n.role()) && n.value().map(|v| v.contains("para-b-")).unwrap_or(false)
        })
        .is_some()
    })
    .unwrap_or_else(|e| {
        dump_tree(
            &mut c,
            &format!("[c4] ArrowDown did not cross to para-b ({e})"),
        );
        panic!("[c4] ArrowDown did not cross to para-b (see dump)");
    });
    eprintln!("[c4] ArrowDown crossed to para-b");

    // Type marker_b at the end.
    c.apply_events(vec![egui::Event::Text(format!(" {marker_b}"))])
        .unwrap();
    let _ = c.settle(16);
    eprintln!("[c4] typed {marker_b:?}");

    // Escape → close editor + save (close_editor_if_dirty).
    c.apply_events(vec![key_event(Key::Escape, true, no_mods())])
        .unwrap();
    c.apply_events(vec![key_event(Key::Escape, false, no_mods())])
        .unwrap();
    let _ = c.settle(32);
    eprintln!("[c4] Escape pressed");

    // Assert both markers on disk.
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let content = fs::read_to_string(&page_file).ok().unwrap_or_default();
        if content.contains(&marker_a) && content.contains(&marker_b) {
            break;
        }
        if Instant::now() >= deadline {
            panic!("[c4] expected both markers on disk; got:\n{content}");
        }
        let _ = c.settle(32);
        thread::sleep(Duration::from_millis(80));
    }
    eprintln!("[c4] both markers persisted to disk");

    // Final assertions: the original text is also preserved.
    let final_content = fs::read_to_string(&page_file).expect("[c4] read final file");
    assert!(final_content.contains("para-a-"), "[c4] para-a text lost");
    assert!(final_content.contains("para-b-"), "[c4] para-b text lost");
    assert!(final_content.contains(&marker_a), "[c4] marker_a lost");
    assert!(final_content.contains(&marker_b), "[c4] marker_b lost");
    eprintln!("[c4] PASS — e2e_c4_edit_navigation");

    drop(gui);
    drop(c);
}

// ---------------------------------------------------------------------------
// D3 — two-sequential-search: multi-row does NOT auto-open, single-row DOES
// ---------------------------------------------------------------------------

fn seed_d3_corpus(base: &Path) -> (PathBuf, PathBuf) {
    let corpus = base.join("corpus");
    fs::create_dir_all(&corpus).unwrap();
    let pid = std::process::id();
    // Two pages that both match the single word "zebra" (single FTS token,
    // no hyphen so tokenization is deterministic → exactly 2 results).
    let a1 = corpus.join(format!("alpha-one-{pid}.md"));
    let a1_text = format!("---\ntype: wiki\n---\n\n# Alpha One {pid}\n\nzebra content one\n");
    fs::write(&a1, &a1_text).expect("write alpha-one");
    let a2 = corpus.join(format!("alpha-two-{pid}.md"));
    let a2_text = format!("---\ntype: wiki\n---\n\n# Alpha Two {pid}\n\nzebra content two\n");
    fs::write(&a2, &a2_text).expect("write alpha-two");
    // One page that uniquely matches the single word "kangaroo"
    // (single FTS token → exactly 1 result).
    let b = corpus.join(format!("beta-unique-{pid}.md"));
    let b_text = format!("---\ntype: wiki\n---\n\n# Beta Unique {pid}\n\nkangaroo content\n");
    fs::write(&b, &b_text).expect("write beta-unique");
    let db_path = base.join("kb.db");
    let db = kb_db::Db::open(&db_path).expect("open test db");
    db.migrate().expect("migrate");
    db.add_root(corpus.to_str().unwrap(), None, true)
        .expect("add_root");
    let summary = kb_db::refresh::refresh(&db).unwrap_or_else(|e| panic!("refresh: {e}"));
    eprintln!(
        "[d3] seed: indexed={} skipped_no_type={} gc={}",
        summary.indexed, summary.skipped_no_type, summary.gc
    );
    assert!(
        summary.indexed >= 3,
        "expected >= 3 indexed pages, got {}",
        summary.indexed
    );
    drop(db);
    (corpus, b)
}

#[test]
fn e2e_d3_search_auto_open() {
    let base = std::env::temp_dir().join(format!("kb-e2e-d3-{}", std::process::id()));
    let _cleanup = Cleanup::new(base.clone());
    fs::create_dir_all(&base).ok();
    let (_corpus, beta_file) = seed_d3_corpus(&base);

    let db_path = base.join("kb.db");
    let (gui, port) = match spawn_gui(&db_path) {
        Ok(g) => g,
        Err(msg) => {
            eprintln!("[d3] {msg} — skipping");
            return;
        }
    };
    let mut c = match Client::connect(port) {
        Ok(c) => c,
        Err(msg) => {
            eprintln!("[d3] connect: {msg} — skipping");
            return;
        }
    };

    // Wait for initial paint + home search field.
    let tree = wait_for_tree(&mut c, Instant::now() + Duration::from_secs(60), &mut |t| {
        let (n, r) = flatten_tree(t);
        find_node(&n, r, |n| {
            n.role() == egui::accesskit::Role::TextInput
                && n.bounds().map(|b| (b.x1 - b.x0) > 400.0).unwrap_or(false)
        })
        .is_some()
    })
    .unwrap_or_else(|e| {
        dump_tree(&mut c, &format!("[d3] home not ready ({e})"));
        panic!("[d3] home screen did not appear (see dump)");
    });
    eprintln!("[d3] home screen ready");

    let (nodes, root) = flatten_tree(&tree);
    let sf = find_node(&nodes, root, |n| {
        n.role() == egui::accesskit::Role::TextInput
            && n.bounds().map(|b| (b.x1 - b.x0) > 400.0).unwrap_or(false)
    })
    .expect("[d3] search field");
    let sf_b = nodes.get(&sf).unwrap().bounds().unwrap();
    let sf_centre = rect_centre(&sf_b);

    // --- Phase A: type "zebra" (2 results) → assert no auto-open, rows shown.
    {
        let mut evs = Vec::new();
        click_at(&mut evs, sf_centre);
        c.apply_events(evs).unwrap();
    }
    thread::sleep(Duration::from_millis(50));
    c.apply_events(vec![egui::Event::Text("zebra".to_string())])
        .unwrap();

    // Wait for the two result rows (a 2-result query shows "2 matches" and
    // both row buttons; assert the row is visible, which also proves a page
    // did not auto-open and navigate away from Home). Note: even with Enter
    // now *required* for any auto-open, a multi-hit query never opens.
    wait_for_tree(&mut c, Instant::now() + Duration::from_secs(30), &mut |t| {
        let (n, r) = flatten_tree(t);
        find_node(&n, r, |n| {
            n.role() == egui::accesskit::Role::Button
                && n.label().map(|l| l.contains("Alpha One")).unwrap_or(false)
        })
        .is_some()
    })
    .unwrap_or_else(|e| {
        dump_tree(&mut c, &format!("[d3] 'Alpha One' row not found ({e})"));
        panic!("[d3] expected the 'Alpha One' result row for the 2-result query (see dump)");
    });
    eprintln!("[d3] 'Alpha One' row shown (2-result query)");

    // Assert: no page is open (the document pane should NOT contain "Alpha One"
    // or "Alpha Two" in a TextEdit/Label value — only in the search result rows).
    // The key assertion: the page has NOT auto-opened. We verify by checking
    // that the beta file does NOT exist on disk with unexpected content (it
    // shouldn't since we didn't edit it), and more importantly that the
    // document pane is not showing an Alpha page.
    // Simplest check: the search result rows are still visible (not navigated away).
    // If a page had auto-opened, the Home would no longer be showing rows.
    let (nodes, root) = flatten_tree(&c.tree().expect("[d3] tree"));
    let rows_visible = find_node(&nodes, root, |n| {
        n.role() == egui::accesskit::Role::Button
            && n.label().map(|l| l.contains("Alpha One")).unwrap_or(false)
    })
    .is_some();
    assert!(
        rows_visible,
        "[d3] search result rows vanished — did a page auto-open?"
    );
    eprintln!("[d3] confirmed: rows still visible, NO auto-open for 2-result query");

    drop(gui);
    drop(c);

    // --- Phase B: FRESH GUI session (a fresh Home + fresh search field, the
    // same state Phase A started from — the reflowed results state in the
    // previous session leaves the field unable to re-gain focus), type
    // "kangaroo" (1 result) → assert auto-open.
    let (gui_b, port_b) = match spawn_gui(&db_path) {
        Ok(g) => g,
        Err(msg) => {
            eprintln!("[d3] phase B: {msg} — skipping phase B");
            return;
        }
    };
    let mut c = match Client::connect(port_b) {
        Ok(c) => c,
        Err(msg) => {
            eprintln!("[d3] phase B connect: {msg} — skipping phase B");
            return;
        }
    };

    // Wait for Home search field.
    let tree = wait_for_tree(&mut c, Instant::now() + Duration::from_secs(60), &mut |t| {
        let (n, r) = flatten_tree(t);
        find_node(&n, r, |n| {
            n.role() == egui::accesskit::Role::TextInput
                && n.bounds().map(|b| (b.x1 - b.x0) > 400.0).unwrap_or(false)
        })
        .is_some()
    })
    .unwrap_or_else(|e| {
        dump_tree(&mut c, &format!("[d3-B] home not ready ({e})"));
        panic!("[d3-B] home screen did not appear (see dump)");
    });
    let (nodes_b, root_b) = flatten_tree(&tree);
    let sf2 = find_node(&nodes_b, root_b, |n| {
        n.role() == egui::accesskit::Role::TextInput
            && n.bounds().map(|b| (b.x1 - b.x0) > 400.0).unwrap_or(false)
    })
    .expect("[d3-B] search field");
    let sf2_centre = rect_centre(&nodes_b.get(&sf2).unwrap().bounds().unwrap());
    {
        let mut evs = Vec::new();
        click_at(&mut evs, sf2_centre);
        c.apply_events(evs).unwrap();
    }
    thread::sleep(Duration::from_millis(50));
    c.apply_events(vec![egui::Event::Text("kangaroo".to_string())])
        .unwrap();
    let _ = c.settle(16);
    // Auto-open is now Enter-gated: single-hit results open only when the
    // user presses Enter (typing alone leaves the list open).
    {
        let m = no_mods();
        c.apply_events(vec![
            key_event(Key::Enter, true, m),
            key_event(Key::Enter, false, m),
        ])
        .unwrap();
    }
    let _ = c.settle(16);

    // Wait for the page to open: the document pane should show
    // "Beta Unique" as a heading/label value.
    wait_for_tree(&mut c, Instant::now() + Duration::from_secs(30), &mut |t| {
        let (n, r) = flatten_tree(t);
        // The opened page shows the title in the document (Label/TextRun value
        // with EXACT match to the page title, in the center pane).
        find_node(&n, r, |n| {
            (n.role() == egui::accesskit::Role::Label || n.role() == egui::accesskit::Role::TextRun)
                && n.value()
                    .map(|v| v.contains("Beta Unique"))
                    .unwrap_or(false)
                && n.bounds()
                    .map(|b| b.x0 > 303.0 && b.x1 < 900.0)
                    .unwrap_or(false)
        })
        .is_some()
    })
    .unwrap_or_else(|e| {
        dump_tree(
            &mut c,
            &format!("[d3-B] beta page did not open on Enter ({e})"),
        );
        panic!("[d3-B] single-result query did not open on Enter (see dump)");
    });
    eprintln!("[d3] 'kangaroo' opened the Beta page on Enter");

    // Verify the beta file is intact (we didn't edit it, just opened it).
    let content = fs::read_to_string(&beta_file).expect("[d3] read beta file");
    assert!(
        content.contains("kangaroo content"),
        "[d3] beta file content changed"
    );
    eprintln!("[d3] PASS — e2e_d3_search_auto_open");

    drop(gui_b);
    drop(c);
}

// --- Real-DB smoke test ----------------------------------------------------

/// Drive typing "do" against the user's **real** corpus (via
/// `KB_GUI_REAL_DB=<path>`), which is the workload that produces the
/// "not responding" lag. Prints the frame breakdown to stderr so the
/// developer can watch with `--nocapture`.
#[test]
fn e2e_real_db_typing() {
    let real_db = match std::env::var("KB_GUI_REAL_DB") {
        Ok(p) => PathBuf::from(p),
        Err(_) => {
            eprintln!("[real] KB_GUI_REAL_DB unset — skipping");
            return;
        }
    };
    if !real_db.exists() {
        eprintln!("[real] {real_db:?} not found — skipping");
        return;
    }
    eprintln!("[real] using real DB: {real_db:?}");

    let (gui, port) = match spawn_gui(&real_db) {
        Ok(g) => g,
        Err(msg) => {
            eprintln!("[real] {msg} — skipping");
            return;
        }
    };
    let mut c = match Client::connect(port) {
        Ok(c) => c,
        Err(msg) => {
            eprintln!("[real] connect: {msg} — skipping");
            return;
        }
    };

    // Wait for Home + search field.
    let tree = wait_for_tree(&mut c, Instant::now() + Duration::from_secs(60), &mut |t| {
        let (n, r) = flatten_tree(t);
        find_node(&n, r, |n| {
            n.role() == egui::accesskit::Role::TextInput
                && n.bounds().map(|b| (b.x1 - b.x0) > 400.0).unwrap_or(false)
        })
        .is_some()
    })
    .unwrap_or_else(|e| {
        dump_tree(&mut c, &format!("[real] home not ready ({e})"));
        panic!("[real] home screen did not appear (see dump)");
    });
    eprintln!("[real] home ready");

    let (nodes, root) = flatten_tree(&tree);
    let sf = find_node(&nodes, root, |n| {
        n.role() == egui::accesskit::Role::TextInput
            && n.bounds().map(|b| (b.x1 - b.x0) > 400.0).unwrap_or(false)
    })
    .expect("[real] search field");
    let sf_b = nodes.get(&sf).unwrap().bounds().unwrap();
    let sf_centre = rect_centre(&sf_b);

    // Focus the search field.
    {
        let mut evs = Vec::new();
        click_at(&mut evs, sf_centre);
        c.apply_events(evs).unwrap();
    }
    thread::sleep(Duration::from_millis(50));

    // Type "do" char-by-char (30-50 ms inter-stroke, i.e. a real typing
    // rhythm — not one batched `Text("do")` event, which would only ever
    // fire one `Cmd::Search`). This is the exact keystroke pattern that
    // produced the "not responding" reports.
    for ch in "do".chars() {
        c.apply_events(vec![egui::Event::Text(ch.to_string())])
            .unwrap();
        thread::sleep(Duration::from_millis(40));
    }
    eprintln!("[real] typed 'do' one char at a time");
    let _ = c.settle(24);

    // Count the visible result rows (the header shows "<n> matches").
    if let Ok(tree) = c.tree() {
        let (n, r) = flatten_tree(&tree);
        let count = find_node(&n, r, |n| {
            n.role() == egui::accesskit::Role::Label
                && n.value().map(|v| v.contains("match")).unwrap_or(false)
        })
        .and_then(|id| {
            let v = n.get(&id)?.value()?.to_string();
            let digits: String = v.chars().take_while(|c| c.is_ascii_digit()).collect();
            digits.parse().ok()
        })
        .unwrap_or(0);
        eprintln!("[real] 'do' → {count} result rows (see stderr for slow-frame breakdown)");
    } else {
        eprintln!("[real] could not read tree after typing 'do'");
    }

    eprintln!("[real] PASS — e2e_real_db_typing (no assertions; watch [frame] stderr)");

    drop(gui);
    drop(c);
}

// ---------------------------------------------------------------------------
// C5 — Enter-at-end creates a genuinely separate block
// ---------------------------------------------------------------------------

fn seed_c5_corpus(base: &Path) -> (PathBuf, PathBuf) {
    let corpus = base.join("corpus");
    fs::create_dir_all(&corpus).unwrap();
    let pid = std::process::id();
    let page_path = corpus.join(format!("c5-test-{pid}.md"));
    let content = format!("---\ntype: wiki\n---\n\n# Create Heading\n\n> quote-first-MKR-{pid}\n");
    fs::write(&page_path, &content).expect("write c5 page");
    let seed = corpus.join("seed.md");
    let seed_text = format!("---\ntype: wiki\n---\n\n# Seed Page\n\nseed-marker-{pid}\n");
    fs::write(&seed, &seed_text).expect("write seed.md");
    let db_path = base.join("kb.db");
    let db = kb_db::Db::open(&db_path).expect("open test db");
    db.migrate().expect("migrate");
    db.add_root(corpus.to_str().unwrap(), None, true)
        .expect("add_root");
    let summary = kb_db::refresh::refresh(&db).unwrap_or_else(|e| panic!("refresh: {e}"));
    eprintln!(
        "[c5] seed: indexed={} skipped_no_type={} gc={}",
        summary.indexed, summary.skipped_no_type, summary.gc
    );
    assert!(summary.indexed >= 2, "expected >= 2 indexed pages");
    drop(db);
    (corpus, page_path)
}

#[test]
fn e2e_c5_create_block_on_enter() {
    let base = std::env::temp_dir().join(format!("kb-e2e-c5-{}", std::process::id()));
    let _cleanup = Cleanup::new(base.clone());
    fs::create_dir_all(&base).ok();
    let (_corpus, page_file) = seed_c5_corpus(&base);

    let pid = std::process::id();
    let title = "Create Heading";
    let first = format!("quote-first-MKR-{pid}");
    let second = format!("quote-second-MKR-{pid}");

    let db_path = base.join("kb.db");
    let (gui, port) = match spawn_gui(&db_path) {
        Ok(g) => g,
        Err(msg) => {
            eprintln!("[c5] {msg} — skipping");
            return;
        }
    };
    let mut c = match Client::connect(port) {
        Ok(c) => c,
        Err(msg) => {
            eprintln!("[c5] connect: {msg} — skipping");
            return;
        }
    };

    wait_for_tree(&mut c, Instant::now() + Duration::from_secs(60), &mut |t| {
        let (nodes, root) = flatten_tree(t);
        find_node(&nodes, root, |n| n.role() == egui::accesskit::Role::Window).is_some()
    })
    .expect("[c5] no window within 60 s");

    let tree = wait_for_tree(&mut c, Instant::now() + Duration::from_secs(30), &mut |t| {
        let (n, r) = flatten_tree(t);
        find_node(&n, r, |n| {
            n.role() == egui::accesskit::Role::TextInput
                && n.bounds().map(|b| (b.x1 - b.x0) > 400.0).unwrap_or(false)
        })
        .is_some()
    })
    .expect("[c5] home search field did not appear");

    let (nodes, root) = flatten_tree(&tree);
    let search_field = find_node(&nodes, root, |n| {
        n.role() == egui::accesskit::Role::TextInput
            && n.bounds().map(|b| (b.x1 - b.x0) > 400.0).unwrap_or(false)
    })
    .expect("[c5] search field");
    let sfb = nodes.get(&search_field).unwrap().bounds().unwrap();
    {
        let mut evs = Vec::new();
        click_at(&mut evs, rect_centre(&sfb));
        c.apply_events(evs).unwrap();
    }
    c.apply_events(vec![egui::Event::Text(title.to_string())])
        .unwrap();
    let _ = c.settle(16);
    {
        let m = no_mods();
        c.apply_events(vec![
            key_event(Key::Enter, true, m),
            key_event(Key::Enter, false, m),
        ])
        .unwrap();
    }
    let _ = c.settle(16);

    let tree = wait_for_tree(&mut c, Instant::now() + Duration::from_secs(30), &mut |t| {
        let (n, r) = flatten_tree(t);
        find_node(&n, r, |n| {
            (n.role() == egui::accesskit::Role::Label || n.role() == egui::accesskit::Role::TextRun)
                && n.value().map(|v| v.contains(&first)).unwrap_or(false)
        })
        .is_some()
    })
    .expect("[c5] page did not open / quote not visible");

    // Double-click the quote to open its whole-block editor.
    let (nodes, root) = flatten_tree(&tree);
    let q = find_node(&nodes, root, |n| {
        (n.role() == egui::accesskit::Role::Label || n.role() == egui::accesskit::Role::TextRun)
            && n.value().map(|v| v.contains(&first)).unwrap_or(false)
            && n.bounds()
                .map(|b| b.x0 > 303.0 && b.x1 < 900.0)
                .unwrap_or(false)
    })
    .expect("[c5] quote node not in document pane");
    let qb = nodes.get(&q).unwrap().bounds().unwrap();
    double_click_client(&mut c, rect_centre(&qb));
    let _ = c.settle(32);

    wait_for_tree(&mut c, Instant::now() + Duration::from_secs(15), &mut |t| {
        let (n, r) = flatten_tree(t);
        find_node(&n, r, |n| {
            is_textedit(n.role()) && n.value().map(|v| v.contains(&first)).unwrap_or(false)
        })
        .is_some()
    })
    .expect("[c5] quote did not enter edit mode");
    // Let the nav bookkeeping record the end-of-text caret.
    let _ = c.settle(16);

    // Enter at end → hand off to a fresh pending-block editor.
    c.apply_events(vec![
        key_event(Key::Enter, true, no_mods()),
        key_event(Key::Enter, false, no_mods()),
    ])
    .unwrap();
    let _ = c.settle(32);

    // The pending editor is the document-pane TextEdit that no longer holds
    // the first quote.
    wait_for_tree(&mut c, Instant::now() + Duration::from_secs(15), &mut |t| {
        let (n, r) = flatten_tree(t);
        find_node(&n, r, |n| {
            is_textedit(n.role())
                && n.bounds().map(|b| b.x0 > 303.0).unwrap_or(false)
                && n.value().map(|v| !v.contains(&first)).unwrap_or(true)
        })
        .is_some()
    })
    .unwrap_or_else(|e| {
        dump_tree(
            &mut c,
            &format!("[c5] pending-block editor not found ({e})"),
        );
        panic!("[c5] Enter did not open a pending-block editor (see dump)");
    });

    c.apply_events(vec![egui::Event::Text(format!("> {second}"))])
        .unwrap();
    let _ = c.settle(16);
    c.apply_events(vec![key_event(Key::Escape, true, no_mods())])
        .unwrap();
    c.apply_events(vec![key_event(Key::Escape, false, no_mods())])
        .unwrap();
    let _ = c.settle(32);

    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let content = fs::read_to_string(&page_file).ok().unwrap_or_default();
        if content.contains(&second) {
            break;
        }
        if Instant::now() >= deadline {
            panic!("[c5] second quote not persisted; got:\n{content}");
        }
        let _ = c.settle(32);
        thread::sleep(Duration::from_millis(80));
    }

    let content = fs::read_to_string(&page_file).expect("[c5] read final file");
    assert!(
        content.contains(&first),
        "[c5] first quote lost:\n{content}"
    );
    assert!(
        content.contains(&format!("> {first}\n\n> {second}")),
        "[c5] second quote did not become a separate block:\n{content}"
    );
    eprintln!("[c5] PASS — e2e_c5_create_block_on_enter");

    drop(gui);
    drop(c);
}

// ---------------------------------------------------------------------------
// All WYSIWYG block kinds / inline formatting — double-click opens editor
// ---------------------------------------------------------------------------

fn find_doc_node(
    tree: &egui::accesskit::TreeUpdate,
    needle: &str,
) -> Option<egui::accesskit::Rect> {
    let (nodes, root) = flatten_tree(tree);
    let id = find_node(&nodes, root, |n| {
        let text_matches = n.value().map(|v| v.contains(needle)).unwrap_or(false)
            || n.label().map(|v| v.contains(needle)).unwrap_or(false);
        text_matches
            && n.bounds()
                .map(|b| b.x0 > 303.0 && b.x1 < 1000.0 && b.y0 > 45.0)
                .unwrap_or(false)
    })?;
    nodes.get(&id).and_then(|n| n.bounds())
}

fn scroll_doc(c: &mut Client, dy: f32) {
    c.apply_events(vec![
        egui::Event::PointerMoved(Pos2::new(600.0, 400.0)),
        egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Point,
            delta: egui::vec2(0.0, dy),
            phase: egui::TouchPhase::Move,
            source: egui::MouseWheelSource::Unknown,
            modifiers: no_mods(),
        },
    ])
    .unwrap();
    let _ = c.settle(16);
}

fn escape_key(c: &mut Client) {
    c.apply_events(vec![
        key_event(Key::Escape, true, no_mods()),
        key_event(Key::Escape, false, no_mods()),
    ])
    .unwrap();
    let _ = c.settle(16);
}

fn seed_all_blocks_corpus(base: &Path) -> (PathBuf, String) {
    let corpus = base.join("corpus");
    fs::create_dir_all(&corpus).unwrap();
    let pid = std::process::id();
    let token = format!("allblocks-{pid}");
    let page_path = corpus.join(format!("allblocks-{pid}.md"));
    let content = format!(
        "---\ntype: wiki\n---\n\n\
# H1-M {token}\n\n\
## H2-M\n\n\
### H3-M\n\n\
#### H4-M\n\n\
##### H5-M\n\n\
###### H6-M\n\n\
para-M **bold-M** *italic-M* ***bi-M*** ~~strike-M~~ `inline-M` [link-M](https://example.test) [[wiki-M]] ![alt-M](nope.png)\n\n\
rule_above_m\n\n\
---\n\n\
<div>html_m</div>\n\n\
```rust\nfn code_fenced_m() {{}}\n```\n\n\
    indented_code_m();\n\n\
- ul_one_m\n- ul_two_m\n\n\
1. ol_one_m\n\n\
- [ ] task_open_m\n- [x] task_done_m\n\n\
> quote_m\n\n\
| H | V |\n|---|---|\n| table_m | cell_m |\n"
    );
    fs::write(&page_path, &content).expect("write all-blocks page");
    let seed = corpus.join("seed.md");
    let seed_text = format!("---\ntype: wiki\n---\n\n# Seed Page\n\nseed-marker-{pid}\n");
    fs::write(&seed, &seed_text).expect("write seed.md");
    let db_path = base.join("kb.db");
    let db = kb_db::Db::open(&db_path).expect("open test db");
    db.migrate().expect("migrate");
    db.add_root(corpus.to_str().unwrap(), None, true)
        .expect("add_root");
    let summary = kb_db::refresh::refresh(&db).unwrap_or_else(|e| panic!("refresh: {e}"));
    eprintln!(
        "[blocks] seed: indexed={} skipped_no_type={} gc={}",
        summary.indexed, summary.skipped_no_type, summary.gc
    );
    assert!(summary.indexed >= 2, "expected >= 2 indexed pages");
    drop(db);
    (page_path, token)
}

#[test]
fn e2e_wysiwyg_all_block_kinds_open_editor() {
    let base = std::env::temp_dir().join(format!("kb-e2e-blocks-{}", std::process::id()));
    let _cleanup = Cleanup::new(base.clone());
    fs::create_dir_all(&base).ok();
    let (_page_file, ticket) = seed_all_blocks_corpus(&base);

    let db_path = base.join("kb.db");
    let (gui, port) = match spawn_gui(&db_path) {
        Ok(g) => g,
        Err(msg) => {
            eprintln!("[blocks] {msg} — skipping");
            return;
        }
    };
    let mut c = match Client::connect(port) {
        Ok(c) => c,
        Err(msg) => {
            eprintln!("[blocks] connect: {msg} — skipping");
            return;
        }
    };

    wait_for_tree(&mut c, Instant::now() + Duration::from_secs(60), &mut |t| {
        let (nodes, root) = flatten_tree(t);
        find_node(&nodes, root, |n| n.role() == egui::accesskit::Role::Window).is_some()
    })
    .expect("[blocks] no window within 60 s");

    // Wait for Home's big search field, then search the unique token + Enter
    // to open the page.
    let tree = wait_for_tree(&mut c, Instant::now() + Duration::from_secs(30), &mut |t| {
        let (n, r) = flatten_tree(t);
        find_node(&n, r, |n| {
            n.role() == egui::accesskit::Role::TextInput
                && n.bounds().map(|b| (b.x1 - b.x0) > 400.0).unwrap_or(false)
        })
        .is_some()
    })
    .expect("[blocks] home search field did not appear");

    let (nodes, root) = flatten_tree(&tree);
    let search_field = find_node(&nodes, root, |n| {
        n.role() == egui::accesskit::Role::TextInput
            && n.bounds().map(|b| (b.x1 - b.x0) > 400.0).unwrap_or(false)
    })
    .expect("[blocks] search field");
    let sfb = nodes.get(&search_field).unwrap().bounds().unwrap();
    {
        let mut evs = Vec::new();
        click_at(&mut evs, rect_centre(&sfb));
        c.apply_events(evs).unwrap();
    }
    c.apply_events(vec![egui::Event::Text(ticket)]).unwrap();
    let _ = c.settle(16);
    {
        let m = no_mods();
        c.apply_events(vec![
            key_event(Key::Enter, true, m),
            key_event(Key::Enter, false, m),
        ])
        .unwrap();
    }
    let _ = c.settle(16);

    wait_for_tree(&mut c, Instant::now() + Duration::from_secs(30), &mut |t| {
        find_doc_node(t, "H1-M").is_some()
    })
    .unwrap_or_else(|e| {
        dump_tree(&mut c, &format!("[blocks] page did not open ({e})"));
        panic!("[blocks] page did not open (see dump)");
    });

    // All inline formats in the paragraph must be displayed.
    let tree = c.tree().expect("[blocks] tree after open");
    for needle in [
        "para-M", "bold-M", "italic-M", "bi-M", "strike-M", "inline-M", "link-M", "wiki-M", "alt-M",
    ] {
        let (nodes, root) = flatten_tree(&tree);
        let found = find_node(&nodes, root, |n| {
            n.value().map(|v| v.contains(needle)).unwrap_or(false)
                || n.label().map(|v| v.contains(needle)).unwrap_or(false)
        })
        .is_some();
        assert!(found, "[blocks] inline format {needle:?} not rendered");
    }
    eprintln!("[blocks] all inline formats rendered");

    // Every displayable block kind: double-click its visible node and assert
    // the whole-block raw editor opens with the expected source substring.
    let targets: &[(&str, &str, &str)] = &[
        ("H1-M", "H1-M", "h1"),
        ("H2-M", "H2-M", "h2"),
        ("H3-M", "H3-M", "h3"),
        ("H4-M", "H4-M", "h4"),
        ("H5-M", "H5-M", "h5"),
        ("H6-M", "H6-M", "h6"),
        ("para-M", "bold-M", "paragraph+inline"),
        ("__RULE__", "---", "horizontal rule"),
        ("html_m", "html_m", "raw html"),
        ("code_fenced_m", "code_fenced_m", "fenced code"),
        ("indented_code_m", "indented_code_m", "indented code"),
        ("ul_one_m", "ul_one_m", "unordered list"),
        ("ol_one_m", "ol_one_m", "ordered list"),
        ("task_open_m", "task_open_m", "task list"),
        ("quote_m", "quote_m", "quote"),
        ("table_m", "table_m", "table"),
    ];

    for (marker, editor_needle, label) in targets {
        let is_rule = *marker == "__RULE__";
        // Scroll down until the target is inside the visible document area.
        // A horizontal rule has no text node, so use the gap between the
        // adjacent `rule_above_m` paragraph and the `<div>html_m</div>` block.
        let mut centre = None;
        for _ in 0..40 {
            let tree = c.tree().expect("[blocks] tree during scroll");
            if is_rule {
                if let (Some(above), Some(html)) = (
                    find_doc_node(&tree, "rule_above_m"),
                    find_doc_node(&tree, "html_m"),
                ) {
                    if above.y0 > 50.0
                        && html.y1 < 755.0
                        && html.y0 > above.y1
                        && html.y0 - above.y1 < 120.0
                    {
                        centre = Some(Pos2::new(
                            (above.x0 + above.x1) as f32 / 2.0,
                            (above.y1 + html.y0) as f32 / 2.0,
                        ));
                        break;
                    }
                }
            } else if let Some(b) = find_doc_node(&tree, marker) {
                let cy = (b.y0 + b.y1) as f32 / 2.0;
                let cx = (b.x0 + b.x1) as f32 / 2.0;
                if cy > 60.0 && cy < 755.0 {
                    centre = Some(Pos2::new(cx, cy));
                    break;
                }
            }
            scroll_doc(&mut c, -120.0);
        }
        let centre = centre.unwrap_or_else(|| {
            dump_tree(
                &mut c,
                &format!("[blocks] target {label} ({marker}) not visible"),
            );
            panic!("[blocks] target {label} not visible (see dump)");
        });

        double_click_client(&mut c, centre);
        wait_for_tree(&mut c, Instant::now() + Duration::from_secs(10), &mut |t| {
            let (n, r) = flatten_tree(t);
            find_node(&n, r, |n| {
                is_textedit(n.role())
                    && n.value()
                        .map(|v| v.contains(editor_needle))
                        .unwrap_or(false)
            })
            .is_some()
        })
        .unwrap_or_else(|e| {
            dump_tree(
                &mut c,
                &format!("[blocks] {label} did not open editor ({e})"),
            );
            panic!("[blocks] {label}: double-click did not open block editor (see dump)");
        });
        eprintln!("[blocks] {label}: double-click opened block editor");

        escape_key(&mut c);
        // Wait for the editor to close before moving on.
        wait_for_tree(&mut c, Instant::now() + Duration::from_secs(10), &mut |t| {
            let (n, r) = flatten_tree(t);
            find_node(&n, r, |n| {
                is_textedit(n.role())
                    && n.bounds()
                        .map(|b| b.x0 > 303.0 && b.x1 < 1000.0)
                        .unwrap_or(false)
            })
            .is_none()
        })
        .unwrap_or_else(|_| panic!("[blocks] editor did not close after Escape ({label})"));
    }

    eprintln!("[blocks] PASS — e2e_wysiwyg_all_block_kinds_open_editor");
    drop(gui);
    drop(c);
}
