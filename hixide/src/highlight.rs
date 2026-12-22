use crate::ansi::{RESET, Style, sgr_into};
use crate::model::{Line, Span, TokenClass};
use crate::theme::{bracket_style, dialog_style_for, line_bg, style_for};

pub fn span_style(span: &Span) -> Style {
    let base = match (span.cls, span.bracket_depth()) {
        (TokenClass::Bracket, Some(depth)) => bracket_style(depth),
        _ => style_for(span.cls),
    };
    with_rich_modifiers(base, span)
}

pub fn overlay_span_style(span: &Span) -> Style {
    with_rich_modifiers(dialog_style_for(span.cls), span)
}

fn with_rich_modifiers(mut style: Style, span: &Span) -> Style {
    if span.bold() {
        style.bold = true;
    }
    if span.italic() {
        style.italic = true;
    }
    if span.underline() {
        style.underline = true;
    }
    if span.strikethrough() {
        style.strikethrough = true;
    }
    style
}

pub fn render_line_colored_into(line: &Line, color: bool, out: &mut String) {
    if !color {
        out.push_str(&line.text);
        return;
    }
    let bg = line.bg.map(line_bg);
    for span in &line.spans {
        if span.text.is_empty() {
            continue;
        }
        let mut style = span_style(span);
        if let Some(bg_rgb) = bg {
            style.bg = Some(bg_rgb);
        }
        let before = out.len();
        sgr_into(style, out);
        let opened = out.len() > before;
        out.push_str(&span.text);
        if opened {
            out.push_str(RESET);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ansi::strip_ansi;
    use crate::model::LineBg;

    #[test]
    fn span_and_overlay_styles_apply_rainbow_brackets_and_text_modifiers() {
        let b0 = Span::bracket(0, "(", 0);
        let b1 = Span::bracket(1, "(", 1);
        let b6 = Span::bracket(2, "(", 6);
        let plain_bracket = Span::simple(0, "(", TokenClass::Bracket);

        assert_eq!(span_style(&b0), span_style(&b6));
        assert_ne!(span_style(&b0), span_style(&b1));
        assert_ne!(span_style(&b0), span_style(&plain_bracket));

        let mut rich = Span::simple(0, "note", TokenClass::Comment);
        rich.set_bold(true);
        rich.set_italic(true);
        rich.set_underline(true);
        rich.set_strikethrough(true);

        let s = span_style(&rich);
        assert!(s.bold && s.italic && s.underline && s.strikethrough);
        let ov = overlay_span_style(&rich);
        assert!(ov.bold && ov.italic && ov.underline && ov.strikethrough);
        assert_ne!(s.fg, ov.fg);
    }

    #[test]
    fn render_line_colored_into_skips_empty_spans_and_applies_diff_backgrounds() {
        let mut line = Line::with_spans(
            "fn x",
            vec![
                Span::simple(0, "", TokenClass::Keyword),
                Span::simple(0, "fn", TokenClass::Keyword),
                Span::simple(2, " ", TokenClass::Whitespace),
                Span::simple(3, "x", TokenClass::Identifier),
            ],
        );

        let mut plain_out = String::new();
        line.bg = Some(LineBg::Add);
        render_line_colored_into(&line, false, &mut plain_out);
        assert_eq!(plain_out, "fn x");
        assert!(!plain_out.contains('\x1b'));

        line.bg = None;
        let mut no_bg_out = String::new();
        render_line_colored_into(&line, true, &mut no_bg_out);
        assert_ne!(no_bg_out, "fn x");
        assert_eq!(strip_ansi(&no_bg_out), "fn x");
        // Empty span produces no escape sequence and uncolored whitespace emits no RESET.
        assert_eq!(no_bg_out.matches(RESET).count(), 2);

        line.bg = Some(LineBg::Add);
        let mut add_out = String::new();
        render_line_colored_into(&line, true, &mut add_out);

        line.bg = Some(LineBg::Del);
        let mut del_out = String::new();
        render_line_colored_into(&line, true, &mut del_out);

        assert_ne!(add_out, no_bg_out);
        assert_ne!(add_out, del_out);
        assert_eq!(strip_ansi(&add_out), "fn x");
        // With a row background tint, the whitespace span also carries background SGR + RESET.
        assert_eq!(add_out.matches(RESET).count(), 3);
    }
}
