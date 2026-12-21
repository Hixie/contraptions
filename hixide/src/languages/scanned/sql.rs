use std::collections::{HashMap, HashSet};
use std::sync::{Arc, OnceLock};

use regex::Regex;

use crate::diffremap::remap_structure;
use crate::languages::classes::{RecoloringHighlighter, lines_from_classes};
use crate::languages::scanned::common::next_char_boundary;
use crate::languages::structure::{LocatedEntry, TreeEntry, scanned_document};
use crate::languages::{Highlighter, HunkStructureContext, Language, LanguageMetadata};
use crate::model::{Document, Line, StructureKind, StructureNode, TokenClass};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TokenKind {
    Word,
    Quoted,
    String,
    Comment,
    Number,
    Parameter,
    Operator,
    Punctuation,
    Bracket,
    End,
    Body,
    BodyEnd,
    Executed,
    Command,
    Other,
}

impl TokenKind {
    fn base_class(self) -> Option<TokenClass> {
        Some(match self {
            Self::Word | Self::Quoted => TokenClass::Identifier,
            Self::String => TokenClass::String,
            Self::Comment => TokenClass::Comment,
            Self::Number => TokenClass::Number,
            Self::Parameter => TokenClass::Parameter,
            Self::Operator => TokenClass::Operator,
            Self::Punctuation | Self::End | Self::Body | Self::BodyEnd | Self::Executed => {
                TokenClass::Punctuation
            }
            Self::Bracket => TokenClass::Bracket,
            Self::Command => TokenClass::Keyword,
            Self::Other => return None,
        })
    }
}

#[derive(Clone, Copy)]
struct Token {
    kind: TokenKind,
    start: usize,
    end: usize,
    body: usize,
}

fn word_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\A[\p{L}_][\p{L}\p{N}_$]*").unwrap())
}

fn string_prefix_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\A(?i:[ebxn]|u&|_[a-z0-9]+)'").unwrap())
}

fn parameter_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r#"\A(?:\$[0-9]+|\$[\p{L}_][\p{L}\p{N}_]*|\?[0-9]+|:'[^'\n]*'|:"[^"\n]*"|(?::|@@?)[\p{L}_][\p{L}\p{N}_$]*)"#,
        )
        .unwrap()
    })
}

fn dollar_quote_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\A\$(?:[\p{L}_][\p{L}\p{N}_]*)?\$").unwrap())
}

fn psql_copy_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\A(?i)\\copy\b.*\bfrom\s+p?stdin\b").unwrap())
}

fn is_name_char(ch: char) -> bool {
    ch.is_alphabetic()
        || ch.is_numeric()
        || matches!(ch, '_' | '$' | ')' | ']' | '"' | '\'' | '`')
}

fn match_copy_data_end(text: &str, at: usize) -> Option<usize> {
    if !text[at..].starts_with("\\.") {
        return None;
    }
    let bytes = text.as_bytes();
    let mut p = at + 2;
    while p < bytes.len() && (bytes[p] == b' ' || bytes[p] == b'\t') {
        p += 1;
    }
    if p >= bytes.len()
        || bytes[p] == b'\n'
        || (bytes[p] == b'\r' && bytes.get(p + 1) == Some(&b'\n'))
    {
        Some(at + 2)
    } else {
        None
    }
}

fn match_sql_number(text: &str, at: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let b0 = *bytes.get(at)?;
    if b0 == b'0' {
        match bytes.get(at + 1) {
            Some(b'x' | b'X')
                if bytes
                    .get(at + 2)
                    .is_some_and(|b| b.is_ascii_hexdigit() || *b == b'_') =>
            {
                let mut p = at + 3;
                while p < bytes.len() && (bytes[p].is_ascii_hexdigit() || bytes[p] == b'_') {
                    p += 1;
                }
                return Some(p);
            }
            Some(b'b' | b'B')
                if bytes
                    .get(at + 2)
                    .is_some_and(|b| matches!(*b, b'0' | b'1' | b'_')) =>
            {
                let mut p = at + 3;
                while p < bytes.len() && matches!(bytes[p], b'0' | b'1' | b'_') {
                    p += 1;
                }
                return Some(p);
            }
            Some(b'o' | b'O')
                if bytes
                    .get(at + 2)
                    .is_some_and(|b| matches!(*b, b'0'..=b'7' | b'_')) =>
            {
                let mut p = at + 3;
                while p < bytes.len() && matches!(bytes[p], b'0'..=b'7' | b'_') {
                    p += 1;
                }
                return Some(p);
            }
            _ => {}
        }
    }

    let mut p = at;
    if b0.is_ascii_digit() {
        p += 1;
        while p < bytes.len() && (bytes[p].is_ascii_digit() || bytes[p] == b'_') {
            p += 1;
        }
        if bytes.get(p) == Some(&b'.') && bytes.get(p + 1) != Some(&b'.') {
            p += 1;
            while p < bytes.len() && (bytes[p].is_ascii_digit() || bytes[p] == b'_') {
                p += 1;
            }
        }
    } else if b0 == b'.' && bytes.get(at + 1).is_some_and(u8::is_ascii_digit) {
        p += 2;
        while p < bytes.len() && (bytes[p].is_ascii_digit() || bytes[p] == b'_') {
            p += 1;
        }
    } else {
        return None;
    }

    if matches!(bytes.get(p), Some(b'e' | b'E')) {
        let mut exp = p + 1;
        if matches!(bytes.get(exp), Some(b'+' | b'-')) {
            exp += 1;
        }
        if bytes.get(exp).is_some_and(u8::is_ascii_digit) {
            exp += 1;
            while exp < bytes.len() && bytes[exp].is_ascii_digit() {
                exp += 1;
            }
            p = exp;
        }
    }
    Some(p)
}

fn match_sql_operator(text: &str, at: usize, mysql: bool) -> Option<usize> {
    let bytes = text.as_bytes();
    if !mysql && text[at..].starts_with("::") {
        return Some(at + 2);
    }
    if text[at..].starts_with(":=") {
        return Some(at + 2);
    }
    let mut p = at;
    while p < bytes.len() {
        let b = bytes[p];
        let ok = if matches!(
            b,
            b'+' | b'*' | b'<' | b'>' | b'=' | b'~' | b'!' | b'%' | b'^' | b'&' | b'|' | b'?'
        ) || (!mysql && (b == b'@' || b == b'#'))
        {
            true
        } else if b == b'/' {
            bytes.get(p + 1) != Some(&b'*')
        } else if b == b'-' {
            if !mysql {
                bytes.get(p + 1) != Some(&b'-')
            } else if bytes.get(p + 1) == Some(&b'-') {
                !(p + 2 >= bytes.len()
                    || text[p + 2..]
                        .chars()
                        .next()
                        .is_some_and(char::is_whitespace))
            } else {
                true
            }
        } else {
            false
        };
        if ok {
            p += 1;
        } else {
            break;
        }
    }
    (p > at).then_some(p)
}

fn match_mysql_line_comment(text: &str, at: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    if bytes.get(at) == Some(&b'#') {
        return Some(at + 1);
    }
    if text[at..].starts_with("--") {
        if at + 2 >= bytes.len() {
            return Some(at + 2);
        }
        let ch = text[at + 2..].chars().next().unwrap_or(' ');
        if ch.is_whitespace() {
            return Some(at + 2 + ch.len_utf8());
        }
    }
    None
}

fn match_mysql_executed_comment(text: &str, at: usize) -> Option<usize> {
    if !text[at..].starts_with("/*!") {
        return None;
    }
    let bytes = text.as_bytes();
    let mut p = at + 3;
    while p < bytes.len() && bytes[p].is_ascii_digit() {
        p += 1;
    }
    Some(p)
}

fn match_delimiter(text: &str, at: usize) -> Option<(String, usize)> {
    if !text
        .get(at..at + "delimiter".len())
        .is_some_and(|s| s.eq_ignore_ascii_case("delimiter"))
    {
        return None;
    }
    let bytes = text.as_bytes();
    let mut p = at + "delimiter".len();
    let ws_start = p;
    while p < bytes.len() && (bytes[p] == b' ' || bytes[p] == b'\t') {
        p += 1;
    }
    if p == ws_start {
        return None;
    }
    let term_start = p;
    while p < bytes.len() {
        let ch = text[p..].chars().next().unwrap_or(' ');
        if ch.is_ascii_alphanumeric()
            || ch == '_'
            || ch.is_whitespace()
            || matches!(ch, '\'' | '"' | '(')
        {
            break;
        }
        p += ch.len_utf8();
    }
    if p == term_start {
        return None;
    }
    let term_end = p;
    while p < bytes.len() && (bytes[p] == b' ' || bytes[p] == b'\t') {
        p += 1;
    }
    let eol = p >= bytes.len()
        || bytes[p] == b'\n'
        || (bytes[p] == b'\r' && bytes.get(p + 1) == Some(&b'\n'));
    eol.then(|| (text[term_start..term_end].to_owned(), term_end))
}

fn quoted_end(text: &str, open: usize, escapes: bool, limit: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let quote = bytes[open];
    let mut at = open + 1;
    while at < limit {
        let b = bytes[at];
        if escapes && b == b'\\' {
            at = if at + 1 < limit {
                next_char_boundary(text, at + 1).min(limit)
            } else {
                limit
            };
        } else if b == quote {
            if at + 1 >= limit || bytes[at + 1] != quote {
                return Some(at + 1);
            }
            at += 2;
        } else {
            at = next_char_boundary(text, at).min(limit);
        }
    }
    None
}

fn block_comment_end(text: &str, open: usize, nests: bool, limit: usize) -> usize {
    let bytes = text.as_bytes();
    let mut depth = 0usize;
    let mut at = open;
    while at + 1 < limit {
        if bytes[at] == b'/' && bytes[at + 1] == b'*' && (nests || depth == 0) {
            depth += 1;
            at += 2;
        } else if bytes[at] == b'*' && bytes[at + 1] == b'/' {
            depth -= 1;
            at += 2;
            if depth == 0 {
                return at;
            }
        } else {
            at = next_char_boundary(text, at);
        }
    }
    limit
}

struct DollarTagFinder {
    positions: HashMap<String, Vec<usize>>,
    passed: HashMap<String, usize>,
}

impl DollarTagFinder {
    fn new(text: &str) -> Self {
        let mut positions: HashMap<String, Vec<usize>> = HashMap::new();
        let bytes = text.as_bytes();
        let mut search = 0usize;
        while let Some(rel) = bytes[search..].iter().position(|&b| b == b'$') {
            let at = search + rel;
            if let Some(m) = dollar_quote_re().find(&text[at..]) {
                let tag = text[at..at + m.end()].to_owned();
                positions.entry(tag).or_default().push(at);
            }
            search = at + 1;
        }
        Self {
            positions,
            passed: HashMap::new(),
        }
    }

    fn find(&mut self, tag: &str, from: usize) -> Option<usize> {
        let found = self.positions.get(tag)?;
        let idx = self.passed.entry(tag.to_owned()).or_insert(0);
        while *idx < found.len() && found[*idx] < from {
            *idx += 1;
        }
        found.get(*idx).copied()
    }
}

struct Lexed {
    tokens: Vec<Token>,
    comments: Vec<Token>,
    mysql: bool,
    unclosed: bool,
}

#[derive(Clone, Copy)]
struct Level {
    end: usize,
    closer: Option<(TokenKind, usize)>,
    body: usize,
}

fn holds_mysql(text: &str, lexed: &Lexed) -> bool {
    if lexed
        .comments
        .iter()
        .any(|c| c.body == 0 && text[c.start..].starts_with("/*!"))
    {
        return true;
    }
    lexed.tokens.iter().enumerate().any(|(index, token)| {
        let prev_is_boundary =
            index == 0 || lexed.tokens[index - 1].kind == TokenKind::End;
        token.body == 0
            && prev_is_boundary
            && (text.as_bytes()[token.start] == b'#'
                || (token.kind == TokenKind::Word
                    && text[token.start..token.end].eq_ignore_ascii_case("delimiter")
                    && match_delimiter(text, token.start).is_some()))
    })
}

fn tokenize(text: &str) -> Lexed {
    let postgresql = lex(text, false);
    if holds_mysql(text, &postgresql) {
        return lex(text, true);
    }
    if !postgresql.unclosed {
        return postgresql;
    }
    let mysql = lex(text, true);
    if mysql.unclosed { postgresql } else { mysql }
}

fn lex(text: &str, mysql: bool) -> Lexed {
    let bytes = text.as_bytes();
    let mut tokens: Vec<Token> = Vec::new();
    let mut comments: Vec<Token> = Vec::new();
    let mut levels: Vec<Level> = vec![Level {
        end: bytes.len(),
        closer: None,
        body: 0,
    }];
    let mut terminator = ";".to_owned();
    let mut next_terminator = bytes.len();
    let mut line_start = true;
    let mut find_tag: Option<DollarTagFinder> = None;
    let mut copying = false;
    let mut copy_pending = false;
    let mut unclosed = false;

    let word_of = |tok: Option<Token>, cur_body: usize| -> String {
        match tok {
            Some(t) if t.body == cur_body && t.kind == TokenKind::Word => {
                text[t.start..t.end].to_lowercase()
            }
            _ => String::new(),
        }
    };

    let push_tok = |kind: TokenKind,
                    start: usize,
                    end: usize,
                    cur_body: usize,
                    levels_len: usize,
                    copying: &mut bool,
                    tokens: &mut Vec<Token>,
                    comments: &mut Vec<Token>|
     -> usize {
        if kind == TokenKind::End {
            *copying = false;
        } else if kind == TokenKind::Word && !mysql && levels_len == 1 {
            let prev = tokens.last().copied();
            if word_of(prev, cur_body) == "from"
                && text[start..end].eq_ignore_ascii_case("stdin")
            {
                *copying = true;
            }
        }
        let tok = Token {
            kind,
            start,
            end,
            body: cur_body,
        };
        if kind == TokenKind::Comment {
            comments.push(tok);
        } else {
            tokens.push(tok);
        }
        end
    };

    let clamp_end = |raw_end: usize,
                     at: usize,
                     level_end: usize,
                     terminator: &str,
                     next_terminator: &mut usize|
     -> usize {
        if terminator != ";" && *next_terminator <= at {
            let after = next_char_boundary(text, at);
            *next_terminator = text[after..]
                .find(terminator)
                .map_or(bytes.len(), |rel| after + rel);
        }
        raw_end.min(level_end).min(*next_terminator)
    };

    let line_end_in_level = |from: usize, level_end: usize| -> usize {
        bytes[from..level_end]
            .iter()
            .position(|&b| b == b'\n')
            .map_or(level_end, |rel| from + rel)
    };

    let mut at = 0usize;
    while at < bytes.len() || levels.len() > 1 {
        let level = *levels.last().unwrap();
        if at >= level.end {
            levels.pop();
            if let Some((ckind, clen)) = level.closer {
                let outer_body = levels.last().unwrap().body;
                at = push_tok(
                    ckind,
                    level.end,
                    level.end + clen,
                    outer_body,
                    levels.len(),
                    &mut copying,
                    &mut tokens,
                    &mut comments,
                );
            }
            continue;
        }

        // Whitespace
        if text[at..].chars().next().is_some_and(char::is_whitespace) {
            let mut ws_end = at;
            while ws_end < bytes.len() {
                let c = text[ws_end..].chars().next().unwrap_or('x');
                if c.is_whitespace() {
                    ws_end += c.len_utf8();
                } else {
                    break;
                }
            }
            let matched = clamp_end(ws_end, at, level.end, &terminator, &mut next_terminator);
            if matched > at {
                if let Some(rel_nl) = bytes[at..matched].iter().position(|&b| b == b'\n') {
                    line_start = true;
                    if copy_pending {
                        copy_pending = false;
                        let from = at + rel_nl + 1;
                        let mut line = from;
                        while line < level.end {
                            if let Some(cde_end) = match_copy_data_end(text, line) {
                                let clamped = clamp_end(
                                    cde_end,
                                    line,
                                    level.end,
                                    &terminator,
                                    &mut next_terminator,
                                );
                                if clamped > line {
                                    break;
                                }
                            }
                            line = (line_end_in_level(line, level.end) + 1).min(level.end);
                        }
                        if line > from {
                            push_tok(
                                TokenKind::String,
                                from,
                                line,
                                level.body,
                                levels.len(),
                                &mut copying,
                                &mut tokens,
                                &mut comments,
                            );
                        }
                        at = if line < level.end {
                            push_tok(
                                TokenKind::End,
                                line,
                                line + 2,
                                level.body,
                                levels.len(),
                                &mut copying,
                                &mut tokens,
                                &mut comments,
                            )
                        } else {
                            line
                        };
                        continue;
                    }
                }
                at = matched;
                continue;
            }
        }

        let b = bytes[at];
        let delim_opt = if mysql && line_start && levels.len() == 1 {
            match_delimiter(text, at)
        } else {
            None
        };
        let is_psql_cmd = !mysql && line_start && levels.len() == 1 && b == b'\\';
        line_start = false;

        if terminator != ";" && text[at..].starts_with(&terminator) {
            at = push_tok(
                TokenKind::End,
                at,
                at + terminator.len(),
                level.body,
                levels.len(),
                &mut copying,
                &mut tokens,
                &mut comments,
            );
        } else if is_psql_cmd {
            let end = line_end_in_level(at, level.end);
            let name = text[at..end]
                .find(char::is_whitespace)
                .map_or(end, |rel| at + rel);
            push_tok(
                TokenKind::Command,
                at,
                name,
                level.body,
                levels.len(),
                &mut copying,
                &mut tokens,
                &mut comments,
            );
            copy_pending = psql_copy_re().is_match(&text[at..end]);
            if end > name {
                push_tok(
                    TokenKind::Other,
                    name,
                    end,
                    level.body,
                    levels.len(),
                    &mut copying,
                    &mut tokens,
                    &mut comments,
                );
            }
            at = push_tok(
                TokenKind::End,
                end,
                end,
                level.body,
                levels.len(),
                &mut copying,
                &mut tokens,
                &mut comments,
            );
        } else if let Some((new_term, delim_end)) = delim_opt {
            terminator = new_term;
            next_terminator = if terminator == ";" {
                bytes.len()
            } else {
                delim_end
            };
            push_tok(
                TokenKind::Word,
                at,
                at + "delimiter".len(),
                level.body,
                levels.len(),
                &mut copying,
                &mut tokens,
                &mut comments,
            );
            at = push_tok(
                TokenKind::End,
                delim_end - terminator.len(),
                delim_end,
                level.body,
                levels.len(),
                &mut copying,
                &mut tokens,
                &mut comments,
            );
        } else if if mysql {
            match_mysql_line_comment(text, at)
                .is_some_and(|e| clamp_end(e, at, level.end, &terminator, &mut next_terminator) > at)
        } else {
            text[at..].starts_with("--")
        } {
            let end = line_end_in_level(at, level.end);
            at = push_tok(
                TokenKind::Comment,
                at,
                end,
                level.body,
                levels.len(),
                &mut copying,
                &mut tokens,
                &mut comments,
            );
        } else if mysql
            && levels.len() == 1
            && let Some(raw_exec_end) = match_mysql_executed_comment(text, at)
        {
            let matched =
                clamp_end(raw_exec_end, at, level.end, &terminator, &mut next_terminator);
            let open = push_tok(
                TokenKind::Executed,
                at,
                matched,
                level.body,
                levels.len(),
                &mut copying,
                &mut tokens,
                &mut comments,
            );
            let close = text[open..].find("*/").map(|rel| open + rel);
            match close {
                Some(c) if c + 2 <= level.end => {
                    levels.push(Level {
                        end: c,
                        closer: Some((TokenKind::Executed, 2)),
                        body: level.body,
                    });
                }
                _ => {
                    levels.push(Level {
                        end: level.end,
                        closer: None,
                        body: level.body,
                    });
                }
            }
            at = open;
        } else if text[at..].starts_with("/*") {
            let end = block_comment_end(text, at, !mysql, level.end);
            at = push_tok(
                TokenKind::Comment,
                at,
                end,
                level.body,
                levels.len(),
                &mut copying,
                &mut tokens,
                &mut comments,
            );
        } else if matches!(b, b'(' | b')' | b'[' | b']' | b'{' | b'}') {
            at = push_tok(
                TokenKind::Bracket,
                at,
                at + 1,
                level.body,
                levels.len(),
                &mut copying,
                &mut tokens,
                &mut comments,
            );
        } else if b == b';' {
            copy_pending = copying;
            let k = if terminator == ";" {
                TokenKind::End
            } else {
                TokenKind::Punctuation
            };
            at = push_tok(
                k,
                at,
                at + 1,
                level.body,
                levels.len(),
                &mut copying,
                &mut tokens,
                &mut comments,
            );
        } else if text[at..].starts_with("..") {
            at = push_tok(
                TokenKind::Punctuation,
                at,
                at + 2,
                level.body,
                levels.len(),
                &mut copying,
                &mut tokens,
                &mut comments,
            );
        } else if b == b','
            || (b == b'.' && !bytes.get(at + 1).is_some_and(u8::is_ascii_digit))
        {
            at = push_tok(
                TokenKind::Punctuation,
                at,
                at + 1,
                level.body,
                levels.len(),
                &mut copying,
                &mut tokens,
                &mut comments,
            );
        } else if matches!(b, b'\'' | b'"' | b'`') {
            let kind = if b == b'\'' || (mysql && b == b'"') {
                TokenKind::String
            } else {
                TokenKind::Quoted
            };
            let escapes = mysql && kind == TokenKind::String;
            let end_opt = quoted_end(text, at, escapes, level.end);
            if end_opt.is_none() && level.end == bytes.len() {
                unclosed = true;
            }
            at = push_tok(
                kind,
                at,
                end_opt.unwrap_or(level.end),
                level.body,
                levels.len(),
                &mut copying,
                &mut tokens,
                &mut comments,
            );
        } else if let Some(m) = string_prefix_re().find(&text[at..])
            && clamp_end(at + m.end(), at, level.end, &terminator, &mut next_terminator)
                == at + m.end()
        {
            let quote = at + m.end() - 1;
            let escapes = mysql || b == b'e' || b == b'E';
            let end_opt = quoted_end(text, quote, escapes, level.end);
            if end_opt.is_none() && level.end == bytes.len() {
                unclosed = true;
            }
            at = push_tok(
                TokenKind::String,
                at,
                end_opt.unwrap_or(level.end),
                level.body,
                levels.len(),
                &mut copying,
                &mut tokens,
                &mut comments,
            );
        } else if let Some(m) = word_re().find(&text[at..]) {
            let matched =
                clamp_end(at + m.end(), at, level.end, &terminator, &mut next_terminator);
            at = push_tok(
                TokenKind::Word,
                at,
                matched,
                level.body,
                levels.len(),
                &mut copying,
                &mut tokens,
                &mut comments,
            );
        } else if let Some(num_end) = match_sql_number(text, at) {
            let matched = clamp_end(num_end, at, level.end, &terminator, &mut next_terminator);
            at = push_tok(
                TokenKind::Number,
                at,
                matched,
                level.body,
                levels.len(),
                &mut copying,
                &mut tokens,
                &mut comments,
            );
        } else if !mysql
            && let Some(m) = dollar_quote_re().find(&text[at..])
            && clamp_end(at + m.end(), at, level.end, &terminator, &mut next_terminator)
                == at + m.end()
        {
            let open = at + m.end();
            let tag = &text[at..open];
            let finder = find_tag.get_or_insert_with(|| DollarTagFinder::new(text));
            let found = finder.find(tag, open);
            let close = found.filter(|&c| c + tag.len() <= level.end);
            let end = close.map_or(level.end, |c| c + tag.len());
            let prev0 = tokens.last().copied();
            let prev1 = tokens.len().checked_sub(2).map(|i| tokens[i]);
            let w0 = word_of(prev0, level.body);
            let w1 = word_of(prev1, level.body);
            if w0 == "as" || w0 == "do" || w1 == "language" {
                push_tok(
                    TokenKind::Body,
                    at,
                    open,
                    level.body,
                    levels.len(),
                    &mut copying,
                    &mut tokens,
                    &mut comments,
                );
                match close {
                    None => {
                        levels.push(Level {
                            end: level.end,
                            closer: None,
                            body: level.body + 1,
                        });
                    }
                    Some(c) => {
                        levels.push(Level {
                            end: c,
                            closer: Some((TokenKind::BodyEnd, tag.len())),
                            body: level.body + 1,
                        });
                    }
                }
                at = open;
            } else {
                at = push_tok(
                    TokenKind::String,
                    at,
                    end,
                    level.body,
                    levels.len(),
                    &mut copying,
                    &mut tokens,
                    &mut comments,
                );
            }
        } else if let Some(m) = parameter_re().find(&text[at..])
            && !(b == b':'
                && at > 0
                && text[..at].chars().next_back().is_some_and(is_name_char))
        {
            let matched =
                clamp_end(at + m.end(), at, level.end, &terminator, &mut next_terminator);
            at = push_tok(
                TokenKind::Parameter,
                at,
                matched,
                level.body,
                levels.len(),
                &mut copying,
                &mut tokens,
                &mut comments,
            );
        } else if let Some(op_end) = match_sql_operator(text, at, mysql) {
            let matched = clamp_end(op_end, at, level.end, &terminator, &mut next_terminator);
            at = push_tok(
                TokenKind::Operator,
                at,
                matched,
                level.body,
                levels.len(),
                &mut copying,
                &mut tokens,
                &mut comments,
            );
        } else {
            let next = next_char_boundary(text, at).min(level.end);
            let k = if b == b':' || b == b'@' {
                TokenClass::Operator
            } else {
                TokenClass::Plain
            };
            at = push_tok(
                if k == TokenClass::Operator {
                    TokenKind::Operator
                } else {
                    TokenKind::Other
                },
                at,
                next,
                level.body,
                levels.len(),
                &mut copying,
                &mut tokens,
                &mut comments,
            );
        }
    }

    Lexed {
        tokens,
        comments,
        mysql,
        unclosed,
    }
}

fn body_closers(tokens: &[Token]) -> HashMap<usize, usize> {
    let mut closers = HashMap::new();
    let mut open: Vec<usize> = Vec::new();
    for (index, token) in tokens.iter().enumerate() {
        if token.kind == TokenKind::Body {
            open.push(index);
        } else if token.kind == TokenKind::BodyEnd {
            while let Some(opener) = open.pop() {
                closers.insert(opener, index);
                if tokens[opener].body == token.body {
                    break;
                }
            }
        }
    }
    closers
}

fn foreign_bodies(
    text: &str,
    tokens: &[Token],
    closers: &HashMap<usize, usize>,
) -> Vec<(usize, usize)> {
    #[derive(Default)]
    struct Stmt {
        bodies: Vec<usize>,
        brackets: isize,
        language: Option<String>,
    }

    let mut statements: Vec<Stmt> = Vec::new();
    let mut foreign: Vec<usize> = Vec::new();
    let mut foreign_set: HashSet<usize> = HashSet::new();

    let finish = |depth: usize,
                  statements: &mut Vec<Stmt>,
                  foreign: &mut Vec<usize>,
                  foreign_set: &mut HashSet<usize>| {
        if depth < statements.len() {
            for st in statements.drain(depth..) {
                if let Some(ref lang) = st.language
                    && lang != "sql"
                    && lang != "plpgsql"
                {
                    for b in st.bodies {
                        if foreign_set.insert(b) {
                            foreign.push(b);
                        }
                    }
                }
            }
        }
    };

    for (index, token) in tokens.iter().enumerate() {
        finish(
            token.body + 1,
            &mut statements,
            &mut foreign,
            &mut foreign_set,
        );
        if token.kind == TokenKind::End {
            finish(token.body, &mut statements, &mut foreign, &mut foreign_set);
            continue;
        }
        while statements.len() <= token.body {
            statements.push(Stmt::default());
        }
        let st = &mut statements[token.body];
        if token.kind == TokenKind::Bracket {
            if matches!(text.as_bytes()[token.start], b'(' | b'[' | b'{') {
                st.brackets += 1;
            } else {
                st.brackets -= 1;
            }
        } else if token.kind == TokenKind::Body {
            st.bodies.push(index);
        } else if st.brackets <= 0
            && index > 0
            && tokens[index - 1].body == token.body
            && tokens[index - 1].kind == TokenKind::Word
            && text[tokens[index - 1].start..tokens[index - 1].end]
                .eq_ignore_ascii_case("language")
        {
            let cleaned: String = text[token.start..token.end]
                .chars()
                .filter(|&c| c != '\'' && c != '"')
                .collect();
            st.language = Some(cleaned.to_lowercase());
        }
    }
    finish(0, &mut statements, &mut foreign, &mut foreign_set);

    foreign
        .into_iter()
        .map(|index| {
            let token = tokens[index];
            let end = match closers.get(&index).and_then(|&ci| tokens.get(ci)) {
                None => text.len(),
                Some(closer) if closer.body == token.body => closer.end,
                Some(closer) => closer.start,
            };
            (token.start, end)
        })
        .collect()
}

fn keyword_map() -> &'static HashMap<&'static str, TokenClass> {
    static MAP: OnceLock<HashMap<&'static str, TokenClass>> = OnceLock::new();
    MAP.get_or_init(|| {
        let mut m = HashMap::new();
        for (cls, words) in [
            (
                TokenClass::StorageKeyword,
                "create alter drop truncate table view function procedure trigger index \
                 type schema sequence extension database domain policy role rule",
            ),
            (
                TokenClass::ControlKeyword,
                "if then else elsif elseif case when end loop while for foreach return \
                 exit continue raise",
            ),
            (
                TokenClass::TypeKeyword,
                "bigint bigserial bit blob bool boolean bytea char character cidr \
                 citext clob date datetime decimal double float float4 float8 inet int \
                 int2 int4 int8 integer interval json jsonb longtext macaddr mediumint \
                 mediumtext money nchar numeric nvarchar oid precision real record \
                 refcursor regclass regtype serial serial4 serial8 smallint smallserial \
                 text time timestamp timestamptz timetz tinyint tinytext tsquery \
                 tsvector uuid varbinary varchar varying void xml",
            ),
            (TokenClass::Boolean, "true false"),
            (
                TokenClass::Keyword,
                "abort action add after all also always analyze and any array as asc \
                 attach authorization auto_increment autoincrement before begin between \
                 both by called cascade cast check collate column comment commit \
                 concurrently conflict constant constraint copy cost cross current \
                 current_date current_time current_timestamp current_user cursor \
                 declare default deferrable deferred definer delete delimiter desc \
                 detach distinct do each enum escape except exclude exception execute \
                 exists explain extract filter first following foreign from full \
                 generated get global grant group having identity ilike immediate \
                 immutable in inherits initially inner insert instead intersect into \
                 invoker is isnull join key language last lateral leading leakproof \
                 left like limit local lock materialized natural new no not nothing \
                 notnull null nulls of off offset old on only or order outer over owner \
                 parallel partition perform pragma preceding primary privileges range \
                 recursive references referencing refresh rename replace restrict \
                 returning returns revoke right rollback row rows savepoint security \
                 select set setof show signed similar some stable start statement \
                 stored strict temp temporary to trailing transaction unbounded union \
                 unique unlogged unsigned until update use user using vacuum values \
                 variadic virtual volatile where window with within without zerofill \
                 zone",
            ),
        ] {
            for w in words.split_whitespace() {
                m.insert(w, cls);
            }
        }
        m
    })
}

fn is_relation_keyword(w: &str) -> bool {
    matches!(
        w,
        "exists" | "from" | "into" | "join" | "on" | "only" | "references" | "table" | "update"
    )
}

fn is_create_modifier(w: &str) -> bool {
    matches!(
        w,
        "constraint"
            | "default"
            | "event"
            | "foreign"
            | "fulltext"
            | "global"
            | "local"
            | "materialized"
            | "or"
            | "procedural"
            | "recursive"
            | "replace"
            | "spatial"
            | "temp"
            | "temporary"
            | "trusted"
            | "unique"
            | "unlogged"
            | "virtual"
    )
}

fn is_create_phrase(p: &str) -> bool {
    matches!(
        p,
        "access method"
            | "data wrapper"
            | "operator class"
            | "operator family"
            | "text search configuration"
            | "text search dictionary"
            | "text search parser"
            | "text search template"
            | "user mapping"
    )
}

fn create_structure_kind(k: &str) -> StructureKind {
    match k {
        "aggregate" | "function" | "procedure" => StructureKind::Function,
        "domain" | "type" => StructureKind::TypeAlias,
        _ => StructureKind::Object,
    }
}

fn is_not_column(w: &str) -> bool {
    matches!(
        w,
        "check"
            | "constraint"
            | "exclude"
            | "foreign"
            | "fulltext"
            | "generated"
            | "like"
            | "partition"
            | "primary"
            | "spatial"
            | "unique"
    )
}

fn is_parameter_mode(w: &str) -> bool {
    matches!(w, "in" | "inout" | "out" | "variadic")
}

fn is_block_kind(k: &str) -> bool {
    matches!(k, "function" | "procedure" | "trigger")
}

fn is_block_ending(w: &str) -> bool {
    matches!(w, "for" | "if" | "loop" | "repeat" | "while")
}

fn is_not_name(w: &str) -> bool {
    matches!(w, "as" | "authorization" | "for" | "on" | "using")
}

struct SqlScanner<'a> {
    text: &'a str,
    mysql: bool,
    tokens: Vec<Token>,
    token_classes: Vec<Option<TokenClass>>,
    entries: Vec<TreeEntry>,
}

impl<'a> SqlScanner<'a> {
    fn run(text: &'a str) -> (Vec<Option<TokenClass>>, Vec<TreeEntry>) {
        let lexed = tokenize(text);
        let closers = body_closers(&lexed.tokens);
        let strings = if lexed.mysql {
            Vec::new()
        } else {
            foreign_bodies(text, &lexed.tokens, &closers)
        };
        let mut s = Self {
            text,
            mysql: lexed.mysql,
            tokens: lexed.tokens,
            token_classes: Vec::new(),
            entries: Vec::new(),
        };
        s.token_classes = (0..s.tokens.len())
            .map(|i| {
                if s.tokens[i].kind == TokenKind::Word {
                    Some(s.word_class(i))
                } else {
                    s.tokens[i].kind.base_class()
                }
            })
            .collect();

        let mut statement: Vec<usize> = Vec::new();
        let mut end = 0usize;
        let mut blocks = 0usize;
        let mut brackets = 0usize;
        let mut created: Option<String> = None;

        for index in 0..s.tokens.len() {
            let token = s.tokens[index];
            end = token.end;
            if token.body > 0 || token.kind == TokenKind::Executed {
                continue;
            }
            statement.push(index);
            let word = s.word_opt(Some(index));
            if s.is_sym(Some(index), "(") || s.is_sym(Some(index), "[") {
                brackets += 1;
            } else if s.is_sym(Some(index), ")") || s.is_sym(Some(index), "]") {
                brackets = brackets.saturating_sub(1);
            } else if brackets == 0 && (word == "begin" || word == "case") {
                let prev_stmt_tok = statement.len().checked_sub(2).map(|i| statement[i]);
                let ends = word == "case" && s.word_opt(prev_stmt_tok) == "end";
                let k = created
                    .get_or_insert_with(|| {
                        s.create_kind(&statement)
                            .map_or_else(String::new, |(ck, _)| ck)
                    })
                    .as_str();
                if !ends && is_block_kind(k) {
                    blocks += 1;
                }
            } else if brackets == 0 && word == "end" {
                let k = created
                    .get_or_insert_with(|| {
                        s.create_kind(&statement)
                            .map_or_else(String::new, |(ck, _)| ck)
                    })
                    .as_str();
                if blocks > 0 && is_block_kind(k) && !is_block_ending(&s.word_opt(Some(index + 1)))
                {
                    blocks -= 1;
                }
            }

            if token.kind == TokenKind::End {
                let is_semi = s.source_opt(Some(index)) == ";";
                let k_is_rule = if is_semi && blocks == 0 && brackets > 0 {
                    created
                        .get_or_insert_with(|| {
                            s.create_kind(&statement)
                                .map_or_else(String::new, |(ck, _)| ck)
                        })
                        .as_str()
                        == "rule"
                } else {
                    false
                };
                if !is_semi || (blocks == 0 && (brackets == 0 || !k_is_rule)) {
                    s.process_statement(&statement, end);
                    statement.clear();
                    blocks = 0;
                    brackets = 0;
                    created = None;
                }
            }
        }
        s.process_statement(&statement, end);
        s.declarations(&closers);

        let mut classes = vec![None; text.len()];
        for (i, tok) in s.tokens.iter().enumerate() {
            let cls = s.token_classes[i];
            classes[tok.start..tok.end].fill(cls);
        }
        for c in lexed.comments {
            classes[c.start..c.end].fill(Some(TokenClass::Comment));
        }
        for (start, stop) in strings {
            classes[start..stop].fill(Some(TokenClass::String));
        }
        (classes, s.entries)
    }

    fn source_opt(&self, index: Option<usize>) -> &'a str {
        index
            .and_then(|i| self.tokens.get(i))
            .map_or("", |t| &self.text[t.start..t.end])
    }

    fn is_sym(&self, index: Option<usize>, sym: &str) -> bool {
        let Some(tok) = index.and_then(|i| self.tokens.get(i)) else {
            return false;
        };
        tok.end - tok.start == sym.len()
            && matches!(
                tok.kind,
                TokenKind::Punctuation | TokenKind::Bracket | TokenKind::Operator
            )
            && &self.text[tok.start..tok.end] == sym
    }

    fn word_opt(&self, index: Option<usize>) -> String {
        match index.and_then(|i| self.tokens.get(i)) {
            Some(tok) if tok.kind == TokenKind::Word => {
                self.text[tok.start..tok.end].to_lowercase()
            }
            _ => String::new(),
        }
    }

    fn word_class(&self, index: usize) -> TokenClass {
        let token = self.tokens[index];
        let call = self.is_sym(Some(index + 1), "(")
            && self.tokens.get(index + 1).is_some_and(|n| n.start == token.end);
        if self.is_sym(Some(index + 1), ".") {
            return if call {
                TokenClass::CallName
            } else {
                TokenClass::Identifier
            };
        }
        let word = self.word_opt(Some(index));
        let prev1 = index.checked_sub(1);
        let prev2 = index.checked_sub(2);
        let prev3 = index.checked_sub(3);
        if self.is_sym(prev1, "::") || (self.is_sym(prev1, ".") && self.is_sym(prev3, "::")) {
            return if keyword_map().get(word.as_str()) == Some(&TokenClass::TypeKeyword) {
                TokenClass::TypeKeyword
            } else {
                TokenClass::TypeName
            };
        }
        if self.is_sym(prev1, ".") {
            return if call {
                TokenClass::CallName
            } else {
                TokenClass::Identifier
            };
        }
        let returning = if self.word_opt(prev1) == "setof" {
            prev2
        } else {
            prev1
        };
        if self.word_opt(returning) == "returns"
            && !matches!(word.as_str(), "null" | "setof" | "table")
        {
            return if keyword_map().get(word.as_str()) == Some(&TokenClass::TypeKeyword)
                || word == "trigger"
            {
                TokenClass::TypeKeyword
            } else {
                TokenClass::TypeName
            };
        }
        if let Some(&kw_cls) = keyword_map().get(word.as_str()) {
            return kw_cls;
        }
        if call && !is_relation_keyword(&self.word_opt(prev1)) {
            TokenClass::CallName
        } else {
            TokenClass::Identifier
        }
    }

    fn is_word_or_quoted(&self, index: Option<usize>) -> bool {
        index
            .and_then(|i| self.tokens.get(i))
            .is_some_and(|t| matches!(t.kind, TokenKind::Word | TokenKind::Quoted))
    }

    fn is_name(&self, index: Option<usize>) -> bool {
        let Some(i) = index else {
            return false;
        };
        let Some(tok) = self.tokens.get(i) else {
            return false;
        };
        tok.kind == TokenKind::Quoted
            || (tok.kind == TokenKind::Word
                && !keyword_map().contains_key(self.word_opt(Some(i)).as_str()))
    }

    fn qualified_name(&self, statement: &[usize], at: usize) -> (Option<usize>, usize) {
        let tok_idx = statement.get(at).copied();
        if !self.is_word_or_quoted(tok_idx) || is_not_name(&self.word_opt(tok_idx)) {
            return (None, at);
        }
        let mut last = at;
        while self.is_sym(statement.get(last + 1).copied(), ".")
            && self.is_word_or_quoted(statement.get(last + 2).copied())
        {
            last += 2;
        }
        (Some(statement[last]), last + 1)
    }

    fn create_kind(&self, statement: &[usize]) -> Option<(String, usize)> {
        let stmt_word = |at: usize| self.word_opt(statement.get(at).copied());
        if stmt_word(0) != "create" {
            return None;
        }
        let mut at = 1usize;
        loop {
            let w = stmt_word(at);
            if is_create_modifier(&w) && (w != "event" || stmt_word(at + 1) == "trigger") {
                at += 1;
            } else if w == "sql" && stmt_word(at + 1) == "security" {
                at += 3;
            } else if (w == "algorithm" || w == "definer")
                && self.is_sym(statement.get(at + 1).copied(), "=")
            {
                at += 3;
                if self.is_sym(statement.get(at).copied(), "(")
                    && self.is_sym(statement.get(at + 1).copied(), ")")
                {
                    at += 2;
                }
                if self.source_opt(statement.get(at).copied()).starts_with('@') {
                    let is_param = statement
                        .get(at)
                        .and_then(|&ti| self.tokens.get(ti))
                        .is_some_and(|t| t.kind == TokenKind::Parameter);
                    at += if is_param { 1 } else { 2 };
                }
            } else {
                break;
            }
        }
        if stmt_word(at).is_empty() {
            return None;
        }
        let phrase = |len: usize| -> String {
            (0..len)
                .map(|i| stmt_word(at + i))
                .collect::<Vec<_>>()
                .join(" ")
        };
        let len = [3usize, 2]
            .into_iter()
            .find(|&l| is_create_phrase(&phrase(l)))
            .unwrap_or(1);
        Some((phrase(len), at + len))
    }

    fn process_statement(&mut self, statement: &[usize], end: usize) {
        if statement.is_empty() {
            return;
        }
        let stmt_word = |s: &Self, at: usize| s.word_opt(statement.get(at).copied());
        let start = self.tokens[statement[0]].start;

        if let Some((kind, mut at)) = self.create_kind(statement) {
            loop {
                if stmt_word(self, at) == "concurrently" {
                    at += 1;
                } else if stmt_word(self, at) == "if" && stmt_word(self, at + 1) == "not" {
                    at += 3;
                } else {
                    break;
                }
            }
            let (name_opt, after) = self.qualified_name(statement, at);
            let structure_kind = create_structure_kind(&kind);
            if let Some(name_ti) = name_opt {
                self.token_classes[name_ti] = Some(if structure_kind == StructureKind::Function {
                    TokenClass::FunctionName
                } else {
                    TokenClass::InterfaceName
                });
            }
            if structure_kind == StructureKind::Function
                && self.is_sym(statement.get(after).copied(), "(")
            {
                self.parameters(statement, after);
            }
            let mut children = Vec::new();
            if kind == "table" && self.is_sym(statement.get(after).copied(), "(") {
                self.columns(statement, after, &mut children);
            }
            let name_str = name_opt.map(|ti| self.source_opt(Some(ti)).to_owned());
            let label = match &name_str {
                None => kind.clone(),
                Some(n) => format!("{kind} {n}"),
            };
            self.entries.push(TreeEntry {
                entry: LocatedEntry {
                    kind: structure_kind,
                    label,
                    name: name_str,
                    name_offset: name_opt.map(|ti| self.tokens[ti].start),
                    start_offset: start,
                    end_offset: end,
                    ast_kind: format!("create {kind}"),
                    meta: None,
                },
                children,
            });
        } else if stmt_word(self, 0) == "alter" && stmt_word(self, 1) == "table" {
            let mut at = 2usize;
            if stmt_word(self, at) == "if" {
                at += 2;
            }
            if stmt_word(self, at) == "only" {
                at += 1;
            }
            let (Some(name_ti), after) = self.qualified_name(statement, at) else {
                return;
            };
            let mut children = Vec::new();
            let mut index = after;
            while index < statement.len() {
                if stmt_word(self, index) != "add" {
                    index += 1;
                    continue;
                }
                let mut col = index + 1;
                if self.is_sym(statement.get(col).copied(), "(") {
                    index = self.columns(statement, col, &mut children) + 1;
                    continue;
                }
                if stmt_word(self, col) == "column" {
                    col += 1;
                    if stmt_word(self, col) == "if" {
                        col += 3;
                    }
                } else if self.is_not_column_elem(statement, col) {
                    index += 1;
                    continue;
                }
                let elem_end = self.element_end(statement, col);
                self.column(statement, col, elem_end, &mut children);
                index = elem_end + 1;
            }
            let executed = statement[0] > 0
                && self.tokens[statement[0] - 1].kind == TokenKind::Executed;
            if executed && children.is_empty() {
                return;
            }
            let name_src = self.source_opt(Some(name_ti));
            self.entries.push(TreeEntry {
                entry: LocatedEntry {
                    kind: StructureKind::Statement,
                    label: format!("alter table {name_src}"),
                    name: None,
                    name_offset: None,
                    start_offset: start,
                    end_offset: end,
                    ast_kind: "alter table".to_owned(),
                    meta: None,
                },
                children,
            });
        }
    }

    fn is_not_column_elem(&self, statement: &[usize], at: usize) -> bool {
        let word = self.word_opt(statement.get(at).copied());
        if is_not_column(&word) {
            return true;
        }
        if word != "key" && word != "index" {
            return false;
        }
        let next = statement.get(at + 1).copied();
        self.is_sym(next, "(")
            || self.word_opt(next) == "using"
            || (self.is_name(next) && self.is_sym(statement.get(at + 2).copied(), "("))
    }

    fn declarations(&mut self, closers: &HashMap<usize, usize>) {
        let n = self.tokens.len();
        for index in 0..n {
            let token = self.tokens[index];
            let prev1 = index.checked_sub(1);
            if self.mysql
                && self.word_opt(Some(index)) == "declare"
                && (self.word_opt(prev1) == "begin" || self.source_opt(prev1) == ";")
            {
                if self.is_name(Some(index + 1)) {
                    self.token_classes[index + 1] = Some(TokenClass::Binding);
                    if self.is_name(Some(index + 2)) {
                        self.token_classes[index + 2] = Some(TokenClass::TypeName);
                    }
                }
                continue;
            }
            let labeled =
                self.is_sym(prev1, ">>") && self.is_sym(index.checked_sub(3), "<<");
            let body_back = if labeled { 4 } else { 1 };
            let opener = index.checked_sub(body_back).and_then(|i| self.tokens.get(i));
            if self.word_opt(Some(index)) != "declare"
                || opener.map(|t| t.kind) != Some(TokenKind::Body)
            {
                continue;
            }
            let mut at = index + 1;
            while self.tokens.get(at).is_some_and(|t| t.body == token.body)
                && self.word_opt(Some(at)) != "begin"
            {
                if self.is_word_or_quoted(Some(at)) {
                    self.token_classes[at] = Some(TokenClass::Binding);
                    let ty_idx = if self.word_opt(Some(at + 1)) == "constant" {
                        at + 2
                    } else {
                        at + 1
                    };
                    if self.is_name(Some(ty_idx)) {
                        self.token_classes[ty_idx] = Some(TokenClass::TypeName);
                    }
                }
                while self.tokens.get(at).is_some_and(|t| t.body == token.body)
                    && self.tokens[at].kind != TokenKind::End
                {
                    if self.tokens[at].kind == TokenKind::Body {
                        at = closers.get(&at).copied().unwrap_or(n);
                    } else {
                        at += 1;
                    }
                }
                at += 1;
            }
        }
    }

    fn element_end(&self, statement: &[usize], at: usize) -> usize {
        let mut depth = 0usize;
        for (rel, &tok_idx) in statement[at..].iter().enumerate() {
            let index = at + rel;
            if self.is_sym(Some(tok_idx), "(") || self.is_sym(Some(tok_idx), "[") {
                depth += 1;
            } else if self.is_sym(Some(tok_idx), ")") || self.is_sym(Some(tok_idx), "]") {
                if depth == 0 {
                    return index;
                }
                depth -= 1;
            } else if depth == 0
                && (self.is_sym(Some(tok_idx), ",")
                    || self.tokens[tok_idx].kind == TokenKind::End)
            {
                return index;
            }
        }
        statement.len()
    }

    fn parameters(&mut self, statement: &[usize], open: usize) {
        let mut at = open + 1;
        loop {
            let end = self.element_end(statement, at);
            let mode = usize::from(is_parameter_mode(
                &self.word_opt(statement.get(at).copied()),
            ));
            let name_pos = at + mode;
            if name_pos + 1 < end && self.is_name(statement.get(name_pos).copied()) {
                let name_ti = statement[name_pos];
                self.token_classes[name_ti] = Some(TokenClass::Parameter);
                if self.is_name(statement.get(name_pos + 1).copied()) {
                    self.token_classes[statement[name_pos + 1]] = Some(TokenClass::TypeName);
                }
            }
            if !self.is_sym(statement.get(end).copied(), ",") {
                return;
            }
            at = end + 1;
        }
    }

    fn columns(&mut self, statement: &[usize], open: usize, columns: &mut Vec<TreeEntry>) -> usize {
        let mut at = open + 1;
        loop {
            let end = self.element_end(statement, at);
            if !self.is_not_column_elem(statement, at) {
                self.column(statement, at, end, columns);
            }
            if !self.is_sym(statement.get(end).copied(), ",") {
                return end;
            }
            at = end + 1;
        }
    }

    fn column(
        &mut self,
        statement: &[usize],
        at: usize,
        end: usize,
        columns: &mut Vec<TreeEntry>,
    ) {
        if at >= end {
            return;
        }
        let name_ti = statement[at];
        if !self.is_word_or_quoted(Some(name_ti)) {
            return;
        }
        self.token_classes[name_ti] = Some(TokenClass::Binding);
        if at + 1 < end && self.is_name(Some(statement[at + 1])) {
            self.token_classes[statement[at + 1]] = Some(TokenClass::TypeName);
        }
        let col_name = self.source_opt(Some(name_ti)).to_owned();
        columns.push(TreeEntry {
            entry: LocatedEntry {
                kind: StructureKind::Variable,
                label: col_name.clone(),
                name: Some(col_name),
                name_offset: Some(self.tokens[name_ti].start),
                start_offset: self.tokens[name_ti].start,
                end_offset: self.tokens[statement[end - 1]].end,
                ast_kind: "column".to_owned(),
                meta: None,
            },
            children: Vec::new(),
        });
    }
}

pub fn sql_lines(text: &str) -> Vec<Line> {
    lines_from_classes(text, &SqlScanner::run(text).0)
}

pub fn sql_document(text: &str) -> Document {
    let (classes, entries) = SqlScanner::run(text);
    scanned_document(text, &classes, &entries)
}

pub struct SqlLanguage;

static META: LanguageMetadata = LanguageMetadata {
    extensions: &[".sql"],
    filenames: &[],
    filename_patterns: &[],
    aliases: &[],
    interpreters: &[],
    signatures: &[],
    shared_extensions: &[],
};

impl Language for SqlLanguage {
    fn id(&self) -> &str {
        "sql"
    }

    fn metadata(&self) -> &LanguageMetadata {
        &META
    }

    fn comment_lines_are_inert(&self) -> bool {
        true
    }

    fn highlight_full_file_on_diff_edit(&self) -> bool {
        true
    }

    fn parse_document(&self, text: &str, _file_name: Option<&str>, _mid_file: bool) -> Document {
        sql_document(text)
    }

    fn highlight_lines(&self, text: &str, _file_name: Option<&str>, _mid_file: bool) -> Vec<Line> {
        sql_lines(text)
    }

    fn create_highlighter(&self, text: &str, _file_name: Option<&str>) -> Box<dyn Highlighter> {
        Box::new(RecoloringHighlighter::new(text, sql_lines))
    }

    fn hunk_structure(&self, ctx: HunkStructureContext<'_>) -> Vec<StructureNode> {
        remap_structure(ctx)
    }
}

pub fn sql_language() -> Arc<dyn Language> {
    static LANG: OnceLock<Arc<dyn Language>> = OnceLock::new();
    LANG.get_or_init(|| Arc::new(SqlLanguage)).clone()
}
