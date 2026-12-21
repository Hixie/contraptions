use std::fmt::Write as _;

pub type Rgb = [u8; 3];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Style {
    pub fg: Option<Rgb>,
    pub bg: Option<Rgb>,
    pub bold: bool,
    pub dim: bool,
    pub italic: bool,
    pub underline: bool,
    pub strikethrough: bool,
}

pub const CSI: &str = "\x1b[";
pub const OSC: &str = "\x1b]";
pub const BEL: &str = "\x07";
pub const RESET: &str = "\x1b[0m";

pub const fn hex(value: &str) -> Rgb {
    let bytes = value.as_bytes();
    let start = if !bytes.is_empty() && bytes[0] == b'#' {
        1
    } else {
        0
    };
    if bytes.len() < start + 6 {
        return [0, 0, 0];
    }
    [
        hex_byte(bytes[start], bytes[start + 1]),
        hex_byte(bytes[start + 2], bytes[start + 3]),
        hex_byte(bytes[start + 4], bytes[start + 5]),
    ]
}

const fn hex_nibble(b: u8) -> u8 {
    match b {
        b'0'..=b'9' => b - b'0',
        b'a'..=b'f' => b - b'a' + 10,
        b'A'..=b'F' => b - b'A' + 10,
        _ => 0,
    }
}

const fn hex_byte(hi: u8, lo: u8) -> u8 {
    (hex_nibble(hi) << 4) | hex_nibble(lo)
}

/// Build the SGR escape sequence that turns `style` on. Empty string if no-op.
pub fn sgr(style: Style) -> String {
    let mut out = String::new();
    sgr_into(style, &mut out);
    out
}

pub fn sgr_into(style: Style, out: &mut String) {
    let has_any = style.bold
        || style.dim
        || style.italic
        || style.underline
        || style.strikethrough
        || style.fg.is_some()
        || style.bg.is_some();
    if !has_any {
        return;
    }
    out.push_str(CSI);
    let mut first = true;
    let mut push_num = |n: u8, buf: &mut String| {
        if !first {
            buf.push(';');
        }
        first = false;
        let _ = write!(buf, "{n}");
    };
    if style.bold {
        push_num(1, out);
    }
    if style.dim {
        push_num(2, out);
    }
    if style.italic {
        push_num(3, out);
    }
    if style.underline {
        push_num(4, out);
    }
    if style.strikethrough {
        push_num(9, out);
    }
    if let Some([r, g, b]) = style.fg {
        push_num(38, out);
        push_num(2, out);
        push_num(r, out);
        push_num(g, out);
        push_num(b, out);
    }
    if let Some([r, g, b]) = style.bg {
        push_num(48, out);
        push_num(2, out);
        push_num(r, out);
        push_num(g, out);
        push_num(b, out);
    }
    out.push('m');
}

/// Wrap `text` in `style`, resetting afterwards.
pub fn paint(text: &str, style: Style) -> String {
    if text.is_empty() {
        return String::new();
    }
    let open = sgr(style);
    if open.is_empty() {
        return text.to_owned();
    }
    let mut out = String::with_capacity(open.len() + text.len() + RESET.len());
    out.push_str(&open);
    out.push_str(text);
    out.push_str(RESET);
    out
}

/// Strip every CSI (`\x1b[[0-9;?]*[A-Za-z]`) and BEL-terminated OSC (`\x1b][^\x07\x1b]*\x07`)
/// escape sequence from `text`.
pub fn strip_ansi(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for (is_escape, part) in split_ansi(text) {
        if !is_escape {
            out.push_str(part);
        }
    }
    out
}

/// Split `text` into plain segments (`(false, segment)`) and ANSI escape sequences
/// (`(true, escape)`).
pub fn split_ansi(text: &str) -> Vec<(bool, &str)> {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut plain_start = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == 0x1b && i + 1 < bytes.len() {
            if bytes[i + 1] == b'[' {
                let mut j = i + 2;
                while j < bytes.len() && (bytes[j].is_ascii_digit() || bytes[j] == b';' || bytes[j] == b'?') {
                    j += 1;
                }
                if j < bytes.len() && bytes[j].is_ascii_alphabetic() {
                    if i > plain_start {
                        out.push((false, &text[plain_start..i]));
                    }
                    out.push((true, &text[i..=j]));
                    i = j + 1;
                    plain_start = i;
                    continue;
                }
            } else if bytes[i + 1] == b']' {
                let mut j = i + 2;
                while j < bytes.len() && bytes[j] != 0x07 && bytes[j] != 0x1b {
                    j += 1;
                }
                if j < bytes.len() && bytes[j] == 0x07 {
                    if i > plain_start {
                        out.push((false, &text[plain_start..i]));
                    }
                    out.push((true, &text[i..=j]));
                    i = j + 1;
                    plain_start = i;
                    continue;
                }
            }
        }
        i += 1;
    }
    if plain_start < bytes.len() || out.is_empty() {
        out.push((false, &text[plain_start..]));
    }
    out
}

/// Number of Unicode scalar values (`char`s) in `s`.
pub fn cp_len(s: &str) -> usize {
    s.chars().count()
}

pub mod term {
    use super::{BEL, CSI, OSC, Rgb};
    use std::fmt::Write as _;

    pub const ENTER_ALT_SCREEN: &str = "\x1b[?1049h";
    pub const LEAVE_ALT_SCREEN: &str = "\x1b[?1049l";
    pub const ENABLE_MOUSE: &str = "\x1b[?1000h\x1b[?1006h";
    pub const DISABLE_MOUSE: &str = "\x1b[?1006l\x1b[?1000l";
    pub const REPORT_ALL_KEYS: &str = "\x1b[>29u";
    pub const REPORT_KEYS_AS_BEFORE: &str = "\x1b[<u";
    pub const ENABLE_BRACKETED_PASTE: &str = "\x1b[?2004h";
    pub const DISABLE_BRACKETED_PASTE: &str = "\x1b[?2004l";
    pub const HIDE_CURSOR: &str = "\x1b[?25l";
    pub const SHOW_CURSOR: &str = "\x1b[?25h";
    pub const CLEAR_LINE: &str = "\x1b[2K";
    pub const HOME: &str = "\x1b[H";
    pub const RESET_DEFAULT_BG: &str = "\x1b]111\x07";
    pub const LINK_END: &str = "\x1b]8;;\x07";

    pub fn move_to(row: usize, col: usize) -> String {
        format!("{CSI}{row};{col}H")
    }

    pub fn set_default_bg(rgb: Rgb) -> String {
        format!("{OSC}11;#{:02x}{:02x}{:02x}{BEL}", rgb[0], rgb[1], rgb[2])
    }

    pub fn link_start(url: &str) -> String {
        let mut safe = String::with_capacity(url.len() + 8);
        for ch in url.chars() {
            if ('!'..='~').contains(&ch) {
                safe.push(ch);
            } else {
                let mut buf = [0u8; 4];
                for &b in ch.encode_utf8(&mut buf).as_bytes() {
                    let _ = write!(safe, "%{b:02X}");
                }
            }
        }
        format!("{OSC}8;;{safe}{BEL}")
    }

    pub fn hyperlink(url: &str, text: &str) -> String {
        format!("{}{text}{LINK_END}", link_start(url))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_parses_valid_rgb_and_falls_back_on_short_or_malformed_inputs() {
        assert_eq!(hex("#1a2B3c"), [0x1a, 0x2b, 0x3c]);
        assert_eq!(hex("ff8000"), [0xff, 0x80, 0x00]);
        assert_eq!(hex("#abcdef_extra"), [0xab, 0xcd, 0xef]);

        for short in ["", "#", "#12345", "12345"] {
            assert_eq!(hex(short), [0, 0, 0], "short input {short:?}");
        }
        assert_eq!(hex("#gg10zz"), [0x00, 0x10, 0x00]);
        assert_ne!(hex("#gg10zz"), hex("#ff10ff"));
    }

    #[test]
    fn sgr_paint_hyperlinks_and_ansi_stripping_preserve_plain_text() {
        assert_eq!(sgr(Style::default()), "");
        assert_eq!(paint("plain", Style::default()), "plain");
        assert_eq!(
            paint(
                "",
                Style {
                    bold: true,
                    ..Style::default()
                }
            ),
            ""
        );

        let full = Style {
            fg: Some([1, 2, 3]),
            bg: Some([4, 5, 6]),
            bold: true,
            dim: true,
            italic: true,
            underline: true,
            strikethrough: true,
        };
        assert_eq!(sgr(full), "\x1b[1;2;3;4;9;38;2;1;2;3;48;2;4;5;6m");
        let painted = paint("hello", full);
        assert_ne!(painted, "hello");
        assert!(painted.ends_with(RESET));
        assert_eq!(strip_ansi(&painted), "hello");

        let linked = term::hyperlink("https://example.com/a b", &painted);
        assert!(linked.contains("https://example.com/a%20b"));
        assert_eq!(strip_ansi(&linked), "hello");
        assert_eq!(term::move_to(3, 7), "\x1b[3;7H");
        assert_eq!(term::set_default_bg([0x0a, 0x1b, 0x2c]), "\x1b]11;#0a1b2c\x07");

        // Incomplete CSI and ESC-aborted OSC sequences remain untouched in plain output.
        assert_eq!(strip_ansi("keep\x1b[31"), "keep\x1b[31");
        assert_eq!(strip_ansi("\x1b]8;;url\x1bplain"), "\x1b]8;;url\x1bplain");
        assert_eq!(split_ansi(""), vec![(false, "")]);

        assert_eq!(cp_len("a🦀b"), 3);
        assert_ne!(cp_len("a🦀b"), "a🦀b".len());
    }
}
