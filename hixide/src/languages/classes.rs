use crate::languages::Highlighter;
use crate::lines::compute_line_starts;
use crate::model::{Line, Span, TokenClass};

pub fn is_opening_bracket(ch: char) -> bool {
    matches!(ch, '(' | '[' | '{' | '⟨' | '⦃' | '⟦')
}

/// Build colored `Line`s from a byte-indexed slice `classes` (`classes.len() >= text.len()`).
/// Characters with `None` default to `TokenClass::Plain`; whitespace outside literal tokens
/// receives `TokenClass::Whitespace`.
pub fn lines_from_classes(text: &str, classes: &[Option<TokenClass>]) -> Vec<Line> {
    let starts = compute_line_starts(text);
    lines_from_classes_with_starts(text, classes, &starts)
}

pub fn lines_from_classes_with_starts(
    text: &str,
    classes: &[Option<TokenClass>],
    line_starts: &[usize],
) -> Vec<Line> {
    let class_at = |offset: usize, ch: char| -> TokenClass {
        let claimed = classes.get(offset).copied().flatten();
        if !ch.is_whitespace() {
            return claimed.unwrap_or(TokenClass::Plain);
        }
        match claimed {
            Some(c) if c.is_literal_content() => c,
            _ => TokenClass::Whitespace,
        }
    };

    let mut lines = Vec::with_capacity(line_starts.len());
    let mut depth = 0usize;

    for (line_idx, &start) in line_starts.iter().enumerate() {
        let end = if line_idx + 1 < line_starts.len() {
            line_starts[line_idx + 1] - 1
        } else {
            text.len()
        };
        let line_str = &text[start..end];
        let mut spans = Vec::new();
        let mut column = 0usize;
        let mut iter = line_str.char_indices().peekable();

        while let Some((rel, ch)) = iter.next() {
            let abs = start + rel;
            let cls = class_at(abs, ch);
            if cls == TokenClass::Bracket {
                let seg_end = rel + ch.len_utf8();
                let segment = &line_str[rel..seg_end];
                let bracket_depth = if is_opening_bracket(ch) {
                    let cur = depth;
                    depth += 1;
                    cur
                } else {
                    depth = depth.saturating_sub(1);
                    depth
                };
                spans.push(Span::bracket(column, segment, bracket_depth));
                column += 1;
            } else {
                let mut seg_end = rel + ch.len_utf8();
                let mut char_count = 1usize;
                while let Some(&(next_rel, next_ch)) = iter.peek() {
                    let next_cls = class_at(start + next_rel, next_ch);
                    if next_cls != cls || next_cls == TokenClass::Bracket {
                        break;
                    }
                    iter.next();
                    seg_end = next_rel + next_ch.len_utf8();
                    char_count += 1;
                }
                spans.push(Span::simple(column, &line_str[rel..seg_end], cls));
                column += char_count;
            }
        }

        if start == end
            && let Some(Some(inside)) = classes.get(start)
            && inside.is_comment()
        {
            spans.push(Span::simple(0, "", *inside));
        }

        lines.push(Line::with_spans(line_str, spans));
    }

    lines
}

/// Flatten colored `lines` back into a byte-indexed `Vec<Option<TokenClass>>` (including
/// the `\n` byte between consecutive lines), for embedded language stretches.
pub fn classes_from_lines(lines: &[Line]) -> Vec<Option<TokenClass>> {
    let mut out = Vec::new();
    for (idx, line) in lines.iter().enumerate() {
        for span in &line.spans {
            out.resize(out.len() + span.text.len(), Some(span.cls));
        }
        if idx + 1 < lines.len() {
            let nl_cls = match line.spans.last() {
                Some(last) if last.text.is_empty() => last.cls,
                _ => TokenClass::Whitespace,
            };
            out.push(Some(nl_cls));
        }
    }
    out
}

type ColorLinesFn = Box<dyn Fn(&str) -> Vec<Line> + Send + Sync>;

pub struct RecoloringHighlighter {
    text: String,
    lines: Vec<Line>,
    color_fn: ColorLinesFn,
}

impl RecoloringHighlighter {
    pub fn new(
        initial: &str,
        color_fn: impl Fn(&str) -> Vec<Line> + Send + Sync + 'static,
    ) -> Self {
        let lines = color_fn(initial);
        Self {
            text: initial.to_owned(),
            lines,
            color_fn: Box::new(color_fn),
        }
    }
}

impl Highlighter for RecoloringHighlighter {
    fn lines(&self) -> &[Line] {
        &self.lines
    }

    fn update(&mut self, text: &str) -> &[Line] {
        if text != self.text {
            self.text.clear();
            self.text.push_str(text);
            self.lines = (self.color_fn)(text);
        }
        &self.lines
    }
}
