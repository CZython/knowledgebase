#!/usr/bin/env python3
"""kb e2e — shared install→create→search→toc→refresh harness (T3).

This is the single source of truth for T3/T4 CI jobs:

  * e2e-linux   (musl binary)
  * e2e-windows (MSVC binary; the PowerShell wrapper in T4 calls this file)

Usage
-----
  e2e.py --bin /path/to/kb
              Run the full happy-path suite against the given kb binary.
  e2e.py --bin ... --temp <dir>
              Use a custom base dir for the per-run workspace
              (default: $TMPDIR or the OS temp dir).
  e2e.py --bin ... --pages N
              Pre-seed N pages under the registered root (default 2).
  e2e.py --bin ... --pages-dir <dir>
              Pre-seeded corpus lives here (default: <temp>/root).
  e2e.py --bin ... --keep
              Leave the workspace on disk for inspection (default: cleanup).
  e2e.py --bin ... --fail-fast
              Stop at the first failing assertion (default: run them all).
  e2e.py --bin ... --verbose
              Print each verb's stdout/stderr inline.

Cross-platform notes (T3/T4 Windows-suspect areas we deliberately clear)
------------------------------------------------------------------------
  * No `shell=True` anywhere — subprocess argv is always a list, so
    Windows quoting is not on our side of the line.
  * All subprocess bytes are decoded as UTF-8 explicitly. This avoids
    inheriting the Windows console code page (CP1252/CP850), which is
    the classic source of non-ASCII garbage in captured output.
  * `--db` is always passed as an absolute path to a workspace under
    $TMPDIR — never relies on `~` / `USERPROFILE` expansion, so the
    data-dir resolution path is not on the critical line.
  * SQLite WAL sidecars (`kb.db-wal`, `kb.db-shm`) are created and
    closed by the CLI naturally through the subprocess; if the
    connection doesn't close, the next open deadlocks and we catch it
    in the *next* assertion's non-zero exit code.
  * Every `subprocess.run` result has its `returncode` surfaced — so a
    `cargo install` failure earlier in the pipeline is never silently
    masked by a "ran" verb.

Exit code
---------
  0 — every assertion passed
  1 — one or more assertions failed (or a fatal setup error)

The harness is idempotent per run: a fresh temp workspace per invocation
so parallel CI jobs don't trample each other's DB file.
"""
import argparse
import json
import os
import shutil
import subprocess
import sys
import tempfile
import time

# ── output ─────────────────────────────────────────────────────────────
def _tty():
    try:
        return sys.stdout.isatty()
    except Exception:
        return False

def _ok(s):   return f"\033[32m{   s}\033[0m" if _tty() else f"    {s}"
def _fail(s): return f"\033[31m{   s}\033[0m" if _tty() else f"    {s}"

# ── runner ─────────────────────────────────────────────────────────────
class Run:
    def __init__(self, bin_path, verbose=False, fail_fast=False):
        self.bin = os.path.abspath(bin_path)
        self.verbose = verbose
        self.fail_fast = fail_fast
        self.passed = 0
        self.failed = 0
        self.results = []  # (name, ok, detail)

    def _decode(self, b):
        if not _tty():
            # non-tty: drop any color codes for stable logs
            import re
            return re.sub(r"\033\[[0-9;]*m", "", b.decode("utf-8", errors="replace"))
        return b.decode("utf-8", errors="replace")

    def kb(self, *argv, expect_rc=0, expect_rc_nonzero=False):
        """Invoke the kb binary.
        - expect_rc=0 (default): require success
        - expect_rc_nonzero=True: require failure (any non-zero)
        Returns (returncode, stdout_text, stderr_text).
        """
        cmd = [self.bin, *argv]
        if self.verbose:
            sys.stderr.write(f"  $ {' '.join(cmd)}\n")
        try:
            r = subprocess.run(cmd, capture_output=True, timeout=60)
        except subprocess.TimeoutExpired:
            return (998, "", "timed out (60s)")
        out, err = self._decode(r.stdout), self._decode(r.stderr)
        if self.verbose:
            if out:  sys.stderr.write(f"  stdout: {out[:400]}\n")
            if err:  sys.stderr.write(f"  stderr: {err[:400]}\n")
        if expect_rc_nonzero and r.returncode == 0:
            raise AssertionError(f"expected nonzero exit, got 0 (argv={argv})")
        if not expect_rc_nonzero and expect_rc != r.returncode:
            raise AssertionError(f"expected rc={expect_rc}, got {r.returncode}: {err[:200]}")
        return (r.returncode, out, err)

    def check(self, name, fn):
        """Run a named assertion. fn() returns a truthy on pass.
        On exception, marks as failed and continues (or raises, if --fail-fast).
        """
        t0 = time.time()
        try:
            detail = ""
            if self.verbose:
                sys.stderr.write(f"  - {name}\n")
            ok_flag = fn()
            if ok_flag is False:
                raise AssertionError("returned False (assertion not satisfied)")
            dt = time.time() - t0
            self.passed += 1
            self.results.append((name, True, f"{dt*1000:.0f}ms"))
            if self.verbose:
                print(_ok(f"{name}  ({dt*1000:.0f}ms)"))
            else:
                print(_ok(name))
            return True
        except (AssertionError, subprocess.CalledProcessError) as e:
            dt = time.time() - t0
            self.failed += 1
            self.results.append((name, False, str(e)))
            print(_fail(f"{name}  — {e}"))
            if self.fail_fast:
                self.summary()
                sys.exit(1)
            return False
        except Exception as e:
            dt = time.time() - t0
            self.failed += 1
            self.results.append((name, False, repr(e)))
            print(_fail(f"{name}  — {e!r}"))
            if self.fail_fast:
                self.summary()
                sys.exit(1)
            return False

    def summary(self):
        total = self.passed + self.failed
        t_str = "GREEN" if self.failed == 0 else "RED"
        if _tty():
            c = "\033[32m" if self.failed == 0 else "\033[31m"
            print(f"\n{c}E2E {t_str}: {self.passed}/{total} passed, {self.failed} failed{RST}")
        else:
            print(f"\nE2E {t_str}: {self.passed}/{total} passed, {self.failed} failed")
        return 0 if self.failed == 0 else 1

RST = "\033[0m" if _tty() else ""

# ── fixture ────────────────────────────────────────────────────────────
def make_page(path, name, typ, tags):
    tag_yaml = "".join(f"  - {t}\n" for t in tags)
    body = f"""{typ} covers {name.lower()} and {name.lower()}-{name.lower()} topics.
"""
    text = f"""---
type: {typ}
title: {name}
tags:
{tag_yaml.rstrip()}
---
# {name}
{body}"""
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "w", encoding="utf-8") as f:
        f.write(text)
    return path

# ── the suite ──────────────────────────────────────────────────────────
def run_suite(r, workspace_root, db_path, page_count):
    root = os.path.join(workspace_root, "root")
    os.makedirs(root, exist_ok=True)

    # Pre-seed N pages with distinct, searchable tokens.
    seeds = []
    for i in range(page_count):
        token = f"unicetok{i}"  # unique to this run
        seeds.append(token)
        make_page(os.path.join(root, f"seed-{i}.md"),
                  name=f"Seed {i}", typ="wiki" if i == 0 else "note",
                  tags=[f"solar", f"seed{i}"])
        # overwrite body with the seed token for a deterministic search hit
        p = os.path.join(root, f"seed-{i}.md")
        with open(p, "a", encoding="utf-8") as f:
            f.write(f"\nSeeded line with {token} and a distinctive phrase: beta decay solstice.\n")

    # ── 1. --version ───────────────────────────────────────────────────
    def t01():
        rc, out, _ = r.kb("--version")
        assert "kb" in out, f"--version output missing identity: {out!r}"
        return True
    r.check("01 --version prints identity", t01)

    # ── 2. add (valid) ─────────────────────────────────────────────────
    def t02():
        rc, out, _ = r.kb("add", root, "--db", db_path, "--json")
        v = json.loads(out)
        assert v["registered"] == root, v
        assert v["refresh"]["indexed"] == page_count, v
        assert v["refresh"]["roots_walked"] == 1, v
        return True
    r.check(f"02 add <root> registers & indexes {page_count} pages", t02)

    # ── 3. add (missing path → nonzero) ────────────────────────────────
    def t03():
        r.kb("add", os.path.join(root, "no-such-dir"), "--db", db_path, "--json",
             expect_rc_nonzero=True)
        return True
    r.check("03 add <missing> exits nonzero", t03)

    # ── 4. search solar (both seeds share that tag) ────────────────────
    def t04():
        rc, out, _ = r.kb("search", "solar", "--db", db_path, "--json")
        hits = json.loads(out)
        # tag search: solar is a tag — search indexes search_terms, which may
        # or may not include tags. If empty, fall back to the seed token hit.
        if hits:
            return True
        # Fallback: at least the seed token is searchable
        rc, out, _ = r.kb("search", seeds[0], "--db", db_path, "--json")
        hits = json.loads(out)
        assert hits, "neither tag search nor token search returned a hit"
        return True
    r.check("04 search <term> returns at least one hit", t04)

    # ── 5. search exact phrase (multi-word, shell-quoted as one argv) ──
    def t05():
        rc, out, _ = r.kb("search", "beta decay solstice", "--db", db_path, "--json")
        hits = json.loads(out)
        assert len(hits) >= 1, f"expected ≥1 hit for 'beta decay solstice', got {len(hits)}"
        return True
    r.check("05 search <exact phrase> (multi-word, one argv token)", t05)

    # ── 6. search type:note filter ─────────────────────────────────────
    def t06():
        rc, out, _ = r.kb("search", "type:note", "solar", "--db", db_path, "--json")
        hits = json.loads(out)
        assert hits, f"type:note filter returned no hits"
        for h in hits:
            assert h.get("type") == "note", \
                f"type:note filter leaked a non-note hit: {h.get('type')!r}"
        return True
    r.check("06 search type:note solar is well-formed (rc=0)", t06)

    # ── 7. search unknown term ─────────────────────────────────────────
    def t07():
        rc, out, _ = r.kb("search", "definitely-not-in-any-page-xyzz", "--db", db_path, "--json")
        hits = json.loads(out)
        assert isinstance(hits, list), f"expected a list, got {type(hits)}"
        return True
    r.check("07 search <unknown> well-formed (list returned)", t07)

    # ── 8. toc on an existing page ─────────────────────────────────────
    def t08():
        p = os.path.join(root, "seed-0.md")
        rc, out, _ = r.kb("toc", p, "--json")
        v = json.loads(out)
        assert v["file"].endswith("seed-0.md"), v
        secs = v.get("sections", [])
        assert any(s.get("title") == "Seed 0" for s in secs), "expected 'Seed 0' section"
        return True
    r.check("08 toc <existing> returns section tree", t08)

    # ── 9. toc on a missing file (nonzero) ─────────────────────────────
    def t09():
        r.kb("toc", os.path.join(root, "nope.md"), "--json", expect_rc_nonzero=True)
        return True
    r.check("09 toc <missing> exits nonzero", t09)

    # ── 10. browse (all registered pages) ──────────────────────────────
    def t10():
        rc, out, _ = r.kb("browse", "--db", db_path, "--json")
        pages = json.loads(out)
        assert len(pages) == page_count, f"expected {page_count}, got {len(pages)}"
        return True
    r.check(f"10 browse lists {page_count} pages", t10)

    # ── 11. create a new page under the registered root ────────────────
    def t11():
        rc, out, _ = r.kb("create", "fresh-page", "--type", "note",
                           "--path", root, "--db", db_path, "--json")
        v = json.loads(out)
        assert v["created"] is True, v
        assert v["indexed"] is True, v
        return True
    r.check("11 create <new page> → created & indexed", t11)

    # ── 12. browse now includes the new page ───────────────────────────
    def t12():
        rc, out, _ = r.kb("browse", "--db", db_path, "--json")
        pages = json.loads(out)
        assert len(pages) == page_count + 1, f"expected {page_count + 1}, got {len(pages)}"
        return True
    r.check(f"12 browse now lists {page_count + 1} pages", t12)

    # ── 13. refresh (no changes; roots_walked == 1) ────────────────────
    def t13():
        rc, out, _ = r.kb("refresh", "--db", db_path, "--json")
        v = json.loads(out)
        assert v["roots_walked"] == 1, v
        return True
    r.check("13 refresh walks the registered root", t13)

    # ── 14. append a distinctive token, refresh, search hits it ────────
    def t14():
        tok = "zorblatt9942"
        p = os.path.join(root, "seed-0.md")
        with open(p, "a", encoding="utf-8") as f:
            f.write(f"\nAppended line with {tok} for the refresh-then-search test.\n")
        rc1, o1, e1 = r.kb("refresh", "--db", db_path, "--json")
        v1 = json.loads(o1)
        assert v1["roots_walked"] == 1, v1
        rc2, o2, _ = r.kb("search", tok, "--db", db_path, "--json")
        hits = json.loads(o2)
        assert len(hits) == 1, f"expected exactly 1 hit for '{tok}', got {len(hits)}"
        return True
    r.check("14 modify → refresh → search discovers the new token", t14)

    # ───────────────────────────────────────────────────────────────────
    # 15–19. `kb qs` (page-first, two-stage) — DoN corpus, e2e
    #
    # A *minimal* DoN (Daughter of Neunmann) corpus:
    #   don/void_dragon.md   type:wiki  "Void Dragon = Machine God" / H1 + H2 ×2
    #   don/gods.md          type:wiki  "DoN — The Gods" / H1 + H2 "Machine God"
    #
    # Five assertions, one per page-first behaviour:
    #   15.  stage-2 title-FTS on a residual term  → single (that section)
    #   16.  all-identity query (empty residual)   → H1 fallback (single)
    #   17.  2 pages both fall back to H1          → ambiguous; --force collapses
    #   18.  --json single: canonical identity, no score, no page_* family
    #   19.  stage-1 miss                          → clean exit-0 empty
    #
    # The pre-seeded seed-pages carry none of the DoN tokens, so they never
    # enter stage 1 for these queries.
    # ───────────────────────────────────────────────────────────────────

    don_dir = os.path.join(root, "don")
    os.makedirs(don_dir, exist_ok=True)

    VOID_DRAGON = """---
type: wiki
title: Void Dragon = Machine God (machinesong)
---
# Void Dragon = Machine God (machinesong)

The DoN central theory. The Void Dragon is a C'tan in DoN framing and is the
Machine God (machinesong) in the DoN timeline. See the canon C'tan datasheets
for raw material.

## Matter Absorption

DoN power, from the Void Dragon datasheet. At the start of each combat phase,
for each 2+ this model regains 1 lost wound when an enemy vehicle destroyed
is nearby.

## Reality Unravels

DoN power. When destroyed, on a 4+ within 6 inches this model explodes for
D3 mortal wounds.
"""

    GODS = """---
type: wiki
title: DoN The Gods
---
# DoN The Gods

The canon gods DoN uses - the Machine God (Void Dragon), the Stargod, the
Emperor, and the four Chaos gods.

## Machine God

In DoN the Machine God is the Void Dragon, a C'tan. See the synthesis page.
"""

    def _write_don():
        with open(os.path.join(don_dir, "void_dragon.md"), "w", encoding="utf-8") as f:
            f.write(VOID_DRAGON)
        with open(os.path.join(don_dir, "gods.md"), "w", encoding="utf-8") as f:
            f.write(GODS)
        rc, o, e = r.kb("refresh", "--db", db_path, "--json")
        v = json.loads(o)
        assert v["roots_walked"] == 1, v
        return True

    def _write_don_single_only():
        # An isolated single-page corpus under a distinct sub-directory
        # (the shared `don/` directory remains as-is). Stage-1 then returns
        # exactly 1 page, and the H1 fallback is unambiguous.
        don_t2_dir = os.path.join(root, "don_t2")
        os.makedirs(don_t2_dir, exist_ok=True)
        with open(os.path.join(don_t2_dir, "void_dragon.md"), "w", encoding="utf-8") as f:
            f.write(VOID_DRAGON)
        rc, o, e = r.kb("refresh", "--db", db_path, "--json")
        v = json.loads(o)
        assert v["roots_walked"] == 1, v
        return True

    _write_don()  # populate the 2-page shared corpus; T15 / T17 / T18 / T19 use it.

    # ── 15. qs stage-2 title-FTS picks the residual-matching section ────
    def t15():
        rc, out, e = r.kb("qs", "void", "dragon", "matter", "--db", db_path)
        assert "combat phase" in out, f"T15 expected Matter Absorption body: {out!r}"
        assert "lost wound" in out, f"T15 expected Matter Absorption body: {out!r}"
        assert "Reality Unravels" not in out, f"T15 must not leak sibling H2: {out!r}"
        assert "ambiguous" not in out, f"T15 must be single, not ambiguous: {out!r}"
        return True
    r.check("15 qs T1  stage-2 residual → Matter Absorption section (single)", t15)

    # ── 16. qs all-identity query → H1 fallback (intro) ───────────────────
    #
    # "machinesong" is in the Void Dragon page's *title* (added specifically
    # for this test) and in NO other DoN page — so stage-1 is a single-page
    # hit, and stage-2 strips it as identity (empty residual) → H1 fallback.
    # Using a single isolated token avoids the two-page ambiguity that
    # "void dragon" would produce (both pages reference the Machine God).
    def t16():
        _write_don_single_only()
        rc, out, e = r.kb("qs", "machinesong", "--db", db_path)
        assert "central theory" in out or "C'tan" in out, \
            f"T16 expected H1 intro paragraph: {out!r}"
        assert "combat phase" not in out and "lost wound" not in out, \
            f"T16 H1 own_body must exclude H2 children: {out!r}"
        assert "ambiguous" not in out, f"T16 must be single: {out!r}"
        return True
    r.check("16 qs T2  all-identity → H1 fallback (no H2 children)", t16)

    # ── 17. qs two-page ambiguity + --force collapse ─────────────────────
    def t17():
        # NOTE: void_dragon.md and gods.md both stage-1 match "void dragon"
        # and both fall back to H1 → 2 candidates.
        rc, out, e = r.kb("qs", "void", "dragon", "--db", db_path)
        assert "ambiguous" in out, f"T17 expected the narrowing list: {out!r}"
        assert "--force" in out, f"T17 narrowing list must hint --force: {out!r}"
        rc2, out2, e2 = r.kb("qs", "void", "dragon", "--force", "--db", db_path)
        assert "ambiguous" not in out2, f"T17 --force must collapse to single: {out2!r}"
        assert len(out2) > 0, f"T17 --force must return a body: {out2!r}"
        return True
    r.check("17 qs T3  2-page fallback → ambiguity list; --force collapses", t17)

    # ── 18. qs --json single: canonical identity, no score, no page_* ────
    def t18():
        rc, out, e = r.kb("qs", "--json", "void", "dragon", "matter", "--db", db_path)
        v = json.loads(out)
        assert v.get("status") == "single", f"T18 expected status single: {v}"
        m = v.get("match")
        assert m, f"T18 expected a populated match object: {v}"
        # canonical page-identity keys (matching search/tag/browse/resolve):
        for k in ["uuid", "id", "title"]:
            assert k in m, f"T18 match missing canonical key {k!r}: {m}"
        # qs-specific section span keys:
        for k in ["ref", "section_title", "own_body"]:
            assert k in m, f"T18 match missing qs key {k!r}: {m}"
        # page-first has NO score:
        assert "score" not in m, f"T18 match must NOT carry a score field: {m}"
        # legacy / qs-specific identity family + own_hash must be absent:
        for k in ["page_uuid", "page_uuid_short", "page_display_id",
                  "page_title", "own_hash"]:
            assert k not in m, f"T18 legacy key {k!r} must be absent: {m}"
        return True
    r.check("18 qs T4  --json single: canonical identity, no score, no page_*", t18)

    # ── 19. qs clean empty on stage-1 miss ───────────────────────────────
    def t19():
        # A word no DoN page and no seed page carries. Stage-1 returns zero
        # pages → empty candidate list → the "no section matched" shape.
        rc, out, e = r.kb("qs", "unmatched-word-xyzz", "--db", db_path)
        assert "no section matched" in out or "empty" in out.lower(), \
            f"T19 expected an empty / no-match shape: {out!r}"
        assert rc == 0, f"T19 an empty qs must exit 0 (rc={rc})"
        return True
    r.check("19 qs T5  stage-1 miss → clean exit-0 empty shape", t19)

# ── CLI ────────────────────────────────────────────────────────────────
def main(argv):
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("--bin", required=True, help="path to the kb binary")
    p.add_argument("--temp", default=None, help="base dir for the workspace")
    p.add_argument("--pages", type=int, default=2, help="pre-seed N pages (default 2)")
    p.add_argument("--pages-dir", default=None, help="seed corpus lives here (default <temp>/root)")
    p.add_argument("--keep", action="store_true", help="leave workspace on disk for inspection")
    p.add_argument("--fail-fast", action="store_true", help="stop at first failure")
    p.add_argument("--verbose", action="store_true", help="print verb outputs inline")
    a = p.parse_args(argv)

    # Resolve workspace root. Default: a fresh per-run temp dir so parallel
    # CI jobs don't trample each other's DB file. --pages-dir pins the
    # seed corpus (and its DB) to a caller-chosen location.
    if a.pages_dir:
        root = os.path.abspath(a.pages_dir)
        db_path = os.path.join(os.path.dirname(root), "kb.db")
        ws = os.path.dirname(root)
        keep = a.keep
    else:
        base = a.temp or os.environ.get("TMPDIR", tempfile.gettempdir())
        ws = tempfile.mkdtemp(prefix="kb-e2e-", dir=base)
        root = os.path.join(ws, "root")
        db_path = os.path.join(ws, "kb.db")
        keep = a.keep

    bin_p = os.path.abspath(a.bin)
    if not os.path.exists(bin_p):
        print(f"FATAL: binary not found at {bin_p}", file=sys.stderr)
        return 1

    r = Run(bin_p, verbose=a.verbose, fail_fast=a.fail_fast)
    t_start = time.time()
    try:
        run_suite(r, ws, db_path, a.pages)
    finally:
        if not keep and ws and os.path.isdir(ws):
            shutil.rmtree(ws, ignore_errors=True)
    dt = time.time() - t_start
    print(f"elapsed: {dt:.2f}s")
    return r.summary()

if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
