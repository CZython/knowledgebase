//! Markdown intermediate representation + parser (PLAN-GUI §7, G3).
//!
//! Two-stage pipeline:
//!
//! 1. **Parse** — `pulldown-cmark` events → an owned IR (`Doc` arena +
//!    recursive inline subtrees). Pure, no egui. Unit-tested headlessly.
//! 2. **Paint** — walk the IR, emit egui widgets. See `render.rs`.
//!
//! ## Parser shape
//!
//! A *frame stack* of `usize` (arena indices of blocks currently open)
//! plus a *slot stack* of `Vec<Inline>` (inline buffers currently open).
//!
//! The invariant is:
//!
//!   `slots.len() >= 1` iff a block is open.
//!   `slots.first()` is the block's own inline vec (the "bottom" of the
//!   stack). `slots.last()` (if any) is the innermost inline wrapper
//!   (Strong / Emphasis / Strikethrough / Link label / Image alt / cell).
//!
//! `Text` / `Code` events push into `slots.last()`. Inline-wrapper closes
//! pop the slot, wrap into the appropriate `Inline`, and push back into
//! `slots.last()` — so nesting works naturally. Block closes pop the slot
//! (the bottom one) and attach it to the block.
//!
//! Container blocks (`BlockQuote`, `ListItem`, `List`) hold their children
//! as arena indices, so a block never owns any sibling / child by value.

// ---------------------------------------------------------------------------
// Types
// ---------------------------------------------------------------------------

/// A complete document: an arena of blocks plus the root order.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Doc {
    /// All blocks in definition order, referenced by `root` and by
    /// container blocks' child index vectors.
    pub blocks: Vec<Block>,
    /// Top-level order of `blocks`. Empty for an empty document.
    pub root: Vec<usize>,
}

/// One block.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Block {
    Heading {
        level: u8,
        inlines: Vec<Inline>,
    },
    Paragraph {
        inlines: Vec<Inline>,
    },
    Code {
        /// Language tag from the fence (e.g. `rust`). `None` for indented.
        lang: Option<String>,
        text: String,
    },
    List {
        ordered: bool,
        /// 1-based starting number for `ordered`.
        start: u64,
        /// Arena indices of child items, in source order.
        items: Vec<usize>,
    },
    ListItem {
        /// The task-list marker character, if present:
        /// `' '` = unchecked, `'x'` = checked, or a non-GFM marker
        /// (`'i'`, `'?'`, `'-'`, `'~'`). `None` = plain list item.
        task: Option<char>,
        /// Direct inline content (tight list items emit inlines directly under
        /// the item with no Paragraph wrapper). Empty for loose items, whose
        /// text lives in `Paragraph` children instead.
        inlines: Vec<Inline>,
        /// Arena indices of child blocks (paragraphs, nested lists, etc.).
        children: Vec<usize>,
    },
    Quote {
        /// Arena indices of child blocks.
        children: Vec<usize>,
    },
    Table {
        /// Per-column alignment (one per column).
        aligns: Vec<Align>,
        header: Vec<Vec<Inline>>,
        rows: Vec<Vec<Vec<Inline>>>,
    },
    Rule,
    Html {
        text: String,
    },
}

/// Column alignment for a table cell (mirrors pulldown-cmark's `Alignment`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Align {
    #[default]
    None,
    Left,
    Center,
    Right,
}

/// An inline (leaf or wrapper) text fragment. Recursive.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Inline {
    Text(String),
    Code(String),
    /// `href` may be a URL, a relative path, or a `kb:` reference. The
    /// renderer maps `href` to internal navigation when it resolves to a
    /// known corpus page (PLAN-GUI §6.16), otherwise opens it in the system
    /// browser.
    ///
    /// `kb:` is this app's internal scheme, written by
    /// [`rewrite_wikilinks`] for `[[wikilinks]]`: the href body is the
    /// *original* bracket content verbatim (`target`, `target|label`, or
    /// `target#Section`), so `flat_text` round-trips it back to `[[…]]`.
    Link {
        href: String,
        label: Vec<Inline>,
    },
    /// A Markdown image. The renderer paints it as an `egui::Image` when
    /// local, as a placeholder when remote / unresolvable.
    Image {
        src: String,
        alt: String,
    },
    Strong(Vec<Inline>),
    Emphasis(Vec<Inline>),
    Strikethrough(Vec<Inline>),
    /// `true` = hard break (newline), `false` = soft break (space).
    Break(bool /* hard */),
}

/// Flatten an inline tree to plain text (for search / a11y / fallback).
pub fn flat_text(inlines: &[Inline]) -> String {
    let mut out = String::with_capacity(64);
    flatten_into(inlines, &mut out);
    out
}

fn flatten_into(inlines: &[Inline], out: &mut String) {
    for i in inlines {
        match i {
            Inline::Text(t) => out.push_str(t),
            Inline::Code(c) => out.push_str(c),
            Inline::Link { label, .. } => flatten_into(label, out),
            Inline::Image { alt, .. } => out.push_str(alt),
            Inline::Strong(v) => flatten_into(v, out),
            Inline::Emphasis(v) => flatten_into(v, out),
            Inline::Strikethrough(v) => flatten_into(v, out),
            Inline::Break(h) => out.push(if *h { '\n' } else { ' ' }),
        }
    }
}

// ---------------------------------------------------------------------------
// Parser
// ---------------------------------------------------------------------------

use pulldown_cmark::{Alignment, CodeBlockKind, Event, Options, Parser, Tag, TagEnd};

impl Block {
    /// Resolve this block's byte range in `body` (a frontmatter-less body) —
    /// the WYSIWYG span-splice target (PLAN-GUI §8.2 / §8.6). The block is
    /// anchored to its own source line(s) by its verbatim content, which is
    /// unambiguous for the splicible kinds (Heading / Paragraph / Code).
    ///
    /// Returns `None` if the anchor is not found (a degenerate document); the
    /// caller falls back to the read-only rendering for that block.
    pub fn range(&self, body: &str) -> Option<std::ops::Range<usize>> {
        let lt0 = std::time::Instant::now();
        let lines = lines_of(body);
        if crate::phase_profile_enabled() {
            crate::record_phase_us("md:lines_of", lt0.elapsed().as_micros());
        }
        match self {
            Block::Heading { level, inlines } => {
                let text = ws_strip(&flat_text(inlines));
                let hashes = "#".repeat(*level as usize);
                if let Some(idx) = lines.iter().position(|(_, line)| {
                    let rest = line.get(hashes.len()..).unwrap_or("");
                    rest.starts_with([' ', '\t']) && ws_strip(&plain_source(&rest[1..])) == text
                }) {
                    return Some(lines[idx].0..end_of(&lines, idx));
                }
                // Setext form: the heading text line followed by a run of `=`
                // (level 1) or `-` (level 2).
                let underline = match level {
                    1 => '=',
                    2 => '-',
                    _ => return None,
                };
                for i in 0..lines.len().saturating_sub(1) {
                    if ws_strip(&plain_source(lines[i].1)) != text {
                        continue;
                    }
                    let u = lines[i + 1].1.trim();
                    if !u.is_empty() && u.chars().all(|c| c == underline) {
                        return Some(lines[i].0..end_of(&lines, i + 1));
                    }
                }
                None
            }
            Block::Paragraph { inlines } => {
                let p0 = std::time::Instant::now();
                let text = ws_strip(&flat_text(inlines));
                if crate::phase_profile_enabled() {
                    crate::record_phase_us("md:para flat_text", p0.elapsed().as_micros());
                }
                let s0 = std::time::Instant::now();
                for i in 0..lines.len() {
                    if lines[i].1.trim().is_empty() {
                        continue;
                    }
                    let j_max = run_end_index(&lines, i);
                    for j in i..=j_max {
                        let run = lines[i..=j]
                            .iter()
                            .map(|(_, l)| *l)
                            .collect::<Vec<_>>()
                            .join("\n");
                        if ws_strip(&plain_source(&run)) == text {
                            if crate::phase_profile_enabled() {
                                crate::record_phase_us("md:para search", s0.elapsed().as_micros());
                            }
                            return Some(lines[i].0..end_of(&lines, j));
                        }
                    }
                }
                if crate::phase_profile_enabled() {
                    crate::record_phase_us("md:para search", s0.elapsed().as_micros());
                }
                None
            }
            Block::Code { text, lang } => {
                // A fence may omit a language (`~~~\ncode\n~~~`), so detect the
                // fenced form from the source itself rather than `lang`.
                if let Some((open, close)) = find_fenced_code_span(&lines, text) {
                    return Some(lines[open].0..end_of(&lines, close));
                }
                let idx = find_code_start(&lines, text, lang.as_deref())?;
                let indent = text
                    .lines()
                    .next()
                    .map(|l| l.chars().take_while(|c| *c == ' ').count())
                    .unwrap_or(0);
                let pad = " ".repeat(indent);
                let mut j = idx;
                while j + 1 < lines.len() {
                    let l = lines[j + 1].1;
                    if l.starts_with(&pad) && !l.trim().is_empty() {
                        j += 1;
                    } else {
                        break;
                    }
                }
                Some(lines[idx].0..end_of(&lines, j))
            }
            // A thematic break / horizontal rule is its own source line.
            Block::Rule => {
                let idx = lines.iter().position(|(_, l)| is_rule_line(l))?;
                Some(lines[idx].0..end_of(&lines, idx))
            }
            // An HTML block's raw source is the run of lines that concatenate
            // to its text (HTML blocks can span several lines).
            Block::Html { text } => {
                let target = text.trim_end_matches('\n');
                if target.trim().is_empty() {
                    return None;
                }
                for i in 0..lines.len() {
                    if lines[i].1.trim().is_empty() {
                        continue;
                    }
                    let j_max = run_end_index(&lines, i);
                    for j in i..=j_max {
                        let run = lines[i..=j]
                            .iter()
                            .map(|(_, l)| *l)
                            .collect::<Vec<_>>()
                            .join("\n");
                        if run.trim_end() == target {
                            return Some(lines[i].0..end_of(&lines, j));
                        }
                    }
                }
                None
            }
            _ => None,
        }
    }
}

/// True if the line is a thematic break (`---`, `***`, `___`, allowing spaces
/// between the marker characters).
fn is_rule_line(line: &str) -> bool {
    let t = line.trim();
    let mut marker = None;
    let mut count = 0usize;
    for c in t.chars() {
        if c == ' ' || c == '\t' {
            continue;
        }
        match marker {
            None if matches!(c, '-' | '*' | '_') => {
                marker = Some(c);
                count += 1;
            }
            Some(m) if m == c => count += 1,
            _ => return false,
        }
    }
    marker.is_some() && count >= 3
}

/// Extract the content of a single-line Markdown list item from a raw source
/// line (`"- apple"`, `"1. apple"`, `"  - [ ] apple"`). Returns `None` if
/// the line is not a top-level list item marker.
pub fn list_item_text_from_line(line: &str) -> Option<String> {
    let t = line.trim_start();
    // Peel off the bullet (`-`/`*`/`+`) or ordered (`N.`) prefix, leaving the
    // item body (which may itself begin with a `[c] ` task marker).
    let rest = if let Some(r) = t.strip_prefix(['-', '*', '+']) {
        let r = r.strip_prefix(' ')?;
        r
    } else {
        let pos = t.find(". ")?;
        let prefix = &t[..pos];
        if prefix.is_empty() || !prefix.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        &t[pos + 2..]
    };
    // Optionally strip a single-char task marker `[c] ` (e.g. `- [ ] todo`,
    // `- [i] in-progress`). A lone `[` is NOT a marker (e.g. a link
    // `- [a link](url)`) — the closing `]` must sit exactly one char in.
    if let Some((_, after)) = task_marker_prefix(rest) {
        return Some(after.to_string());
    }
    Some(rest.to_string())
}

/// Match a single-char task-list marker `[c] ` at the start of a list item's
/// body (the text after the bullet/number prefix). Returns the marker char and
/// the remainder, or `None` if the prefix is not a marker.
///
/// A lone `[` is *not* a marker — the closing `]` must sit exactly one char in
/// so that `- [a link](url)` (a link) is not mistaken for `- [a link] (url)`.
pub(crate) fn task_marker_prefix(s: &str) -> Option<(char, &str)> {
    let b = s.as_bytes();
    // `[x] ` = 4 bytes: `[`, x, `]`, space. `x` may be any single char.
    if b.len() >= 4 && b[0] == b'[' && b[2] == b']' && b[3] == b' ' {
        let c = b[1] as char;
        return Some((c, &s[4..]));
    }
    None
}

/// True if `c` is one of the non-GFM special task markers the user agreed are
/// *display-only* (not clickable-toggleable): in-progress / unclear / blocked /
/// custom glyphs. `' '`, `'x'`, `'X'` are GFM and DO toggle.
pub fn is_special_marker(c: char) -> bool {
    matches!(c, 'i' | '?' | '-' | '~')
}

/// Return the toggled task marker. Space ↔ x; `X` → space; special markers
/// (`i`/`?`/`-`/`~`) never toggle (they are display-only); any other char is
/// treated as "unchecked" and toggles to `x`.
pub fn toggle_task(c: char) -> char {
    match c {
        ' ' => 'x',
        'x' => ' ',
        'X' => ' ',
        other if is_special_marker(other) => other,
        other => {
            // Non-GFM, non-special: treat as unchecked → checked.
            let _ = other;
            'x'
        }
    }
}

/// Each line of `body` as `(byte_offset_of_line_start, &str)`, where the
/// offset is *exclusive* of the terminating `\n` (i.e. the start of the
/// content). This is the unit the span resolver works in.
pub fn lines_of(body: &str) -> Vec<(usize, &str)> {
    let mut out = Vec::new();
    let mut off = 0usize;
    for line in body.lines() {
        out.push((off, line));
        off += line.len() + 1;
    }
    out
}

/// End offset (exclusive) of the line at index `i` into `lines`: past its
/// terminating `\n` if present, else the start of *next* line. Total.
pub fn end_of(lines: &[(usize, &str)], i: usize) -> usize {
    let (start, line) = lines[i];
    if i + 1 < lines.len() {
        lines[i + 1].0
    } else {
        start + line.len()
    }
}

/// Index of the last consecutive non-blank line starting at `i` (the run
/// boundary for a paragraph). If `i` is blank, returns `i`.
pub fn run_end_index(lines: &[(usize, &str)], i: usize) -> usize {
    let mut j = i;
    while j + 1 < lines.len() && !lines[j + 1].1.trim().is_empty() {
        j += 1;
    }
    j
}

/// True for the Unicode characters that practically only appear in
/// box-drawing / block diagrams. Used to keep ASCII-art runs together.
fn is_art_char(c: char) -> bool {
    matches!(
        c,
        '\u{2500}'..='\u{257F}' // box drawing
            | '\u{2580}'..='\u{259F}' // block elements
            | '\u{25A0}'..='\u{25FF}' // geometric shapes (◄ ▼ …)
    )
}

/// True if `text` looks like a box diagram / ASCII art (contains at least one
/// box-drawing, block, or geometric-shape character).
pub(crate) fn looks_like_ascii_art(text: &str) -> bool {
    text.chars().any(is_art_char)
}

fn is_art_line(line: &str) -> bool {
    !line.trim().is_empty() && line.chars().any(is_art_char)
}

/// Guard ASCII-art runs from CommonMark's indented-code rules.
///
/// A diagram drawn in a paragraph often has lines indented far enough to
/// start an *indented code block*, but a single line at column 0 ends that
/// block. CommonMark then splits one picture into a `Code` block followed by
/// a `Paragraph`, and the parts render in different fonts/containers (and the
/// paragraph loses its indentation). Wrap each contiguous run of art lines in
/// a fence so the whole picture is parsed as one preformatted code block.
///
/// Only lines containing box/block/geometric characters are considered, and
/// runs inside an existing fenced block are left untouched — so ordinary
/// prose, lists, and GFM tables are unaffected.
fn fence_ascii_art(md: &str) -> String {
    let mut out = String::with_capacity(md.len() + 32);
    let mut in_fence = false;
    let mut in_art = false;

    for line in md.split_inclusive('\n') {
        let trimmed = line.trim_start();
        let is_fence = trimmed.starts_with("```") || trimmed.starts_with("~~~");

        if is_fence {
            if in_art {
                close_art(&mut out);
                in_art = false;
            }
            in_fence = !in_fence;
            out.push_str(line);
            continue;
        }

        if !in_fence && is_art_line(line) {
            if !in_art {
                out.push_str("```\n");
                in_art = true;
            }
            out.push_str(line);
        } else {
            if in_art {
                close_art(&mut out);
                in_art = false;
            }
            out.push_str(line);
        }
    }

    if in_art {
        close_art(&mut out);
    }
    out
}

fn close_art(out: &mut String) {
    if !out.ends_with('\n') {
        out.push('\n');
    }
    out.push_str("```\n");
}

/// Locate a fenced code block's `(open_line, close_line)` by matching the
/// fence characters (``` or ~~~) around the block's literal `text`. Handles
/// fences with no info string, which `lang` cannot disambiguate.
fn find_fenced_code_span(lines: &[(usize, &str)], text: &str) -> Option<(usize, usize)> {
    let target = text.trim_end_matches('\n');
    for (start, (_, line)) in lines.iter().enumerate() {
        let t = line.trim_start();
        let fence = if t.starts_with("```") {
            '`'
        } else if t.starts_with("~~~") {
            '~'
        } else {
            continue;
        };
        let open_len = t.chars().take_while(|&c| c == fence).count();
        if open_len < 3 {
            continue;
        }
        for (close, (_, cline)) in lines.iter().enumerate().skip(start + 1) {
            let c = cline.trim();
            if c.is_empty() {
                continue;
            }
            let n = c.chars().take_while(|&ch| ch == fence).count();
            if n >= open_len && n == c.chars().count() {
                let body = lines[start + 1..close]
                    .iter()
                    .map(|(_, l)| *l)
                    .collect::<Vec<_>>()
                    .join("\n");
                if body.trim_end_matches('\n') == target {
                    return Some((start, close));
                }
                // This fence closed a different block; try the next opening.
                break;
            }
        }
    }
    None
}

/// Line-index of the first line of a `Code` block by content anchor: the
/// opening fence carrying the language tag (fenced), or the first source line
/// whose trimmed content equals the block's first line (indented).
fn find_code_start(lines: &[(usize, &str)], text: &str, lang: Option<&str>) -> Option<usize> {
    let first = ws_strip(text.lines().next().unwrap_or(""));
    if lang.is_some() {
        let want = lang.unwrap_or("");
        lines.iter().position(|(_, l)| {
            let t = l.trim_start();
            t.starts_with("```") && t["```".len()..].trim() == want
        })
    } else {
        lines
            .iter()
            .position(|(_, l)| ws_strip(l.trim_end()) == first)
    }
}

/// Flatten pulldown events in `text` to plain content (markers removed) —
/// so IR plain text (which already drops markers) matches an anchor line that
/// *carries* the markers (inline code, emphasis, links). Collects `Text` and
/// `Code` leaves inline; emits a space for `HardBreak` / `SoftBreak` so
/// adjacent inline fragments on the source side line up with the IR side.
pub fn plain_in(text: &str) -> String {
    let mut out = String::new();
    for ev in Parser::new_ext(
        text,
        Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS,
    ) {
        match ev {
            Event::Text(t) => out.push_str(&t),
            Event::Code(c) => out.push_str(&c),
            Event::HardBreak | Event::SoftBreak => out.push(' '),
            _ => {}
        }
    }
    out
}

/// Source-side counterpart of [`plain_in`]: apply the same preprocessing the
/// parser does ([`rewrite_wikilinks`]) before flattening, so a source anchor
/// like `[[target]]` lines up with the IR's link label (`target`).
pub fn plain_source(text: &str) -> String {
    plain_in(&rewrite_wikilinks(text))
}

/// Collapse internal whitespace runs to a single space and trim — used to
/// normalize IR plain text against a source anchor (which may carry differing
/// indentation, hard-break spacing, or trailing punctuation noise).
pub fn ws_strip(s: &str) -> String {
    let mut out = String::new();
    for c in s.chars() {
        if c.is_whitespace() {
            if !out.ends_with(' ') {
                out.push(' ');
            }
        } else {
            out.push(c);
        }
    }
    out.trim().to_string()
}

/// Rewrite `[[wikilinks]]` so `pulldown-cmark` turns them into
/// `Inline::Link` (CommonMark does not natively parse them).
///
/// | source        | rewritten to              |
/// |---------------|---------------------------|
/// | `[[target]]`  | `[target](kb:target)`    |
/// | `[[t\|label]]`| `[label](kb:t)`          |
///
/// The `kb:` scheme is this app's internal marker (PLAN-GUI §6.16). The
/// link handler (`block_edit::link_handler`) strips it before resolving via
/// `kb_core::resolve`. `flat_text` on the resulting link emits the *label*,
/// matching the existing escape-hatch behavior for `[text](url)` paragraphs
/// under the WYSIWYG edit path (§8.3).
///
/// Matches the *first* un-nested `]]` after an `[[`; a newline ends a
/// candidate (wikilinks are single-line). A `[[` whose candidate does not
/// close within the line is emitted verbatim.
fn rewrite_wikilinks(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let bytes = s.as_bytes();
    let n = bytes.len();
    let mut i = 0usize;
    while i < n {
        if bytes[i] == b'[' && i + 1 < n && bytes[i + 1] == b'[' {
            let mut j = i + 2;
            let mut closed = false;
            while j + 1 < n {
                if bytes[j] == b']' && bytes[j + 1] == b']' {
                    closed = true;
                    break;
                }
                if bytes[j] == b'\n' {
                    break;
                }
                j += 1;
            }
            if closed {
                let inner = &s[i + 2..j];
                let (target, label) = match inner.find('|') {
                    Some(p) => (inner[..p].to_string(), inner[p + 1..].to_string()),
                    None => (inner.to_string(), inner.to_string()),
                };
                out.push('[');
                out.push_str(&label);
                out.push_str("](kb:");
                out.push_str(&target);
                out.push(')');
                i = j + 2;
                continue;
            }
        }
        let ch = s[i..].chars().next().map(|c| c.len_utf8()).unwrap_or(1);
        out.push_str(&s[i..i + ch]);
        i += ch;
    }
    out
}

/// Parse a Markdown string into a `Doc` (the G3 renderer's input).
///
/// Enables GFM extras (tables, strikethrough, task lists). CommonMark is
/// the base dialect.
pub fn parse(md: &str) -> Doc {
    let md = fence_ascii_art(md);
    let md = rewrite_wikilinks(&md);
    let mut opts = Options::empty();
    opts.insert(Options::ENABLE_TABLES);
    opts.insert(Options::ENABLE_STRIKETHROUGH);
    opts.insert(Options::ENABLE_TASKLISTS);
    let parser = Parser::new_ext(&md, opts);
    let events: Vec<Event> = parser.collect();

    let mut doc = Doc::default();
    let mut stack: Vec<usize> = Vec::new(); // open block frames
    let mut slots: Vec<Vec<Inline>> = Vec::new(); // open inline slots (bottom = block's inlines)
    let mut hrefs: Vec<String> = Vec::new(); // href/src in flight for Link / Image
    let mut img: Vec<bool> = Vec::new(); // parallel: is the slot an Image?
    let mut table: Option<TableBuilder> = None;

    for ev in events {
        match ev {
            // ---------- block starts ---------------------------------------
            Event::Start(Tag::Heading { level, .. }) => {
                let idx = doc.blocks.len();
                doc.blocks.push(Block::Heading {
                    level: level as u8,
                    inlines: Vec::new(),
                });
                attach(&mut doc, &stack, idx);
                stack.push(idx);
                slots.push(Vec::new());
            }
            Event::Start(Tag::Paragraph) => {
                let idx = doc.blocks.len();
                doc.blocks.push(Block::Paragraph {
                    inlines: Vec::new(),
                });
                attach(&mut doc, &stack, idx);
                stack.push(idx);
                slots.push(Vec::new());
            }
            Event::Start(Tag::CodeBlock(kind)) => {
                let lang = match kind {
                    CodeBlockKind::Indented => None,
                    CodeBlockKind::Fenced(s) => {
                        let t = s.trim();
                        if t.is_empty() {
                            None
                        } else {
                            Some(t.to_string())
                        }
                    }
                };
                let idx = doc.blocks.len();
                doc.blocks.push(Block::Code {
                    lang,
                    text: String::new(),
                });
                attach(&mut doc, &stack, idx);
                stack.push(idx);
                // No inline slot: text lands directly in the block's `text`.
            }
            Event::Start(Tag::List(number)) => {
                let idx = doc.blocks.len();
                doc.blocks.push(Block::List {
                    ordered: number.is_some(),
                    start: number.unwrap_or(1),
                    items: Vec::new(),
                });
                attach(&mut doc, &stack, idx);
                stack.push(idx);
            }
            Event::Start(Tag::Item) => {
                let idx = doc.blocks.len();
                doc.blocks.push(Block::ListItem {
                    task: None,
                    inlines: Vec::new(),
                    children: Vec::new(),
                });
                attach(&mut doc, &stack, idx);
                stack.push(idx);
                slots.push(Vec::new());
            }
            Event::Start(Tag::BlockQuote(_)) => {
                let idx = doc.blocks.len();
                doc.blocks.push(Block::Quote {
                    children: Vec::new(),
                });
                attach(&mut doc, &stack, idx);
                stack.push(idx);
            }
            Event::Start(Tag::Table(aligns)) => {
                table = Some(TableBuilder {
                    aligns: aligns.iter().map(align_of).collect(),
                    header: Vec::new(),
                    rows: Vec::new(),
                    row: Vec::new(),
                });
            }
            Event::Start(Tag::TableRow) => {
                if let Some(t) = table.as_mut() {
                    t.row = Vec::new();
                }
            }
            Event::Start(Tag::TableCell) => {
                slots.push(Vec::new());
            }
            Event::Start(Tag::HtmlBlock) => {
                let idx = doc.blocks.len();
                doc.blocks.push(Block::Html {
                    text: String::new(),
                });
                attach(&mut doc, &stack, idx);
                stack.push(idx);
            }
            Event::Start(Tag::Link { dest_url, .. }) => {
                hrefs.push(dest_url.to_string());
                img.push(false);
                slots.push(Vec::new());
            }
            Event::Start(Tag::Image { dest_url, .. }) => {
                hrefs.push(dest_url.to_string());
                img.push(true);
                slots.push(Vec::new());
            }
            Event::Start(Tag::Strong) => {
                slots.push(Vec::new());
            }
            Event::Start(Tag::Emphasis) => {
                slots.push(Vec::new());
            }
            Event::Start(Tag::Strikethrough) => {
                slots.push(Vec::new());
            }

            // ---------- inline leaves --------------------------------------
            Event::Text(t) => {
                let txt = t.into_string();
                if let Some(&i) = stack.last() {
                    if let Block::Code { text, .. } = doc.blocks.get_mut(i).expect("frame") {
                        text.push_str(&txt);
                    } else if let Some(slot) = slots.last_mut() {
                        slot.push(Inline::Text(txt));
                    }
                } else if let Some(slot) = slots.last_mut() {
                    slot.push(Inline::Text(txt));
                }
            }
            Event::Code(c) => {
                if let Some(slot) = slots.last_mut() {
                    slot.push(Inline::Code(c.to_string()));
                }
            }
            Event::InlineHtml(h) => {
                if let Some(slot) = slots.last_mut() {
                    slot.push(Inline::Text(format!("<{h}>")));
                }
            }
            Event::SoftBreak => {
                if let Some(slot) = slots.last_mut() {
                    slot.push(Inline::Break(false));
                }
            }
            Event::HardBreak => {
                if let Some(slot) = slots.last_mut() {
                    slot.push(Inline::Break(true));
                }
            }
            Event::TaskListMarker(checked) => {
                for &i in stack.iter().rev() {
                    if let Block::ListItem { task, .. } = doc.blocks.get_mut(i).expect("item") {
                        *task = Some(if checked { 'x' } else { ' ' });
                        break;
                    }
                }
            }
            Event::Html(h) => {
                if stack.last().is_some_and(|i| {
                    matches!(doc.blocks.get(*i).expect("frame"), Block::Html { .. })
                }) {
                    if let Some(&i) = stack.last() {
                        if let Block::Html { text } = doc.blocks.get_mut(i).expect("frame") {
                            text.push_str(&h);
                        }
                    }
                }
            }
            Event::Rule => {
                let idx = doc.blocks.len();
                doc.blocks.push(Block::Rule);
                attach(&mut doc, &stack, idx);
            }
            Event::FootnoteReference(_) | Event::InlineMath(_) | Event::DisplayMath(_) => {}

            // ---------- ends -----------------------------------------------
            Event::End(TagEnd::Heading(_)) => {
                let slot = slots.pop().expect("heading slot");
                let idx = stack.pop().expect("heading frame");
                if let Block::Heading { inlines, .. } = &mut doc.blocks[idx] {
                    *inlines = slot;
                }
            }
            Event::End(TagEnd::Paragraph) => {
                let slot = slots.pop().expect("paragraph slot");
                let idx = stack.pop().expect("paragraph frame");
                if let Block::Paragraph { inlines, .. } = &mut doc.blocks[idx] {
                    *inlines = slot;
                }
            }
            Event::End(TagEnd::CodeBlock) => {
                stack.pop();
            }
            Event::End(TagEnd::Item) => {
                let slot = slots.pop().expect("item slot");
                let idx = stack.pop().expect("item frame");
                if let Block::ListItem { inlines, .. } = &mut doc.blocks[idx] {
                    *inlines = slot;
                }
            }
            Event::End(TagEnd::List(_)) => {
                stack.pop();
            }
            Event::End(TagEnd::BlockQuote(_)) => {
                stack.pop();
            }
            Event::End(TagEnd::Table) => {
                let t = table.take().expect("table");
                let idx = doc.blocks.len();
                doc.blocks.push(Block::Table {
                    aligns: t.aligns,
                    header: t.header,
                    rows: t.rows,
                });
                attach(&mut doc, &stack, idx);
            }
            Event::End(TagEnd::TableHead) => {
                if let Some(t) = table.as_mut() {
                    t.header = std::mem::take(&mut t.row);
                }
            }
            Event::End(TagEnd::TableRow) => {
                if let Some(t) = table.as_mut() {
                    t.rows.push(std::mem::take(&mut t.row));
                }
            }
            Event::End(TagEnd::TableCell) => {
                let slot = slots.pop().expect("cell slot");
                if let Some(t) = table.as_mut() {
                    t.row.push(slot);
                }
            }
            Event::End(TagEnd::Link) => {
                let label = slots.pop().expect("link slot");
                let href = hrefs.pop().unwrap_or_default();
                let _ = img.pop();
                slots
                    .last_mut()
                    .expect("parent slot")
                    .push(Inline::Link { href, label });
            }
            Event::End(TagEnd::Image) => {
                let slot = slots.pop().expect("image slot");
                let src = hrefs.pop().unwrap_or_default();
                let _is_img = img.pop();
                slots.last_mut().expect("parent slot").push(Inline::Image {
                    src,
                    alt: flat_text(&slot),
                });
            }
            Event::End(TagEnd::HtmlBlock) => {
                stack.pop();
            }
            Event::End(TagEnd::Strong) => {
                let slot = slots.pop().expect("strong slot");
                slots
                    .last_mut()
                    .expect("parent slot")
                    .push(Inline::Strong(slot));
            }
            Event::End(TagEnd::Emphasis) => {
                let slot = slots.pop().expect("emph slot");
                slots
                    .last_mut()
                    .expect("parent slot")
                    .push(Inline::Emphasis(slot));
            }
            Event::End(TagEnd::Strikethrough) => {
                let slot = slots.pop().expect("strike slot");
                slots
                    .last_mut()
                    .expect("parent slot")
                    .push(Inline::Strikethrough(slot));
            }
            _ => {}
        }
    }

    extract_non_gfm_task_markers(&mut doc);
    doc
}

/// After `pulldown-cmark`'s task-list pass (which only recognises GFM's
/// `[ ]` / `[x]` / `[X]`), walk every `ListItem` that is *still* untagged and
/// scan its inlines for a leading `[<c>] ` where `<c>` is any single character
/// other than the GFM set. Strip those 4 chars (which may be split across
/// multiple `Inline::Text` leaves if the source was a multi-line tight item)
/// and tag the item with its marker char. This is what lets the WYSIWYG
/// surface show a clickable glyph for special markers (`[i]`, `[?]`, `[-]`,
/// `[~]`) while still preserving their character through the round-trip.
fn extract_non_gfm_task_markers(doc: &mut Doc) {
    for block in doc.blocks.iter_mut() {
        let Block::ListItem { task, inlines, .. } = block else {
            continue;
        };
        if task.is_some() {
            continue;
        }
        // pulldown-cmark may split the leading run into multiple `Text`
        // inlines (e.g. `Text("[") + Text("i") + Text("]") + Text(" ")`),
        // so concatenate the leading text leaves until the marker candidate
        // either matches or is ruled out.
        let mut prefix: String = String::new();
        let mut leaves_consumed: usize = 0;
        for leaf in inlines.iter() {
            if let Inline::Text(t) = leaf {
                prefix.push_str(t);
                leaves_consumed += 1;
                // Stop extending once we have 4 chars — enough to decide
                // whether the prefix is a `[c] ` marker.
                if prefix.len() >= 4 {
                    break;
                }
                continue;
            }
            break;
        }
        let Some((c, _rest)) = task_marker_prefix(&prefix) else {
            continue;
        };
        if c == ' ' || c == 'x' || c == 'X' {
            // GFM territory — already handled by the TaskListMarker event (or
            // a degenerate document) and must not be re-stripped here.
            continue;
        }
        // Rebuild `inlines` minus the 4-char marker prefix, consuming up to
        // 4 chars from the leading `Text` leaves (only the same set that was
        // concatenated into `prefix`).
        let mut rebuilt: Vec<Inline> = Vec::new();
        let mut budget: usize = 4;
        for (k, leaf) in inlines.iter().enumerate() {
            if k >= leaves_consumed {
                rebuilt.push(leaf.clone());
                continue;
            }
            match leaf {
                Inline::Text(t) => {
                    if budget == 0 {
                        if !t.is_empty() {
                            rebuilt.push(Inline::Text(t.to_string()));
                        }
                        continue;
                    }
                    let take = std::cmp::min(budget, t.len());
                    budget -= take;
                    let after = &t[take..];
                    if !after.is_empty() {
                        rebuilt.push(Inline::Text(after.to_string()));
                    }
                }
                other => rebuilt.push(other.clone()),
            }
        }
        *inlines = rebuilt;
        *task = Some(c);
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn align_of(a: &Alignment) -> Align {
    match a {
        Alignment::Left => Align::Left,
        Alignment::Center => Align::Center,
        Alignment::Right => Align::Right,
        _ => Align::None,
    }
}

/// Attach a new block into the current container (if any), or into `root`.
fn attach(doc: &mut Doc, stack: &[usize], idx: usize) {
    if let Some(&top) = stack.last() {
        match doc.blocks.get_mut(top).expect("frame") {
            Block::Quote { children, .. } | Block::ListItem { children, .. } => {
                children.push(idx);
                return;
            }
            Block::List { items, .. } => {
                items.push(idx);
                return;
            }
            _ => {}
        }
    }
    doc.root.push(idx);
}

struct TableBuilder {
    aligns: Vec<Align>,
    header: Vec<Vec<Inline>>,
    rows: Vec<Vec<Vec<Inline>>>,
    row: Vec<Vec<Inline>>,
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn regression_real_corpus_file() {
        let Some(p) = std::env::var_os("KB_GUI_REAL_FILE") else {
            return;
        };
        let s = std::fs::read_to_string(p).unwrap();
        let _ = parse(&s);
    }

    #[test]
    fn tight_list_item_carries_inlines() {
        // Tight list: inlines land directly under Item (no Paragraph wrapper),
        // including emphasis / code inside the item.
        let d = parse("- first item\n- an *emphasis* and `code`");
        assert_eq!(d.root.len(), 1);
        match &d.blocks[d.root[0]] {
            Block::List { items, .. } => {
                assert_eq!(items.len(), 2);
                match &d.blocks[items[1]] {
                    Block::ListItem { inlines, .. } => {
                        assert!(!inlines.is_empty(), "tight item inlines empty");
                        assert!(
                            inlines.iter().any(|i| matches!(i, Inline::Emphasis(_))),
                            "emphasis missing: {inlines:?}"
                        );
                    }
                    other => panic!("expected item, got {other:?}"),
                }
            }
            other => panic!("expected list, got {other:?}"),
        }
    }

    #[test]
    fn ascii_art_run_is_one_code_block() {
        let body = "Intro\n\n          ┌───┐\n          │ x │\n◄─────────┴───┘\n\nOutro";
        let d = parse(body);
        let codes: Vec<_> = d
            .blocks
            .iter()
            .filter_map(|b| match b {
                Block::Code { text, .. } => Some(text.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(codes.len(), 1, "one preformatted block: {codes:?}");
        assert!(codes[0].contains("┌───┐"), "{:?}", codes[0]);
        assert!(codes[0].contains("◄─────────┴───┘"), "{:?}", codes[0]);
        assert_eq!(codes[0].lines().count(), 3);
        assert!(d.blocks.iter().any(|b| matches!(
            b,
            Block::Paragraph { inlines } if flat_text(inlines) == "Intro"
        )));
        assert!(d.blocks.iter().any(|b| matches!(
            b,
            Block::Paragraph { inlines } if flat_text(inlines) == "Outro"
        )));
    }

    #[test]
    fn fenced_ascii_art_is_not_refenced() {
        let d = parse("```\n┌───┐\n└───┘\n```");
        let codes: Vec<_> = d
            .blocks
            .iter()
            .filter_map(|b| match b {
                Block::Code { text, .. } => Some(text.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(codes.len(), 1, "{codes:?}");
        assert_eq!(codes[0], "┌───┐\n└───┘\n");
    }

    #[test]
    fn empty_md_is_empty() {
        let d = parse("");
        assert!(d.root.is_empty());
    }

    #[test]
    fn h1_is_a_heading_inline() {
        let d = parse("# hi  there");
        assert_eq!(d.root.len(), 1);
        match &d.blocks[d.root[0]] {
            Block::Heading { level, inlines } => {
                assert_eq!(*level, 1);
                assert!(flat_text(inlines).contains("hi"));
            }
            other => panic!("expected heading, got {other:?}"),
        }
    }

    #[test]
    fn paragraph_with_strong_and_link() {
        let d = parse("see **bold** [x](https://x) for more");
        assert_eq!(d.root.len(), 1);
        match &d.blocks[d.root[0]] {
            Block::Paragraph { inlines } => {
                let has_strong = inlines.iter().any(|i| {
                    matches!(
                        i,
                        Inline::Strong(v)
                            if v.iter().any(|x| matches!(x, Inline::Text(t) if t == "bold"))
                    )
                });
                let has_link = inlines.iter().any(|i| {
                    matches!(
                        i,
                        Inline::Link { label, .. }
                            if label.iter().any(|x| matches!(x, Inline::Text(t) if t == "x"))
                    )
                });
                assert!(has_strong, "strong not found in {inlines:?}");
                assert!(has_link, "link not found in {inlines:?}");
            }
            other => panic!("expected paragraph, got {other:?}"),
        }
    }

    #[test]
    fn code_block() {
        let d = parse("```rust\nfn main() {}\n```");
        assert_eq!(d.root.len(), 1);
        match &d.blocks[d.root[0]] {
            Block::Code { lang, text } => {
                assert_eq!(lang.as_deref(), Some("rust"));
                assert!(text.contains("fn main"), "text: {text:?}");
            }
            other => panic!("expected code block, got {other:?}"),
        }
    }

    #[test]
    fn task_list_items() {
        let d = parse("- [ ] to do\n- [x] done");
        assert_eq!(d.root.len(), 1);
        match &d.blocks[d.root[0]] {
            Block::List { ordered, items, .. } => {
                assert!(!ordered);
                assert_eq!(items.len(), 2);
                match &d.blocks[items[0]] {
                    Block::ListItem { task, .. } => assert_eq!(task, &Some(' ')),
                    other => panic!("expected item, got {other:?}"),
                }
                match &d.blocks[items[1]] {
                    Block::ListItem { task, .. } => assert_eq!(task, &Some('x')),
                    other => panic!("expected item, got {other:?}"),
                }
            }
            other => panic!("expected list, got {other:?}"),
        }
    }

    #[test]
    fn non_gfm_task_markers_are_extracted() {
        let d = parse("- [i] in-progress\n- [?] pending-check\n- [-] blocked\n- [~] other");
        assert_eq!(d.root.len(), 1);
        match &d.blocks[d.root[0]] {
            Block::List { items, .. } => {
                assert_eq!(items.len(), 4);
                let want = ['i', '?', '-', '~'];
                for (i, &want_c) in want.iter().enumerate() {
                    match &d.blocks[items[i]] {
                        Block::ListItem { task, inlines, .. } => {
                            assert_eq!(task, &Some(want_c), "item {i}");
                            let flat = flat_text(inlines);
                            assert!(
                                !flat.contains('[') && !flat.contains(']'),
                                "item {i} inlines still carry brackets: {flat:?}"
                            );
                        }
                        other => panic!("expected item, got {other:?}"),
                    }
                }
            }
            other => panic!("expected list, got {other:?}"),
        }
    }

    #[test]
    fn is_special_marker_table() {
        assert!(is_special_marker('i'));
        assert!(is_special_marker('?'));
        assert!(is_special_marker('-'));
        assert!(is_special_marker('~'));
        assert!(!is_special_marker(' '));
        assert!(!is_special_marker('x'));
        assert!(!is_special_marker('X'));
        assert!(!is_special_marker('a'));
    }

    #[test]
    fn toggle_task_semantics() {
        assert_eq!(toggle_task(' '), 'x');
        assert_eq!(toggle_task('x'), ' ');
        assert_eq!(toggle_task('X'), ' ');
        assert_eq!(toggle_task('i'), 'i');
        assert_eq!(toggle_task('?'), '?');
        assert_eq!(toggle_task('-'), '-');
        assert_eq!(toggle_task('~'), '~');
        assert_eq!(toggle_task('a'), 'x');
    }

    #[test]
    fn blockquote_with_paragraph() {
        let d = parse("> quoted line");
        assert_eq!(d.root.len(), 1);
        match &d.blocks[d.root[0]] {
            Block::Quote { children } => {
                assert_eq!(children.len(), 1);
                match &d.blocks[children[0]] {
                    Block::Paragraph { inlines } => {
                        assert!(flat_text(inlines).contains("quoted"));
                    }
                    other => panic!("expected paragraph, got {other:?}"),
                }
            }
            other => panic!("expected blockquote, got {other:?}"),
        }
    }

    #[test]
    fn table_with_header_and_row() {
        let d = parse("| a | b |\n|---|---|\n| 1 | 2 |");
        assert_eq!(d.root.len(), 1);
        match &d.blocks[d.root[0]] {
            Block::Table { header, rows, .. } => {
                assert_eq!(header.len(), 2);
                assert_eq!(rows.len(), 1);
                assert_eq!(rows[0].len(), 2);
            }
            other => panic!("expected table, got {other:?}"),
        }
    }

    #[test]
    fn flat_text_joins_wrappers() {
        let v = vec![
            Inline::Text("a ".into()),
            Inline::Strong(vec![Inline::Text("b".into())]),
            Inline::Text(" c".into()),
        ];
        assert_eq!(flat_text(&v), "a b c");
    }

    // ======================================================================
    // Span resolution tests (G4 §8.2)
    // ======================================================================

    /// Convention: when a non-last line is the end of a block, the span
    /// **consumes** its trailing `\n` (so a single-line replacement keeps the
    /// following blank-line / section separator in place).
    #[test]
    fn span_h1_resolves_its_own_line() {
        let body = "# Top heading\n\ntext below";
        let d = parse(body);
        let h1 = &d.blocks[d.root[0]];
        let r = h1.range(body).expect("h1 span");
        assert_eq!(&body[r.clone()], "# Top heading\n");
    }

    #[test]
    fn span_h3_among_many() {
        let body = "# A\npara one\n\n### C\n\n# D";
        let d = parse(body);
        let h3 = &d.blocks[d.root[2]];
        let r = h3.range(body).expect("h3 span");
        assert_eq!(&body[r.clone()], "### C\n");
    }

    #[test]
    fn span_paragraph_single_line() {
        let body = "# H\njust a line\n\n## H2";
        let d = parse(body);
        let para = &d.blocks[d.root[1]];
        let r = para.range(body).expect("para span");
        assert_eq!(&body[r.clone()], "just a line\n");
    }

    #[test]
    fn span_paragraph_hard_break() {
        let body = "# H\nline one  \nline two\n\n# next";
        let d = parse(body);
        let para = &d.blocks[d.root[1]];
        let r = para.range(body).expect("para span");
        assert_eq!(&body[r.clone()], "line one  \nline two\n");
    }

    #[test]
    fn span_para_does_not_gobble_headings() {
        let body = "first\n# H\nsecond";
        let d = parse(body);
        let first = &d.blocks[d.root[0]];
        let r = first.range(body).expect("span");
        assert_eq!(&body[r.clone()], "first\n");
        // H itself gets its own line
        let h = &d.blocks[d.root[1]];
        let r2 = h.range(body).expect("span");
        assert_eq!(&body[r2.clone()], "# H\n");
    }

    #[test]
    fn span_para_ignoring_trivially_identical_headings() {
        // A H1 "Para" and a Paragraph "Para": they cannot be distinguished by
        // content alone. The H1 should resolve to the # line, the Paragraph to
        // its own line. If a user's paragraph is literally "# Para" with a
        // leading space, it still resolves to the plain line (the `starts_with`
        // + space check rejects the # line for the paragraph because the #
        // line's "rest" begins with the second #, not a space).
        let body = "# Para\n# Para\n\nPlain Para body";
        let d = parse(body);
        let h1_first = &d.blocks[d.root[0]];
        let r1 = h1_first.range(body).expect("h1 span");
        assert_eq!(&body[r1.clone()], "# Para\n");
        let h1_second = &d.blocks[d.root[1]];
        let r2 = h1_second.range(body).expect("h1b span");
        assert_eq!(&body[r2.clone()], "# Para\n");
        // The third block is a paragraph whose content is "Plain Para body".
        let para = &d.blocks[d.root[2]];
        let r3 = para.range(body).expect("para span");
        assert_eq!(&body[r3.clone()], "Plain Para body");
    }

    #[test]
    fn span_fenced_code_block_resolves_full_fence_plus_body() {
        let body = "# H\n```rust\nfn main() {\n    let x = 1;\n}\n```\n# H2";
        let d = parse(body);
        let code = &d.blocks[d.root[1]];
        let r = code.range(body).expect("code span");
        assert_eq!(
            &body[r.clone()],
            "```rust\nfn main() {\n    let x = 1;\n}\n```\n"
        );
    }

    #[test]
    fn span_fenced_code_block_ending_at_eof() {
        let body = "```rust\nlet x = 1;\n```";
        let d = parse(body);
        let code = &d.blocks[d.root[0]];
        let r = code.range(body).expect("code span");
        assert_eq!(&body[r.clone()], "```rust\nlet x = 1;\n```");
    }

    #[test]
    fn span_indented_code_block() {
        let body = "para\n\n    indented line one\n    indented line two\n\nnext";
        let d = parse(body);
        let code = &d.blocks[d.root[1]];
        let r = code.range(body).expect("code span");
        assert_eq!(
            &body[r.clone()],
            "    indented line one\n    indented line two\n"
        );
    }

    #[test]
    fn span_non_splicible_blocks_return_none() {
        let body = "para\n\n---\n\n> quote\n\n- item\n\n<table>\n  </table>";
        let d = parse(body);
        for &idx in &d.root {
            match &d.blocks[idx] {
                Block::Heading { .. }
                | Block::Paragraph { .. }
                | Block::Code { .. }
                | Block::Rule
                | Block::Html { .. } => {}
                // Quote, List, ListItem, Table still resolve via their
                // sub-unit walkers rather than `Block::range`.
                other => {
                    assert!(
                        other.range(body).is_none(),
                        "{other:?} unexpectedly resolved a span"
                    );
                }
            }
        }
    }

    #[test]
    fn span_paragraph_with_inline_code() {
        let body = "use `kb_core::frontmatter`;";
        let d = parse(body);
        let para = &d.blocks[d.root[0]];
        let r = para.range(body).expect("span");
        assert_eq!(&body[r.clone()], "use `kb_core::frontmatter`;");
    }

    // ======================================================================
    // Wikilink pre-pass tests
    // ======================================================================

    #[test]
    fn rewrite_wikilinks_bare_target() {
        let s = "see [[target]] for more";
        assert_eq!(rewrite_wikilinks(s), "see [target](kb:target) for more");
    }

    #[test]
    fn rewrite_wikilinks_pipe_label() {
        let s = "see [[the-target|the label]] for more";
        assert_eq!(
            rewrite_wikilinks(s),
            "see [the label](kb:the-target) for more"
        );
    }

    #[test]
    fn rewrite_wikilinks_multiple() {
        let s = "a [[one]] b [[two]] c [[three]]";
        assert_eq!(
            rewrite_wikilinks(s),
            "a [one](kb:one) b [two](kb:two) c [three](kb:three)"
        );
    }

    #[test]
    fn rewrite_wikilinks_unterminated_is_verbatim() {
        let s = "oops [[unfinished";
        assert_eq!(rewrite_wikilinks(s), "oops [[unfinished");
    }

    #[test]
    fn rewrite_wikilinks_newline_breaks_candidate() {
        let s = "line 1 [[a\nline 2]] b";
        // The `]]` on line 2 is not paired with the `[[` on line 1: the
        // candidate ends at the newline and is emitted verbatim.
        assert_eq!(rewrite_wikilinks(s), "line 1 [[a\nline 2]] b");
    }

    #[test]
    fn rewrite_wikilinks_leaves_regular_links() {
        let s = "[a](https://x) and [[w]]";
        assert_eq!(rewrite_wikilinks(s), "[a](https://x) and [w](kb:w)");
    }

    #[test]
    fn parse_bare_wikilink_becomes_kb_link() {
        let d = parse("see [[target]]");
        assert_eq!(d.root.len(), 1);
        match &d.blocks[d.root[0]] {
            Block::Paragraph { inlines } => {
                let links: Vec<_> = inlines
                    .iter()
                    .filter(|i| matches!(i, Inline::Link { .. }))
                    .collect();
                assert_eq!(links.len(), 1, "links: {inlines:?}");
                match &links[0] {
                    Inline::Link { href, label } => {
                        assert_eq!(href, "kb:target");
                        assert!(flat_text(label).contains("target"));
                    }
                    other => panic!("expected Link, got {other:?}"),
                }
            }
            other => panic!("expected paragraph, got {other:?}"),
        }
    }

    #[test]
    fn parse_pipe_wikilink_uses_label() {
        let d = parse("see [[the-target|the label]]");
        assert_eq!(d.root.len(), 1);
        match &d.blocks[d.root[0]] {
            Block::Paragraph { inlines } => {
                let link = inlines
                    .iter()
                    .find_map(|i| match i {
                        Inline::Link { href, label } => Some((href.clone(), flat_text(label))),
                        _ => None,
                    })
                    .expect("a link");
                assert_eq!(link.0, "kb:the-target");
                assert_eq!(link.1, "the label");
            }
            other => panic!("expected paragraph, got {other:?}"),
        }
    }
}
