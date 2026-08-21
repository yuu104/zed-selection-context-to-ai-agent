//! Position and path arithmetic for the LSP side.
//!
//! Kept apart from protocol handling because this is the part with real edge
//! cases: UTF-16 offsets, whole-line selections, percent-encoded URIs.

use serde_json::Value;

/// Cap on the text carried by one `selection_changed`. Zed asks for code
/// actions on every cursor move, so without this a select-all in a large file
/// would ship the whole buffer over and over.
pub const MAX_SELECTION_BYTES: usize = 64 * 1024;

/// `((start_line, start_character), (end_line, end_character))`.
pub type Span = ((u64, u64), (u64, u64));

pub fn line_range(range: &Value) -> Span {
    let read = |point: &Value| {
        (
            point["line"].as_u64().unwrap_or(0),
            point["character"].as_u64().unwrap_or(0),
        )
    };
    (read(&range["start"]), read(&range["end"]))
}

/// The last line a selection actually covers.
///
/// Zed reports a whole-line selection as ending at character 0 of the *next*
/// line. Passing that through verbatim claims one line more than the user
/// selected — selecting line 15 alone would be reported as lines 15-16.
pub fn mention_end_line(start: (u64, u64), end: (u64, u64)) -> u64 {
    if end.1 == 0 && end.0 > start.0 {
        end.0 - 1
    } else {
        end.0
    }
}

/// Cut at the limit without splitting a character.
pub fn truncate(mut text: String) -> String {
    if text.len() <= MAX_SELECTION_BYTES {
        return text;
    }
    let mut end = MAX_SELECTION_BYTES;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    text.truncate(end);
    text
}

pub fn slice(text: &str, range: &Value) -> String {
    let (start, end) = line_range(range);
    let from = byte_offset(text, start.0, start.1);
    let to = byte_offset(text, end.0, end.1);
    if from >= to {
        return String::new();
    }
    text[from..to].to_string()
}

/// Convert an LSP position (line + UTF-16 code units) to a byte offset.
pub fn byte_offset(text: &str, line: u64, character: u64) -> usize {
    let mut line_start = 0usize;
    if line > 0 {
        let mut seen = 0u64;
        let mut found = false;
        for (i, byte) in text.bytes().enumerate() {
            if byte == b'\n' {
                seen += 1;
                if seen == line {
                    line_start = i + 1;
                    found = true;
                    break;
                }
            }
        }
        if !found {
            return text.len();
        }
    }

    let mut utf16 = 0u64;
    for (i, ch) in text[line_start..].char_indices() {
        if utf16 >= character || ch == '\n' {
            return line_start + i;
        }
        utf16 += ch.len_utf16() as u64;
    }
    text.len()
}

pub fn uri_to_path(uri: &str) -> String {
    let rest = uri.strip_prefix("file://").unwrap_or(uri);
    // Drop the authority in `file://host/path`; nothing but localhost appears.
    let rest = match rest.find('/') {
        Some(0) => rest,
        Some(i) => &rest[i..],
        None => rest,
    };
    percent_decode(rest)
}

pub fn basename(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).ok();
            if let Some(byte) = hex.and_then(|h| u8::from_str_radix(h, 16).ok()) {
                out.push(byte);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn range(sl: u64, sc: u64, el: u64, ec: u64) -> Value {
        json!({
            "start": { "line": sl, "character": sc },
            "end": { "line": el, "character": ec },
        })
    }

    #[test]
    fn slices_within_one_line() {
        let text = "let a = 1;\nlet b = 2;\n";
        assert_eq!(slice(text, &range(1, 4, 1, 5)), "b");
    }

    #[test]
    fn slices_across_lines() {
        let text = "one\ntwo\nthree\n";
        assert_eq!(slice(text, &range(0, 0, 1, 3)), "one\ntwo");
    }

    #[test]
    fn empty_range_is_empty() {
        let text = "abc\n";
        assert_eq!(slice(text, &range(0, 2, 0, 2)), "");
    }

    /// An emoji is two UTF-16 units. Getting this wrong shifts the selection.
    #[test]
    fn counts_utf16_units() {
        let text = "let x = \"🙂ok\";";
        // 🙂 spans characters 9-10, so "o" starts at character 11.
        assert_eq!(slice(text, &range(0, 11, 0, 13)), "ok");
    }

    #[test]
    fn line_beyond_end_clamps() {
        let text = "a\n";
        assert_eq!(byte_offset(text, 99, 0), text.len());
    }

    #[test]
    fn whole_line_selection_does_not_gain_a_line() {
        // Zed selects line 15 (0-based 14) as 14:0 -> 15:0.
        assert_eq!(mention_end_line((14, 0), (15, 0)), 14);
        // Two whole lines: 14:0 -> 16:0 covers lines 14 and 15.
        assert_eq!(mention_end_line((14, 0), (16, 0)), 15);
        // A partial selection ending mid-line keeps its end line.
        assert_eq!(mention_end_line((14, 2), (15, 7)), 15);
        // Within one line, nothing changes.
        assert_eq!(mention_end_line((14, 0), (14, 9)), 14);
        // A bare cursor stays on its own line.
        assert_eq!(mention_end_line((14, 0), (14, 0)), 14);
    }

    #[test]
    fn truncates_on_char_boundary() {
        // Three-byte characters make the limit land off a boundary.
        let text = "あ".repeat(MAX_SELECTION_BYTES);
        let cut = truncate(text);
        assert!(cut.len() <= MAX_SELECTION_BYTES);
        assert!(cut.chars().all(|c| c == 'あ'), "characters were split");
    }

    #[test]
    fn keeps_short_text_as_is() {
        assert_eq!(truncate("abc".to_string()), "abc");
    }

    #[test]
    fn decodes_file_uri() {
        assert_eq!(uri_to_path("file:///Users/me/a%20b.rs"), "/Users/me/a b.rs");
        assert_eq!(uri_to_path("file:///tmp/x.rs"), "/tmp/x.rs");
    }

    #[test]
    fn takes_the_last_path_segment() {
        assert_eq!(basename("/a/b/c.rs"), "c.rs");
        assert_eq!(basename("c.rs"), "c.rs");
    }
}
