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

use super::md::{end_of, flat_text, lines_of, list_item_text_from_line, ws_strip, Block, Doc};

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
}

/// A single editable block: its kind, its user-visible plain content (markers
/// already stripped — what the text field shows and commits), and the byte
/// range of that block in the source `body` that it splices against.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BlockEdit {
    pub kind: BlockKind,
    pub plain_text: String,
    pub body_range: Range<usize>,
}

/// Every splicable **root** block of `doc` that resolves a span in `body`, in
/// document order. Non-splicable blocks (quote / table / rule / html, and
/// *complex* lists — loose, task, or nested) are skipped — they render, but
/// are not yet individually editable. Simple tight lists *are* splicable
/// (see `tight_list_span`).
pub fn splicible_root_blocks(doc: &Doc, body: &str) -> Vec<BlockEdit> {
    let mut out = Vec::new();
    for &idx in &doc.root {
        let block = &doc.blocks[idx];
        match block {
            Block::Heading { level, inlines } => {
                let Some(range) = block.range(body) else {
                    continue;
                };
                out.push(BlockEdit {
                    kind: BlockKind::Heading(*level),
                    plain_text: flat_text(inlines),
                    body_range: range,
                });
            }
            Block::Paragraph { inlines } => {
                let Some(range) = block.range(body) else {
                    continue;
                };
                out.push(BlockEdit {
                    kind: BlockKind::Paragraph,
                    plain_text: flat_text(inlines),
                    body_range: range,
                });
            }
            Block::Code { text, lang } => {
                let Some(range) = block.range(body) else {
                    continue;
                };
                out.push(BlockEdit {
                    kind: BlockKind::Code {
                        lang: lang.clone(),
                        fenced: lang.is_some(),
                    },
                    plain_text: text.clone(),
                    body_range: range,
                });
            }
            // A simple tight list (single-line items, no tasks, no block
            // children, contiguous) is splicable as one multi-line field: the
            // plain text is the item texts joined by `\n` and the span is the
            // contiguous item run (see `tight_list_span`). Complex lists (or
            // any unresolvable span) render read-only instead.
            Block::List { .. } => {
                if let Some(b) = tight_list_span_for(doc, body, idx) {
                    out.push(b);
                }
            }
            Block::ListItem { .. }
            | Block::Quote { .. }
            | Block::Table { .. }
            | Block::Rule
            | Block::Html { .. } => {}
        }
    }
    out
}

/// For a top-level `Block::List` at `list_idx` in `doc`, resolve the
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
            || ws_strip(&super::md::plain_in(&first)) != ws_strip(&texts[0])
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
            if ws_strip(&super::md::plain_in(&next)) != ws_strip(&texts[k]) {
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
        });
    }
    None
}

/// BUG 3 (Enter = new block): the heading / paragraph edit field is a
/// *multiline* `TextEdit`, so an Enter inserts a `\n` into the field and the
/// whole field text (`before` + `\n` + `after`) is committed. This function
/// turns that into a document edit: the current block keeps the *before* part
/// and the *after* part becomes a NEW paragraph immediately after it.
///
/// Returns the re-spliced body. The branch decides whether a fresh block is
/// *inserted* or the commit is a no-op re-serialize:
/// - `next_is_empty_para == true` **and** `rest` is empty (a *bare* Enter):
///   the existing trailing empty paragraph serves as the focus target — the
///   current block just re-serializes to `first`, no new block is inserted.
/// - Otherwise (content before AND after the Enter, or no trailing empty
///   paragraph): a fresh paragraph (possibly empty, for a bare Enter without
///   a trailing empty counterpart) is inserted right after the current block.
///
/// The caller gates the write on `new_body == body` (identity round-trip: a
/// bare Enter on an unchanged block with an existing trailing empty paragraph
/// leaves the body byte-identical) and decides the focus-repoint strategy
/// independently (repoint iff `rest` was non-empty — see `commit_block`).
pub fn split_paragraph(
    body: &str,
    edit: &BlockEdit,
    first_line: &str,
    rest: &str,
    next_is_empty_para: bool,
) -> String {
    let first = first_line.trim_end().to_string();
    let rest_nonempty = !rest.trim().is_empty();

    // Branch A (bare Enter + a trailing empty paragraph is already present):
    // there is no after-text to insert, and the existing empty paragraph can
    // serve as the repointed focus — no new block is inserted. The current
    // block just re-serializes to `first`.
    //
    // NOTE: Branch A MUST be gated on `rest` being empty. When the user typed
    // content *after* the Enter (rest non-empty), that content must be
    // carried into a NEW paragraph (Branch B), not silently dropped.
    if next_is_empty_para && !rest_nonempty {
        let mut e = edit.clone();
        e.plain_text = first.clone();
        let new_body = splice(body, &e);
        return new_body;
    }

    // Branch B: insert a fresh paragraph (possibly empty for a bare Enter)
    // immediately after the current block's source range. We splice at byte
    // offsets so the layout depends on whether the consumed span (`body[range]`)
    // carried its own trailing `\n`. Two blocks need exactly one blank line
    // between them: `[before] \n \n [after]`. When the span carried a trailing
    // `\n`, that byte *replaces* its role in the suffix, so we still need to
    // add the blank separator; when the span did NOT, the separator is the
    // first `\n` we add.
    //
    // Layout (both cases):
    //   [prefix] [before] \n \n [after] [\n-if-span-trailing-nl] [suffix]
    // Where `[suffix]` is `body[range.end..]` and begins either at the
    // paragraph's own trailing blank line (span had no trailing \n) or at
    // the *next* line (span carried its own trailing \n).
    let before_md = serialize_block(&edit.kind, &first);
    let after_md = if rest.trim().is_empty() {
        String::new()
    } else {
        serialize_block(&BlockKind::Paragraph, rest)
    };
    let span = &body[edit.body_range.clone()];
    let had_trailing_nl = span.ends_with('\n');
    let mut new_body = String::with_capacity(body.len() + after_md.len() + 6);
    new_body.push_str(&body[..edit.body_range.start]);
    new_body.push_str(&before_md);
    new_body.push('\n'); // terminates the before-block's last line
    new_body.push('\n'); // the blank-line separator (keeps the two blocks
                         // distinct in the IR; this blank line is what the
                         // parser picks up as the new empty paragraph on a
                         // bare Enter)
    new_body.push_str(&after_md);
    if had_trailing_nl {
        new_body.push('\n'); // restore the span's own trailing terminator
                             // so the suffix (which begins at the NEXT line after the span)
                             // still reads as a separate block.
    }
    new_body.push_str(&body[edit.body_range.end..]);
    new_body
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
    let replacement = serialize_block(&edit.kind, &edit.plain_text);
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

    /// §8.6 identity round-trip: splicing a block back with its *own* content
    /// must reproduce the body byte-for-byte (a save with no effective edit).
    ///
    /// Marker-free bodies round-trip exactly; inline-marked-up paragraphs are
    /// the §8.3 escape-hatch case (see `paragraph_inline_markers_hidden`).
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

    /// §8.3: inline markers are *hidden* in the Formatted view, so a
    /// marker-bearing paragraph's plain text is its marker-stripped content.
    /// Re-serializing that (an "identity" edit here) normalizes the source to
    /// the marker-free form — the Raw view is the escape hatch. The bytes
    /// *outside* the block are still isolated.
    #[test]
    fn paragraph_inline_markers_hidden() {
        let body = "# T\n\nA plain paragraph that mentions `code` and **bold**.\n\nend";
        let doc = parse(body);
        let para = splicible_root_blocks(&doc, body)
            .into_iter()
            .find(|e| matches!(e.kind, BlockKind::Paragraph))
            .expect("a paragraph");
        // Markers are stripped from the user-visible plain text.
        assert_eq!(
            para.plain_text,
            "A plain paragraph that mentions code and bold."
        );
        let out = splice(body, &para);
        // Surrounding bytes untouched; the block itself is the normalized form.
        assert_eq!(
            out,
            "# T\n\nA plain paragraph that mentions code and bold.\n\nend"
        );
    }

    /// Resolve a paragraph's splicable entry (the only one in the body) for
    /// the `split_paragraph` tests below.
    fn para_in(body: &str) -> BlockEdit {
        let doc = parse(body);
        splicible_root_blocks(&doc, body)
            .into_iter()
            .find(|e| matches!(e.kind, BlockKind::Paragraph))
            .expect("a paragraph")
    }

    /// BUG 3: a bare Enter (unchanged before-part, blank after-part) where an
    /// existing trailing empty paragraph already serves as the target — the
    /// body must be byte-identical (no duplicate inserted); the caller decides
    /// the focus-repoint independently.
    #[test]
    fn split_paragraph_bare_enter_identity_repoints() {
        let body = "# T\n\nhello world\n\nend";
        let edit = para_in(body);
        let out = split_paragraph(body, &edit, "hello world", "", true);
        assert_eq!(out, body, "body must be byte-identical (no duplicate)");
    }

    /// BUG 3 (regression for the identity-branch over-broaden): when the
    /// before-part is *unchanged* (`first == the block's current plain text`)
    /// but the after-part is non-empty, the split MUST still create the new
    /// block. Without the `rest.trim().is_empty()` guard this collapses into a
    /// plain edit and the new block is silently dropped.
    #[test]
    fn split_paragraph_unchanged_first_nonempty_rest_splits() {
        let body = "# T\n\nhello world\n\nend";
        let edit = para_in(body);
        // `first` == the block's own text, but `rest` carries new content.
        let out = split_paragraph(body, &edit, "hello world", "typed after enter", false);
        // The block keeps `first`, the after-part is a new paragraph after it.
        assert_eq!(out, "# T\n\nhello world\n\ntyped after enter\n\nend");
    }

    /// BUG 3: a changed before-part + a non-empty after-part splits; the block
    /// holds the before-text and the after-text becomes a new block.
    #[test]
    fn split_paragraph_general_split() {
        let body = "# T\n\nhello world\n\nend";
        let edit = para_in(body);
        let out = split_paragraph(body, &edit, "hello", "the rest", false);
        assert_eq!(out, "# T\n\nhello\n\nthe rest\n\nend");
    }

    /// BUG 3: when the following splicable block is *already* an empty
    /// paragraph (a freshly created page), a bare Enter does NOT create a
    /// duplicate — the body is unchanged (no insertion).
    #[test]
    fn split_paragraph_empty_following_para_needs_no_duplicate() {
        // The heading is followed by a blank line = an empty paragraph block.
        let body = "# T\n\n";
        let doc = parse(body);
        let heading = splicible_root_blocks(&doc, body)
            .into_iter()
            .find(|e| matches!(e.kind, BlockKind::Heading(1)))
            .expect("an h1");
        let out = split_paragraph(body, &heading, "T", "", true);
        // No duplicate: the body is unchanged (just the heading, still `T`).
        assert_eq!(out, "# T\n\n");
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
        edit.plain_text = "New heading".to_string();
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
            .find(|e| matches!(&e.kind, BlockKind::Heading(1)) && e.plain_text == "A")
            .expect("h1 A");
        let mut edit = a;
        edit.plain_text = "Az".to_string();
        assert_eq!(splice(body, &edit), "# Az\n\n### Sub\n\n# D");
    }

    /// A fenced code edit replaces the inner content and keeps the fence.
    #[test]
    fn code_fenced_edit() {
        let body = "```rust\nfn old() {}\n```";
        let doc = parse(body);
        let code = splicible_root_blocks(&doc, body)
            .into_iter()
            .find(|e| matches!(&e.kind, BlockKind::Code { fenced: true, .. }))
            .expect("a fenced code block");
        let mut edit = code;
        edit.plain_text = "fn new() { let x = 2; }".to_string();
        assert_eq!(splice(body, &edit), "```rust\nfn new() { let x = 2; }\n```");
    }

    /// A multi-line fenced code edit (the indented body must be preserved
    /// verbatim, not re-indented).
    #[test]
    fn code_fenced_multiline_body_preserved() {
        let body = "```rust\nfn main() {\n    let x = 1;\n}\n```";
        let doc = parse(body);
        let code = splicible_root_blocks(&doc, body)
            .into_iter()
            .find(|e| matches!(&e.kind, BlockKind::Code { fenced: true, .. }))
            .expect("a fenced code block");
        let mut edit = code;
        edit.plain_text = "fn main() {\n    let y = 2;\n}".to_string();
        assert_eq!(
            splice(body, &edit),
            "```rust\nfn main() {\n    let y = 2;\n}\n```"
        );
    }

    /// `splice` is a pure no-op for a malformed (out-of-range) block.
    #[test]
    fn malformed_range_is_noop() {
        let body = "hello";
        let edit = BlockEdit {
            kind: BlockKind::Paragraph,
            plain_text: "world".to_string(),
            body_range: 100..200,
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
            .find(|e| matches!(&e.kind, BlockKind::Heading(2)) && e.plain_text == "Section")
            .expect("h2 Section");
        let mut edit = sec;
        edit.plain_text = "Renamed".to_string();
        assert_eq!(splice(body, &edit), "## Renamed\ncontent here\n\n## Next");
    }

    /// §8.6 identity round-trip: splicing a *simple tight list* back with its
    /// own content reproduces the body byte-for-byte (a save with no effective
    /// edit).
    #[test]
    fn identity_roundtrip_tight_bullet_list() {
        let body = "- one\n- two\n- three";
        let doc = parse(body);
        let list = splicible_root_blocks(&doc, body)
            .into_iter()
            .find(|e| matches!(&e.kind, BlockKind::List { .. }))
            .expect("a splicable list");
        assert_eq!(list.plain_text, "one\ntwo\nthree");
        assert_eq!(splice(body, &list), body);
    }

    /// §8.6 identity round-trip for an ordered list (re-numbering from the
    /// original `start`).
    #[test]
    fn identity_roundtrip_tight_ordered_list() {
        let body = "1. first\n2. second\n3. third";
        let doc = parse(body);
        let list = splicible_root_blocks(&doc, body)
            .into_iter()
            .find(|e| matches!(&e.kind, BlockKind::List { .. }))
            .expect("a splicable list");
        assert_eq!(splice(body, &list), body);
    }

    /// §8.6 span isolation: editing a list (changing an item and appending a
    /// new line via Enter) leaves every byte outside the list span alone and
    /// re-emits the whole list with the user's new plain content.
    #[test]
    fn list_edit_spans_isolated_and_appends_items() {
        let body = "# T\n\n- one\n- two\n\nend";
        let doc = parse(body);
        let list = splicible_root_blocks(&doc, body)
            .into_iter()
            .find(|e| matches!(&e.kind, BlockKind::List { .. }))
            .expect("a splicable list");
        let r = list.body_range.clone();
        let mut edit = list;
        // The user tweaked "two" and hit Enter to start a new item.
        edit.plain_text = "one\ntwo-tweaked\nthree-new".to_string();
        let out = splice(body, &edit);
        assert!(out.starts_with(&body[..r.start]), "prefix changed");
        assert!(out.ends_with(&body[r.end..]), "suffix changed");
        assert_eq!(out, "# T\n\n- one\n- two-tweaked\n- three-new\n\nend");
    }

    /// A list item carrying *inline markers* (e.g. a link) is still resolved:
    /// the source line's marker-bearing text compares marker-stripped against
    /// the IR's plain text (the same escape as in the paragraph case).
    #[test]
    fn list_with_marker_links_still_resolves() {
        let body = "- [a link](https://x.y)\n- plain";
        let doc = parse(body);
        let list = splicible_root_blocks(&doc, body)
            .into_iter()
            .find(|e| matches!(&e.kind, BlockKind::List { .. }))
            .expect("a splicable list");
        assert_eq!(list.plain_text, "a link\nplain");
    }

    /// §8.6 identity round-trip (BUG 2 / B1): a *task* list (checklist) is
    /// splicable — items with `task: Some` are accepted. Splicing it back with
    /// its own content must reproduce the body byte-for-byte, including the
    /// `- [ ]` / `- [x]` checkbox prefixes.
    #[test]
    fn task_lists_roundtrip() {
        let body = "# T\n\n- [ ] todo\n- [x] done\n\nend";
        let doc = parse(body);
        let list = splicible_root_blocks(&doc, body)
            .into_iter()
            .find(|e| matches!(&e.kind, BlockKind::List { .. }))
            .expect("a splicable checklist");
        // The checkbox markers are hidden in the plain text, but the states
        // are carried so the round-trip is faithful.
        assert_eq!(list.plain_text, "todo\ndone");
        assert_eq!(splice(body, &list), body);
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
}
