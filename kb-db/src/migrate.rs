//! migrate — idempotent schema creation (PLAN §8 / §10 `conn`/`migrate`).
//!
//! One logical schema version is applied in a single transaction; every
//! statement is `IF NOT EXISTS`-guarded (or a no-op drop/create), so
//! calling it repeatedly against a live DB is a no-op once applied.
//!
//! The schema mirrors PLAN §8 exactly:
//!
//! ```sql
//! roots / pages / page_gates / page_tags / meta / tag_aliases / links
//! ```
//!
//! Full-text search is a Turso native FTS index over the `pages` columns
//! (`idx_pages_fts`, built by [`FTS_INDEX_SQL`]). The engine keeps it in
//! lockstep with `pages`, so the indexer only ever writes `pages` — there is
//! no external-content table and no sync triggers.

use crate::sql::{Connection, OptionalExtension, Result};

/// Current schema version (recorded in `meta.version` for future upgrades).
///
/// v4: recreate the FTS indexes when they were built with a non-default
/// tokenizer (a live DB carried `WITH (tokenizer = 'ngram')` from an early
/// experiment; see [`recreate_stale_fts_indexes`]).
pub const SCHEMA_VERSION: &str = "4";

/// D2: the *single owner* of the `pages` gate-phrase column name. The SQL
/// column literal used to be hand-typed in 4+ queries across `kb/main.rs` —
/// a rename was a multi-file edit with no compiler help. Query sites now
/// `format!` this in, so a future schema rename touches `SCHEMA_SQL` (below)
/// and this one const, and every query follows automatically. (The DDL in
/// `SCHEMA_SQL` stays a literal: it is the definition site.)
pub const COL_SEARCH_REQUIRED_PHRASE: &str = "search_required_phrase";
/// The `pages.mcp_hidden` column: `NULL` when not hidden, `'1'` when
/// `mcp_hidden: true` is set in the page's frontmatter. The MCP read
/// server (T2) drops rows where this is set, so the agent cannot learn
/// the page exists; the CLI surface is unaffected (the CLI does not
/// read this column; `kb search` / `kb browse` / `kb show` etc. show
/// the page exactly as before). Storing `'1'` (not `0`/`1` INTEGERs)
/// follows the existing schema convention of optional `TEXT` columns
/// (e.g. `search_required_phrase`), which the reconcile adds via
/// `ALTER TABLE … ADD COLUMN {col} TEXT`.
pub const COL_MCP_HIDDEN: &str = "mcp_hidden";

/// The complete v0 schema (PLAN §8). Idempotent.
const SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS roots (
  path           TEXT PRIMARY KEY,   -- the registered root path (as given; canonicalised at walk time)
  added_at       TEXT,               -- ISO-8601 (UTC)
  extra_exts     TEXT,               -- per-root `--ext` add-ons, '\n'-joined (default = .md only)
  include_hidden INTEGER DEFAULT 0,  -- 0 = skip dot-directories (default)
  seq            INTEGER NOT NULL DEFAULT 0  -- most-recent-first tiebreak for dedupe
);

CREATE TABLE IF NOT EXISTS pages (
  abs_path         TEXT NOT NULL,
  id               TEXT NOT NULL,
  type             TEXT NOT NULL,
  root             TEXT NOT NULL,
  rel_path         TEXT NOT NULL,
  title            TEXT,
  language         TEXT,
  description      TEXT,
  search_required_phrase TEXT,
  mcp_hidden TEXT,
  frontmatter_text TEXT,
  body             TEXT,
   mtime_ns         INTEGER NOT NULL,
   content_hash     TEXT NOT NULL,
   uuid             TEXT,    -- stable page-identity token (16-hex, etag_of(id\0abs_path)); indexed, prefix-matchable
   created_at       TEXT,
   updated_at       TEXT,
   PRIMARY KEY (abs_path)
);
CREATE INDEX IF NOT EXISTS idx_pages_id  ON pages(id);
CREATE INDEX IF NOT EXISTS idx_pages_type     ON pages(type);
CREATE INDEX IF NOT EXISTS idx_pages_language ON pages(language);
CREATE INDEX IF NOT EXISTS idx_pages_root     ON pages(root);

CREATE TABLE IF NOT EXISTS page_gates (
  abs_path TEXT NOT NULL,
  term     TEXT NOT NULL,
  PRIMARY KEY (abs_path, term)
);

CREATE TABLE IF NOT EXISTS page_tags (
  abs_path TEXT NOT NULL,
  tag      TEXT NOT NULL,
  PRIMARY KEY (abs_path, tag)
);
CREATE INDEX IF NOT EXISTS idx_page_tags_tag ON page_tags(tag);

CREATE TABLE IF NOT EXISTS meta (
  key   TEXT PRIMARY KEY,
  value TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS tag_aliases (
  alias     TEXT PRIMARY KEY,
  canonical TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS links (
  from_path TEXT,
  to_path   TEXT,
  style     TEXT,
  PRIMARY KEY (from_path, to_path, style)
);
CREATE INDEX IF NOT EXISTS idx_links_to ON links(to_path);

-- §v3: the `sections` table (section-search / `kb quick-search`). One row
-- per page heading + one per page (the `'*'` preamble row). `ref` stores
-- the CANONICAL form only (dotted number or `'*'`); a title-path is a
-- resolution input (`Doc::resolve`), never a stored value. `ordinal` is
-- document order (the `'*'` row is 0) — the tie-break sort key so `1.2`
-- precedes `1.10`. No `REFERENCES pages(uuid)`: `kb-db` is the
-- Turso-routed façade and never sets the `foreign_keys` pragma, so a
-- `ON DELETE CASCADE` there would be inert; page GC deletes sections
-- explicitly (`delete_page` / `gc_orphaned_pages` / `full_rebuild`).
-- `full_body` is storage-only (`--full` returns) — NOT FTS-indexed: it is
-- a superset of `own_body` and would double-count the same tokens.
CREATE TABLE IF NOT EXISTS sections (
  page_uuid   TEXT    NOT NULL,
  ref         TEXT    NOT NULL,
  ordinal     INTEGER NOT NULL,
  level       INTEGER NOT NULL,
  title       TEXT    NOT NULL,
  own_body    TEXT    NOT NULL,
  full_body   TEXT,
  own_end_line INTEGER,
  mtime_ns    INTEGER NOT NULL,
  own_hash    TEXT    NOT NULL,
  PRIMARY KEY (page_uuid, ref)
);
CREATE INDEX IF NOT EXISTS idx_sections_page    ON sections(page_uuid);
CREATE INDEX IF NOT EXISTS idx_sections_ordinal ON sections(page_uuid, ordinal);

-- Legacy SQLite FTS5 artifacts (from pre-Turso databases) are dropped so an
-- upgraded file does not keep a virtual table the engine cannot read. This
-- is best-effort: `IF EXISTS` is a no-op on a fresh Turso database.
DROP TRIGGER IF EXISTS pages_ai;
DROP TRIGGER IF EXISTS pages_au;
DROP TRIGGER IF EXISTS pages_ad;

-- The FTS5 virtual table and its shadow tables. On a legacy DB the upgrade
-- path removes the virtual-table row from `sqlite_schema` so Turso can open
-- the file (see `legacy.rs`); dropping the shadow tables here cleans up the
-- rest.
DROP TABLE IF EXISTS pages_fts;
DROP TABLE IF EXISTS pages_fts_data;
DROP TABLE IF EXISTS pages_fts_idx;
DROP TABLE IF EXISTS pages_fts_content;
DROP TABLE IF EXISTS pages_fts_docsize;
DROP TABLE IF EXISTS pages_fts_config;
"#;

/// Turso native full-text search (Tantivy-backed). Unlike SQLite FTS5 this
/// is a real index on `pages`, maintained automatically by the engine, so
/// no external-content table and no sync triggers are needed. `fts_match`,
/// `fts_score` and `fts_highlight` in queries resolve against this index.
///
/// Built *after* `reconcile_pages_columns`, because a pre-existing `pages`
/// table may still be missing one of the indexed columns (e.g. `description`)
/// until the reconcile adds it.
const FTS_INDEX_SQL: &str = "\
CREATE INDEX IF NOT EXISTS idx_pages_fts ON pages
  USING fts (title, description, body, frontmatter_text);
CREATE INDEX IF NOT EXISTS idx_sections_fts ON sections
  USING fts (title, own_body);";

/// The two FTS index names, in creation order. Used to detect a *stale*
/// definition before [`FTS_INDEX_SQL`] would otherwise skip it: `CREATE
/// INDEX IF NOT EXISTS` never rewrites an index that already exists, so a DB
/// whose FTS index was built with an explicit tokenizer (an early build used
/// `WITH (tokenizer = 'ngram')`) keeps that tokenizer forever — including
/// across `kb refresh --full`, which only rewrites rows, not the index.
const FTS_INDEX_NAMES: &[&str] = &["idx_pages_fts", "idx_sections_fts"];

/// Is the stored definition of `name` a non-default (explicit-tokenizer)
/// FTS index? Reads `sqlite_master.sql` — a pure catalog read. A missing
/// index is not "stale": the `IF NOT EXISTS` create path handles it.
fn fts_index_is_stale(conn: &Connection, name: &str) -> Result<bool> {
    let sql: Option<String> = conn
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type='index' AND name=?1",
            crate::sql::params![name],
            |r| r.get(0),
        )
        .optional()?;
    let Some(sql) = sql else {
        return Ok(false);
    };
    // The schema wants the engine default tokenizer (SimpleTokenizer +
    // LowerCaser). Any explicit `WITH (...)` clause means the index was built
    // with a custom tokenizer and must be rebuilt.
    Ok(sql.to_ascii_lowercase().contains(" with ("))
}

/// Drop and rebuild any FTS index whose stored definition is stale — an
/// explicit `WITH (...)` tokenizer clause (see [`fts_index_is_stale`]). The
/// rebuild re-indexes the rows already present in `pages` / `sections`, so no
/// caller-side reindex is needed. No-op on a fresh or already-correct DB.
fn recreate_stale_fts_indexes(conn: &Connection) -> Result<()> {
    for name in FTS_INDEX_NAMES {
        if fts_index_is_stale(conn, name)? {
            conn.execute(format!("DROP INDEX IF EXISTS {name}"), ())?;
        }
    }
    conn.execute_batch(FTS_INDEX_SQL)?;
    Ok(())
}

/// The `pages`-column-backed *B-tree* indexes that must be created only
/// **after** [`reconcile_pages_columns`] has guaranteed their columns exist.
/// `idx_pages_fts` (FTS) and `idx_pages_id` are safe pre-reconcile (their
/// columns ship with the DDL); but `idx_pages_uuid` indexes a column that
/// only *pre-existing* (pre-uuid) `pages` tables gain via the reconcile —
/// so it must run later, or Turso fails with
/// `invalid expression in CREATE INDEX: uuid`.
const POST_RECONCILE_INDEXES_SQL: &str = "\
CREATE INDEX IF NOT EXISTS idx_pages_uuid ON pages(uuid);";

/// The `pages` columns the schema guarantees to exist. `migrate` reconciles
/// a *pre-existing* `pages` table to this column set. `CREATE TABLE
/// IF NOT EXISTS` only creates the table when it's absent — it never touches
/// the *columns* of a table an older version already created, which is why a
/// DB built before a column rename/addition fails with `table pages has no
/// column named search_required_phrase` on the first write. This list is the
/// single source of truth for "what columns must be present"; adding a
/// column to the schema means adding it to the DDL *and* to this list (the
/// second is what migrates live databases).
const PAGES_COLUMNS: &[&str] = &[
    "abs_path",
    "id",
    "type",
    "root",
    "rel_path",
    "title",
    "language",
    "description",
    "search_required_phrase",
    "mcp_hidden",
    "frontmatter_text",
    "body",
    "mtime_ns",
    "content_hash",
    "uuid",
    "created_at",
    "updated_at",
];

/// Column *renames* to apply, `(old_name, new_name)`, in order. A rename is
/// distinct from an addition: the underlying column already exists carrying
/// live data, so it must be **`ALTER TABLE … RENAME COLUMN`**'d (data
/// preserved) rather than dropped and re-added. The Turso FTS index is
/// (re)built *after* the reconcile, so a rename touching an indexed column
/// cannot strand a stale index. The one rename in this codebase's history
/// is `search_terms` → `search_required_phrase` (`d38340e`, SCHEMA_VERSION
/// 1→2 — the authors assumed "no on-disk DBs to migrate"; a live DB proves
/// otherwise). A live DB on that column is exactly your `refresh` /
/// `full-rebuild` "table pages has no column named search_required_phrase"
/// failure.
const PAGES_COLUMN_RENAMES: &[(&str, &str)] = &[("search_terms", COL_SEARCH_REQUIRED_PHRASE)];

/// Reconcile a pre-existing `pages` table to the current column set:
/// 1. **Rename** each `(old, new)` in [`PAGES_COLUMN_RENAMES`] when the old
///    name is present and the new name is not — data-preserving.
/// 2. **Add** any column in [`PAGES_COLUMNS`] still absent after the renames
///    — for columns genuinely *added* (no prior column to rename into) and
///    to future-proof the reconcile.
///
/// Each added column is nullable `TEXT`, matching the DDL's convention for
/// the optional columns — a row created before the column existed simply gets
/// `NULL`, exactly as a fresh insert of an optional field would. No-op when
/// the table isn't present yet (the `SCHEMA_SQL` DDL creates it with the
/// full column set) or when it already matches.
fn reconcile_pages_columns(conn: &Connection) -> Result<()> {
    let exists: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='pages')",
        [],
        |r| r.get(0),
    )?;
    if !exists {
        return Ok(());
    }
    let mut current: Vec<String> = conn
        .prepare("PRAGMA table_info(pages)")?
        .query_map((), |r| r.get::<_, String>(1))?
        .collect::<Result<_>>()?;
    // Phase 1: renames — old present, new absent.
    for (old, new) in PAGES_COLUMN_RENAMES {
        let has_old = current.iter().any(|c| c == old);
        let has_new = current.iter().any(|c| c == new);
        if has_old && !has_new {
            // RENAME COLUMN preserves the data and the FTS index follows the
            // column rename automatically.
            conn.execute(
                format!("ALTER TABLE pages RENAME COLUMN {old} TO {new}"),
                [],
            )?;
            if let Some(slot) = current.iter_mut().find(|c| c == old) {
                *slot = new.to_string();
            }
        }
    }
    // Phase 2: additions — anything in the guaranteed set still absent.
    for col in PAGES_COLUMNS {
        if !current.iter().any(|c| c == col) {
            conn.execute(format!("ALTER TABLE pages ADD COLUMN {col} TEXT"), ())?;
            current.push(col.to_string());
        }
    }
    Ok(())
}

/// The tables the schema guarantees to exist. `needs_migration` reads this
/// list against `sqlite_master` — a pure catalog read, no lock.
const REQUIRED_TABLES: &[&str] = &[
    "roots",
    "pages",
    "page_gates",
    "page_tags",
    "meta",
    "tag_aliases",
    "links",
    "sections",
];

/// A *read-only* answer to "does this connection need one write-pass of
/// `migrate`?" — `true` when any of the schema guarantees is missing:
/// one of the required tables absent, a `pages` column rename pending
/// (old name present, new absent), a guaranteed `pages` column absent, or
/// the `meta.version` marker not at [`SCHEMA_VERSION`]. Steady state — an
/// already-migrated DB — returns `false`.
///
/// This is the lock-free half of the migration contract: `migrate` takes
/// the WAL writer lock (schema DDL, the `meta` upsert), and a CLI invocation
/// that is purely a read (e.g. `kb search`) must not pay that cost. With N
/// concurrent `kb` invocations there is one writer at a time — a probe
/// first means N readers + (at most one) writer instead of N writers
/// queueing (the `database is locked` regression: 6 concurrent `kb search`
/// → ~3 failures because every startup re-ran the idempotent-but-writing
/// `migrate` against each other with no `busy_timeout`).
pub fn needs_migration(conn: &Connection) -> Result<bool> {
    // (a) any required table missing.
    let mut missing_table = false;
    for t in REQUIRED_TABLES {
        let present: i64 = conn.query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = ?1",
            crate::sql::params![t],
            |r| r.get(0),
        )?;
        if present == 0 {
            missing_table = true;
            break;
        }
    }
    if missing_table {
        return Ok(true);
    }

    // (b) a `pages` column rename pending, or (c) a guaranteed column absent.
    // Both are pure catalog reads (`PRAGMA table_info`).
    let current: Vec<String> = conn
        .prepare("PRAGMA table_info(pages)")?
        .query_map((), |r| r.get::<_, String>(1))?
        .collect::<Result<_>>()?;
    for (old, new) in PAGES_COLUMN_RENAMES {
        let has_old = current.iter().any(|c| c == old);
        let has_new = current.iter().any(|c| c == new);
        if has_old && !has_new {
            return Ok(true);
        }
    }
    for col in PAGES_COLUMNS {
        if !current.iter().any(|c| c == col) {
            return Ok(true);
        }
    }

    // (d) an FTS index built with a non-default tokenizer (stale definition).
    for name in FTS_INDEX_NAMES {
        if fts_index_is_stale(conn, name)? {
            return Ok(true);
        }
    }

    // (e) version marker not present or not at the current schema version.
    let v: Option<String> = conn
        .query_row("SELECT value FROM meta WHERE key = 'version'", (), |r| {
            r.get(0)
        })
        .optional()?;
    Ok(v.as_deref() != Some(SCHEMA_VERSION))
}

/// Apply the schema to `conn`. Idempotent — safe to call on every open —
/// and *upward*: a database created by an older version (whose `pages`
/// table predates a column rename/addition) is reconciled to the current
/// column set — renaming in place, preserving data — rather than failing
/// on the first write.
///
/// On a steady-state (already-migrated) DB this is a **no-op**: it takes
/// the read-only [`needs_migration`] probe first and only runs the
/// write-path DDL when the probe reports a gap. This is what keeps read-only
/// CLI invocations (e.g. concurrent `kb search`) from taking the WAL writer
/// lock at startup and `database is locked`-ing each other (see
/// `needs_migration` docs).
pub fn migrate(conn: &Connection) -> Result<()> {
    if !needs_migration(conn)? {
        return Ok(());
    }
    conn.execute_batch(SCHEMA_SQL)?;
    reconcile_pages_columns(conn)?;
    conn.execute_batch(POST_RECONCILE_INDEXES_SQL)?;
    recreate_stale_fts_indexes(conn)?;
    conn.execute(
        "INSERT INTO meta(key, value) VALUES ('version', ?1)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        crate::sql::params![SCHEMA_VERSION],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn migrate_is_idempotent() {
        let conn = Connection::open_in_memory().unwrap();
        migrate(&conn).unwrap();
        migrate(&conn).unwrap(); // second apply must be a no-op
        let n: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(n >= 8, "expected full schema, got {n} tables");
        let v: String = conn
            .query_row("SELECT value FROM meta WHERE key='version'", (), |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(v, SCHEMA_VERSION);
    }

    fn column_names(conn: &Connection) -> Vec<String> {
        conn.prepare("PRAGMA table_info(pages)")
            .unwrap()
            .query_map((), |r| r.get::<_, String>(1))
            .unwrap()
            .collect::<Result<_>>()
            .unwrap()
    }

    /// The regression behind `kb: refresh: table pages has no column named
    /// search_required_phrase`: a DB from an older version carries the pre-
    /// rename `search_terms` column. `migrate` must **rename it in place** —
    /// data preserved — not drop it (CREATE TABLE IF NOT EXISTS never
    /// reconciles an existing table's columns). Crucially, a gate phrase that
    /// was indexed into the old column must *survive* under the new name, or
    /// the user's hidden-phrase gating silently breaks.
    #[test]
    fn migrate_renames_search_terms_to_search_required_phrase_preserving_data() {
        let conn = Connection::open_in_memory().unwrap();
        // The v0/v1 `pages` shape: identity + text columns, gate column under
        // its ORIGINAL name `search_terms` (commit d38340e renamed it).
        conn.execute_batch(
            "CREATE TABLE pages (
               abs_path TEXT NOT NULL,
               id       TEXT NOT NULL,
               type     TEXT NOT NULL,
               root     TEXT NOT NULL,
               rel_path TEXT NOT NULL,
               title    TEXT,
               language TEXT,
               description TEXT,
               search_terms TEXT,
               frontmatter_text TEXT,
               body     TEXT,
               mtime_ns INTEGER NOT NULL,
               content_hash TEXT NOT NULL,
               created_at TEXT,
               updated_at TEXT,
               PRIMARY KEY (abs_path)
             );
             INSERT INTO pages
               (abs_path, id, type, root, rel_path,
                search_terms, mtime_ns, content_hash)
             VALUES ('/root/a.md', 'note:a', 'note', '/root', 'a.md',
                'fanfic daughter of neunmann', 1, 'h');",
        )
        .unwrap();
        // Sanity: starts with the OLD name and NOT the new one.
        let before = column_names(&conn);
        assert!(before.iter().any(|c| c == "search_terms"));
        assert!(!before.iter().any(|c| c == COL_SEARCH_REQUIRED_PHRASE));
        // The live value in the old column that must survive the migration.
        let old_val: String = conn
            .query_row(
                "SELECT search_terms FROM pages WHERE abs_path='/root/a.md'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(old_val, "fanfic daughter of neunmann");

        migrate(&conn).unwrap();

        let after = column_names(&conn);
        assert!(
            after.iter().any(|c| c == COL_SEARCH_REQUIRED_PHRASE),
            "rename must produce the new column name; got: {after:?}"
        );
        assert!(
            !after.iter().any(|c| c == "search_terms"),
            "old name must be gone after rename; got: {after:?}"
        );
        // The data moved with the column and is now queryable by the new name
        // (i.e. the gate phrase is preserved, not stranded).
        let new_val: Option<String> = conn
            .query_row(
                format!(
                    "SELECT {COL_SEARCH_REQUIRED_PHRASE} FROM pages WHERE abs_path='/root/a.md'"
                ),
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            new_val.as_deref(),
            Some("fanfic daughter of neunmann"),
            "renamed column must retain its prior value"
        );
        // Still idempotent on top of the reconcile (no error, no double-rename).
        migrate(&conn).unwrap();
    }

    /// The general reconcile: a `pages` table that predates a *genuinely
    /// added* optional column (no prior column to rename it from) must gain
    /// that column, with pre-existing rows reading NULL in it — the exact
    /// semantics of a fresh insert of an optional field.
    #[test]
    fn migrate_adds_missing_optional_pages_column() {
        let conn = Connection::open_in_memory().unwrap();
        // A `pages` shape missing *both* the gate column and one more
        // optional column (`description`), to exercise the additive path.
        conn.execute_batch(
            "CREATE TABLE pages (
               abs_path TEXT NOT NULL,
               id       TEXT NOT NULL,
               type     TEXT NOT NULL,
               root     TEXT NOT NULL,
               rel_path TEXT NOT NULL,
               title    TEXT,
               language TEXT,
               frontmatter_text TEXT,
               body     TEXT,
               mtime_ns INTEGER NOT NULL,
               content_hash TEXT NOT NULL,
               created_at TEXT,
               updated_at TEXT,
               PRIMARY KEY (abs_path)
             );
             INSERT INTO pages
               (abs_path, id, type, root, rel_path, mtime_ns, content_hash)
             VALUES ('/root/a.md', 'note:a', 'note', '/root', 'a.md', 1, 'h');",
        )
        .unwrap();
        let before = column_names(&conn);
        assert!(!before.iter().any(|c| c == "description"));
        assert!(!before.iter().any(|c| c == COL_SEARCH_REQUIRED_PHRASE));

        migrate(&conn).unwrap();

        let after = column_names(&conn);
        assert!(
            after.iter().any(|c| c == "description"),
            "additive reconcile must add 'description'; got: {after:?}"
        );
        assert!(
            after.iter().any(|c| c == COL_SEARCH_REQUIRED_PHRASE),
            "additive reconcile must add the gate column; got: {after:?}"
        );
        // Pre-existing rows survive; the newly-added optional columns read NULL.
        let (title, desc): (Option<String>, Option<String>) = conn
            .query_row(
                "SELECT title, description FROM pages WHERE abs_path='/root/a.md'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert!(
            title.is_none(),
            "untouched column stays as it was: {title:?}"
        );
        assert!(
            desc.is_none(),
            "newly-added column is NULL on a pre-existing row: {desc:?}"
        );
        migrate(&conn).unwrap(); // idempotent on top
    }

    /// A DB that is *already* on the current schema must migrate as a no-op
    /// for `pages` — no spurious renames or additions, existing data intact.
    #[test]
    fn migrate_is_a_noop_already_current_pages() {
        let conn = Connection::open_in_memory().unwrap();
        migrate(&conn).unwrap(); // fresh + reconciled
        conn.execute(
            format!(
                "INSERT INTO pages
                 (abs_path, id, type, root, rel_path, {COL_SEARCH_REQUIRED_PHRASE}, mtime_ns, content_hash)
                 VALUES ('/root/a.md', 'note:a', 'note', '/root', 'a.md', 'token bucket', 1, 'h')"
            ),
            [],
        )
        .unwrap();
        // Second migrate must not error, duplicate, or drop the value.
        migrate(&conn).unwrap();
        let names = column_names(&conn);
        assert_eq!(
            names
                .iter()
                .filter(|c| c.as_str() == COL_SEARCH_REQUIRED_PHRASE)
                .count(),
            1,
            "gate column must appear exactly once: {names:?}"
        );
        let v: Option<String> = conn
            .query_row(
                format!(
                    "SELECT {COL_SEARCH_REQUIRED_PHRASE} FROM pages WHERE abs_path='/root/a.md'"
                ),
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(v.as_deref(), Some("token bucket"));
    }

    // ---------------------------------------------------------------------
    // needs_migration — the lock-free half of the migration contract (read-only
    // probe; `migrate` short-circuits on it). Regression: 6 concurrent `kb
    // search` → ~3 fail with `database is locked`, because each startup
    // re-ran the idempotent-but-writing `migrate` path (schema DDL + meta
    // upsert) with no probe gate and no busy_timeout.
    // ---------------------------------------------------------------------

    fn fresh() -> Connection {
        Connection::open_in_memory().unwrap()
    }

    /// A brand-new DB needs one write-pass (no tables yet).
    #[test]
    fn needs_migration_fresh_db_reports_true() {
        assert!(needs_migration(&fresh()).unwrap());
    }

    /// A fully-migrated DB reports `false` — steady state.
    #[test]
    fn needs_migration_steady_state_reports_false() {
        let c = fresh();
        migrate(&c).unwrap();
        assert!(!needs_migration(&c).unwrap());
        // And a second `migrate` must now short-circuit as a no-op — same
        // result as before, but read-only.
        migrate(&c).unwrap();
    }

    /// Dropping any required table forces a re-write.
    #[test]
    fn needs_migration_missing_table_reports_true() {
        let c = fresh();
        migrate(&c).unwrap();
        c.execute_batch("DROP TABLE sections").unwrap();
        assert!(needs_migration(&c).unwrap());
        // ...and `migrate` re-creates it.
        migrate(&c).unwrap();
        assert!(!needs_migration(&c).unwrap());
    }

    /// A `meta.version` older than SCHEMA_VERSION (a downgraded DB) is
    /// treated as "needs (re-)apply" — matches the `migrate` write-path
    /// behaviour of the `INSERT … ON CONFLICT DO UPDATE` upsert.
    #[test]
    fn needs_migration_stale_version_reports_true() {
        let c = fresh();
        migrate(&c).unwrap();
        c.execute("UPDATE meta SET value = '2' WHERE key = 'version'", [])
            .unwrap();
        assert!(needs_migration(&c).unwrap());
        migrate(&c).unwrap();
        assert!(!needs_migration(&c).unwrap());
    }

    /// The rename case already exercised by
    /// `migrate_renames_search_terms_to_search_required_phrase_preserving_data`
    /// (data-preserving); the probe must flag it as `true` so the write-path
    /// is reached at all.
    #[test]
    fn needs_migration_renames_pending_reports_true() {
        let c = fresh();
        c.execute_batch(
            "CREATE TABLE pages (
               abs_path TEXT NOT NULL, id TEXT NOT NULL, type TEXT NOT NULL,
               root TEXT NOT NULL, rel_path TEXT NOT NULL, title TEXT,
               language TEXT, description TEXT, search_terms TEXT,
               frontmatter_text TEXT, body TEXT, mtime_ns INTEGER NOT NULL,
               content_hash TEXT NOT NULL, created_at TEXT, updated_at TEXT,
               PRIMARY KEY (abs_path))",
        )
        .unwrap();
        assert!(
            needs_migration(&c).unwrap(),
            "rename search_terms → search_required_phrase pending → probe true"
        );
        migrate(&c).unwrap();
        assert!(!needs_migration(&c).unwrap());
    }

    /// Regression for the "6 concurrent `kb search` → ~3 die with `database
    /// is locked`" report. N concurrent *steady-state* start-ups (open +
    /// migrate) must all succeed: with the probe in place they are N readers
    /// (no write-path), and `Db::open` now sets `busy_timeout` so the
    /// one-off *migration* case (DB not yet up to date) queues instead of
    /// hard-erroring on the WAL writer lock.
    #[test]
    fn steady_state_startups_are_concurrency_safe() {
        use crate::{sql::Error as DbErr, Db};
        type Startup = std::result::Result<(), DbErr>;
        const N: usize = 8;
        let path = std::env::temp_dir().join("kb_migrate_concurrency_safe.db");
        let _ = std::fs::remove_file(&path);
        // Seed a fully-migrated DB up front (one connection, clean).
        {
            let seed = Db::open(&path).unwrap();
            seed.migrate().unwrap();
        }
        let mut handles = Vec::with_capacity(N);
        for _ in 0..N {
            let p = path.clone();
            handles.push(std::thread::spawn(move || -> Startup {
                let db = Db::open(&p)?;
                db.migrate()?;
                Ok(())
            }));
        }
        let failures: Vec<(usize, DbErr)> = handles
            .into_iter()
            .enumerate()
            .filter_map(|(i, h)| h.join().expect("thread panicked").err().map(|e| (i, e)))
            .collect();
        assert!(
            failures.is_empty(),
            "{n} of {N} steady-state start-ups failed with {failures:?}",
            n = failures.len()
        );
        let _ = std::fs::remove_file(&path);
    }
}
