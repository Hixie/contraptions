use crate::model::TokenClass;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GlobSyntax {
    Git,
    Go,
}

fn is_git_class(name: &str) -> bool {
    matches!(
        name,
        "alnum"
            | "alpha"
            | "blank"
            | "cntrl"
            | "digit"
            | "graph"
            | "lower"
            | "print"
            | "punct"
            | "space"
            | "upper"
            | "xdigit"
    )
}

fn is_go_class(name: &str) -> bool {
    is_git_class(name) || matches!(name, "ascii" | "word")
}

/// Assign token classes across `text[start..end]` for a Git wildmatch or Go/Docker glob pattern.
pub fn color_glob(
    text: &str,
    classes: &mut [Option<TokenClass>],
    start: usize,
    end: usize,
    syntax: GlobSyntax,
) {
    let bytes = text.as_bytes();
    let mut brackets = true;
    let mut last_class_end: Option<usize> = None;
    if syntax == GlobSyntax::Go {
        let mut pos = start;
        while pos + 1 < end {
            if bytes[pos] == b':' && bytes[pos + 1] == b']' {
                last_class_end = Some(pos);
            }
            pos += 1;
        }
    }

    let mut at = start;
    while at < end {
        let ch = text[at..end].chars().next().expect("non-empty slice");
        let ch_len = ch.len_utf8();
        if ch == '\\' && at + 1 < end {
            let escaped = text[at + 1..end].chars().next().expect("escaped char");
            let esc_len = escaped.len_utf8();
            classes[at..at + 1].fill(Some(TokenClass::Punctuation));
            classes[at + 1..at + 1 + esc_len].fill(Some(TokenClass::String));
            at += 1 + esc_len;
            continue;
        }
        if ch == '[' && brackets {
            let go_end = match syntax {
                GlobSyntax::Git => None,
                GlobSyntax::Go => Some(last_class_end),
            };
            if let Some(close) = bracket_end(text, at, end, go_end)
                && close > at
            {
                classes[at..close].fill(Some(TokenClass::Regex));
                at = close;
                continue;
            }
            brackets = false;
        }
        let cls = match ch {
            '*' | '?' => TokenClass::Regex,
            '/' => TokenClass::Punctuation,
            _ => TokenClass::String,
        };
        classes[at..at + ch_len].fill(Some(cls));
        at += ch_len;
    }
}

fn bracket_end(
    text: &str,
    open: usize,
    end: usize,
    go_last_class_end: Option<Option<usize>>,
) -> Option<usize> {
    let bytes = text.as_bytes();
    let go = go_last_class_end.is_some();
    let mut at = open + 1;
    if at < end && (bytes[at] == b'^' || (!go && bytes[at] == b'!')) {
        at += 1;
    }
    let mut low: i32 = -1;
    if at < end && bytes[at] == b']' {
        if go {
            return None;
        }
        low = 0x5d;
        at += 1;
    }
    let mut after_class = false;
    let mut no_class_before = at;

    while at < end {
        let ch = text[at..end].chars().next().expect("non-empty slice");
        if ch == ']' {
            return Some(at + 1);
        }
        if ch == '-' && low >= 0 && at + 1 < end && bytes[at + 1] != b']' {
            let escaped = bytes[at + 1] == b'\\';
            let high_at = if escaped { at + 2 } else { at + 1 };
            if high_at >= end {
                return None;
            }
            let high_ch = text[high_at..end].chars().next().expect("range end char");
            let high = high_ch as i32;
            if go && ((!escaped && high == 0x2d) || high < low) {
                return None;
            }
            at = high_at + high_ch.len_utf8();
            low = if !go && high > 0x7f {
                0x80 | (high & 0x3f)
            } else {
                -1
            };
            continue;
        }
        if go && ch == '-' && !after_class {
            return None;
        }
        if ch == '[' && at + 1 < end && bytes[at + 1] == b':' && at >= no_class_before {
            let mut close = at + 2;
            while close < end && bytes[close] != b']' {
                close += 1;
            }
            if close == end && !go {
                return None;
            }
            if close < end && close > at + 2 && bytes[close - 1] == b':' {
                let name = &text[at + 2..close - 1];
                let known = if go {
                    is_go_class(name.strip_prefix('^').unwrap_or(name))
                } else {
                    is_git_class(name)
                };
                if !known {
                    return None;
                }
                at = close + 1;
                low = -1;
                after_class = true;
                continue;
            }
            if let Some(Some(lce)) = go_last_class_end
                && lce >= at + 2
            {
                return None;
            }
            no_class_before = close;
        }
        let escaped = ch == '\\';
        let member_at = if escaped { at + 1 } else { at };
        if member_at >= end {
            return None;
        }
        let member_ch = text[member_at..end].chars().next().expect("member char");
        low = member_ch as i32;
        at = member_at + member_ch.len_utf8();
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn runs(pattern: &str, syntax: GlobSyntax) -> Vec<(String, Option<TokenClass>)> {
        let mut classes = vec![None; pattern.len()];
        color_glob(pattern, &mut classes, 0, pattern.len(), syntax);
        let mut out: Vec<(String, Option<TokenClass>)> = Vec::new();
        for (idx, ch) in pattern.char_indices() {
            let cls = classes[idx];
            if let Some(last) = out.last_mut()
                && last.1 == cls
            {
                last.0.push(ch);
            } else {
                out.push((ch.to_string(), cls));
            }
        }
        out
    }

    #[test]
    fn colors_wildcards_separators_escapes_and_literals() {
        assert_eq!(
            runs("src/**/*.c?", GlobSyntax::Git),
            vec![
                ("src".into(), Some(TokenClass::String)),
                ("/".into(), Some(TokenClass::Punctuation)),
                ("**".into(), Some(TokenClass::Regex)),
                ("/".into(), Some(TokenClass::Punctuation)),
                ("*".into(), Some(TokenClass::Regex)),
                (".c".into(), Some(TokenClass::String)),
                ("?".into(), Some(TokenClass::Regex)),
            ]
        );
        assert_eq!(
            runs(r"a\*b\", GlobSyntax::Git),
            vec![
                ("a".into(), Some(TokenClass::String)),
                ("\\".into(), Some(TokenClass::Punctuation)),
                (r"*b\".into(), Some(TokenClass::String)),
            ]
        );
    }

    #[test]
    fn colors_git_and_go_bracket_expressions() {
        assert_eq!(
            runs(r"[!a]1[^b]2[]x]3[a-\]]4[\]]5", GlobSyntax::Git),
            vec![
                ("[!a]".into(), Some(TokenClass::Regex)),
                ("1".into(), Some(TokenClass::String)),
                ("[^b]".into(), Some(TokenClass::Regex)),
                ("2".into(), Some(TokenClass::String)),
                ("[]x]".into(), Some(TokenClass::Regex)),
                ("3".into(), Some(TokenClass::String)),
                (r"[a-\]]".into(), Some(TokenClass::Regex)),
                ("4".into(), Some(TokenClass::String)),
                (r"[\]]".into(), Some(TokenClass::Regex)),
                ("5".into(), Some(TokenClass::String)),
            ]
        );
        assert_eq!(
            runs("[[:word:]]", GlobSyntax::Git),
            vec![("[[:word:]]".into(), Some(TokenClass::String))]
        );
        assert_eq!(
            runs("[[:word:]]", GlobSyntax::Go),
            vec![("[[:word:]]".into(), Some(TokenClass::Regex))]
        );
        assert_eq!(
            runs("[[:^alpha:]]", GlobSyntax::Go),
            vec![("[[:^alpha:]]".into(), Some(TokenClass::Regex))]
        );
        assert_eq!(
            runs("[[:^alpha:]]", GlobSyntax::Git),
            vec![("[[:^alpha:]]".into(), Some(TokenClass::String))]
        );
        assert_eq!(
            runs("[a-é-[:alpha:]]", GlobSyntax::Git),
            vec![
                ("[a-é-[:alpha:]".into(), Some(TokenClass::Regex)),
                ("]".into(), Some(TokenClass::String)),
            ]
        );
        for invalid in ["[a--]", "[z-a]", "[a-[]", "[a-😀-b]", "[]a]", "[-a]", "[a-]"] {
            assert_eq!(
                runs(invalid, GlobSyntax::Go),
                vec![(invalid.into(), Some(TokenClass::String))],
                "{invalid}"
            );
        }
        for unclosed in [r"[\", r"[a-\"] {
            assert_eq!(
                runs(unclosed, GlobSyntax::Git),
                vec![(unclosed.into(), Some(TokenClass::String))]
            );
            assert_eq!(
                runs(unclosed, GlobSyntax::Go),
                vec![(unclosed.into(), Some(TokenClass::String))]
            );
        }
    }
}
