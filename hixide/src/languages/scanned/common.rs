use crate::languages::structure::{LocatedEntry, TreeEntry};
use crate::model::TokenClass;

#[derive(Debug, Clone)]
pub struct ArenaEntry {
    pub entry: LocatedEntry,
    pub children: Vec<usize>,
}

/// Convert an index-based entry arena and root list into `Vec<TreeEntry>` iteratively.
pub fn build_tree_entries(arena: &[ArenaEntry], roots: &[usize]) -> Vec<TreeEntry> {
    enum Step<'a> {
        Enter(usize),
        Leave(&'a [usize]),
    }

    let mut stack: Vec<Step<'_>> = Vec::with_capacity(roots.len() * 2);
    for &root in roots.iter().rev() {
        stack.push(Step::Enter(root));
    }

    let mut built: Vec<TreeEntry> = Vec::with_capacity(roots.len());
    while let Some(step) = stack.pop() {
        match step {
            Step::Enter(id) => {
                let node = &arena[id];
                built.push(TreeEntry {
                    entry: node.entry.clone(),
                    children: Vec::new(),
                });
                if !node.children.is_empty() {
                    stack.push(Step::Leave(&node.children));
                    for &child in node.children.iter().rev() {
                        stack.push(Step::Enter(child));
                    }
                }
            }
            Step::Leave(child_ids) => {
                let split_at = built.len() - child_ids.len();
                let children = built.split_off(split_at);
                if let Some(parent) = built.last_mut() {
                    parent.children = children;
                }
            }
        }
    }
    built
}

/// Byte index of the next UTF-8 `char` boundary after `offset`, clamped to `text.len()`.
#[inline]
pub fn next_char_boundary(text: &str, offset: usize) -> usize {
    if offset >= text.len() {
        return text.len();
    }
    let bytes = text.as_bytes();
    let mut next = offset + 1;
    while next < bytes.len() && (bytes[next] & 0xc0) == 0x80 {
        next += 1;
    }
    next
}

/// Byte index of the previous UTF-8 `char` boundary before `offset`, or `0`.
#[inline]
pub fn prev_char_boundary(text: &str, offset: usize) -> usize {
    if offset == 0 {
        return 0;
    }
    let bytes = text.as_bytes();
    let mut prev = offset.min(bytes.len()) - 1;
    while prev > 0 && (bytes[prev] & 0xc0) == 0x80 {
        prev -= 1;
    }
    prev
}

/// Byte offset of the start of the first line in `text` that is neither blank
/// nor a comment line starting with one of `comment_starts` after leading non-`\n` whitespace.
pub fn first_content_line_offset(text: &str, comment_starts: &[u8]) -> usize {
    let bytes = text.as_bytes();
    let mut line_start = 0usize;
    while line_start < bytes.len() {
        let mut at = line_start;
        while at < bytes.len() {
            let ch = text[at..].chars().next().unwrap_or('\n');
            if ch != '\n' && ch.is_whitespace() {
                at += ch.len_utf8();
            } else {
                break;
            }
        }
        if at >= bytes.len() {
            return line_start;
        }
        if bytes[at] == b'\n' {
            line_start = at + 1;
            continue;
        }
        if comment_starts.contains(&bytes[at]) {
            if let Some(rel_nl) = bytes[at..].iter().position(|&b| b == b'\n') {
                line_start = at + rel_nl + 1;
                continue;
            }
            return line_start;
        }
        return line_start;
    }
    bytes.len()
}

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
    let stripped = name.strip_prefix('^').unwrap_or(name);
    is_git_class(stripped) || matches!(stripped, "ascii" | "word")
}

/// Assign token classes to each byte of the glob pattern in `text[start..end]`.
pub fn color_glob(
    text: &str,
    classes: &mut [Option<TokenClass>],
    start: usize,
    end: usize,
    syntax: GlobSyntax,
) {
    let bytes = text.as_bytes();
    let mut brackets = true;
    let mut last_class_end: Option<usize> = if syntax == GlobSyntax::Go {
        Some(0)
    } else {
        None
    };
    let mut go_last_colon_bracket: isize = -1;
    if syntax == GlobSyntax::Go {
        let mut i = start;
        while i + 1 < end {
            if bytes[i] == b':' && bytes[i + 1] == b']' {
                go_last_colon_bracket = i as isize;
            }
            i += 1;
        }
        let _ = last_class_end.take();
    }

    let mut at = start;
    while at < end {
        let b = bytes[at];
        if b == b'\\' && at + 1 < end {
            classes[at] = Some(TokenClass::Punctuation);
            let escaped_end = next_char_boundary(text, at + 1).min(end);
            classes[at + 1..escaped_end].fill(Some(TokenClass::String));
            at = escaped_end;
            continue;
        }
        if b == b'[' && brackets {
            let go_hint = (syntax == GlobSyntax::Go).then_some(go_last_colon_bracket);
            if let Some(close) = bracket_end(text, at, end, go_hint) {
                classes[at..close].fill(Some(TokenClass::Regex));
                at = close;
                continue;
            }
            brackets = false;
        }
        let next = next_char_boundary(text, at).min(end);
        let cls = match b {
            b'*' | b'?' => TokenClass::Regex,
            b'/' => TokenClass::Punctuation,
            _ => TokenClass::String,
        };
        classes[at..next].fill(Some(cls));
        at = next;
    }
}

fn bracket_end(
    text: &str,
    open: usize,
    end: usize,
    go_last_class_end: Option<isize>,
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
        let b = bytes[at];
        if b == b']' {
            return Some(at + 1);
        }
        if b == b'-' && low >= 0 && at + 1 < end && bytes[at + 1] != b']' {
            let escaped = bytes[at + 1] == b'\\';
            let high_at = if escaped { at + 2 } else { at + 1 };
            let high_ch = if high_at < end {
                text[high_at..end].chars().next()
            } else {
                None
            };
            let high = high_ch.map_or(-1, |c| c as i32);
            if go && ((!escaped && high == 0x2d) || high < low) {
                return None;
            }
            at = match high_ch {
                Some(c) => (high_at + c.len_utf8()).min(end + 1),
                None => high_at + 1,
            };
            low = if !go && high > 0x7f {
                0x80 | (high & 0x3f)
            } else {
                -1
            };
            continue;
        }
        if go && b == b'-' && !after_class {
            return None;
        }
        if b == b'[' && at + 1 < end && bytes[at + 1] == b':' && at >= no_class_before {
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
                    is_go_class(name)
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
            if let Some(last_ce) = go_last_class_end
                && last_ce >= (at + 2) as isize
            {
                return None;
            }
            no_class_before = close;
        }
        let escaped = b == b'\\';
        let member_at = if escaped { at + 1 } else { at };
        if member_at >= end {
            return None;
        }
        let ch = text[member_at..end].chars().next()?;
        low = ch as i32;
        at = member_at + ch.len_utf8();
    }
    None
}
