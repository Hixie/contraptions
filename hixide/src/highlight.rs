use crate::ansi::{RESET, Style, sgr_into};
use crate::model::{Line, Span, TokenClass};
use crate::theme::{bracket_style, dialog_style_for, line_bg, style_for};

pub fn span_style(span: &Span) -> Style {
    let base = match (span.cls, span.bracket_depth) {
        (TokenClass::Bracket, Some(depth)) => bracket_style(depth),
        _ => style_for(span.cls),
    };
    with_rich_modifiers(base, span)
}

pub fn overlay_span_style(span: &Span) -> Style {
    with_rich_modifiers(dialog_style_for(span.cls), span)
}

fn with_rich_modifiers(mut style: Style, span: &Span) -> Style {
    if span.bold {
        style.bold = true;
    }
    if span.italic {
        style.italic = true;
    }
    if span.underline {
        style.underline = true;
    }
    if span.strikethrough {
        style.strikethrough = true;
    }
    style
}

pub fn render_line_plain(line: &Line) -> &str {
    &line.text
}

pub fn render_line_colored(line: &Line, color: bool) -> String {
    if !color {
        return line.text.clone();
    }
    let mut out = String::with_capacity(line.text.len() * 2 + 16);
    render_line_colored_into(line, true, &mut out);
    out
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
