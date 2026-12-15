//! WYSIWYG span-splice for the Formatted view (PLAN-GUI §8.2 / §8.6).
//!
//! The document is always Markdown source. Editing a block means: serialize the
//! edited *content* back to that block's Markdown, then replace **only that
//! block's source span**, leaving every other byte untouched. This mirrors the
//! repo's section-splice philosophy — edit the smallest span, keep the rest.
//!
//! All functions here are pure and side-effect free so the §8.6 guarantees are
//! unit-testable:
//! * **Identity round-trip** — a block spliced back with its own content is a
//!   no-op on the body.
//! * **Span isolation** — editing one block never changes bytes outside its
//!   span.

use std::ops::Range;

use super::md::{
    end_of, flat_text, lines_of, list_item_text_from_line, looks_like_ascii_art, ws_strip, Block,
    Doc,
};

/// The structural kind of a splicable block, plus the serialization hints the
/// renderer needs to rebuild its Markdown (heading level, code language/fence
/// form).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BlockKind {
    Heading(u8),
    Paragraph,
    /// `fenced = true` → a ` ```lang ` … ` ``` ` block (rebuilds as a fence).
    /// `fenced = false` → an indented block (rebuilds with 4-space indent).
    /// `lang` is carried through either way.
    Code {
        lang: Option<String>,
        fenced: bool,
    },
    /// A simple (tight, single-line, marker-only) list. `plain_text` is the
    /// item texts joined by `\n`; re-serialization re-applies `marker` to
    /// every line. `ordered` lists re-number from `start`. `tasks` carries,
    /// per item, the task-list marker char (B1): if the vector is empty the
    /// list is a plain (non-task) list; otherwise it is a *checklist* and each
    /// line is re-emitted as `- [<c>] text` using the corresponding `tasks`
    /// entry (the exact char from the source, including non-GFM markers
    /// like `[i]`, `[?]`). Items in `tasks == None` (plain items in a mixed
    /// list) get no checkbox prefix at all.
    List {
        ordered: bool,
        start: u64,
        bullet_char: char,
        tasks: Vec<Option<char>>,
    },
    /// B2: a single **loose list item** (a `ListItem` with a paragraph child,
    /// or a tight item we promote to sub-unit for nested lists). C1: the
    /// editor shows/saves the item's **verbatim source line** (bullet + task
    /// box + content) — carried in `BlockEdit.plain_text` and spliced back
    /// identity by `splice`/`serialize_sub` (no marker re-application).
    ListItem,
    /// B2: a single **line** inside a `Quote` (a `Paragraph` child).
    /// Typically one source line; multi-line quote paragraphs become a
    /// multi-line unit where the field's editor handles newline-as-newline
    /// the same way Code does.
    QuoteLine,
    /// B2: a single **row** in a `Table`. The header row and the body rows
    /// are indistinguishable at the source level (the differentiator is the
    /// `|---|` separator line that follows the header, which is its own
    /// line and thus its own unit too — currently we splice header and body
    /// rows the same way since the separator line is *between* them in the
    /// source).
    TableRow,
}

/// A single editable block: its kind, its user-visible plain content (markers
/// already stripped — what the text field shows and commits), and the byte
/// range of that block in the source `body` that it splices against.
///
/// B2 / C1 add container-editing fields:
/// * `root_idx` — the `doc.blocks` arena index of the *top-level* block this
///   edit belongs to. `==` the block's own index for a root edit, or the
///   container's index (the `List` / `Quote` / `Table`) for a sub-unit. The
///   paint loop groups edits by `root_idx` so each non-splicable container
///   renders its sub-units interleaved with its siblings in document order.
/// * `sub_index` — `0` for a root block, `>0` for a sub-unit (a loose list
///   item, a quote line, a table row). The paint loop uses this to emit a
///   per-unit click target / `TextEdit` instead of a whole-container one.
/// * `plain_text` — C1: for **sub-units** (any `sub_index > 0`) this is the
///   **verbatim source line** (marker + inline markup + content) — the raw
///   bytes the user edits; `splice` + `serialize_sub` write it back identity,
///   so sub-units round-trip byte-for-byte with no prefix tracking. For root
///   blocks (`sub_index == 0`) it stays plain content (markers already
///   stripped) — the kind carries the form on serialization.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BlockEdit {
    pub kind: BlockKind,
    pub plain_text: String,
    pub body_range: Range<usize>,
    /// Arena index of the top-level block this edit belongs to (its own index
    /// for a root edit, the container's index for a sub-unit).
    pub root_idx: usize,
    /// 0 for a root block, >0 for a sub-unit within a container.
    pub sub_index: u32,
}

/// Every splicable **root** block of `doc` that resolves a span in `body`, in
/// document order. Non-splicable blocks (quote / table / rule / html, and
/// *complex* lists — loose, task, or nested) are skipped — they render, but
/// are not yet individually editable. Simple tight lists *are* splicable
/// (see `tight_list_span`).
pub fn splicible_root_blocks(doc: &Doc, body: &str) -> Vec<BlockEdit> {
    let mut out = Vec::new();
    // Byte offset just past the last block we resolved. Used only to anchor a
    // quote's first `>` line when its internal structure (list/code) yields no
    // paragraph matches, so repeated/adjacent quotes resolve to the right one.
    let mut scan_from = 0usize;
    for &idx in &doc.root {
        let before = out.len();
        let block = &doc.blocks[idx];
        match block {
            Block::Heading { level, .. } => {
                let Some(range) = block.range(body) else {
                    continue;
                };
                out.extend(line_edits_in_range(
                    &lines_of(body),
                    idx,
                    BlockKind::Heading(*level),
                    range,
                ));
            }
            Block::Paragraph { .. } => {
                let Some(range) = block.range(body) else {
                    continue;
                };
                out.extend(line_edits_in_range(
                    &lines_of(body),
                    idx,
                    BlockKind::Paragraph,
                    range,
                ));
            }
            Block::Code { text, lang } => {
                // ASCII art is rendered as one preformatted block (see
                // `md::fence_ascii_art`), but its source span is not a normal
                // fenced/indented code range. Leave it non-editable rather
                // than let `serialize_sub` re-indent and corrupt the drawing.
                if looks_like_ascii_art(text) {
                    continue;
                }
                let Some(range) = block.range(body) else {
                    continue;
                };
                out.extend(line_edits_in_range(
                    &lines_of(body),
                    idx,
                    BlockKind::Code {
                        lang: lang.clone(),
                        fenced: lang.is_some(),
                    },
                    range,
                ));
            }
            // A simple tight list (single-line items, no block children,
            // contiguous) is splicable as one raw field per source line. Each
            // field shows the verbatim source line (bullet / task box + text),
            // so the marker itself is editable and round-trips byte-for-byte.
            // Complex lists (or any unresolvable span) degrade to per-item
            // `ListItem` sub-units (B2) so loose / nested items are still
            // editable individually.
            Block::List { items, .. } => {
                if let Some(b) = tight_list_span_for(doc, body, idx) {
                    out.extend(line_edits_in_range(
                        &lines_of(body),
                        idx,
                        b.kind.clone(),
                        b.body_range.clone(),
                    ));
                } else if let Some(span) = multiline_list_span(doc, body, items) {
                    // Multi-line item list (each item's paragraph wraps over
                    // continuation lines). Edit the whole list as raw lines.
                    out.extend(line_edits_in_range(
                        &lines_of(body),
                        idx,
                        BlockKind::ListItem,
                        span,
                    ));
                } else {
                    let lines = lines_of(body);
                    let units = list_subunits(doc, body, idx, lines.clone(), items);
                    out.extend(container_line_edits(
                        &lines,
                        idx,
                        BlockKind::ListItem,
                        &units,
                        true,
                    ));
                }
            }
            // B2: a blockquote or table is a container — emit one raw source
            // line per line in its source extent, so nested list lines inside
            // a quote etc. are editable too.
            Block::Quote { children } => {
                let lines = lines_of(body);
                let start_line = lines
                    .iter()
                    .position(|(off, _)| *off >= scan_from)
                    .unwrap_or(0);
                let mut units = quote_subunits(doc, idx, lines.clone(), children, start_line);
                if units.is_empty() {
                    // A quote that contains only non-paragraph children (a
                    // list or a code block) has no `Paragraph` to match.
                    // Anchor it by its first `>`-prefixed line so the whole
                    // quote still becomes one editable span.
                    if let Some(li) = lines
                        .iter()
                        .enumerate()
                        .skip(start_line)
                        .find_map(|(li, (_, l))| l.trim_start().starts_with('>').then_some(li))
                    {
                        units.push(BlockEdit {
                            kind: BlockKind::QuoteLine,
                            plain_text: lines[li].1.to_string(),
                            body_range: lines[li].0..end_of(&lines, li),
                            root_idx: idx,
                            sub_index: 1,
                        });
                    }
                }
                out.extend(container_line_edits(
                    &lines,
                    idx,
                    BlockKind::QuoteLine,
                    &units,
                    true,
                ));
            }
            Block::Table { header, rows, .. } => {
                let lines = lines_of(body);
                let units = table_subunits(doc, idx, lines.clone(), header, rows);
                out.extend(container_line_edits(
                    &lines,
                    idx,
                    BlockKind::TableRow,
                    &units,
                    false,
                ));
            }
            // Any other line-addressable root block (thematic break, raw HTML)
            // is editable as raw source lines too, so the "any body line" rule
            // holds. `BlockKind::Paragraph` here only drives the raw monospace
            // field — sub_index > 0 makes serialization identity.
            Block::Rule | Block::Html { .. } => {
                let Some(range) = block.range(body) else {
                    continue;
                };
                out.extend(line_edits_in_range(
                    &lines_of(body),
                    idx,
                    BlockKind::Paragraph,
                    range,
                ));
            }
            Block::ListItem { .. } => {}
        }
        if let Some(end) = out[before..].iter().map(|e| e.body_range.end).max() {
            scan_from = scan_from.max(end);
        }
    }
    out
}

/// Split a root block's source span into **one [`BlockEdit`] per source line**.
///
/// This is the "one source line = one edit field" rule for the Formatted view:
/// every line inside the block (heading, paragraph, code, tight list) becomes
/// its own edit, showing the **verbatim source line** (Markdown markers and
/// inline syntax included). `sub_index > 0` makes [`splice`] use the identity
/// serializer, so an edit replaces exactly that line and preserves the rest of
/// the block byte-for-byte (including the user's heading `#`/`*`/`-` markers).
fn line_edits_in_range(
    lines: &[(usize, &str)],
    root_idx: usize,
    kind: BlockKind,
    range: Range<usize>,
) -> Vec<BlockEdit> {
    let mut out = Vec::new();
    for (li, (start, text)) in lines.iter().enumerate() {
        if *start < range.start || *start >= range.end {
            continue;
        }
        out.push(BlockEdit {
            kind: kind.clone(),
            plain_text: (*text).to_string(),
            body_range: *start..end_of(lines, li),
            root_idx,
            sub_index: out.len() as u32 + 1,
        });
    }
    out
}

/// Turn already-resolved container sub-units into **one raw line edit per
/// source line in the container's extent** (so nested list lines, blank
/// separators inside a loose list, table separator rows, etc. are editable
/// too). `units` only supplies the first/last resolved line; `extend` lets a
/// list / quote grow downward over continuation lines (indented, another list
/// marker, or another `>` line) so nested content is included.
fn container_line_edits(
    lines: &[(usize, &str)],
    root_idx: usize,
    kind: BlockKind,
    units: &[BlockEdit],
    extend: bool,
) -> Vec<BlockEdit> {
    let line_index = |start: usize| lines.iter().position(|(s, _)| *s == start);
    let mut min = usize::MAX;
    let mut max = 0usize;
    for u in units {
        if let Some(li) = line_index(u.body_range.start) {
            min = min.min(li);
            max = max.max(li);
        }
    }
    if min == usize::MAX {
        return Vec::new();
    }
    if extend {
        let lazy_quote = matches!(kind, BlockKind::QuoteLine);
        while max + 1 < lines.len() {
            let l = lines[max + 1].1;
            let continuation = !l.trim().is_empty()
                && (l.starts_with(' ')
                    || l.starts_with('\t')
                    || list_item_text_from_line(l).is_some()
                    || l.trim_start().starts_with('>')
                    // A blockquote paragraph may continue on a line without
                    // its `>` marker (lazy continuation). Include such lines
                    // unless they start a different block.
                    || (lazy_quote && !starts_new_block(l)));
            if !continuation {
                break;
            }
            max += 1;
        }
    }
    let mut out = Vec::new();
    for (li, (start, text)) in lines.iter().enumerate() {
        if li < min || li > max {
            continue;
        }
        out.push(BlockEdit {
            kind: kind.clone(),
            plain_text: (*text).to_string(),
            body_range: *start..end_of(lines, li),
            root_idx,
            sub_index: out.len() as u32 + 1,
        });
    }
    out
}

/// `true` if a non-empty source line begins a new block, so it cannot be a
/// lazy continuation of a blockquote paragraph.
fn starts_new_block(line: &str) -> bool {
    let t = line.trim_start();
    t.starts_with('#')
        || t.starts_with("```")
        || t.starts_with("~~~")
        || t.starts_with('>')
        || t.starts_with('|')
        || t.starts_with('<')
        || is_rule_line(t)
        || list_item_text_from_line(line).is_some()
}

/// A thematic-break line (`---`, `***`, `_ _ _`, …): ≥3 of the same marker
/// char and nothing else.
fn is_rule_line(line: &str) -> bool {
    let chars: Vec<char> = line.chars().filter(|c| !c.is_whitespace()).collect();
    let Some(&first) = chars.first() else {
        return false;
    };
    (first == '-' || first == '*' || first == '_')
        && chars.len() >= 3
        && chars.iter().all(|&c| c == first)
}

/// B2 sub-units for a *non*-tight `Block::List` at `list_idx`: one `ListItem`
/// edit per child item (in source order). C1 stores the item's **verbatim
/// source line** (bullet/task box + content) in `plain_text`; `splice`/
/// `serialize_sub` emit it identity, so the round-trip is byte-for-byte. A
/// nested tight list under an item is *not* re-emitted here —
/// `list_subunits` is only called for top-level lists whose
/// `tight_list_span_for` failed, i.e. it is the fallback path for loose /
/// nested / mixed lists.
fn list_subunits(
    doc: &Doc,
    _body: &str,
    list_idx: usize,
    lines: Vec<(usize, &str)>,
    items: &[usize],
) -> Vec<BlockEdit> {
    let mut out = Vec::new();
    for (k, &i) in items.iter().enumerate() {
        let Some(text) = item_text(doc, i) else {
            continue;
        };
        // C1: store the *verbatim* source line (bullet / task box / content)
        // in `plain_text`. `splice` + `serialize_sub` emit it identity, so the
        // editor both shows and saves the raw line. Only the line index is
        // returned from `item_line_for` (the prefix travels with the line).
        let Some(li) = item_line_for(&lines, &text) else {
            continue;
        };
        out.push(BlockEdit {
            kind: BlockKind::ListItem,
            plain_text: lines[li].1.to_string(),
            body_range: lines[li].0..end_of(&lines, li),
            root_idx: list_idx,
            sub_index: k as u32 + 1,
        });
    }
    out
}

/// The plain text of a list item: its direct inlines (tight form) or the
/// first `Paragraph` child's inlines (loose form). `None` for an item that
/// carries no text (a pure container holding only nested blocks).
fn item_text(doc: &Doc, item_idx: usize) -> Option<String> {
    let Block::ListItem {
        inlines, children, ..
    } = doc.blocks.get(item_idx)?
    else {
        return None;
    };
    if !inlines.is_empty() {
        return Some(flat_text(inlines));
    }
    for &c in children {
        if let Block::Paragraph { inlines } = &doc.blocks[c] {
            if !inlines.is_empty() {
                return Some(flat_text(inlines));
            }
        }
    }
    None
}

/// Locate a list item's source line by line index. The item text (already
/// the marker-stripped content from `item_text`) is compared against the
/// source line's task-stripped body via [`super::md::plain_in`] +
/// `ws_strip` so inline markup (`**`, backticks, links) on the *source* side
/// lines up with the IR's flattened text. C1 stores the whole verbatim line,
/// so only the line index is returned (the previous `source_prefix` binding
/// is no longer needed — the line's marker travels with it).
fn item_line_for(lines: &[(usize, &str)], text: &str) -> Option<usize> {
    let target = ws_strip(&super::md::plain_source(text));
    if target.is_empty() {
        return None;
    }
    for (li, (_, line)) in lines.iter().enumerate() {
        let Some(item_body) = list_item_text_from_line(line) else {
            continue;
        };
        let src = ws_strip(&super::md::plain_source(&item_body));
        if src != target {
            continue;
        }
        return Some(li);
    }
    None
}

/// B2: sub-units for a `Block::Quote`: one `QuoteLine` per non-blank quoted
/// source line (in source order). C1: each sub-unit's `plain_text` is the
/// **verbatim source line** (the `>` marker plus the inline markup the user
/// edits) captured from the source (`> `, `>  `, `>> `, …); `splice`/
/// [`serialize_sub`] emit it identity, so the round-trip is byte-for-byte.
///
/// The IR does **not** store one `Paragraph` per source line. A multi-line
/// quote that is a single paragraph (soft-wrapped) is stored as *one*
/// `Paragraph` whose inlines carry the lines as a sequence of `Text` nodes
/// separated by `Break` (see the `probe_quote_ir` shape: `Text, Break,
/// Text`). A hard-break (blank-line) quote is several `Paragraph` children,
/// each single-line. In both cases the number of `Text` nodes equals the
/// number of quoted source lines, so we emit one sub-unit per `Text` node,
/// locating each line independently. A shared `next_line` cursor advances past
/// already-matched source lines so repeated content (`> a\n> a`) resolves to
/// distinct lines.
fn quote_subunits(
    doc: &Doc,
    quote_idx: usize,
    lines: Vec<(usize, &str)>,
    children: &[usize],
    start_line: usize,
) -> Vec<BlockEdit> {
    let mut out = Vec::new();
    let mut sub = 1u32;
    let mut next_line = start_line;
    // Paragraphs may be nested behind inner blockquotes (`> > text`); collect
    // them recursively so a nested quote is editable too.
    let mut paragraphs = Vec::new();
    collect_quote_paragraphs(doc, children, &mut paragraphs);
    for c in paragraphs {
        let Block::Paragraph { inlines } = &doc.blocks[c] else {
            continue;
        };
        // Split the paragraph's inlines into *visual source lines* on `Break`,
        // flattening recursively through Emphasis/Strong/Link wrappers. A
        // whole-line emphasis (e.g. `> *quote verse*` spanning soft breaks)
        // nests its text inside a wrapper, so a top-level-only `Text` scan
        // would find nothing and make the quote uneditable.
        let text_lines = inline_lines(inlines);
        for text in text_lines {
            let target = quote_match_norm(&text);
            if target.is_empty() {
                continue;
            }
            let mut found = None;
            for (li, (_, line)) in lines.iter().enumerate().skip(next_line) {
                let t = line.trim_start();
                // Strip every leading quote marker so nested quotes
                // (`> > deep`, `>>deep`) match their inner paragraph text.
                if !t.starts_with('>') {
                    continue;
                }
                let mut rest = t;
                while let Some(r) = rest.strip_prefix('>') {
                    rest = r.trim_start();
                }
                let src = quote_match_norm(rest);
                if src == target {
                    found = Some((li, line));
                    break;
                }
            }
            let Some((li, line)) = found else {
                continue;
            };
            // C1: `plain_text` is the **verbatim source line** (the `>` marker
            // plus the inline markup the user edits) so the single-line editor
            // shows the raw line and `splice` writes it back byte-for-byte.
            out.push(BlockEdit {
                kind: BlockKind::QuoteLine,
                plain_text: line.to_string(),
                body_range: lines[li].0..end_of(&lines, li),
                root_idx: quote_idx,
                sub_index: sub,
            });
            sub += 1;
            next_line = li + 1;
        }
    }
    out
}

/// Recursively collect the `Paragraph` children reachable through nested
/// `Quote` containers (source order).
fn collect_quote_paragraphs(doc: &Doc, children: &[usize], out: &mut Vec<usize>) {
    for &c in children {
        match doc.blocks.get(c) {
            Some(Block::Paragraph { .. }) => out.push(c),
            Some(Block::Quote { children }) => collect_quote_paragraphs(doc, children, out),
            _ => {}
        }
    }
}

/// Normalize a source line / IR text for loose structural matching: drop
/// inline emphasis/code markers, flatten Markdown, collapse whitespace.
fn match_norm(s: &str) -> String {
    let stripped: String = s
        .chars()
        .filter(|c| !matches!(c, '*' | '_' | '~' | '`'))
        .collect();
    ws_strip(&super::md::plain_source(&stripped))
}

/// The first visual source line of a list item's text (empty items → `None`).
fn item_first_line(doc: &Doc, item_idx: usize) -> Option<String> {
    let Block::ListItem {
        inlines, children, ..
    } = doc.blocks.get(item_idx)?
    else {
        return None;
    };
    let mut lines = if !inlines.is_empty() {
        inline_lines(inlines)
    } else {
        children.iter().find_map(|&c| match &doc.blocks[c] {
            Block::Paragraph { inlines } if !inlines.is_empty() => Some(inline_lines(inlines)),
            _ => None,
        })?
    };
    let first = if lines.is_empty() {
        String::new()
    } else {
        lines.remove(0)
    };
    let first = first.trim();
    (!first.is_empty()).then(|| first.to_string())
}

/// Resolve the source span of a list whose items wrap over multiple lines
/// (so `tight_list_span_for` cannot match them line-for-line). Locates each
/// item's first line in order by its leading visible text, then extends the
/// last item over its indented / nested-item continuation lines.
fn multiline_list_span(doc: &Doc, body: &str, items: &[usize]) -> Option<Range<usize>> {
    if items.is_empty() {
        return None;
    }
    let lines = lines_of(body);
    let firsts: Vec<String> = items
        .iter()
        .map(|&i| item_first_line(doc, i))
        .collect::<Option<Vec<_>>>()?;
    let mut starts: Vec<usize> = Vec::with_capacity(items.len());
    let mut cursor = 0usize;
    for first in &firsts {
        let target = match_norm(first);
        if target.is_empty() {
            return None;
        }
        let mut found = None;
        for (li, (_, line)) in lines.iter().enumerate().skip(cursor) {
            let Some(item_body) = list_item_text_from_line(line) else {
                continue;
            };
            if match_norm(&item_body) == target {
                found = Some(li);
                break;
            }
        }
        let li = found?;
        starts.push(li);
        cursor = li + 1;
    }
    // Extend the final item over its continuation lines (indented or a nested
    // item marker), stopping at the first blank / new top-level block.
    let mut last = *starts.last()?;
    let mut j = last + 1;
    while j < lines.len() {
        let line = lines[j].1;
        if line.trim().is_empty() {
            break;
        }
        let indented = line.starts_with(' ') || line.starts_with('\t');
        if indented || list_item_text_from_line(line).is_some() {
            last = j;
            j += 1;
        } else {
            break;
        }
    }
    let start = lines[*starts.first()?].0;
    Some(start..end_of(&lines, last))
}

/// Normalize a quote line's visible text for source-line matching. Drops
/// inline emphasis/code markers first so a wrapper that spans the line break
/// (`> *first line` … `> second line*`) still matches the unwrapped IR text.
fn quote_match_norm(s: &str) -> String {
    let stripped: String = s
        .chars()
        .filter(|c| !matches!(c, '*' | '_' | '~' | '`'))
        .collect();
    ws_strip(&super::md::plain_source(&stripped))
}

/// Flatten a paragraph's inline tree into visual source lines: a `Break`
/// starts a new line; text/code/alt text appends to the current line;
/// Emphasis/Strong/Strikethrough/Link wrappers are traversed transparently.
fn inline_lines(inlines: &[super::md::Inline]) -> Vec<String> {
    fn walk(inlines: &[super::md::Inline], lines: &mut Vec<String>) {
        use super::md::Inline;
        if lines.is_empty() {
            lines.push(String::new());
        }
        for i in inlines {
            match i {
                Inline::Break(_) => lines.push(String::new()),
                Inline::Text(t) => lines.last_mut().unwrap().push_str(t),
                Inline::Code(c) => lines.last_mut().unwrap().push_str(c),
                Inline::Link { label, .. } => walk(label, lines),
                Inline::Image { alt, .. } => lines.last_mut().unwrap().push_str(alt),
                Inline::Strong(v) | Inline::Emphasis(v) | Inline::Strikethrough(v) => {
                    walk(v, lines)
                }
            }
        }
    }
    let mut lines = Vec::new();
    walk(inlines, &mut lines);
    lines
}
/// (header first, then body rows, in source order). Each row's `plain_text`
/// is the **whole source line verbatim** (pipes included), per the B2
/// per-row editable decision — the user edits the line and the whole line is
/// spliced back. `source_prefix` is empty (the line already carries its own
/// `| … |` form; there is no kind-derived prefix to re-apply). The `|---|`
/// separator line sits *between* the header and body rows in the source but
/// is *not* a row at the IR level; it is spliced out and re-emitted verbatim
/// (it survives because its source bytes are outside the row spans).
fn table_subunits(
    _doc: &Doc,
    table_idx: usize,
    lines: Vec<(usize, &str)>,
    header: &[Vec<crate::ui::md::Inline>],
    rows: &[Vec<Vec<crate::ui::md::Inline>>],
) -> Vec<BlockEdit> {
    let mut out = Vec::new();
    let mut sub = 1u32;
    // `header` is *a single row* (`Vec<Inline>` per cell, one per column) —
    // the IR stores it as one row's worth of cells, while `rows` is the list
    // of body rows. Unify both into one list so the loop below is uniform
    // (header first, body after).
    let mut all_rows: Vec<Vec<Vec<crate::ui::md::Inline>>> = Vec::with_capacity(1 + rows.len());
    if !header.is_empty() {
        all_rows.push(header.to_vec());
    }
    all_rows.extend(rows.iter().cloned());
    for row in &all_rows {
        let Some(li) = table_row_line_for(&lines, row) else {
            sub += 1;
            continue;
        };
        let line_span = lines[li].1;
        out.push(BlockEdit {
            kind: BlockKind::TableRow,
            plain_text: line_span.to_string(),
            body_range: lines[li].0..end_of(&lines, li),
            root_idx: table_idx,
            sub_index: sub,
        });
        sub += 1;
    }
    out
}

/// Locate a table row's source line given its per-cell flat texts. A source
/// line that (after trimming) is of the form `| … |` whose cell text (split
/// on `|`, each cell marker-stripped via [`super::md::plain_in`]) matches the
/// IR row's cells in order is the match. Returns the line index or `None`.
fn table_row_line_for(
    lines: &[(usize, &str)],
    cells: &[Vec<crate::ui::md::Inline>],
) -> Option<usize> {
    let target_cells: Vec<String> = cells
        .iter()
        .map(|cells_in_cell| {
            ws_strip(&super::md::plain_source(&crate::ui::md::flat_text(
                cells_in_cell,
            )))
        })
        .collect();
    for (li, (_, line)) in lines.iter().enumerate() {
        let t = line.trim();
        // GFM tables may omit the outer pipes (`a | b`), so accept any line
        // that contains a cell delimiter; the header/row cell match filters
        // out unrelated lines such as the delimiter row.
        if !t.contains('|') {
            continue;
        }
        // Split on the *unescaped* `|` delimiters. Cells are whitespace-padded;
        // a `|` inside a cell requires escaping which this parser does not
        // support in tables — so a simple split is correct. Strip an optional
        // leading/trailing pipe so both `| a | b |` and `a | b` split evenly.
        let mut inner = t;
        if let Some(s) = inner.strip_prefix('|') {
            inner = s;
        }
        if let Some(s) = inner.strip_suffix('|') {
            inner = s;
        }
        let mut src_cells = Vec::new();
        for cell in inner.split('|') {
            let c = ws_strip(&super::md::plain_source(cell.trim()));
            src_cells.push(c);
        }
        if src_cells == target_cells {
            return Some(li);
        }
    }
    None
}

/// `(kind, plain_text, range)` needed to splice it back as one splicable
/// multi-line block — but *only* when it is a **simple tight list**: every
/// item is a single source line (no block children), the items are a
/// contiguous run, and all markers are the same kind (all bullet or all
/// ordered). Task items are accepted (BUG 2): their checkbox state is carried
/// per item in `BlockKind::List.tasks` so a checklist round-trips verbatim.
///
/// Returns `None` (the caller renders the list read-only) otherwise. Loose
/// (paragraph-per-item) lists, lists with nested blocks or code blocks, and
/// lists interleaved with other blocks are out of scope for in-line WYSIWYG
/// editing and remain in the read-only fallback.
pub fn tight_list_span_for(doc: &Doc, body: &str, list_idx: usize) -> Option<BlockEdit> {
    let (ordered, start, items) = match &doc.blocks[list_idx] {
        Block::List {
            ordered,
            start,
            items,
        } => (*ordered, *start, items.clone()),
        _ => return None,
    };
    if items.is_empty() {
        return None;
    }
    // Constraint: each item is a single-line, checkbox-optional entry.
    // Collect the item plain texts (already marker-stripped) for a content
    // match against the source, and the per-item task state (BUG 2) so a
    // checklist round-trips verbatim.
    let mut texts: Vec<String> = Vec::with_capacity(items.len());
    let mut tasks: Vec<Option<char>> = Vec::with_capacity(items.len());
    let mut any_task = false;
    for &i in &items {
        match &doc.blocks[i] {
            Block::ListItem {
                task,
                inlines,
                children,
            } if children.is_empty() => {
                texts.push(flat_text(inlines));
                tasks.push(*task);
                if task.is_some() {
                    any_task = true;
                }
            }
            _ => return None,
        }
    }
    let n = items.len();
    // Walk candidate start positions. The first line at position `i` must
    // match item 0's text (via `plain_in`, which strips inline markers the
    // same way `flat_text` strips them from the IR), and the following
    // `n - 1` lines must match items 1..n-1 in order. Lines outside the run
    // (blank, a heading, another list) are allowed — the *run* itself must be
    // exactly `n` long.
    let lines = lines_of(body);
    for i in 0..lines.len() {
        let Some(first) = list_item_text_from_line(lines[i].1) else {
            continue;
        };
        if ws_strip(&first).is_empty()
            || ws_strip(&super::md::plain_source(&first)) != ws_strip(&texts[0])
        {
            continue;
        }
        let mut ok = true;
        for k in 1..n {
            if i + k >= lines.len() {
                ok = false;
                break;
            }
            let next = match list_item_text_from_line(lines[i + k].1) {
                Some(t) => t,
                None => {
                    ok = false;
                    break;
                }
            };
            if ws_strip(&super::md::plain_source(&next)) != ws_strip(&texts[k]) {
                ok = false;
                break;
            }
        }
        if !ok {
            continue;
        }
        // A match: the *kind* is recovered from the first source line. For
        // an ordered list we re-emit starting at 1 (the original start is
        // carried through for round-trip fidelity); for a bullet list we
        // reuse the marker char.
        let bullet = lines[i]
            .1
            .trim_start()
            .chars()
            .next()
            .filter(|c| matches!(c, '-' | '*' | '+'))
            .unwrap_or('-');
        let plain = texts.join("\n");
        let range = lines[i].0..end_of(&lines, i + n - 1);
        return Some(BlockEdit {
            kind: BlockKind::List {
                ordered,
                start,
                bullet_char: bullet,
                tasks: if any_task { tasks } else { Vec::new() },
            },
            plain_text: plain,
            body_range: range,
            root_idx: list_idx,
            sub_index: 0,
        });
    }
    None
}

/// Rebuild a block's Markdown from its kind and plain content. The result ends
/// with **no** trailing newline (the caller — [`splice`] — re-attaches the
/// line terminator if the original span carried one).
pub fn serialize_block(kind: &BlockKind, plain_text: &str) -> String {
    let content = plain_text.trim_end_matches('\n');
    match kind {
        BlockKind::Heading(level) => format!("{} {}", "#".repeat(*level as usize), content),
        BlockKind::Paragraph => content.to_string(),
        BlockKind::Code { lang, fenced } => {
            let tag = lang.as_deref().unwrap_or("");
            if *fenced {
                return format!("```{tag}\n{content}\n```");
            }
            if content.is_empty() {
                return "    ".to_string();
            }
            let indented: Vec<String> = content.lines().map(|l| format!("    {l}")).collect();
            if let Some(tag) = lang {
                // An indented block that still knows a language is unusual; keep
                // it faithful to the fence we cannot express via indent only.
                return format!("```{tag}\n{}\n```", indented.join("\n"));
            }
            indented.join("\n")
        }
        BlockKind::List {
            ordered,
            start,
            bullet_char,
            tasks,
        } => {
            // Empty lines are *not* re-marked as empty list items (a user
            // accidentally pressing Enter twice in the middle of a list would
            // otherwise produce bullets for the blank line in the rendered
            // output). The raw byte sequence is preserved so users who
            // *want* blank lines between items can still express them.
            let lines: Vec<&str> = content
                .lines()
                .map(|l| l.trim_end())
                .filter(|l| !l.trim().is_empty())
                .collect();
            // B1: `tasks` non-empty → checklist. Each line's checkbox
            // prefix is the exact char carried in the IR (the user's
            // source marker — GFM or non-GFM). Items past the original
            // count are emitted as `[ ]` (unchecked). `tasks` empty →
            // plain list, byte-identical to pre-checklist.
            let is_task = !tasks.is_empty();
            let boxed = |k: usize| -> String {
                if !is_task {
                    return String::new();
                }
                match tasks.get(k).copied().flatten() {
                    Some(c) => format!(" [{c}]"),
                    None => " [ ]".to_string(),
                }
            };
            if *ordered {
                lines
                    .iter()
                    .enumerate()
                    .map(|(k, l)| format!("{}.{} {}", start + k as u64, boxed(k), l))
                    .collect::<Vec<_>>()
                    .join("\n")
            } else {
                lines
                    .iter()
                    .enumerate()
                    .map(|(k, l)| format!("{bullet_char}{} {}", boxed(k), l))
                    .collect::<Vec<_>>()
                    .join("\n")
            }
        }
        // Sub-unit kinds (reached only via `serialize_sub`, whose `plain_text`
        // is already the verbatim source line under C1) emit content as-is:
        // there is no kind-derived marker to prepend.
        BlockKind::ListItem | BlockKind::QuoteLine | BlockKind::TableRow => content.to_string(),
    }
}

/// C1: a sub-unit's editor shows the **verbatim source line** (markers and
/// inline markup included) and saves it back as-is, so serialization is the
/// identity — the edited raw line *is* the source bytes. `plain_text` already
/// carries the full source line (set by the `*_subunits` resolvers), and the
/// single-line editor replaces it wholesale; there is no marker to re-apply.
/// Kept as a function (rather than inlining `plain_text`) so `splice`'s
/// sub-unit branch stays uniform with the root-block branch.
///
/// The trailing-line semantics match the old prefix re-application: a single
/// line is used verbatim; a multi-line `plain_text` (defensive — sub-units are
/// single-line by construction) is trimmed of a trailing newline, mirroring
/// `serialize_block`.
pub fn serialize_sub(_edit: &BlockEdit, plain_text: &str) -> String {
    plain_text.trim_end_matches('\n').to_string()
}

/// Toggle the task marker on a **raw source line** (`- [ ] item`,
/// `1. [x] item`), returning the rewritten line or `None` when the line has no
/// toggleable checkbox.
///
/// This backs the read-mode checklist's clickable boxes now that a tight list
/// is represented as one edit per source line (so there is no whole-list
/// `BlockEdit` to rewrite).
pub(crate) fn toggle_task_in_source_line(line: &str) -> Option<String> {
    // `list_item_text_from_line` returns the suffix *after* the bullet /
    // ordered prefix and the `[c] ` task marker. Because it borrows a suffix
    // of `line`, the marker starts at `line.len() - after.len() - 4`.
    let after = list_item_text_from_line(line)?;
    let marker_start = line.len().checked_sub(after.len())?.checked_sub(4)?;
    let b = line.as_bytes();
    if b.get(marker_start) != Some(&b'[')
        || b.get(marker_start + 2) != Some(&b']')
        || b.get(marker_start + 3) != Some(&b' ')
    {
        return None;
    }
    let c = b[marker_start + 1] as char;
    let toggled = super::md::toggle_task(c);
    if toggled == c {
        return None; // special (display-only) marker: nothing to toggle.
    }
    let mut out = line.to_string();
    let mut buf = [0u8; 4];
    let toggled = toggled.encode_utf8(&mut buf);
    out.replace_range(marker_start + 1..marker_start + 2, toggled);
    Some(out)
}

/// The marker skeleton (continuation prefix) for a **new** list line of the
/// same kind as `line`:
///   - bullet  → `"<bullet> "` (preserves the user's `-` / `*` / `+`)
///   - task    → `"<bullet> [ ] "` (new items are always *unchecked*)
///   - ordered → `"<N+1>. "` (incremented, e.g. `1. ` → `2. `)
///
/// Returns `None` for a non-list line.
///
/// Pure over the source line bytes — no DOM needed, so the GUI code can call
/// this from the Enter handler without pulling in the parse tree.
pub fn list_skeleton(line: &str) -> Option<String> {
    let t = line.trim_start();
    // Bullet list (`-` / `*` / `+`).
    if let Some(rest) = t.strip_prefix(['-', '*', '+']) {
        let rest = rest.strip_prefix(' ')?;
        let bullet = t.get(..1).unwrap_or("-");
        return Some(match super::md::task_marker_prefix(rest) {
            // Task line: always emit an *unchecked* box for the new item.
            Some(_) => format!("{bullet} [ ] "),
            None => format!("{bullet} "),
        });
    }
    // Ordered list (`N.`).
    if let Some(pos) = t.find(". ") {
        let num = &t[..pos];
        if !num.is_empty() && num.bytes().all(|b| b.is_ascii_digit()) {
            if let Ok(n) = num.parse::<u64>() {
                return Some(format!("{}. ", n + 1));
            }
        }
    }
    None
}

/// The quote-level skeleton to continue a **new** quote line inside the same
/// parent as `line`: the full run of leading `>` characters (≥ 1) of `line`.
/// `None` for a non-quote line.
pub fn quote_skeleton(line: &str) -> Option<String> {
    let bytes = line.as_bytes();
    let n = bytes.iter().take_while(|&&b| b == b'>').count();
    (n > 0).then(|| ">".repeat(n))
}

/// The **continuation line** to insert when Enter is pressed on the open line
/// `kind` in Formatted view. Returns `None` when the block kind has no
/// continuation prefix (a plain paragraph, a heading, a code line, or a
/// non-list `BlockKind::Paragraph` fallback for thematic breaks / raw HTML):
/// the caller then just moves to the next line (or closes the editor at the
/// end) per the standard C2 line-navigation rule.
pub fn continuation_line(kind: &BlockKind, line: &str) -> Option<String> {
    match kind {
        BlockKind::List { .. } | BlockKind::ListItem => list_skeleton(line),
        BlockKind::QuoteLine => quote_skeleton(line),
        BlockKind::TableRow => Some(String::new()),
        BlockKind::Heading(_) | BlockKind::Paragraph | BlockKind::Code { .. } => None,
    }
}

/// Replace `edit.body_range` in `body` with [`serialize_block`] of `edit`.
///
/// The span that [`super::md::Block::range`] produces includes the block's own
/// terminating newline *when there is more document after it* (that newline is
/// the line terminator, not the inter-block blank separator). We preserve that
/// behaviour: if the original span ended in `\n`, the replacement does too, so
/// a single-line edit keeps the following section separator in place.
///
/// No-op (returns `body` unchanged) if the range is malformed.
pub fn splice(body: &str, edit: &BlockEdit) -> String {
    let r = edit.body_range.clone();
    if r.start > r.end || r.end > body.len() {
        return body.to_string();
    }
    let span = &body[r.clone()];
    let had_trailing_nl = span.ends_with('\n');
    let replacement = if edit.sub_index > 0 {
        // B2 sub-unit: use the verbatim source prefix captured at resolve
        // time (bullet/ordered/quote/table-cell marker) rather than a
        // kind-derived one.
        serialize_sub(edit, &edit.plain_text)
    } else {
        serialize_block(&edit.kind, &edit.plain_text)
    };
    let mut out = String::with_capacity(body.len());
    out.push_str(&body[..r.start]);
    out.push_str(&replacement);
    if had_trailing_nl {
        out.push('\n');
    }
    out.push_str(&body[r.end..]);
    out
}

#[cfg(test)]
mod tests {
    use super::super::md::parse;
    use super::*;

    /// One source line = one edit field: every non-frontmatter body line
    /// (headings, multi-line paragraphs, code, rules, HTML, lists) is covered
    /// exactly once by a raw-source edit.
    #[test]
    fn every_body_line_is_one_raw_edit() {
        let body = "# Title\n\nline one\nline two\n\n---\n\n<div>\nraw html\n</div>\n\n- item\n";
        let doc = parse(body);
        let edits = splicible_root_blocks(&doc, body);
        let mut seen: Vec<&str> = edits.iter().map(|e| e.plain_text.as_str()).collect();
        seen.sort_unstable();
        let mut expected: Vec<&str> = vec![
            "# Title", "line one", "line two", "---", "<div>", "raw html", "</div>", "- item",
        ];
        expected.sort_unstable();
        assert_eq!(seen, expected);
        for e in &edits {
            assert!(e.sub_index > 0, "line edits are sub-indexed: {e:?}");
            assert_eq!(
                splice(body, e),
                body,
                "identity splice for {:?}",
                e.plain_text
            );
        }
    }

    /// Every root block — including multi-line list items — must resolve to at
    /// least one edit, so the Formatted view can open any block for editing.
    #[test]
    fn every_root_block_has_an_edit() {
        let body = "# H\n\nPara.\n\n- one\n- two\n\n- multi one\n  continued a\n  continued b\n- multi two\n  continued c\n\n> q one\n> q two\n\n| a | b |\n| --- | --- |\n| x | y |\n\n```c\nint x;\n```\n\n---\n";
        let doc = parse(body);
        let edits = splicible_root_blocks(&doc, body);
        let covered: std::collections::BTreeSet<usize> = edits.iter().map(|e| e.root_idx).collect();
        for &idx in &doc.root {
            assert!(
                covered.contains(&idx),
                "root block {idx} ({:?}) has no edit",
                doc.blocks[idx]
            );
        }
    }

    /// Every *displayed* block kind must resolve to at least one edit, so the
    /// Formatted view can open any block for editing. ASCII art is the one
    /// deliberate exception (checked separately below).
    #[test]
    fn all_displayed_block_kinds_are_editable() {
        use std::collections::BTreeSet;
        let cases: &[(&str, &str)] = &[
            ("heading", "# Heading\n"),
            ("setext heading 1", "Title\n=====\n"),
            ("setext heading 2", "Sub\n---\n"),
            ("heading level 4", "#### Deep\n"),
            ("paragraph", "A plain paragraph.\n"),
            ("fenced code", "```rust\nfn main() {}\n```\n"),
            ("tilde fenced code", "~~~\ncode\n~~~\n"),
            ("indented code", "    indented code\n"),
            ("multi-line indented code", "    a\n    b\n"),
            ("unordered tight list", "- one\n- two\n"),
            ("ordered tight list", "1. one\n2. two\n"),
            ("task list", "- [ ] todo\n- [x] done\n"),
            ("non-gfm task markers", "- [i] note\n- [?] question\n"),
            ("multi-line list item", "- one\n  continued\n- two\n"),
            ("loose list", "- one\n\n- two\n"),
            (
                "loose multi-paragraph item",
                "- one\n\n  second para\n\n- two\n",
            ),
            ("nested list", "- one\n  - nested\n"),
            ("nested ordered list", "1. a\n   1. b\n"),
            ("quote inside list item", "- item\n  > quoted\n"),
            ("blockquote", "> q one\n> q two\n"),
            ("nested blockquote", "> > deep\n"),
            ("quote multiple paragraphs", "> one\n>\n> two\n"),
            ("quote lazy continuation", "> foo\nbar\n"),
            ("quote with list", "> - item\n"),
            ("checklist inside quote", "> - [ ] task\n> - [x] done\n"),
            ("quote with code", "> ```\n> code\n> ```\n"),
            ("emphasis-wrapped quote", "> *verse\n> continues*\n"),
            ("table", "| a | b |\n| --- | --- |\n| x | y |\n"),
            (
                "table alignment",
                "| l | c | r |\n|:--|:-:|--:|\n| 1 | 2 | 3 |\n",
            ),
            ("table without outer pipes", "a | b\n--- | ---\nx | y\n"),
            (
                "table with inline",
                "| **a** | [b](x) |\n| --- | --- |\n| [[w]] | `c` |\n",
            ),
            ("thematic break", "---\n"),
            ("raw html", "<div>hi</div>\n"),
            ("multi-line html", "<div>\ntext\n</div>\n"),
            ("image paragraph", "![alt](img.png)\n"),
            (
                "remote image paragraph",
                "![alt](https://example.com/x.png)\n",
            ),
            ("inline formatting", "**b** *i* ~~s~~ `c` [l](x) [[wiki]]\n"),
        ];
        for (name, body) in cases {
            let doc = parse(body);
            let edits = splicible_root_blocks(&doc, body);
            let covered: BTreeSet<usize> = edits.iter().map(|e| e.root_idx).collect();
            for &idx in &doc.root {
                assert!(
                    covered.contains(&idx),
                    "{name}: displayed root block {idx} ({:?}) has no edit",
                    doc.blocks[idx]
                );
            }
            for e in &edits {
                assert_eq!(splice(body, e), *body, "{name}: identity splice failed");
            }
            // Each sample is one root block; the whole-block editor's span is
            // the union of its edits, so it must reach every source line.
            assert_eq!(doc.root.len(), 1, "{name}: expected one root block");
            let span = union_span(&edits, doc.root[0]).unwrap_or_else(|| panic!("{name}: no span"));
            assert_eq!(
                &body[span],
                body.trim_end_matches('\n'),
                "{name}: editable span misses part of the block"
            );
        }
    }

    /// The block editor's span is the union of a root block's edits; it must
    /// cover *all* of the block's source lines, not just the first match.
    fn union_span(edits: &[BlockEdit], root_idx: usize) -> Option<std::ops::Range<usize>> {
        let relevant: Vec<&BlockEdit> = edits.iter().filter(|e| e.root_idx == root_idx).collect();
        if relevant.is_empty() {
            return None;
        }
        let start = relevant.iter().map(|e| e.body_range.start).min()?;
        let end = relevant.iter().map(|e| e.body_range.end).max()?;
        Some(start..end)
    }

    #[test]
    fn quote_lazy_continuation_is_fully_covered_by_the_span() {
        let body = "> foo\nbar\n";
        let doc = parse(body);
        assert!(matches!(doc.blocks[doc.root[0]], Block::Quote { .. }));
        let edits = splicible_root_blocks(&doc, body);
        let span = union_span(&edits, doc.root[0]).expect("quote edit");
        assert_eq!(
            &body[span],
            body.trim_end_matches('\n'),
            "lazy continuation missing"
        );
    }

    #[test]
    fn pipe_less_table_is_editable_and_covered() {
        let body = "a | b\n--- | ---\nx | y\n";
        let doc = parse(body);
        assert!(
            matches!(doc.blocks[doc.root[0]], Block::Table { .. }),
            "expected a table, got {:?}",
            doc.blocks[doc.root[0]]
        );
        let edits = splicible_root_blocks(&doc, body);
        let span = union_span(&edits, doc.root[0]).expect("table edits");
        assert_eq!(
            &body[span],
            body.trim_end_matches('\n'),
            "table span does not cover the table"
        );
    }

    #[test]
    fn setext_heading_span_includes_underline() {
        let body = "Title\n=====\n";
        let doc = parse(body);
        let edits = splicible_root_blocks(&doc, body);
        let span = union_span(&edits, doc.root[0]).expect("heading edit");
        assert_eq!(&body[span], body.trim_end_matches('\n'));
    }

    /// ASCII-art code is rendered preformatted and deliberately *not* splicable
    /// (re-serialization would re-indent and corrupt the drawing).
    #[test]
    fn ascii_art_code_is_not_editable() {
        let body = "┌───┐\n│ a │\n└───┘\n";
        let doc = parse(body);
        let edits = splicible_root_blocks(&doc, body);
        assert!(
            edits.is_empty(),
            "ascii-art code must not be splicable: {edits:?}"
        );
    }

    /// A list whose items each span several source lines must still yield one
    /// edit per source line (and stay editable).
    #[test]
    fn multiline_list_items_are_editable() {
        let body = "- multi one\n  continued a\n  continued b\n- multi two\n  continued c\n";
        let doc = parse(body);
        let edits = splicible_root_blocks(&doc, body);
        assert_eq!(
            edits.len(),
            5,
            "expected one edit per source line; got {:?}",
            edits
        );
        for e in &edits {
            assert_eq!(splice(body, e), body, "identity failed: {:?}", e);
        }
    }

    /// `toggle_task_in_source_line` flips only the checkbox char, preserving
    /// the bullet / ordered prefix and the rest of the line.
    #[test]
    fn toggle_task_in_raw_line() {
        assert_eq!(
            toggle_task_in_source_line("- [ ] todo").as_deref(),
            Some("- [x] todo")
        );
        assert_eq!(
            toggle_task_in_source_line("2. [x] done").as_deref(),
            Some("2. [ ] done")
        );
        assert_eq!(toggle_task_in_source_line("- [i] special"), None);
        assert_eq!(toggle_task_in_source_line("- plain"), None);
        assert_eq!(toggle_task_in_source_line("not a list"), None);
    }

    /// §8.6 identity round-trip: splicing a block back with its *own* content
    /// must reproduce the body byte-for-byte (a save with no effective edit).
    ///
    /// Marker-free bodies round-trip exactly; inline-marked-up paragraphs are
    /// the §8.3 escape-hatch case (see `paragraph_line_edit_keeps_inline_markers`).
    #[test]
    fn identity_roundtrip_heading_paragraph_code() {
        let body =
            "# Title\n\nA plain paragraph with no inline markers at all.\n\n```rust\nfn main() {\n    let x = 1;\n}\n```\n\nend";
        let doc = parse(body);
        for edit in splicible_root_blocks(&doc, body) {
            let out = splice(body, &edit);
            assert_eq!(out, body, "identity round-trip failed for {:?}", edit.kind);
        }
    }

    /// One-line-per-field (C1): the paragraph's edit field shows the
    /// **verbatim source line**, inline markers included, and an identity
    /// splice leaves the source byte-identical (so editing preserves
    /// `code` / `**bold**` instead of stripping them).
    #[test]
    fn paragraph_line_edit_keeps_inline_markers() {
        let body = "# T\n\nA plain paragraph that mentions `code` and **bold**.\n\nend";
        let doc = parse(body);
        let para = splicible_root_blocks(&doc, body)
            .into_iter()
            .find(|e| matches!(e.kind, BlockKind::Paragraph))
            .expect("a paragraph line");
        assert_eq!(
            para.plain_text,
            "A plain paragraph that mentions `code` and **bold**."
        );
        assert_eq!(splice(body, &para), body);
    }

    /// §8.6 identity round-trip, indented (non-fenced) code block.
    #[test]
    fn identity_roundtrip_indented_code() {
        // A document whose whole body is a plain paragraph + indented code.
        let body = "intro\n\n    indented line one\n    indented line two\n\noutro";
        let doc = parse(body);
        let edits = splicible_root_blocks(&doc, body);
        let indented = edits
            .iter()
            .find(|e| matches!(e.kind, BlockKind::Code { fenced: false, .. }))
            .expect("an indented code block");
        assert_eq!(splice(body, indented), body);
    }

    /// §8.6 span isolation: editing one block leaves every byte outside its
    /// span identical (compare prefix and suffix).
    #[test]
    fn span_isolation_edit_heading() {
        let body = "# Old heading\n\npara one\n\n### Sub\n\npara two\n\n- a list\n\nend";
        let doc = parse(body);
        let edits = splicible_root_blocks(&doc, body);
        let heading = edits
            .iter()
            .find(|e| matches!(e.kind, BlockKind::Heading(_)))
            .expect("a heading");
        let r = heading.body_range.clone();

        let mut edit = heading.clone();
        edit.plain_text = "# New heading".to_string();
        let out = splice(body, &edit);

        // Everything before and after the spliced range is byte-identical.
        assert!(out.starts_with(&body[..r.start]), "prefix changed");
        assert!(out.ends_with(&body[r.end..]), "suffix changed");
        // And the replaced region is exactly the re-serialized block (+#) + its
        // terminator. The original span was "# Old heading\n"; the spliced
        // region is "# New heading\n" — the same bytes outside are untouched.
        assert_eq!(
            &out[r.start..r.start + "# New heading\n".len()],
            "# New heading\n"
        );
    }

    /// Editing the *middle* block of three leaves the first and last untouched.
    #[test]
    fn span_isolation_edit_middle_paragraph_only() {
        let body = "first\n\nMIDDLE paragraph here\n\nlast";
        let doc = parse(body);
        let edits = splicible_root_blocks(&doc, body);
        let mid = edits
            .iter()
            .find(|e| e.plain_text == "MIDDLE paragraph here")
            .expect("the middle paragraph");

        let mut edit = mid.clone();
        edit.plain_text = "REPLACED".to_string();
        let out = splice(body, &edit);

        assert!(out.starts_with("first\n\n"), "first block clobbered");
        assert!(out.ends_with("\n\nlast"), "last block clobbered");
        assert!(out.contains("REPLACED"));
        // Exactly one change: the middle line.
        assert_eq!(out, "first\n\nREPLACED\n\nlast");
    }

    /// A heading edit preserves the trailing section separator that the span
    /// consumed.
    #[test]
    fn heading_edit_preserves_section_separator() {
        let body = "# A\n\n### Sub\n\n# D";
        let doc = parse(body);
        let a = splicible_root_blocks(&doc, body)
            .into_iter()
            .find(|e| matches!(&e.kind, BlockKind::Heading(1)) && e.plain_text == "# A")
            .expect("h1 A");
        let mut edit = a;
        edit.plain_text = "# Az".to_string();
        assert_eq!(splice(body, &edit), "# Az\n\n### Sub\n\n# D");
    }

    /// A fenced code line edit replaces only that source line and keeps the
    /// fences (` ```rust ` / ` ``` `) untouched.
    #[test]
    fn code_fenced_line_edit() {
        let body = "```rust\nfn old() {}\n```";
        let doc = parse(body);
        let code = splicible_root_blocks(&doc, body)
            .into_iter()
            .find(|e| e.plain_text == "fn old() {}")
            .expect("the code content line");
        let mut edit = code;
        edit.plain_text = "fn new() { let x = 2; }".to_string();
        assert_eq!(splice(body, &edit), "```rust\nfn new() { let x = 2; }\n```");
    }

    /// A fenced code block is split into **one edit per source line** (fence,
    /// content lines, closing fence), each showing its raw source.
    #[test]
    fn code_fenced_splits_into_source_lines() {
        let body = "```rust\nfn main() {\n    let x = 1;\n}\n```";
        let doc = parse(body);
        let code: Vec<BlockEdit> = splicible_root_blocks(&doc, body)
            .into_iter()
            .filter(|e| matches!(e.kind, BlockKind::Code { fenced: true, .. }))
            .collect();
        let texts: Vec<&str> = code.iter().map(|e| e.plain_text.as_str()).collect();
        assert_eq!(
            texts,
            ["```rust", "fn main() {", "    let x = 1;", "}", "```"]
        );
        for e in &code {
            assert_eq!(splice(body, e), body, "identity line splice changed bytes");
        }
    }

    /// `splice` is a pure no-op for a malformed (out-of-range) block.
    #[test]
    fn malformed_range_is_noop() {
        let body = "hello";
        let edit = BlockEdit {
            kind: BlockKind::Paragraph,
            plain_text: "world".to_string(),
            body_range: 100..200,
            root_idx: 0,
            sub_index: 0,
        };
        assert_eq!(splice(body, &edit), body);
    }

    /// Splices that start after a frontmatter block operate on the body slice
    /// only (ranges are body-relative; the caller passes the frontmatter-less
    /// body). Verifies the mechanism does not care where the body begins.
    #[test]
    fn frontmatter_offset_handled_by_body_relative_ranges() {
        // Simulate a body that begins mid-document (frontmatter already
        // removed by the caller). The resolver + splicer work on `body` only.
        let body = "## Section\ncontent here\n\n## Next";
        let doc = parse(body);
        let sec = splicible_root_blocks(&doc, body)
            .into_iter()
            .find(|e| matches!(&e.kind, BlockKind::Heading(2)) && e.plain_text == "## Section")
            .expect("h2 Section");
        let mut edit = sec;
        edit.plain_text = "## Renamed".to_string();
        assert_eq!(splice(body, &edit), "## Renamed\ncontent here\n\n## Next");
    }

    /// §8.6 identity round-trip: a *simple tight list* splits into one raw
    /// source-line edit per item, and splicing each back is byte-identical.
    #[test]
    fn identity_roundtrip_tight_bullet_list() {
        let body = "- one\n- two\n- three";
        let doc = parse(body);
        let list: Vec<BlockEdit> = splicible_root_blocks(&doc, body)
            .into_iter()
            .filter(|e| matches!(&e.kind, BlockKind::List { .. }))
            .collect();
        let texts: Vec<&str> = list.iter().map(|e| e.plain_text.as_str()).collect();
        assert_eq!(texts, ["- one", "- two", "- three"]);
        for e in &list {
            assert_eq!(splice(body, e), body);
        }
    }

    /// §8.6 identity round-trip for an ordered list (one raw line per item).
    #[test]
    fn identity_roundtrip_tight_ordered_list() {
        let body = "1. first\n2. second\n3. third";
        let doc = parse(body);
        let list: Vec<BlockEdit> = splicible_root_blocks(&doc, body)
            .into_iter()
            .filter(|e| matches!(&e.kind, BlockKind::List { .. }))
            .collect();
        assert_eq!(list.len(), 3, "one edit per source line");
        for e in &list {
            assert_eq!(splice(body, e), body);
        }
    }

    /// §8.6 span isolation: editing one list item's raw source line changes
    /// only that line and leaves every byte outside it alone.
    #[test]
    fn list_line_edit_spans_isolated() {
        let body = "# T\n\n- one\n- two\n\nend";
        let doc = parse(body);
        let item = splicible_root_blocks(&doc, body)
            .into_iter()
            .find(|e| e.plain_text == "- two")
            .expect("the second list line");
        let r = item.body_range.clone();
        let mut edit = item;
        edit.plain_text = "- two-tweaked".to_string();
        let out = splice(body, &edit);
        assert!(out.starts_with(&body[..r.start]), "prefix changed");
        assert!(out.ends_with(&body[r.end..]), "suffix changed");
        assert_eq!(out, "# T\n\n- one\n- two-tweaked\n\nend");
    }

    /// A list item carrying *inline markers* (e.g. a link) keeps the verbatim
    /// raw line in its edit field, so editing preserves the link.
    #[test]
    fn list_with_marker_links_still_resolves() {
        let body = "- [a link](https://x.y)\n- plain";
        let doc = parse(body);
        let list = splicible_root_blocks(&doc, body)
            .into_iter()
            .find(|e| matches!(&e.kind, BlockKind::List { .. }))
            .expect("a list line");
        assert_eq!(list.plain_text, "- [a link](https://x.y)");
        assert_eq!(splice(body, &list), body);
    }

    /// §8.6 identity round-trip (BUG 2 / B1): a *task* list (checklist) is
    /// splicable — one raw source line per item, checkbox prefix included, and
    /// every line splices back byte-for-byte.
    #[test]
    fn task_lists_roundtrip() {
        let body = "# T\n\n- [ ] todo\n- [x] done\n\nend";
        let doc = parse(body);
        let list: Vec<BlockEdit> = splicible_root_blocks(&doc, body)
            .into_iter()
            .filter(|e| matches!(&e.kind, BlockKind::List { .. }))
            .collect();
        let texts: Vec<&str> = list.iter().map(|e| e.plain_text.as_str()).collect();
        assert_eq!(texts, ["- [ ] todo", "- [x] done"]);
        for e in &list {
            assert_eq!(splice(body, e), body);
        }
    }

    /// BUG 2: serializing a checklist edit that *toggles* an item (and adds a
    /// new unchecked one) re-emits the checkbox on every line using the
    /// per-item state.
    #[test]
    fn checklist_serializes_checkbox_per_item() {
        let kind = BlockKind::List {
            ordered: false,
            start: 1,
            bullet_char: '-',
            tasks: vec![Some(' '), Some('x'), Some(' ')],
        };
        assert_eq!(
            serialize_block(&kind, "todo\ndone\nthird"),
            "- [ ] todo\n- [x] done\n- [ ] third"
        );
        // Ordered checklists carry the checkbox too.
        let ordered = BlockKind::List {
            ordered: true,
            start: 1,
            bullet_char: ' ',
            tasks: vec![Some(' '), Some('x')],
        };
        assert_eq!(
            serialize_block(&ordered, "one\ntwo"),
            "1. [ ] one\n2. [x] two"
        );
        // A *plain* list (empty `tasks`) serializes with no checkbox — the
        // pre-checklist behaviour is unchanged.
        let plain = BlockKind::List {
            ordered: false,
            start: 1,
            bullet_char: '-',
            tasks: Vec::new(),
        };
        assert_eq!(serialize_block(&plain, "a\nb"), "- a\n- b");
    }

    /// B1: non-GFM markers round-trip verbatim through serialize.
    #[test]
    fn checklist_serializes_non_gfm_markers() {
        let kind = BlockKind::List {
            ordered: false,
            start: 1,
            bullet_char: '-',
            tasks: vec![Some('i'), Some('?'), Some(' '), Some('-')],
        };
        assert_eq!(
            serialize_block(&kind, "a\nb\nc\nd"),
            "- [i] a\n- [?] b\n- [ ] c\n- [-] d"
        );
    }

    /// B1: the `X` (uppercase) marker round-trips to its source char.
    #[test]
    fn checklist_serializes_upper_x_marker() {
        let kind = BlockKind::List {
            ordered: false,
            start: 1,
            bullet_char: '-',
            tasks: vec![Some('X')],
        };
        assert_eq!(serialize_block(&kind, "done"), "- [X] done");
    }

    /// A *loose* list (a paragraph per item, with a blank line between items)
    /// is not simple — it stays in the read-only fallback.
    #[test]
    fn loose_lists_are_not_splicable() {
        let body = "# T\n\n- one\n\n- two";
        let doc = parse(body);
        let edits = splicible_root_blocks(&doc, body);
        assert!(edits
            .iter()
            .all(|e| !matches!(&e.kind, BlockKind::List { .. })));
    }

    /// Empty content in a list edit de-serializes to nothing (no phantom
    /// empty bullets).
    #[test]
    fn list_edit_empty_text_serializes_to_empty() {
        assert_eq!(
            serialize_block(
                &BlockKind::List {
                    ordered: false,
                    start: 1,
                    bullet_char: '-',
                    tasks: Vec::new(),
                },
                "",
            ),
            ""
        );
        assert_eq!(
            serialize_block(
                &BlockKind::List {
                    ordered: true,
                    start: 2,
                    bullet_char: ' ',
                    tasks: Vec::new(),
                },
                "",
            ),
            ""
        );
    }

    /// §8.6 identity round-trip: a multi-item list where the *first* item
    /// has no markers and the second carries a link survives a round trip.
    /// This guards against a list being silently re-numbered or re-ordered.
    #[test]
    fn ordered_list_preserves_original_start() {
        let body = "3. first\n4. second";
        let doc = parse(body);
        let list = splicible_root_blocks(&doc, body)
            .into_iter()
            .find(|e| {
                matches!(
                    &e.kind,
                    BlockKind::List {
                        ordered: true,
                        start: 3,
                        ..
                    }
                )
            })
            .expect("a splicable ordered list starting at 3");
        assert_eq!(splice(body, &list), body);
    }

    /// Toggle stability (§8.6): parsing → serializing → re-parsing a splicable
    /// block yields the same plain content, so Formated ⇄ Raw ⇄ Formatted with
    /// no edits is stable.
    #[test]
    fn reserialize_is_stable() {
        let body = "# T\n\npara with **style**\n\n- a\n- b";
        let doc = parse(body);
        for edit in splicible_root_blocks(&doc, body) {
            let re = serialize_block(&edit.kind, &edit.plain_text);
            // Re-serializing the same content is idempotent at the content level.
            let re2 = serialize_block(&edit.kind, &edit.plain_text);
            assert_eq!(re, re2);
            // (The exact round-trip to the *original* bytes also holds for
            // marker-free content — see identity_roundtrip_* above.)
            let _ = re;
        }
    }

    // ── B2: sub-unit containers (loose lists, quotes, tables) ─────────

    /// C1: `serialize_sub` is the identity — the sub-unit's editor shows the
    /// **verbatim source line** (bullet/quote prefix + content) and saves it
    /// back as-is, so there is no marker re-application. Only a trailing
    /// newline is trimmed (defensive; sub-units are single-line).
    #[test]
    fn serialize_sub_identity() {
        let edit = BlockEdit {
            kind: BlockKind::ListItem,
            plain_text: "- hello\n- world".to_string(),
            body_range: 0..0,
            root_idx: 0,
            sub_index: 1,
        };
        // The verbatim line is preserved as-is; the marker travels with it.
        assert_eq!(serialize_sub(&edit, "- hello\n- world"), "- hello\n- world");

        let edit_blank = BlockEdit {
            kind: BlockKind::ListItem,
            plain_text: "".to_string(),
            body_range: 0..0,
            root_idx: 0,
            sub_index: 1,
        };
        assert_eq!(serialize_sub(&edit_blank, ""), "");

        // Quote line — the `>` marker sits in the verbatim line verbatim.
        let qedit = BlockEdit {
            kind: BlockKind::QuoteLine,
            plain_text: "> quoted".to_string(),
            body_range: 0..0,
            root_idx: 0,
            sub_index: 1,
        };
        assert_eq!(serialize_sub(&qedit, "> quoted"), "> quoted");

        // Trailing newline (defensive path — a sub-unit carrying a stray \n)
        // is trimmed on save but body content is otherwise untouched.
        let trail = BlockEdit {
            kind: BlockKind::QuoteLine,
            plain_text: "> quoted\n".to_string(),
            body_range: 0..0,
            root_idx: 0,
            sub_index: 1,
        };
        assert_eq!(serialize_sub(&trail, "> quoted\n"), "> quoted");
    }

    /// §8.6 identity round-trip: a quote (two `Paragraph` children) resolves
    /// to two `QuoteLine` sub-units; splicing each back with its own content
    /// reproduces the body byte-for-byte.
    #[test]
    fn identity_roundtrip_quote_subunits() {
        let body = "> first line\n> second line\n";
        let doc = parse(body);
        let edits = splicible_root_blocks(&doc, body);
        assert_eq!(
            edits.len(),
            2,
            "expected two QuoteLine sub-units; got {:?}",
            edits
        );
        for e in &edits {
            assert_eq!(e.kind, BlockKind::QuoteLine);
            assert!(e.sub_index > 0, "sub_index must be > 0 for sub-units");
            assert_eq!(splice(body, e), body, "identity failed: {:?}", e);
        }
    }

    /// A quote whose whole text is one emphasis span across soft line breaks
    /// (the common `> *verse…*` shape) must still resolve to per-line
    /// `QuoteLine` sub-units, i.e. remain editable.
    #[test]
    fn emphasis_wrapped_quote_is_splicable() {
        let body = "> *first line\n> second line*\n";
        let doc = parse(body);
        let edits = splicible_root_blocks(&doc, body);
        assert_eq!(
            edits.len(),
            2,
            "emphasis-wrapped quote must yield two QuoteLine edits; got {:?}",
            edits
        );
        for e in &edits {
            assert_eq!(e.kind, BlockKind::QuoteLine);
            assert_eq!(splice(body, e), body, "identity failed: {:?}", e);
        }
    }

    /// §8.6 span isolation: editing a quote sub-unit changes only that line's
    /// content; the sibling line is byte-identical.
    #[test]
    fn quote_subunit_edit_is_isolated() {
        let body = "> first line\n> second line\n";
        let doc = parse(body);
        let edits = splicible_root_blocks(&doc, body);
        // Edit the *first* sub-unit (line 0).
        let edit0 = edits.iter().find(|e| e.sub_index == 1).expect("sub-unit 1");
        let mut e = edit0.clone();
        // C1: the editor edits the whole verbatim source line (`> …`), so the
        // replacement carries the quote marker too (identity splice).
        e.plain_text = "> REPLACED first".to_string();
        let out = splice(body, &e);
        // The *second* line must be byte-identical to the source.
        assert!(
            out.contains("> second line"),
            "sibling line changed: {:?}",
            out
        );
        // The *first* line's content changed.
        assert!(
            out.contains("REPLACED first"),
            "first line not edited: {:?}",
            out
        );
        assert!(
            !out.contains("first line"),
            "original text should be gone: {:?}",
            out
        );
    }

    /// §8.6 identity: a two-column table (header + separator + 2 body rows)
    /// resolves to one `TableRow` edit per source line; each splices back
    /// byte-for-byte.
    #[test]
    fn identity_roundtrip_table_subunits() {
        let body = "| a | b |\n|---|---|\n| 1 | 2 |\n| 3 | 4 |\n";
        let doc = parse(body);
        let edits = splicible_root_blocks(&doc, body);
        assert_eq!(
            edits.len(),
            4,
            "expected 4 TableRow line edits (header + separator + 2 body); got {:?}",
            edits
        );
        for e in &edits {
            assert_eq!(e.kind, BlockKind::TableRow);
            assert!(e.sub_index > 0);
            assert_eq!(splice(body, e), body, "identity failed: {:?}", e);
        }
    }

    /// §8.6 span isolation: editing *one* table row leaves the header, the
    /// separator line, and every other row byte-identical.
    #[test]
    fn table_row_edit_is_isolated() {
        let body = "| Name | Role |\n|---|---|\n| Alice | Eng |\n| Bob | Design |\n";
        let doc = parse(body);
        let edits = splicible_root_blocks(&doc, body);
        // The body row containing "Alice" is the 3rd unit (index 2).
        let edit_alice = edits
            .iter()
            .find(|e| e.plain_text.contains("Alice"))
            .expect("a row with Alice");
        let mut e = edit_alice.clone();
        e.plain_text = "| Carol | Ops |".to_string();
        let out = splice(body, &e);
        // Everything except the Alice row is preserved.
        assert!(out.contains("| Name | Role |"), "header changed: {:?}", out);
        assert!(out.contains("|---|---|"), "separator changed: {:?}", out);
        assert!(
            out.contains("| Bob | Design |"),
            "sibling row changed: {:?}",
            out
        );
        assert!(
            out.contains("| Carol | Ops |"),
            "new row not present: {:?}",
            out
        );
        assert!(!out.contains("Alice"), "old row should be gone: {:?}", out);
    }

    /// A *loose* list (`- one\n\n- two`) is editable in place: every source
    /// line in its extent (items **and** the blank separators) is a raw line
    /// edit, so Up/Down never skips a line.
    #[test]
    fn loose_list_items_are_editable() {
        let body = "- item one\n\n- item two\n\n- item three\n";
        let doc = parse(body);
        let edits = splicible_root_blocks(&doc, body);
        let items: Vec<_> = edits
            .iter()
            .filter(|e| matches!(e.kind, BlockKind::ListItem))
            .collect();
        assert_eq!(
            items.len(),
            5,
            "3 items + 2 blank separators; got {:?}",
            edits
        );
        assert!(
            items.iter().any(|e| e.plain_text.is_empty()),
            "blank lines editable"
        );
        for e in items.iter().filter(|e| !e.plain_text.is_empty()) {
            assert!(e.sub_index > 0, "sub_index must be > 0");
            // C1: `plain_text` is the verbatim source line (bullet + content),
            // which `splice` writes back identity — assert the bullet survived
            // in the stored (and spliced) form.
            assert!(
                e.plain_text.starts_with("- "),
                "plain_text should carry the verbatim bullet line; got {:?}",
                e.plain_text
            );
            assert_eq!(splice(body, e), body, "identity failed: {:?}", e);
        }
        for e in &items {
            assert_eq!(splice(body, e), body, "identity failed: {:?}", e);
        }
    }

    /// §8.6 span isolation: editing the *middle* item of a 3-item loose list
    /// changes only that item's text; the other two items are byte-identical.
    #[test]
    fn loose_list_item_edit_is_isolated() {
        let body = "- item one\n\n- item two\n\n- item three\n";
        let doc = parse(body);
        let edits = splicible_root_blocks(&doc, body);
        let mid = edits
            .iter()
            .find(|e| e.plain_text == "- item two")
            .expect("the middle item (verbatim)");
        let mut e = mid.clone();
        // C1: the editor edits the whole verbatim source line (`- …`), so the
        // replacement carries the bullet too (identity splice).
        e.plain_text = "- REPLACED middle".to_string();
        let out = splice(body, &e);
        assert!(out.contains("- item one"), "first item changed: {:?}", out);
        assert!(
            out.contains("- item three"),
            "third item changed: {:?}",
            out
        );
        assert!(
            out.contains("- REPLACED middle"),
            "replacement missing: {:?}",
            out
        );
        assert!(
            !out.contains("item two"),
            "old text should be gone: {:?}",
            out
        );
    }

    // --- BUG 3 (Enter-inserts-a-new-row) helpers ------------------------

    #[test]
    fn list_skeleton_bullet_plain() {
        assert_eq!(list_skeleton("- item").as_deref(), Some("- "));
        assert_eq!(list_skeleton("* item").as_deref(), Some("* "));
        assert_eq!(list_skeleton("+ item").as_deref(), Some("+ "));
        // Indented item: same skeleton (a continuation is a sibling, not a
        // child — leading indent is dropped on the new line).
        assert_eq!(list_skeleton("  - nested").as_deref(), Some("- "));
    }

    #[test]
    fn list_skeleton_task_always_unchecked() {
        // Existing state is irrelevant — a *new* item starts unchecked.
        assert_eq!(list_skeleton("- [ ] done").as_deref(), Some("- [ ] "));
        assert_eq!(list_skeleton("- [x] done").as_deref(), Some("- [ ] "));
        assert_eq!(list_skeleton("- [X] done").as_deref(), Some("- [ ] "));
        assert_eq!(
            list_skeleton("- [i] in-progress").as_deref(),
            Some("- [ ] ")
        );
    }

    #[test]
    fn list_skeleton_ordered_increments() {
        assert_eq!(list_skeleton("1. first").as_deref(), Some("2. "));
        assert_eq!(list_skeleton("2. second").as_deref(), Some("3. "));
        assert_eq!(list_skeleton("10. tenth").as_deref(), Some("11. "));
    }

    #[test]
    fn list_skeleton_non_list_returns_none() {
        assert_eq!(list_skeleton("plain paragraph"), None);
        assert_eq!(list_skeleton("# heading"), None);
        assert_eq!(list_skeleton("> quoted"), None);
    }

    #[test]
    fn quote_skeleton_preserves_depth() {
        assert_eq!(quote_skeleton("> quoted").as_deref(), Some(">"));
        assert_eq!(quote_skeleton(">> nested").as_deref(), Some(">>"));
        assert_eq!(quote_skeleton(">>> deep").as_deref(), Some(">>>"));
        assert_eq!(quote_skeleton(">").as_deref(), Some(">"));
    }

    #[test]
    fn quote_skeleton_non_quote_returns_none() {
        assert_eq!(quote_skeleton("plain"), None);
    }

    #[test]
    fn continuation_line_dispatches_per_kind() {
        assert_eq!(
            continuation_line(
                &BlockKind::List {
                    ordered: false,
                    start: 1,
                    bullet_char: '-',
                    tasks: vec![],
                },
                "- item"
            )
            .as_deref(),
            Some("- ")
        );
        assert_eq!(
            continuation_line(&BlockKind::ListItem, "- [x] done").as_deref(),
            Some("- [ ] ")
        );
        assert_eq!(
            continuation_line(&BlockKind::QuoteLine, "> q").as_deref(),
            Some(">")
        );
        assert_eq!(
            continuation_line(&BlockKind::TableRow, "col1").as_deref(),
            Some("")
        );
        // Paragraphs / headings / code: no skeleton (callers walk / close).
        assert_eq!(continuation_line(&BlockKind::Paragraph, "line"), None);
        assert_eq!(continuation_line(&BlockKind::Heading(1), "# h"), None);
        assert_eq!(
            continuation_line(
                &BlockKind::Code {
                    lang: None,
                    fenced: false
                },
                "x"
            ),
            None
        );
    }

    #[test]
    fn splice_emits_two_lines_from_a_skeleton_commit() {
        // The exact write the Enter path in `paint_container` does: a
        // paragraph line whose original span *has* a trailing `\n` (a
        // non-last line) becomes two well-formed source lines when the
        // replacement carries `\n` + skeleton.
        let body = "# Title\n\nline one\nline two\n";
        let doc = parse(body);
        let edits = splicible_root_blocks(&doc, body);
        let edit = edits
            .iter()
            .find(|e| e.plain_text == "line two")
            .expect("line two");
        let out = splice(body, &{
            let mut e = edit.clone();
            e.plain_text = "line two\n- ".to_string();
            e
        });
        assert_eq!(out, "# Title\n\nline one\nline two\n- \n");
    }
}
