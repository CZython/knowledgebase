//! Source-position helpers shared by the Raw editor and Formatted preview.
//!
//! The scroll-sync anchor is a byte offset in the full open-page body (the
//! same text Raw edits, frontmatter included). Formatted block spans are
//! body-relative, so the Formatted view offsets them by the frontmatter
//! prefix length before reading/writing the anchor.

/// Byte offset of the start of `line` (0-based) in `body`.
pub(crate) fn line_start_byte(body: &str, line: usize) -> usize {
    if line == 0 {
        return 0;
    }
    let mut current = 0usize;
    for (i, b) in body.bytes().enumerate() {
        if b == b'\n' {
            current += 1;
            if current == line {
                return i + 1;
            }
        }
    }
    body.len()
}

/// 0-based line index containing `byte` in `body`.
pub(crate) fn line_for_byte(body: &str, byte: usize) -> usize {
    body.bytes()
        .take(byte.min(body.len()))
        .filter(|&b| b == b'\n')
        .count()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn line_byte_roundtrip_with_frontmatter() {
        let body = "---\ntype: wiki\ntitle: x\n---\n# Heading\n\nbody\n";
        assert_eq!(line_start_byte(body, 0), 0);
        assert_eq!(
            line_start_byte(body, 4),
            body.find("---\n#").unwrap() + "---\n".len()
        );
        let heading_start = body.find("# Heading").unwrap();
        assert_eq!(line_start_byte(body, 4), heading_start);
        assert_eq!(line_for_byte(body, heading_start), 4);
        assert_eq!(line_for_byte(body, body.find("body").unwrap()), 6);
        assert_eq!(line_start_byte(body, 6), body.find("body").unwrap());
    }

    #[test]
    fn line_helpers_clamp_at_end() {
        let body = "a\nb";
        assert_eq!(line_start_byte(body, 0), 0);
        assert_eq!(line_start_byte(body, 1), 2);
        assert_eq!(line_start_byte(body, 99), body.len());
        assert_eq!(line_for_byte(body, 0), 0);
        assert_eq!(line_for_byte(body, 2), 1);
        assert_eq!(line_for_byte(body, 99), 1);
    }
}
