use crate::*;

/// The synthetic ToC row for an optional frontmatter frame. Mirrors the
/// `Section` metrics (`start_line` is 0-based, `end_line` exclusive, byte
/// spans half-open) so the outline stays a uniform table:
///
/// * `lines` / `chars` — the whole `---`-delimited block, both delimiters
///   included (exactly what `kb show <file> fm` returns).
/// * `body_lines` / `body_chars` — the *interior* between the delimiters
///   (the fields themselves, delimiters excluded).
struct FmRow {
    start_line: usize,
    end_line: usize,
    start: usize,
    end: usize,
    own_start: usize,
    own_end_line: usize,
    own_end: usize,
}

/// Build the frontmatter outline row if the file has a well-formed frame.
///
/// Works on *any* markdown file — this is a pure parse over the bytes, with
/// no DB lookup, so `kb toc` is equally usable on a page and on a stray
/// `notes.md` that was never indexed.
fn fm_row(data: &[u8]) -> Option<FmRow> {
    let f = fm::find_fm(data)?;
    let lines = lines_of_str(data);
    let line_start = |n: usize| -> usize { lines.iter().take(n).map(String::len).sum() };
    let start = line_start(f.open_line);
    let end = line_start(f.close_line + 1);
    let own_start = start + lines.get(f.open_line).map(String::len).unwrap_or(0);
    let own_end = end.saturating_sub(lines.get(f.close_line).map(String::len).unwrap_or(0));
    Some(FmRow {
        start_line: f.open_line,
        end_line: f.close_line + 1,
        start,
        end,
        own_start,
        own_end_line: f.close_line,
        own_end,
    })
}

pub(crate) fn cmd_toc(file: &Path, json: bool) -> Kb {
    let data = read_file(file)?;
    let fm = fm_row(&data);
    let doc = Doc::new(data);
    if json {
        let mut rows: Vec<String> = Vec::with_capacity(doc.sections.len() + 1);
        if let Some(f) = &fm {
            rows.push(format!(
                "{{\"ref\":\"fm\",\"level\":0,\"title\":\"frontmatter\",\"line\":{},\"lines\":{},\"chars\":{},\"body_lines\":{},\"body_chars\":{}}}",
                f.start_line + 1,
                f.end_line.saturating_sub(f.start_line),
                f.end.saturating_sub(f.start),
                f.own_end_line.saturating_sub(f.start_line + 1),
                f.own_end.saturating_sub(f.own_start)
            ));
        }
        rows.extend(doc.sections.iter().map(|s| {
            format!(
                "{{\"ref\":{},\"level\":{},\"title\":{},\"line\":{},\"lines\":{},\"chars\":{},\"body_lines\":{},\"body_chars\":{}}}",
                jstr(&s.ref_),
                s.level,
                jstr(&s.title),
                s.start_line + 1,
                s.end_line.saturating_sub(s.start_line),
                s.end.saturating_sub(s.start),
                s.own_end_line.saturating_sub(s.start_line),
                s.own_end.saturating_sub(s.start)
            )
        }));
        println!(
            "{{\"file\":{},\"sections\":[{}]}}",
            jstr(&file.display().to_string()),
            rows.join(",")
        );
        return Ok(EXIT_OK);
    }
    if fm.is_none() && doc.sections.is_empty() {
        println!("{}: (no sections)", file.display());
        return Ok(EXIT_OK);
    }
    if let Some(f) = &fm {
        println!(
            "frontmatter   ref fm  (level 0)  [{} lines, {} chars]",
            f.end_line.saturating_sub(f.start_line),
            f.end.saturating_sub(f.start)
        );
    }
    for s in &doc.sections {
        let indent = "  ".repeat((s.level.saturating_sub(1)) as usize);
        println!(
            "{indent}{}   ref {}  (level {})  [{} lines, {} chars]",
            s.title,
            s.ref_,
            s.level,
            s.end_line.saturating_sub(s.start_line),
            s.end.saturating_sub(s.start)
        );
    }
    Ok(EXIT_OK)
}


pub(crate) fn cmd_show(file: &Path, ref_: Option<&str>, body: bool, full: bool, json: bool, show_etag: bool) -> Kb {
    let data = read_file(file)?;
    let doc = Doc::new(data);

    let Some(r) = ref_ else {
        // No ref → whole file.
        let text = String::from_utf8_lossy(&doc.data);
        if show_etag {
            println!("{}", etag_of(&doc.data));
            return Ok(EXIT_OK);
        }
        if json {
            println!(
                "{{\"file\":{},\"lines\":{},\"bytes\":{},\"etag\":{},\"text\":{}}}",
                jstr(&file.display().to_string()),
                doc.total_lines,
                doc.data.len(),
                jstr(&etag_of(&doc.data)),
                jstr(&text)
            );
        } else {
            print!("{text}");
        }
        return Ok(EXIT_OK);
    };

    if is_fm_ref(r) {
        return cmd_show_fm(&doc.data, r, json, show_etag);
    }

    if body && full {
        return Err(("--body and --full are mutually exclusive".into(), EXIT_ERR));
    }
    let use_full = full;
    let bytes: Vec<u8> = (if use_full {
        doc.full_bytes(r).map_err(|e| (e.to_string(), EXIT_SECTION))
    } else {
        doc.own_bytes(r).map_err(|e| (e.to_string(), EXIT_SECTION))
    })?
    .to_vec();

    if show_etag {
        println!("{}", etag_of(&bytes));
        return Ok(EXIT_OK);
    }

    // The `'*'` page-level row (the preamble) is *not* a heading section —
    // `resolve` maps it to the `usize::MAX` sentinel, so it skips the
    // `sections[idx]` indexing below and renders from the page span.
    let is_page_row = r == Doc::PAGE_ROW_REF;
    let (span_title, span_level, start_line, end_line): (String, u8, usize, usize) =
        if is_page_row {
            let rgn = doc.page_span();
            (
                file.file_name()
                    .and_then(|n| n.to_str().map(String::from))
                    .unwrap_or_default(),
                0,
                0,
                rgn.end,
            )
        } else {
            let idx = doc.resolve(r).map_err(|e| (e.to_string(), EXIT_SECTION))?;
            let s = &doc.sections[idx];
            let end_line = if use_full { s.end_line } else { s.own_end_line };
            (s.title.clone(), s.level, s.start_line, end_line)
        };
    if json {
        let span = if use_full { "full" } else { "body" };
        println!(
            "{{\"ref\":{},\"title\":{},\"level\":{},\"span\":\"{}\",\"line\":{},\"lines\":{},\"etag\":{},\"text\":{}}}",
            jstr(if is_page_row { Doc::PAGE_ROW_REF } else { r }),
            jstr(&span_title),
            span_level,
            span,
            start_line + 1,
            end_line.saturating_sub(start_line),
            jstr(&etag_of(&bytes)),
            jstr(&String::from_utf8_lossy(&bytes))
        );
    } else {
        print!("{}", String::from_utf8_lossy(&bytes));
    }
    Ok(EXIT_OK)
}

/// Is `r` a frontmatter ref (`fm` or `fm.<key>`)?
pub(crate) fn is_fm_ref(r: &str) -> bool {
    r == "fm" || r.starts_with("fm.")
}


/// Byte-level line splitter — inverse of `commit`'s `split_inclusive('\n')`
/// on valid UTF-8. Local helper (the kernel's is private to `kb-core`).
pub(crate) fn lines_of_str(data: &[u8]) -> Vec<String> {
    let s = std::str::from_utf8(data).unwrap_or("");
    s.split_inclusive('\n').map(|l| l.to_string()).collect()
}


/// Show a frontmatter frame or a single field in `data`.
/// `fm` prints the whole `---\n...\n---` block including its delimiters.
/// `fm.<key>` prints *just* that field's line(s).
pub(crate) fn cmd_show_fm(
    data: &[u8],
    r: &str,
    json: bool,
    show_etag: bool,
) -> Kb {
    let fm = match fm::find_fm(data) {
        Some(f) => f,
        None => return Err(("no frontmatter frame found".into(), EXIT_SECTION)),
    };
    let lines = lines_of_str(data);
    // Include both delimiters (open..=close) in the "frame" view.
    let frame: Vec<&str> = lines
        .iter()
        .skip(fm.open_line)
        .take(fm.close_line - fm.open_line + 1)
        .map(|s| s.as_str())
        .collect();
    let interior: Vec<&str> = if frame.len() >= 2 {
        frame[1..frame.len() - 1].to_vec()
    } else {
        Vec::new()
    };
    let key: Option<&str> = r.strip_prefix("fm.").map(|s| s.trim());
    let text: String = match key {
        None => frame.concat(),
        Some(k) => {
            // Find the `key:` line, then emit it plus any trailing contiguous
            // `- item` / blank / comment lines (list fields). Interior lines
            // already carry their trailing newline (split_inclusive), so we
            // push them as-is.
            let mut out = String::new();
            let mut i = 0usize;
            while i < interior.len() {
                let t = interior[i].trim_start_matches('\u{feff}').trim();
                let Some(colon) = t.find(':') else { i += 1; continue; };
                if t[..colon].trim() == k {
                    out.push_str(interior[i]);
                    if !out.ends_with('\n') {
                        out.push('\n');
                    }
                    let mut j = i + 1;
                    while j < interior.len() {
                        let nt = interior[j].trim_start_matches('\u{feff}').trim();
                        if nt.starts_with('-') || nt.is_empty() || nt.starts_with('#') {
                            out.push_str(interior[j]);
                            if !out.ends_with('\n') {
                                out.push('\n');
                            }
                            j += 1;
                        } else {
                            break;
                        }
                    }
                    break;
                }
                i += 1;
            }
            out
        }
    };
    if show_etag {
        println!("{}", etag_of(text.as_bytes()));
        return Ok(EXIT_OK);
    }
    if json {
        println!(
            "{{\"ref\":{},\"etag\":{},\"text\":{}}}",
            jstr(r),
            jstr(&etag_of(text.as_bytes())),
            jstr(&text)
        );
    } else {
        print!("{text}");
    }
    Ok(EXIT_OK)
}


/// Extract the `<key>` part of a `fm.<key>` ref.
pub(crate) fn fm_key(r: &str) -> Option<&str> {
    r.strip_prefix("fm.")
}


/// Resolve the fm value from the optional `--value` flag, falling back to the
/// text source.
pub(crate) fn fm_resolve_value(value: &Option<String>, text: &TextSource, file: &Path) -> Result<String, (String, i32)> {
    if let Some(v) = value {
        return Ok(v.clone());
    }
    read_text(text, file)
}

