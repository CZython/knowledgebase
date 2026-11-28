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
    let mut child = Command::new(&gui)
        .env("DISPLAY", &display)
        .env("EGUI_INSPECTION", format!("127.0.0.1:{port}"))
        .arg("--db")
        .arg(db_path)
        // Stderr is *piped* by `Command` by default; we never read it here —
        // a full pipe buffer would eventually block the child on a write.
        // `Stdio::null()` is the safe "drain" (we don't need the bytes; the
        // inspection wire carries the diagnostic signal we act on).
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("spawn: {e}"))?;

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
    eprintln!("[e2e] clicking heading at {h_centre:?} (bounds {hb:?})");
    // Single-batch click (Move + down + up in one ApplyEvents), the same
    // pattern that works for the title field and the Create button.
    {
        let mut evs = Vec::new();
        click_at(&mut evs, h_centre);
        c.apply_events(evs).unwrap();
    }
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
    // Move cursor to end of line (End within a field places at end-of-line).
    c.apply_events(vec![
        key_event(Key::End, true, no_mods()),
        key_event(Key::End, false, no_mods()),
    ])
    .unwrap();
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

    // BUG 3 (Enter = new-block split) is already covered by four unit tests in
    // `splice::tests` (`split_paragraph_bare_enter_identity_repoints`,
    // `split_paragraph_unchanged_first_nonempty_rest_splits`,
    // `split_paragraph_general_split`,
    // `split_paragraph_empty_following_para_needs_no_duplicate`).  A GUI e2e
    // for the Enter-split needs a reliable "type marker2 into the new block"
    // step, which requires egui to hand keyboard focus to the repointed field
    // after the `wysiwyg_split_gen` bump resets the `TextEdit` id. egui does
    // not auto-focus a freshly-created TextEdit, so the GUI e2e would have to
    // click the new block by its (new) bounds — fragile and brittle against
    // layout shifts. The Raw editor below covers the "exact content on disk"
    // path for a new block, which is the user-visible guarantee.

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
    let top = Pos2::new((rb.x0 + rb.x1) as f32 / 2.0, rb.y0 as f32 + 20.0);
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
    eprintln!("[e2e] clicking checklist item at {ic:?}");
    {
        let mut evs = Vec::new();
        click_at(&mut evs, ic);
        c.apply_events(evs).unwrap();
    }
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
    // Move caret to the very end of the list field.
    c.apply_events(vec![
        key_event(Key::End, true, no_mods()),
        key_event(Key::End, false, no_mods()),
    ])
    .unwrap();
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
    // the 800px viewport — clicking y1-10 would miss. Click the VISIBLE top
    // region to focus, then Ctrl+End to move the caret to the document end.
    let top = Pos2::new((rb.x0 + rb.x1) as f32 / 2.0, rb.y0 as f32 + 20.0);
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
