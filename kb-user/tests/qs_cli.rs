//! End-to-end tests for `kb quick-search` / `kb qs` (the §v3 section-search
//! surface). Drives the real `kb` binary as a subprocess over a throwaway
//! root + DB and pins the *shell* contract: the single / ambiguous / empty
//! result shapes, `--force` top-1, and the `--json` envelope. The pure SQL
//! path (`section_search_sql` → live `sections` FTS read) is otherwise
//! untested — these tests exercise it for real against `add` → `qs`.
//!
//! A key regression here is the "nothing in the DB" case the user hit: a
//! live database whose `pages` rows predate the `sections` table returns
//! nothing from `qs`. That is fixed by the `backfill_sections` step in
//! `Db::migrate`; these tests prove `add` (which indexes with section rows)
//! and every subsequent `qs` hit the index.

use std::path::PathBuf;
use std::process::Command;

fn kb() -> Command {
    Command::new(
        std::env::var("CARGO_BIN_EXE_kb").expect("CARGO_BIN_EXE_kb unset — run under cargo test"),
    )
}

/// Throwaway root + throwaway DB (independent of the user's `~/.local/...`
/// DB), mirroring the `T6` harness in `section_cli.rs`. `--db` is a global
/// flag, so it is prepended before the subcommand + its flags.
struct Qs {
    root: PathBuf,
    db: PathBuf,
}
impl Qs {
    fn new(tag: &str) -> Self {
        let base =
            std::env::temp_dir().join(format!("kb_qs_{pid}_{tag}", pid = std::process::id()));
        let root = base.join("root");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let db = base.join("kb.db");
        let _ = std::fs::remove_file(&db);
        Qs { root, db }
    }
    /// Run `kb --db <db> <args…>` and return `(code, stdout, stderr)`.
    fn run(&self, args: &[&str]) -> (i32, String, String) {
        let db = self.db.to_string_lossy().into_owned();
        let mut cmd = kb();
        cmd.arg(format!("--db={db}"));
        for x in args {
            cmd.arg(x);
        }
        let out = cmd.output().expect("failed to run kb");
        (
            out.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    }
    /// Write a `type: note` page at `rel` whose body is `# <title>` + `body`.
    fn page(&self, rel: &str, title: &str, body: &str) {
        let content = format!("---\ntype: note\ntitle: {title}\n---\n{body}");
        std::fs::write(self.root.join(rel), content).unwrap();
    }
    /// Register `root` (indexes whatever pages are present).
    fn add(&self) -> (i32, String, String) {
        self.run(&["add", self.root.to_str().unwrap()])
    }
}
impl Drop for Qs {
    fn drop(&mut self) {
        if let Some(parent) = self.root.parent() {
            let _ = std::fs::remove_dir_all(parent);
        }
    }
}

// ---------------------------------------------------------------------------
// `qs` — the search-verb surface (add → qs)
// ---------------------------------------------------------------------------

#[test]
fn qs_single_hit_returns_section_body() {
    let s = Qs::new("single");
    // Stage 1 (`kb search`) matches the page by its INDEXED FIELDS
    // (title / description / body / frontmatter_text). Only one page
    // in this DB carries the residual word `zygote`, so stage-1 produces
    // a single page, and stage-2 falls back to its title section → single.
    s.page("one.md", "One", "# One\nthe zygote divides\n");
    s.page("two.md", "Two", "# Two\nnothing relevant here\n");
    let (code, _o, err) = s.add();
    assert_eq!(code, 0, "add: {err}");

    let (code, out, err) = s.run(&["qs", "zygote", "divides"]);
    assert_eq!(code, 0, "qs single: {err}");
    // single shape: the (title-)section's own_body, verbatim, no "ambiguous".
    assert!(
        out.contains("zygote divides"),
        "single must return the section body: {out:?}"
    );
    // a two-line body → no narrowing list.
    assert!(
        !out.contains("ambiguous"),
        "a single match must not be the ambiguous list: {out:?}"
    );
    assert!(
        out.lines().count() <= 4,
        "single is terse (body only), got: {out:?}"
    );
}

#[test]
fn qs_ambiguous_returns_narrowing_list_and_force_takes_top1() {
    let s = Qs::new("amb");
    // The same token (zygote) in two sections on two pages → ambiguous.
    s.page("a.md", "A", "# A\nzygote alpha\n");
    s.page("b.md", "B", "# B\nzygote beta\n");
    let (code, _o, err) = s.add();
    assert_eq!(code, 0, "add: {err}");

    let (code, out, err) = s.run(&["qs", "zygote"]);
    assert_eq!(code, 0, "qs ambiguous: {err}");
    assert!(
        out.contains("ambiguous"),
        "a multi-token match is the narrowing list: {out:?}"
    );
    // the hint tells the user how to force a top-1.
    assert!(
        out.contains("--force"),
        "ambiguous list must hint --force: {out:?}"
    );

    // `--force` collapses to the top-1 body (no "ambiguous" marker).
    let (code, out_f, err_f) = s.run(&["qs", "zygote", "--force"]);
    assert_eq!(code, 0, "qs --force: {err_f}");
    assert!(
        !out_f.contains("ambiguous"),
        "--force must take the top-1, not the list: {out_f:?}"
    );
    // the top-1 body is one of the two (alpha or beta) zygote lines.
    assert!(
        out_f.contains("zygote") && !out_f.is_empty(),
        "--force returns a body: {out_f:?}"
    );
}

#[test]
fn qs_empty_result_is_exit_0_with_empty_message() {
    let s = Qs::new("empty");
    s.page("one.md", "One", "# One\nsome body\n");
    let (code, _o, err) = s.add();
    assert_eq!(code, 0, "add: {err}");

    let (code, out, err) = s.run(&["qs", "zzznotthere"]);
    assert_eq!(
        code, 0,
        "an empty qs result is a *clean* empty, not an error (err: {err})"
    );
    assert!(
        out.contains("no section matched") || out.contains("empty"),
        "empty must be signalled clearly: {out:?}"
    );
}

#[test]
fn qs_json_is_a_wellformed_envelope() {
    let s = Qs::new("json");
    s.page("one.md", "One", "# One\nthe zygote divides\n");
    let (code, _o, err) = s.add();
    assert_eq!(code, 0, "add: {err}");

    let (code, out, err) = s.run(&["qs", "--json", "zygote", "divides"]);
    assert_eq!(code, 0, "qs --json: {err}");
    let out = out.trim();
    assert!(
        out.starts_with('{') && out.ends_with('}'),
        "a single JSON object on stdout: {out:?}"
    );
    // envelope fields, regardless of single/ambiguous.
    for k in ["\"status\":", "\"query\":"] {
        assert!(out.contains(k), "missing {k} in: {out}");
    }
    // single → the match is present.
    assert!(
        out.contains("\"match\": {") || out.contains("\"match\":{"),
        "a single match must populate 'match': {out}"
    );
    assert!(
        out.contains("\"own_body\":"),
        "match must carry own_body: {out}"
    );
    assert!(
        out.contains("zygote"),
        "the matched body echoes the query token: {out}"
    );
}

#[test]
fn qs_rejects_a_nonsense_query_but_succeeds_on_a_known_one() {
    // Guard against a regression where *any* qs query errors (the original
    // "kb qs doesn't find anything / nothing in DB" report). A known token
    // must hit; an unknown one must be a clean empty (exit 0), not an I/O
    // error (exit 1 / non-zero).
    let s = Qs::new("known");
    s.page("one.md", "One", "# One\nquokka reference\n");
    let (code, _o, err) = s.add();
    assert_eq!(code, 0, "add: {err}");

    let (code, out, err) = s.run(&["qs", "quokka"]);
    assert_eq!(code, 0, "known token must succeed: {err}");
    assert!(out.contains("quokka"), "matched body: {out:?}");

    let (code, _o2, err2) = s.run(&["qs", "nonsense-word"]);
    assert_eq!(code, 0, "unknown token is a clean empty, exit 0: {err2}");
}

/// The qs page-identity fields use the **canonical** names shared by
/// `search`, `tag`, `browse`, and `resolve` (`uuid` / `uuid_short` / `id` /
/// `title`) — *not* `qs`-specific variants (`page_uuid` / `page_uuid_short` /
/// `page_display_id` / `page_title`). An agent that reads one `kb` surface
/// must be able to read every other: a single, uniform vocabulary.
///
/// This pins both directions for **both** the `match` shape (single) and the
/// `candidates` shape (ambiguous), and also that `own_hash` (index-time etag
/// material) is deliberately NOT surfaced in the match object — an
/// `if_unchanged` etag must come from `kb show`, not from qs.
/// Assert that canonical identity names are present (in both the spaced
/// `render()` form — used by the `match` object — and the no-space
/// `render_compact()` form — used by `candidates` entries), and that the
/// legacy `page_*` / `own_hash` family is absent in both forms.
fn assert_canonical_uuid_shape(out: &str) {
    // Each canonical key must appear in at least one of the two render styles.
    for k in ["uuid", "uuid_short", "id", "title"] {
        let spaced = format!("\"{k}\": ");
        let compact = format!("\"{k}\":");
        assert!(
            out.contains(&spaced) || out.contains(&compact),
            "qs JSON must emit the canonical key {k:?} (matching \
             search/tag/browse/resolve); got: {out}"
        );
    }
    // The legacy family must be absent in BOTH render styles.
    for k in [
        "page_uuid",
        "page_uuid_short",
        "page_display_id",
        "page_title",
        "own_hash",
    ] {
        let spaced = format!("\"{k}\": ");
        let compact = format!("\"{k}\":");
        assert!(
            !out.contains(&spaced) && !out.contains(&compact),
            "qs JSON must NOT emit the legacy / qs-specific key {k:?}; got: {out}"
        );
    }
}

#[test]
fn qs_json_single_match_uses_canonical_page_identity_names() {
    let s = Qs::new("identity_single");
    s.page("one.md", "One", "# One\nthe quokka burrows\n");
    let (code, _o, err) = s.add();
    assert_eq!(code, 0, "add: {err}");

    let (code, out, err) = s.run(&["qs", "--json", "quokka"]);
    assert_eq!(code, 0, "qs --json: {err}");
    assert!(
        out.contains("\"match\": {") || out.contains("\"match\":{"),
        "single-hit JSON must populate 'match': {out}"
    );
    assert_canonical_uuid_shape(&out);
}

#[test]
fn qs_json_ambiguous_candidates_use_canonical_page_identity_names() {
    let s = Qs::new("identity_amb");
    s.page("one.md", "One", "# One\nthe quokka burrows\n");
    s.page("two.md", "Two", "# Two\nthe quokka digs\n");
    let (code, _o, err) = s.add();
    assert_eq!(code, 0, "add: {err}");

    let (code, out, err) = s.run(&["qs", "--json", "quokka"]);
    assert_eq!(code, 0, "qs --json: {err}");
    assert!(
        out.contains("\"candidates\": [") || out.contains("\"candidates\":["),
        "ambiguous-hit JSON must populate 'candidates': {out}"
    );
    assert_canonical_uuid_shape(&out);
}

// ---------------------------------------------------------------------------
// DoN corpus — page-first semantics, exercised end-to-end
//
// DoN = *Daughter of Neunmann* (the user's WH40K fanfic — Void Dragon /
// Machine God as a C'tan, DoN-invented cast sections). Each test below
// builds a *minimal* corpus of 1–3 pages modelled on the DoN reference
// pages (`ref/03_void_dragon_machine_god.md`, `06_named_characters/*`),
// so the stage-1 / stage-2 interaction is fully determined by the fixture.
//
//   T1 — stage-2 title-FTS picks the section whose *title* matches the
//        residual (a term that is not identity). Result: a single, the
//        section's `own_body` verbatim (not the whole page).
//   T2 — all-identity query (empty residual) → fallback to the page's
//        first heading; the H1's own_body is the answer.
//   T3 — ambiguity list: two stage-1 pages both fall back to their H1
//        (two candidates). `--force` collapses to the top-1.
//   T4 — JSON single-match shape carries the canonical page-identity keys
//        (uuid / uuid_short / id / title) and the qs-specific `ref` /
//        `section_title` / `own_body` span, and NO `score` / no
//        `page_uuid_*` legacy family / no `own_hash`.
//   T5 — residual that stage-2 title FTS can't match but that stage-1
//        body FTS did (so the page is a stage-1 hit) → fallback to H1.
// ---------------------------------------------------------------------------

/// A single DoN-flavoured page (03_void_dragon_machine_god.md): a C'tan
/// power page with H1 title + two H2s (Matter Absorption, Reality
/// Unravels).
const VOID_DRAGON_BODY: &str = "\
---\ntype: wiki\ntitle: Void Dragon = Machine God\n---\n\
# Void Dragon = Machine God\n\n\
The DoN central theory. The Void Dragon — a C'tan in DoN framing — IS the\n\
Machine God. See the canon C'tan datasheets for the raw material.\n\n\
## Matter Absorption\n\n\
DoN power, from the Void Dragon datasheet. At the start of each combat phase,\n\
for each 2+ this model regains 1 lost wound when an enemy vehicle destroyed\n\
is nearby.\n\n\
## Reality Unravels\n\n\
DoN power. When destroyed, on a 4+ within 6\" this model explodes for D3\n\
mortal wounds.\n";

/// A one-section DoN page (06_named_characters/03_gods.md): the "Machine
/// God" H2 cross-references the Void Dragon.
const GODS_BODY: &str = "\
---\n\
type: wiki\n\
title: DoN — The Gods (DoN-uses)\n\
---\n\
# DoN — The Gods (DoN-uses)\n\n\
The canon gods DoN uses — the Machine God / Void Dragon, the Stargod, the\n\
Emperor, and the four Chaos gods.\n\n\
## Machine God\n\n\
In DoN the Machine God is the Void Dragon, a C'tan. See the synthesis page.\n";

#[test]
fn don_t1_single_via_stage2_title_fts_on_residual() {
    // One DoN page with two H2s. Query carries the page's identity-terms
    // (void/dragon, from slug+title) AND "matter" (which IS a section
    // title: "Matter Absorption"). Stage-2 residual after strip =
    // ["matter"]; FTS on section titles matches "Matter Absorption" →
    // single, that section's own_body verbatim.
    let s = Qs::new("don_t1");
    std::fs::write(s.root.join("void_dragon.md"), VOID_DRAGON_BODY).unwrap();
    let (code, _o, err) = s.add();
    assert_eq!(code, 0, "add: {err}");

    let (code, out, err) = s.run(&["qs", "void", "dragon", "matter"]);
    assert_eq!(code, 0, "qs T1: {err}");
    // single shape — the Matter Absorption section's own_body verbatim:
    assert!(
        out.contains("combat phase") && out.contains("lost wound"),
        "T1 single must return the Matter Absorption section's own_body: {out:?}"
    );
    // and must NOT contain the *sibling* Reality Unravels body, which
    // proves we did not accidentally fall back to the H1.
    assert!(
        !out.contains("Reality Unravels") && !out.contains("D3 mortal"),
        "T1 must not return the whole page / a sibling section: {out:?}"
    );
    assert!(
        !out.contains("ambiguous"),
        "a single section must be the single shape: {out:?}"
    );
}

#[test]
fn don_t2_identity_only_query_falls_back_to_h1() {
    // One DoN page. Query is a single token that is in the page's *title*
    // (machinesong, planted for this test) and in NO other DoN page — so
    // stage-1 is a single-page hit and stage-2 strips it as identity,
    // leaving an empty residual → H1 fallback.
    // H1's own_body is the H1 block (intro text before the first H2),
    // which contains "central theory" and "C'tan".
    let s = Qs::new("don_t2");
    // Write a single-page corpus where the H1 title carries "machinesong"
    // but the H2s do NOT — so "void dragon machinesong" is stage-1 single
    // AND stage-2 all-identity.
    let body = "\
---\n\
type: wiki\n\
title: Void Dragon = Machine God (machinesong)\n\
---\n\
# Void Dragon = Machine God (machinesong)\n\n\
The DoN central theory. The Void Dragon is a C'tan in DoN framing.\n\n\
## Matter Absorption\n\n\
A sibling (not relevant to this test).\n\n\
## Reality Unravels\n\n\
Another sibling (not relevant to this test).\n";
    std::fs::write(s.root.join("void_dragon.md"), body).unwrap();
    let (code, _o, err) = s.add();
    assert_eq!(code, 0, "add: {err}");

    let (code, out, err) = s.run(&["qs", "void", "dragon", "machinesong"]);
    assert_eq!(code, 0, "qs T2: {err}");
    // H1 fallback (the intro paragraph before the first H2):
    assert!(
        out.contains("central theory") && out.contains("C'tan"),
        "T2 must return the H1's own_body (the intro paragraph): {out:?}"
    );
    let excluded = !(out.contains("sibling") || out.contains("Reality Unravels"));
    assert!(
        excluded,
        "T2 H1's own_body must not include its H2 children: {out:?}"
    );
}

#[test]
fn don_t3_ambiguous_list_two_pages_force_collapses() {
    // Two DoN pages, both carrying the "void dragon" identity. Query
    // "void dragon" → both pages hit stage-1; both fall back to their H1
    // (empty residual on both) → 2 candidates → ambiguity list.
    let s = Qs::new("don_t3");
    std::fs::write(s.root.join("void_dragon.md"), VOID_DRAGON_BODY).unwrap();
    std::fs::write(s.root.join("gods.md"), GODS_BODY).unwrap();
    let (code, _o, err) = s.add();
    assert_eq!(code, 0, "add: {err}");

    let (code, out, err) = s.run(&["qs", "void", "dragon"]);
    assert_eq!(code, 0, "qs T3 ambiguous: {err}");
    assert!(
        out.contains("ambiguous"),
        "T3 two-page fallback must produce the narrowing list: {out:?}"
    );
    assert!(
        out.contains("--force"),
        "T3 ambiguity list must hint --force: {out:?}"
    );
    // and --force collapses to a single:
    let (code_f, out_f, err_f) = s.run(&["qs", "void", "dragon", "--force"]);
    assert_eq!(code_f, 0, "qs T3 --force: {err_f}");
    assert!(
        !out_f.contains("ambiguous"),
        "T3 --force must return the single, not the list: {out_f:?}"
    );
}

#[test]
fn don_t4_json_match_carries_canonical_identity_names() {
    // Same single-shape as T1, but through `--json`. The `match` object
    // must carry the **canonical** page-identity keys (uuid / uuid_short /
    // id / title, the same ones `kb search` / `kb tag` / `kb browse` /
    // `kb resolve` emit), plus the qs-specific `ref` / `section_title` /
    // `own_body` span — and **no** `score` field (there is no fts_score in
    // the page-first model) and **no** `page_uuid_*` legacy family / no
    // `own_hash`.
    let s = Qs::new("don_t4");
    std::fs::write(s.root.join("void_dragon.md"), VOID_DRAGON_BODY).unwrap();
    let (code, _o, err) = s.add();
    assert_eq!(code, 0, "add: {err}");

    let (code, out, err) = s.run(&["qs", "--json", "void", "dragon", "matter"]);
    assert_eq!(code, 0, "qs T4 --json: {err}");
    // single shape in JSON:
    assert!(
        out.contains("\"match\": {") || out.contains("\"match\":{"),
        "T4 single-hit --json must populate 'match': {out}"
    );
    // canonical page-identity keys must be present:
    assert_canonical_uuid_shape(&out);
    // and score must be ABSENT (page-first has no fts_score):
    assert!(
        !out.contains("\"score\":"),
        "T4 qs --json must not emit a score (no fts_score in page-first); got: {out}"
    );
    // and the qs-specific section span must be present:
    assert!(
        out.contains("\"own_body\":"),
        "T4 match must carry own_body: {out}"
    );
    assert!(
        out.contains("\"section_title\":"),
        "T4 match must carry section_title: {out}"
    );
}

#[test]
fn don_t5_residual_in_body_not_in_title_falls_back_to_h1() {
    // One DoN page with a distinctive token *quasar-solstice* planted in
    // the H1 body (intro paragraph), not in any section title. Query
    // "void dragon quasar solstice" → stage-1 hits (the page's body
    // contains all four terms); stage-2 residual after identity-strip =
    // ["quasar", "solstice"]; section-title FTS on that residual matches
    // no section title (no title contains "quasar" or "solstice") →
    // fallback to the page's H1 → single, the H1's own_body (which
    // contains the planted token).
    let s = Qs::new("don_t5");
    // A single DoN page with a distinctive token ("quasar solstice") in
    // its H1 intro paragraph, not in any section title.
    let body = "\
# Void Dragon = Machine God\n\n\
The DoN central theory. The Void Dragon is a C'tan. Its quasar solstice\n\
signature is the DoN hook: a quasar solstice marks the DoN timeline's B2 trigger.\n\n\
## Matter Absorption\n\n\
A sibling section (not relevant to this test).\n";
    std::fs::write(
        s.root.join("void_dragon.md"),
        format!("---\ntype: wiki\n---\n{body}"),
    )
    .unwrap();
    let (code, _o, err) = s.add();
    assert_eq!(code, 0, "add: {err}");

    let (code, out, err) = s.run(&["qs", "void", "dragon", "quasar", "solstice"]);
    assert_eq!(code, 0, "qs T5: {err}");
    // The H1 fallback — intro paragraph with the planted token:
    assert!(
        out.contains("quasar") && out.contains("DoN"),
        "T5 must return the H1 (fallback) whose body carries the residual: \
         {out:?}"
    );
    // Must NOT be the Matter Absorption sibling:
    assert!(
        !out.contains("sibling section"),
        "T5 must return the H1, not a sibling section: {out:?}"
    );
}
