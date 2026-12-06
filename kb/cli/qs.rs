//! `kb quick-search` / `kb qs` — two-stage page→section search
//! (QUICK_SEARCH.md).
//!
//! One verb, three entry names (`quick-search`, `qs`, and the `section
//! search` subverb) → `cmd_qs`.
//!
//! ## Stage 1 — page search
//!
//! The full query (including `type:` / `language:` / `tag:` / `Null` /
//! gate-phrase filters **and** OR / NOT content terms) runs against the
//! `pages` FTS index — exactly the `kb search` surface (`search_rows`).
//! The result is a ranked set of *pages*.
//!
//! ## Stage 2 — section select (per stage-1 page)
//!
//! Identity words (the page's own `title` + `display id` + gate-phrase
//! tokens) are **stripped** from the query's positive content terms. The
//! *residual* terms are matched against `sections.title` only — no
//! `own_body` fallback, no `fts_score`.
//!
//! - Residual non-empty and ≥1 `sections.title` match → those section(s).
//! - Residual empty OR zero `sections.title` matches → the **title-section**
//!   fallback: the first section with `level > 0` (the first heading); if
//!   the page has no heading, the `*` (preamble) section.
//!
//! Gate words are never re-matched against section titles — they were
//! already applied page-level in stage 1, and re-issuing them here would
//! poison section selection.
//!
//! ## Decision shape
//!
//! Output: a **single** (a section's `own_body`, or `full_body` under
//! `--full`) / **ambiguous** (a narrowing candidate list) / **empty**
//! shape, plus a `--json` full-record envelope the consumer above filters.
//!
//! - 1 candidate → single (the section's own_body verbatim).
//! - N>1 candidates → ambiguous (deterministic order: by page display id,
//!   then by section ordinal). `--force` takes the first.
//! - 0 candidates → empty.

use crate::*;
use std::collections::BTreeSet;
use std::path::Path;

/// A section's positional identity: `(ref, level, ordinal)`. Named so the
/// 3-tuple (wrapped in `Vec<_>` / used as a `Result` return) doesn't trip
/// `clippy::type_complexity`.
type SectionRef = (String, i64, i64);

/// A matched section's positional identity + its title.
type SectionRefTitle = (String, i64, i64, String);

/// A stage-2 selection result: a (page, section) pair, ready to render.
///
/// The page-identity fields use the **canonical names shared by `search`,
/// `tag`, `browse`, and `resolve`** — `id` (display id), `uuid` (full), and
/// `uuid_short` (shortest-unique prefix) — so a consumer that reads one
/// `kb` surface can read every other. The section-specific fields (own
/// `ref` / `section_title` / body span) stay, because they are `qs`-specific.
#[derive(Clone, Debug)]
pub(crate) struct QsRow {
    pub(crate) uuid: String,
    pub(crate) uuid_short: String,
    pub(crate) id: String,
    pub(crate) title: Option<String>,
    pub(crate) ref_: String,
    pub(crate) level: i64,
    pub(crate) ordinal: i64,
    pub(crate) section_title: String,
    pub(crate) own_body: String,
    pub(crate) full_body: Option<String>,
    pub(crate) own_end_line: i64,
}

// =============================================================================
// Stage-2 helpers — pure, unit-tested
// =============================================================================

/// Lowercased identity tokens for a page: the page's own `title`, its
/// `display id`, and the tokens of the corpus's `page_gates` rows. These
/// are the words a query used *only to identify the page* — they should
/// not be re-matched against section titles in stage 2.
fn tokenize_identity(id: &str, title: Option<&str>, gate_text: &str) -> BTreeSet<String> {
    let mut set = BTreeSet::new();
    // The display id is `type:slug` (e.g. `wiki:don`) — only the slug
    // carries the page's identity content. Splitting the id on `:` first
    // and using the *last* segment gives us the slug (`don`), with the
    // type prefix (`wiki`) excluded — it is grammatical structure, not
    // page identity.
    let slug = id.rsplit(':').next().unwrap_or(id);
    for t in slug.split(|c: char| !c.is_alphanumeric()) {
        let tl = t.to_ascii_lowercase();
        if !tl.is_empty() {
            set.insert(tl);
        }
    }
    if let Some(t) = title {
        for tok in t.split(|c: char| !c.is_alphanumeric()) {
            let tl = tok.to_ascii_lowercase();
            if !tl.is_empty() {
                set.insert(tl);
            }
        }
    }
    for tok in gate_text.split(|c: char| !c.is_alphanumeric()) {
        let tl = tok.to_ascii_lowercase();
        if !tl.is_empty() {
            set.insert(tl);
        }
    }
    set
}

/// Decide whether a positive content term should be *kept* in stage 2 (i.e.
/// NOT an identity token and not trivially a stopword). Identity tokens
/// are stripped; non-identity terms are the *residual* that drives section
/// title matching.
///
/// A term is *dropped* only when **every piece** (split on non-alphanumeric
/// boundaries) is either an identity token (id / title / gate) or a stopword
/// — i.e. it carries no residual content at all. A term with at least one
/// piece that is *not* identity and *not* a stopword is kept (the residual
/// piece is what should drive section title matching).
///
/// For a single-word query like `attention` the check reduces to
/// `identity.contains("attention")` or `STOP.contains("attention")`.
/// For a quoted phrase `"self attention"` every piece must be identity or
/// stopword to drop the phrase.
fn term_is_identity(term: &str, identity: &BTreeSet<String>) -> bool {
    const STOP: &[&str] = &[
        "a", "an", "the", "is", "are", "of", "to", "in", "on", "and", "or", "it", "its",
    ];
    let mut any_piece = false;
    for tok in term.split(|c: char| !c.is_alphanumeric()) {
        let tl = tok.to_ascii_lowercase();
        if tl.is_empty() {
            continue;
        }
        any_piece = true;
        let non_identity = !identity.contains(&tl) && !STOP.contains(&&*tl);
        if non_identity {
            return false; // residual piece → keep the term
        }
    }
    any_piece // an empty term (no pieces) is trivially "identity"
}

/// Remove identity / all-stopword terms from a (possibly empty) set of
/// content terms, returning the *residual* term list. Phrase terms are kept
/// whole when they carry at least one residual piece (so a phrase can FTS-
/// phrase-match a section title that also includes an identity token).
fn strip_page_identity_terms(
    terms: &[search_grammar::Term],
    identity: &BTreeSet<String>,
) -> Vec<String> {
    let mut out = Vec::new();
    for t in terms {
        let (text, _phrase) = match t {
            search_grammar::Term::Token { text, phrase } => (text.clone(), *phrase),
        };
        if term_is_identity(&text, identity) {
            continue;
        }
        out.push(text);
    }
    out
}

/// Pick the title-section fallback for a page: the first section with
/// `level > 0` (the document-order first heading), or the `*` (preamble)
/// section if no heading exists.
fn pick_title_section(sections: &[(String, i64, i64)]) -> Option<(String, i64, i64)> {
    let mut preamble: Option<(String, i64, i64)> = None;
    for (ref_, level, ordinal) in sections {
        if *ref_ == "*" {
            if preamble.is_none() {
                preamble = Some((ref_.clone(), *level, *ordinal));
            }
            continue;
        }
        if *level > 0 {
            return Some((ref_.clone(), *level, *ordinal));
        }
    }
    preamble
}

/// Stage-2: fetch all sections for a page (in ordinal order, including the
/// `*` preamble if present).
fn sections_for(db: &Db, uuid: &str) -> Result<Vec<SectionRef>, (String, i32)> {
    let stmt = db
        .conn
        .prepare("SELECT ref, level, ordinal FROM sections WHERE page_uuid = ?1 ORDER BY ordinal ASC")
        .map_err(|e| (format!("prepare sections: {e}"), EXIT_ERR))?;
    let rows = stmt
        .query_map(params![uuid], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, i64>(2)?,
            ))
        })
        .map_err(|e| (format!("sections rows: {e}"), EXIT_ERR))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| (format!("sections rows: {e}"), EXIT_ERR))?;
    Ok(rows)
}

/// Stage-2: fetch the section rows whose titles match `residual_render` for
/// one page, ordered by ordinal. Returns a `Vec<(ref, level, ordinal, title)>`.
fn section_title_matches(
    db: &Db,
    uuid: &str,
    residual_render: &str,
) -> Result<Vec<SectionRefTitle>, (String, i32)> {
    let sql = "SELECT ref, level, ordinal, title \
               FROM sections \
               WHERE page_uuid = ?1 AND fts_match(sections.title, ?2) \
               ORDER BY ordinal ASC";
    let stmt = db
        .conn
        .prepare(sql)
        .map_err(|e| {
            let msg = if std::env::var_os("KB_DEBUG_SQL").is_some() {
                format!("prepare section title match: {e}\nSQL: {sql}\nresidual: {residual_render}")
            } else {
                format!("prepare section title match: {e}")
            };
            (msg, EXIT_ERR)
        })?;
    let rows = stmt
        .query_map(params![uuid, residual_render], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, String>(3)?,
            ))
        })
        .map_err(|e| (format!("section title match: {e}"), EXIT_ERR))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| (format!("section title match rows: {e}"), EXIT_ERR))?;
    Ok(rows)
}

/// Fetch the (ref, level, ordinal, title, own_body, full_body, own_end_line)
/// of one specific section for a page. `abs_path` is the stage-1 page's abs
/// path (the `uuid_short_for` probe's self-salt — the full uuid is salted by
/// it, so the probe resolves correctly against `pages.abs_path`).
fn get_section(
    db: &Db,
    uuid: &str,
    abs_path: &str,
    ref_: &str,
) -> Result<QsRow, (String, i32)> {
    let uuid_short = uuid_short_for(db, uuid, abs_path).unwrap_or_else(|_| uuid.to_string());
    let row = db
        .conn
        .query_row(
            "SELECT sections.ref, sections.level, sections.ordinal, sections.title,
                    sections.own_body, sections.full_body, sections.own_end_line,
                    pages.id, pages.title, pages.abs_path
               FROM sections JOIN pages ON pages.uuid = sections.page_uuid
               WHERE sections.page_uuid = ?1 AND sections.ref = ?2",
            params![uuid, ref_],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, Option<String>>(5)?,
                    r.get::<_, i64>(6)?,
                    r.get::<_, String>(7)?,
                    r.get::<_, Option<String>>(8)?,
                ))
            },
        )
        .map_err(|e| (format!("fetch section: {e}; uuid={uuid} ref={ref_}"), EXIT_ERR))?;
    Ok(QsRow {
        uuid: uuid.to_string(),
        uuid_short,
        id: row.7,
        title: row.8,
        ref_: row.0,
        level: row.1,
        ordinal: row.2,
        section_title: row.3,
        own_body: row.4,
        full_body: row.5,
        own_end_line: row.6,
    })
}

/// Full two-stage pipeline (page-first `qs`).
///
/// Returns `(candidates, missing_tag)`. `missing_tag` is `Some(tag_value)`
/// when stage 1 short-circuited because a `tag:` filter had no match in the
/// corpus (the CLI prints a specific message in that case).
///
/// The candidates are returned **deterministically sorted** by
/// (page display id, section ordinal) so `--force` (first) and the
/// ambiguous render are reproducible.
pub(crate) fn qs_rows(
    db: &Db,
    query: &str,
    limit: usize,
) -> Result<(Vec<QsRow>, Option<String>), (String, i32)> {
    // ---- stage 1: the same `kb search` surface (page-level FTS) ----------
    let (pages, missing_tag) = search_rows(db, query, limit)?;
    if missing_tag.is_some() || pages.is_empty() {
        return Ok((Vec::new(), missing_tag));
    }

    // Parse the query once more to know the residual content terms and the
    // corpus's gate-phrase text (the gate-text column in `search_required_phrase`
    // is a list of gate *values*; we only need the query's positive terms
    // here, since stage 2 runs against a *specific* stage-1 page).
    let parsed = search_grammar::parse(query);
    let positive_terms: Vec<search_grammar::Term> = {
        let mut v = parsed.and_terms.clone();
        v.extend(parsed.or_group.clone());
        v
    };

    // ---- stage 2: per-stage-1 page, select a section --------------------
    let mut candidates: Vec<QsRow> = Vec::new();
    for page in &pages {
        // Build the identity set for this page: id, title, gate-phrase
        // tokens (the gate-phrase list in `search_required_phrase`).
        let gate_tokens: String = page
            .search_required_phrase
            .clone()
            .unwrap_or_default();
        let identity = tokenize_identity(&page.id, page.title.as_deref(), &gate_tokens);

        // Strip identity + stopword terms from the positive content terms.
        let residual = strip_page_identity_terms(&positive_terms, &identity);

        // Fetch this page's sections in ordinal order (to know whether a
        // title-section fallback exists and what it is).
        let secs = sections_for(db, &page.uuid)?;
        if secs.is_empty() {
            // A page with no sections at all is not a qs candidate.
            continue;
        }
        let fallback = pick_title_section(&secs)
            .clone()
            .ok_or_else(|| ("no section found for page (internal)".to_string(), EXIT_ERR))?;

        // Render the residual as a single FTS string (no scoring) and run
        // a title-only FTS match against this page's sections.
        let residual_render = render_residual_fts(&residual);
        let picked: Vec<SectionRef> = if residual_render.is_empty() {
            // An all-identity residual: every content term of the query is
            // the page's own identity, so the page is the hit and the
            // fallback is its first heading (or `*` preamble).
            vec![fallback]
        } else {
            let m = section_title_matches(db, &page.uuid, &residual_render)?;
            if m.is_empty() {
                // The page reached stage 1 (via its body / other fields) but
                // no section title matched the residual. Fall back to the
                // page's title section — the "this page *is* the hit" case.
                vec![fallback]
            } else {
                m.into_iter().map(|(r, l, o, _t)| (r, l, o)).collect()
            }
        };

        for (sec_ref, _level, _ordinal) in picked {
            match get_section(db, &page.uuid, &page.abs_path, &sec_ref) {
                Ok(row) => candidates.push(row),
                Err(_) => {
                    // A section ref that failed to resolve is skipped — the
                    // candidate set would otherwise be inconsistent.
                }
            }
        }
    }

    // Deduplicate (if a section somehow appears in both the residual match
    // and the fallback) and sort deterministically: by (page.display_id,
    // section.ordinal).
    candidates.sort_by(|a, b| {
        a.id.cmp(&b.id).then_with(|| a.ordinal.cmp(&b.ordinal))
    });
    candidates.dedup_by(|a, b| a.id == b.id && a.ref_ == b.ref_ && a.ordinal == b.ordinal);

    Ok((candidates, None))
}

/// Render a list of residual terms as a single FTS query string (no scoring
/// needed in stage 2): AND-joined, each term rendered with `render_term`.
fn render_residual_fts(residual: &[String]) -> String {
    if residual.is_empty() {
        return String::new();
    }
    if residual.len() == 1 {
        let t = search_grammar::Term::Token {
            text: residual[0].clone(),
            phrase: residual[0].contains(' '),
        };
        return search_grammar::render_term(&t);
    }
    let parts: Vec<String> = residual
        .iter()
        .map(|txt| {
            let t = search_grammar::Term::Token {
                text: txt.clone(),
                phrase: txt.contains(' '),
            };
            search_grammar::render_term(&t)
        })
        .collect();
    parts.join(" AND ")
}

/// Render a single section match (the "single" / forced top-1 human shape).
fn render_single(row: &QsRow, full: bool) -> String {
    if full {
        row.full_body.clone().unwrap_or_else(|| row.own_body.clone())
    } else {
        row.own_body.clone()
    }
}

/// Render the ambiguous narrowing list (no per-row body truncation — the
/// consumer above does that).
fn render_ambiguous(rows: &[QsRow], query: &str, _full: bool) -> String {
    let mut o = String::new();
    o.push_str(&format!(
        "⚠  ambiguous — {} sections matched {query:?}:\n\n",
        rows.len()
    ));
    for (i, r) in rows.iter().enumerate() {
        o.push_str(&format!(
            "   {}.  {}  ·  {}  {:?}\n",
            i + 1,
            r.id,
            r.ref_,
            r.section_title
        ));
    }
    o.push('\n');
    o.push_str(&format!(
        "  to fetch a full body:   kb show <page-uuid> <ref>\n  to force top-1:         kb qs {query} --force\n"
    ));
    o
}

/// The `--json` full-record envelope (status + match/candidates + hint).
fn render_json(
    rows: &[QsRow],
    query: &str,
    full: bool,
    force: bool,
) -> String {
    let (status, match_row, ambiguous) = {
        if rows.is_empty() {
            ("empty", None, false)
        } else if rows.len() == 1 || force {
            ("single", Some(&rows[0]), false)
        } else {
            ("ambiguous", None, true)
        }
    };

    let mut out = String::new();
    out.push_str("{\n");
    out.push_str(&format!("  \"status\": {},\n", jstr(status)));
    out.push_str(&format!("  \"query\": {},\n", jstr(query)));
    if full {
        out.push_str("  \"full\": true,\n");
    }

    if let Some(r) = match_row {
        out.push_str("  \"match\": ");
        out.push_str(&render_match_obj(r, full));
        out.push_str(",\n");
        out.push_str("  \"candidates\": [],\n");
        out.push_str(&format!("  \"hint\": {}\n", jstr(&hint_str(r))));
    } else if ambiguous {
        out.push_str("  \"match\": null,\n");
        let cands: Vec<String> = rows.iter().map(render_candidate_obj).collect();
        out.push_str(&format!("  \"candidates\": {},\n", block_array(&cands)));
        out.push_str("  \"hint\": null\n");
    } else {
        out.push_str("  \"match\": null,\n");
        out.push_str("  \"candidates\": [],\n");
        out.push_str("  \"hint\": null\n");
    }

    out.push('}');
    out
}

/// One `match` object (the full record for a single / forced row).
///
/// Page-identity fields use the **canonical names shared by `search`, `tag`,
/// `browse`, and `resolve`** — `id` (display id), `uuid` (full), and
/// `uuid_short` (shortest-unique prefix) — *not* `qs`-specific variants, so a
/// consumer that reads one `kb` surface can read every other. The section's
/// own `ref` / `section_title` / body span stay (they are `qs`-specific).
fn render_match_obj(r: &QsRow, full: bool) -> String {
    let mut o = JObject::new();
    o.s("uuid", &r.uuid);
    if !r.uuid_short.is_empty() && r.uuid_short != r.uuid {
        o.s("uuid_short", &r.uuid_short);
    }
    o.s("id", &r.id);
    if let Some(t) = &r.title {
        if !t.is_empty() {
            o.s("title", t);
        }
    }
    o.s("ref", &r.ref_);
    o.i("level", r.level);
    o.i("ordinal", r.ordinal);
    o.s("section_title", &r.section_title);
    o.s("own_body", &r.own_body);
    if full {
        if let Some(fb) = &r.full_body {
            o.s("full_body", fb);
        }
    }
    o.i("own_end_line", r.own_end_line);
    o.render()
}

/// One `candidates` entry (a narrower handle, no body).
///
/// Same **canonical** page-identity names as `render_match_obj` (and as
/// `search` / `tag` / `browse` / `resolve`): `uuid`, `uuid_short`, `id` — so
/// the candidate list and the `match` object (and every other `kb` surface)
/// speak one vocabulary.
fn render_candidate_obj(r: &QsRow) -> String {
    let mut o = JObject::new();
    o.s("uuid", &r.uuid);
    if !r.uuid_short.is_empty() && r.uuid_short != r.uuid {
        o.s("uuid_short", &r.uuid_short);
    }
    o.s("id", &r.id);
    if let Some(t) = &r.title {
        if !t.is_empty() {
            o.s("title", t);
        }
    }
    o.s("ref", &r.ref_);
    o.i("level", r.level);
    o.i("ordinal", r.ordinal);
    o.s("section_title", &r.section_title);
    o.render_compact()
}

/// The copy-pasteable `kb show` target for a candidate row.
fn hint_str(r: &QsRow) -> String {
    if r.ref_ == "*" {
        format!("kb show {}", r.uuid)
    } else {
        format!("kb show {} {}", r.uuid, r.ref_)
    }
}

/// The verb body: `db` is already open + migrated.
pub(crate) fn cmd_qs(
    dbpath: Option<&Path>,
    query: &str,
    json: bool,
    force: bool,
    full: bool,
    limit: Option<usize>,
) -> Kb {
    let db = open_db(dbpath)?;
    let limit = limit.unwrap_or(20);
    let (rows, missing_tag) = qs_rows(&db, query, limit)?;

    if let Some(tag) = missing_tag {
        if !json {
            println!("0 results (no pages tagged {tag:?} in the corpus)");
        } else {
            println!("{{ \"status\": \"empty\", \"query\": {} }}", jstr(query));
        }
        return Ok(EXIT_OK);
    }

    if json {
        println!("{}", render_json(&rows, query, full, force));
        return Ok(EXIT_OK);
    }

    if rows.is_empty() {
        println!("×  no section matched {query:?}  (page matches: 0)");
        println!("   did you mean:  kb qs with a narrower tag/ type: filter");
        return Ok(EXIT_OK);
    }

    if rows.len() == 1 || force {
        // The single match is *the answer* — the content, verbatim, no
        // page handle / section reference. `--full` switches the span to
        // the section's full body (incl. subsections).
        print!("{}", render_single(&rows[0], full));
    } else {
        print!("{}", render_ambiguous(&rows, query, full));
    }
    Ok(EXIT_OK)
}

// =============================================================================
// Pure-helper unit tests (no DB).
// =============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    fn btree_of(s: &[&str]) -> BTreeSet<String> {
        s.iter().map(|t| t.to_string()).collect()
    }

    // ---- tokenize_identity -------------------------------------------------

    #[test]
    fn tokenize_identity_includes_id_title_and_gates() {
        let s = tokenize_identity(
            "wiki:don",
            Some("Don Self-Attention Is All You Need"),
            "self attention paper",
        );
        assert!(s.contains("don"));
        assert!(s.contains("self"));
        assert!(s.contains("attention"));
        assert!(s.contains("is"));
        assert!(s.contains("all"));
        assert!(s.contains("you"));
        assert!(s.contains("need"));
        assert!(s.contains("paper"));
        // `wiki` is the type prefix (before the colon) — not an identity
        // token in our model (the slug is "don", which IS covered).
        assert!(!s.contains("machine"));
    }

    // ---- term_is_identity --------------------------------------------------

    #[test]
    fn term_is_identity_strips_identity_tokens() {
        let id = btree_of(&["self", "attention", "don", "need"]);
        assert!(term_is_identity("self", &id));
        assert!(term_is_identity("attention", &id));
        assert!(!term_is_identity("quokka", &id));
    }

    #[test]
    fn term_is_identity_strips_stopwords() {
        let id = btree_of(&["self", "attention"]);
        for w in ["a", "an", "the", "is", "are", "of", "to", "in", "on", "and", "or", "it", "its"] {
            assert!(term_is_identity(w, &id), "stopword {w} should drop");
        }
    }

    #[test]
    fn term_is_identity_phrase_drops_only_when_all_pieces_identity_or_stopword() {
        let id = btree_of(&["self", "attention"]);
        // all pieces are identity → drop
        assert!(term_is_identity("self attention", &id));
        // quokka is NOT in id → residual piece → keep
        assert!(!term_is_identity("quokka attention", &id));
        // empty identity: no pieces are identity, "self" and "attention"
        // are not stopwords → residual → keep
        let empty = btree_of(&[]);
        assert!(!term_is_identity("self attention", &empty));
    }

    // ---- strip_page_identity_terms -----------------------------------------

    #[test]
    fn strip_removes_identity_and_stopwords_keeps_residual() {
        let id = btree_of(&["self", "attention", "don"]);
        let terms = vec![
            search_grammar::Term::Token {
                text: "self".into(),
                phrase: false,
            },
            search_grammar::Term::Token {
                text: "attention".into(),
                phrase: false,
            },
            search_grammar::Term::Token {
                text: "is".into(),
                phrase: false,
            },
            search_grammar::Term::Token {
                text: "a".into(),
                phrase: false,
            },
            search_grammar::Term::Token {
                text: "quokka".into(),
                phrase: false,
            },
        ];
        let residual = strip_page_identity_terms(&terms, &id);
        assert_eq!(residual, vec!["quokka".to_string()]);
    }

    #[test]
    fn strip_keeps_non_identity_phrase_whole() {
        let id = btree_of(&["don"]);
        let terms = vec![search_grammar::Term::Token {
            text: "self attention".into(),
            phrase: true,
        }];
        let residual = strip_page_identity_terms(&terms, &id);
        assert_eq!(residual, vec!["self attention".to_string()]);
    }

    // ---- pick_title_section ------------------------------------------------

    #[test]
    fn pick_title_section_prefers_first_level_gt_0() {
        // ordinals ascending; ref "1" is the H1, "*" is the preamble, "2" is H2.
        let secs = vec![
            ("*".to_string(), 0, 0),
            ("1".to_string(), 1, 1),
            ("2".to_string(), 2, 2),
        ];
        let got = pick_title_section(&secs).unwrap();
        assert_eq!(got.0, "1");
        assert_eq!(got.1, 1);
    }

    #[test]
    fn pick_title_section_falls_back_to_preamble() {
        let secs = vec![("*".to_string(), 0, 0)];
        let got = pick_title_section(&secs).unwrap();
        assert_eq!(got.0, "*");
    }

    #[test]
    fn pick_title_section_none_if_empty() {
        let secs = Vec::<(String, i64, i64)>::new();
        assert!(pick_title_section(&secs).is_none());
    }

    // ---- render_residual_fts -----------------------------------------------

    #[test]
    fn render_residual_fts_empty_is_empty() {
        assert_eq!(render_residual_fts(&[]), "");
    }

    #[test]
    fn render_residual_fts_single_is_prefix() {
        assert_eq!(render_residual_fts(&["quokka".into()]), "quokka*");
    }

    #[test]
    fn render_residual_fts_multi_is_and_joined() {
        let r = render_residual_fts(&["quokka".into(), "attention".into()]);
        assert_eq!(r, "quokka* AND attention*");
    }

    #[test]
    fn render_residual_fts_phrase_is_quoted() {
        let r = render_residual_fts(&["self attention".into()]);
        assert_eq!(r, "\"self attention\"");
    }
}
