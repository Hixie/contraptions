use std::sync::OnceLock;

use regex::Regex;
use unicode_segmentation::UnicodeSegmentation;

use crate::ansi::strip_ansi;
use crate::unicode_width::unicode_width;

fn emoji_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"\p{Extended_Pictographic}|[\x{1F1E6}-\x{1F1FF}]|\u{20E3}")
            .expect("emoji regex")
    })
}

/// Extended grapheme clusters of `text` as a reader sees them.
pub fn graphemes(text: &str) -> Vec<&str> {
    text.graphemes(true).collect()
}

/// Byte offsets `(start, end)` of the extended grapheme cluster containing `byte_index`.
pub fn grapheme_at(text: &str, byte_index: usize) -> (usize, usize) {
    if byte_index >= text.len() {
        return (text.len(), text.len());
    }
    for (idx, g) in text.grapheme_indices(true) {
        let end = idx + g.len();
        if byte_index >= idx && byte_index < end {
            return (idx, end);
        }
    }
    (text.len(), text.len())
}

/// Terminal column width of a single grapheme cluster.
pub fn char_columns(cluster: &str) -> usize {
    let mut chars = cluster.chars();
    let first = chars.next();
    let has_second = chars.next().is_some();
    if first.is_some() && has_second && emoji_regex().is_match(cluster) {
        2
    } else {
        unicode_width(cluster)
    }
}

/// Number of terminal columns `text` occupies.
pub fn columns(text: &str) -> usize {
    text.graphemes(true).map(char_columns).sum()
}

/// Number of terminal columns `text` occupies after ANSI escapes are stripped.
pub fn visible_width(text: &str) -> usize {
    columns(&strip_ansi(text))
}

/// Whether `ch` is a C0, DEL, or C1 control character with no printable glyph.
pub fn is_non_printable_char(ch: char) -> bool {
    let c = ch as u32;
    c < 0x20 || (0x7f..=0x9f).contains(&c)
}

/// Printable glyph or Unicode Control Pictures glyph for `ch`.
pub fn glyph_for(ch: char) -> char {
    let c = ch as u32;
    if c < 0x20 {
        char::from_u32(0x2400 + c).unwrap_or('␦')
    } else if c == 0x7f {
        '␡'
    } else if (0x80..=0x9f).contains(&c) {
        '␦'
    } else {
        ch
    }
}

/// Replace control characters in `text` with their Control Pictures glyphs.
pub fn show_controls(text: &str) -> String {
    text.chars().map(glyph_for).collect()
}

/// Terminal cells filled by `text` after replacing control characters with Control Pictures.
pub fn shown_cells(text: &str) -> Vec<String> {
    cells(&show_controls(text))
}

/// Terminal cells filled by `text` from left to right. Wide characters place `""`
/// in trailing continuation cells; zero-width standalone clusters draw on a space.
pub fn cells(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for g in text.graphemes(true) {
        let width = char_columns(g);
        if width == 0 {
            out.push(format!(" {g}"));
        } else {
            out.push(g.to_owned());
            for _ in 1..width {
                out.push(String::new());
            }
        }
    }
    out
}
