use regex::Regex;

/// Compiled matcher that tests a pattern anchored at the start of the first line
/// that is neither blank nor a comment.
#[derive(Debug, Clone)]
pub struct FirstContentLineMatcher {
    comment_starts: String,
    anchored_pattern: Regex,
    line_has_caret: bool,
}

impl FirstContentLineMatcher {
    pub fn new(comment_starts: &str, pattern: &str) -> Self {
        let anchored = format!(r"\A(?:{pattern})");
        let anchored_pattern = Regex::new(&anchored).expect("valid evidence regex");
        let line_has_caret = pattern.starts_with('^');
        Self {
            comment_starts: comment_starts.to_owned(),
            anchored_pattern,
            line_has_caret,
        }
    }

    pub fn is_match(&self, text: &str) -> bool {
        let Some(offset) = first_content_line_offset(text, &self.comment_starts) else {
            return false;
        };
        if self.line_has_caret && offset > 0 {
            return false;
        }
        self.anchored_pattern.is_match(&text[offset..])
    }
}

/// Byte offset of the first line in `text` that is neither blank nor a comment line,
/// or `None` when every line is blank or a comment.
pub fn first_content_line_offset(text: &str, comment_starts: &str) -> Option<usize> {
    let mut at = 0usize;
    while at < text.len() {
        let rest = &text[at..];
        let mut cursor = at;
        let mut first_non_ws = None;
        for (rel, ch) in rest.char_indices() {
            if ch == '\n' {
                cursor = at + rel + 1;
                break;
            }
            if !is_horizontal_space(ch) {
                first_non_ws = Some(ch);
                break;
            }
        }
        match first_non_ws {
            None => {
                // Either hit `\n` on a blank line (`cursor > at`), or reached EOF on a blank line.
                if cursor > at {
                    at = cursor;
                    continue;
                }
                return None;
            }
            Some(ch) if comment_starts.contains(ch) => {
                match text[at..].find('\n') {
                    Some(nl) => {
                        at += nl + 1;
                        continue;
                    }
                    None => return None,
                }
            }
            Some(_) => return Some(at),
        }
    }
    None
}

fn is_horizontal_space(ch: char) -> bool {
    ch != '\n' && (ch.is_whitespace() || ch == '\u{feff}')
}

/// Build a reusable closure matching `pattern` at the start of the first non-blank,
/// non-comment line of a source string.
pub fn first_content_line_matches(
    comment_starts: &str,
    pattern: &str,
) -> impl Fn(&str) -> bool + Send + Sync + use<> {
    let matcher = FirstContentLineMatcher::new(comment_starts, pattern);
    move |text: &str| matcher.is_match(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_first_non_blank_non_comment_line() {
        let opens_with_key = first_content_line_matches(";#", r"[^\S\n]*key\b");
        assert!(opens_with_key("key"));
        assert!(opens_with_key("\n  \r\n\x0c\n; note\n  # note\nkey=1\n"));
        assert!(opens_with_key("  key=1"));

        assert!(!opens_with_key("other\nkey\n"));
        assert!(!opens_with_key("; key\n"));
        assert!(!opens_with_key("; key"));
        assert!(!opens_with_key("% key\n"));
        assert!(!opens_with_key("\n\n"));
        assert!(!opens_with_key(""));
    }

    #[test]
    fn treats_special_character_class_metacharacters_literally() {
        let evidence = first_content_line_matches(r"]^-\", "x");
        assert!(evidence("] a\n^ b\n- c\n\\ d\nx"));
        assert!(!evidence("a\nx"));
    }

    #[test]
    fn skips_large_runs_of_blank_and_comment_lines_in_linear_time() {
        let opens_with_section = first_content_line_matches("#", r"\[server\]");
        let mut big = "\n".repeat(200_000);
        big.push_str(&"# comment\n".repeat(100_000));
        big.push_str("[server]\n");
        assert!(opens_with_section(&big));
    }
}
