use std::collections::HashSet;
use std::sync::{Arc, OnceLock};

use regex::Regex;

use crate::diffremap::remap_structure;
use crate::languages::classes::{RecoloringHighlighter, lines_from_classes};
use crate::languages::scanned::common::{ArenaEntry, build_tree_entries, next_char_boundary};
use crate::languages::structure::{LocatedEntry, TreeEntry, scanned_document};
use crate::languages::{Highlighter, HunkStructureContext, Language, LanguageMetadata};
use crate::model::{Document, Line, StructureKind, StructureNode, TokenClass};

fn is_directive_name(word: &str) -> bool {
    matches!(
        word,
        "include"
            | "include_next"
            | "import"
            | "define"
            | "undef"
            | "if"
            | "ifdef"
            | "ifndef"
            | "elif"
            | "elifdef"
            | "elifndef"
            | "else"
            | "endif"
            | "error"
            | "warning"
            | "pragma"
            | "line"
            | "ident"
            | "sccs"
            | "assert"
            | "unassert"
    )
}

fn is_keyword(name: &str) -> bool {
    matches!(
        name,
        "AFTER"
            | "ALIGN_WITH_INPUT"
            | "AS_NEEDED"
            | "ASCIZ"
            | "ASSERT"
            | "AT"
            | "BEFORE"
            | "BYTE"
            | "COMMONPAGESIZE"
            | "CONSTRUCTORS"
            | "COPY"
            | "CREATE_OBJECT_SYMBOLS"
            | "DSECT"
            | "ENTRY"
            | "EXCLUDE_FILE"
            | "EXTERN"
            | "FILEHDR"
            | "FILL"
            | "FLAGS"
            | "FORCE_COMMON_ALLOCATION"
            | "FORCE_GROUP_ALLOCATION"
            | "GROUP"
            | "HIDDEN"
            | "INCLUDE"
            | "INFO"
            | "INHIBIT_COMMON_ALLOCATION"
            | "INPUT"
            | "INPUT_SECTION_FLAGS"
            | "INSERT"
            | "KEEP"
            | "LD_FEATURE"
            | "LENGTH"
            | "LINKER_VERSION"
            | "LONG"
            | "MAXPAGESIZE"
            | "MEMORY"
            | "NOCROSSREFS"
            | "NOCROSSREFS_TO"
            | "NOLOAD"
            | "ONLY_IF_RO"
            | "ONLY_IF_RW"
            | "ORIGIN"
            | "OUTPUT"
            | "OUTPUT_ARCH"
            | "OUTPUT_FORMAT"
            | "OVERLAY"
            | "PHDRS"
            | "PROVIDE"
            | "PROVIDE_HIDDEN"
            | "QUAD"
            | "READONLY"
            | "REGION_ALIAS"
            | "REVERSE"
            | "SEARCH_DIR"
            | "SECTIONS"
            | "SHORT"
            | "SIZEOF_HEADERS"
            | "SORT"
            | "SORT_BY_ALIGNMENT"
            | "SORT_BY_INIT_PRIORITY"
            | "SORT_BY_NAME"
            | "SORT_NONE"
            | "SPECIAL"
            | "SQUAD"
            | "STARTUP"
            | "SUBALIGN"
            | "TARGET"
            | "TYPE"
            | "VERSION"
    )
}

fn is_file_command(cmd: &str) -> bool {
    matches!(
        cmd,
        "GROUP"
            | "INPUT"
            | "OUTPUT"
            | "OUTPUT_ARCH"
            | "OUTPUT_FORMAT"
            | "SEARCH_DIR"
            | "STARTUP"
            | "TARGET"
    )
}

fn is_expression_command(cmd: &str) -> bool {
    matches!(
        cmd,
        "ASSERT" | "BYTE" | "FILL" | "LONG" | "QUAD" | "SHORT" | "SQUAD"
    )
}

fn is_provider(cmd: &str) -> bool {
    matches!(cmd, "PROVIDE" | "PROVIDE_HIDDEN" | "HIDDEN")
}

fn is_assignment_op(op: &str) -> bool {
    matches!(
        op,
        "=" | "+=" | "-=" | "*=" | "/=" | "&=" | "|=" | "^=" | "<<=" | ">>="
    )
}

fn is_statement_stop(tok: &str) -> bool {
    matches!(tok, ";" | "{" | "}")
}

fn is_program_header_type(s: &str) -> bool {
    s.len() > 3
        && s.starts_with("PT_")
        && s.as_bytes()[3..]
            .iter()
            .all(|&b| b.is_ascii_uppercase() || b == b'_')
}

fn preprocessor_line_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r#"(?m)^[ \t]*#(?:(?:include|include_next|import)[ \t]*[<"]|(?:define|undef|ifdef|ifndef)\b|(?:else|endif)[ \t\r]*(?:/[*/]|$))"#,
        )
        .unwrap()
    })
}

fn scan_c_string(text: &str, open: usize, quote: u8) -> usize {
    let bytes = text.as_bytes();
    let mut at = open + 1;
    while at < bytes.len() && bytes[at] != quote && bytes[at] != b'\n' {
        if bytes[at] == b'\\' {
            if bytes.get(at + 1) == Some(&b'\r') && bytes.get(at + 2) == Some(&b'\n') {
                at += 3;
            } else if at + 1 < bytes.len() {
                at = next_char_boundary(text, at + 1);
            } else {
                at += 1;
            }
        } else {
            at = next_char_boundary(text, at);
        }
    }
    if bytes.get(at) == Some(&quote) {
        at + 1
    } else {
        at
    }
}

fn scan_continued_slash_comment(bytes: &[u8], start: usize) -> usize {
    let mut at = start;
    loop {
        while at < bytes.len() && bytes[at] != b'\n' {
            at += 1;
        }
        let before_nl = if at > start && bytes[at - 1] == b'\r' {
            at - 1
        } else {
            at
        };
        if before_nl > start && bytes[before_nl - 1] == b'\\' && at < bytes.len() {
            at += 1;
        } else {
            return at;
        }
    }
}

fn scan_directive_rest(bytes: &[u8], start: usize) -> usize {
    scan_continued_slash_comment(bytes, start)
}

fn scan_preprocessed_hash_comment(text: &str, start: usize) -> usize {
    let bytes = text.as_bytes();
    let mut at = start + 1;
    while at < bytes.len() {
        match bytes[at] {
            b'\n' => break,
            b'\\' => {
                if bytes.get(at + 1) == Some(&b'\r') && bytes.get(at + 2) == Some(&b'\n') {
                    at += 3;
                } else if bytes.get(at + 1) == Some(&b'\n') {
                    at += 2;
                } else {
                    at += 1;
                }
            }
            b'"' => at = scan_c_string(text, at, b'"'),
            b'\'' => at = scan_c_string(text, at, b'\''),
            b'/' => {
                if bytes.get(at + 1) == Some(&b'*') {
                    at = text[at + 2..]
                        .find("*/")
                        .map_or(bytes.len(), |rel| at + 2 + rel + 2);
                } else if bytes.get(at + 1) == Some(&b'/') {
                    return scan_continued_slash_comment(bytes, at + 2);
                } else {
                    at += 1;
                }
            }
            _ => at = next_char_boundary(text, at),
        }
    }
    at
}

fn is_file_char(b: u8) -> bool {
    b.is_ascii_alphanumeric()
        || matches!(
            b,
            b'_' | b'.' | b'\\' | b'$' | b'~' | b'-' | b'+' | b':' | b'[' | b']'
        )
}

fn match_file_name(text: &str, position: usize, preprocessed: bool) -> Option<(usize, usize)> {
    let bytes = text.as_bytes();
    let mut at = position;
    while at < bytes.len() {
        let ch = text[at..].chars().next().unwrap_or('x');
        if ch.is_whitespace() {
            at += ch.len_utf8();
        } else {
            break;
        }
    }
    if at >= bytes.len() {
        return None;
    }
    let starts_comment = |pos: usize| -> bool {
        bytes.get(pos) == Some(&b'/')
            && (bytes.get(pos + 1) == Some(&b'*')
                || (preprocessed && bytes.get(pos + 1) == Some(&b'/')))
    };
    if starts_comment(at) {
        return None;
    }
    if text[at..].starts_with("-l") && bytes.get(at + 2).copied().is_some_and(is_file_char) {
        let mut end = at + 3;
        while end < bytes.len() && is_file_char(bytes[end]) {
            end += 1;
        }
        return Some((at, end));
    }
    let b0 = bytes[at];
    if !(b0.is_ascii_alphabetic()
        || matches!(b0, b'_' | b'/' | b'.' | b'\\' | b'$' | b'~' | b'='))
    {
        return None;
    }
    let mut end = at + 1;
    loop {
        while end < bytes.len() && is_file_char(bytes[end]) {
            end += 1;
        }
        if bytes.get(end) == Some(&b'/') && !starts_comment(end) {
            end += 1;
        } else {
            break;
        }
    }
    Some((at, end))
}

fn is_pattern_end_char(b: u8) -> bool {
    is_file_char(b) || matches!(b, b'/' | b',' | b'=' | b'?' | b'*' | b'^' | b'!')
}

fn is_call_ahead(text: &str, end: usize) -> bool {
    let bytes = text.as_bytes();
    let mut at = end;
    while at < bytes.len() {
        let ch = text[at..].chars().next().unwrap_or('x');
        if ch.is_whitespace() {
            at += ch.len_utf8();
        } else {
            break;
        }
    }
    if bytes.get(at) != Some(&b'(') {
        return false;
    }
    at += 1;
    while at < bytes.len() {
        let ch = text[at..].chars().next().unwrap_or('x');
        if ch.is_whitespace() {
            at += ch.len_utf8();
        } else {
            break;
        }
    }
    let mut w_end = at;
    while w_end < bytes.len()
        && (bytes[w_end].is_ascii_alphanumeric() || bytes[w_end] == b'_')
    {
        w_end += 1;
    }
    !matches!(
        &text[at..w_end],
        "COPY" | "DSECT" | "INFO" | "NOLOAD" | "OVERLAY" | "READONLY" | "TYPE"
    )
}

fn name_class(name: &str, called: bool) -> TokenClass {
    if name == "." || name == "/DISCARD/" || is_keyword(name) {
        return TokenClass::Keyword;
    }
    if called && !name.contains('.') {
        return TokenClass::CallName;
    }
    if name.starts_with('.') {
        TokenClass::TypeName
    } else {
        TokenClass::Identifier
    }
}

fn is_line_leading_spaces(bytes: &[u8], at: usize) -> bool {
    let mut i = at;
    while i > 0 && (bytes[i - 1] == b' ' || bytes[i - 1] == b'\t') {
        i -= 1;
    }
    i == 0 || bytes[i - 1] == b'\n'
}

fn is_word_dot_dollar(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'$')
}

enum RawLexKind {
    Comment,
    Directive,
    Hash,
    String,
    Number,
    Name,
    Operator,
    Bracket,
    Punctuation,
}

fn next_raw_token(text: &str, from: usize, preprocessed: bool) -> Option<(RawLexKind, usize, usize)> {
    let bytes = text.as_bytes();
    let mut at = from;
    while at < bytes.len() {
        let b = bytes[at];
        if text[at..].starts_with("/*") {
            let end = text[at + 2..]
                .find("*/")
                .map_or(bytes.len(), |rel| at + 2 + rel + 2);
            return Some((RawLexKind::Comment, at, end));
        }
        if preprocessed && text[at..].starts_with("//") {
            let end = scan_continued_slash_comment(bytes, at + 2);
            return Some((RawLexKind::Comment, at, end));
        }
        if !preprocessed && b == b'#' {
            let end = bytes[at..]
                .iter()
                .position(|&x| x == b'\n')
                .map_or(bytes.len(), |rel| at + rel);
            return Some((RawLexKind::Comment, at, end));
        }
        if preprocessed && b == b'#' {
            if is_line_leading_spaces(bytes, at) {
                let mut p = at + 1;
                while p < bytes.len() && (bytes[p] == b' ' || bytes[p] == b'\t') {
                    p += 1;
                }
                let w_start = p;
                while p < bytes.len() && (bytes[p].is_ascii_alphanumeric() || bytes[p] == b'_') {
                    p += 1;
                }
                if p > w_start && is_directive_name(&text[w_start..p]) {
                    return Some((RawLexKind::Directive, at, p));
                }
            }
            return Some((RawLexKind::Hash, at, at + 1));
        }
        if b == b'"' {
            let end = if preprocessed {
                scan_c_string(text, at, b'"')
            } else {
                bytes[at + 1..]
                    .iter()
                    .position(|&x| x == b'"')
                    .map_or(bytes.len(), |rel| at + 1 + rel + 1)
            };
            return Some((RawLexKind::String, at, end));
        }
        // Numbers: `0[xX][0-9A-Fa-f]+[KkMm]? | \$[0-9A-Fa-f]+[KkMm]?(?![\w.$]) | [0-9][0-9A-Fa-f]*[HhOoXx]?[KkMm]?`
        if b == b'0'
            && matches!(bytes.get(at + 1), Some(b'x' | b'X'))
            && bytes.get(at + 2).is_some_and(u8::is_ascii_hexdigit)
        {
            let mut end = at + 3;
            while end < bytes.len() && bytes[end].is_ascii_hexdigit() {
                end += 1;
            }
            if matches!(bytes.get(end), Some(b'K' | b'k' | b'M' | b'm')) {
                end += 1;
            }
            return Some((RawLexKind::Number, at, end));
        }
        if b == b'$' && bytes.get(at + 1).is_some_and(u8::is_ascii_hexdigit) {
            let mut end = at + 2;
            while end < bytes.len() && bytes[end].is_ascii_hexdigit() {
                end += 1;
            }
            if matches!(bytes.get(end), Some(b'K' | b'k' | b'M' | b'm')) {
                end += 1;
            }
            if !bytes.get(end).copied().is_some_and(is_word_dot_dollar) {
                return Some((RawLexKind::Number, at, end));
            }
        }
        if b.is_ascii_digit() {
            let mut end = at + 1;
            while end < bytes.len() && bytes[end].is_ascii_hexdigit() {
                end += 1;
            }
            if matches!(
                bytes.get(end),
                Some(b'H' | b'h' | b'O' | b'o' | b'X' | b'x')
            ) {
                end += 1;
            }
            if matches!(bytes.get(end), Some(b'K' | b'k' | b'M' | b'm')) {
                end += 1;
            }
            return Some((RawLexKind::Number, at, end));
        }
        // Names: `/DISCARD/ | \.[A-Za-z_][\w.$]*(?:-[\w.$]+)* | [A-Za-z_.$][\w.$]*`
        if text[at..].starts_with("/DISCARD/") {
            return Some((RawLexKind::Name, at, at + "/DISCARD/".len()));
        }
        if b == b'.'
            && bytes
                .get(at + 1)
                .is_some_and(|&x| x.is_ascii_alphabetic() || x == b'_')
        {
            let mut end = at + 2;
            while end < bytes.len() && is_word_dot_dollar(bytes[end]) {
                end += 1;
            }
            while bytes.get(end) == Some(&b'-')
                && bytes.get(end + 1).copied().is_some_and(is_word_dot_dollar)
            {
                end += 2;
                while end < bytes.len() && is_word_dot_dollar(bytes[end]) {
                    end += 1;
                }
            }
            return Some((RawLexKind::Name, at, end));
        }
        if b.is_ascii_alphabetic() || matches!(b, b'_' | b'.' | b'$') {
            let mut end = at + 1;
            while end < bytes.len() && is_word_dot_dollar(bytes[end]) {
                end += 1;
            }
            return Some((RawLexKind::Name, at, end));
        }
        // Operators: `<<=|>>=|[-+*/%&|^<>!=]=|<<|>>|&&|\|\||[-+*/%&|^~!<>=?:\\]`
        for op in ["<<=", ">>="] {
            if text[at..].starts_with(op) {
                return Some((RawLexKind::Operator, at, at + 3));
            }
        }
        if matches!(
            b,
            b'-' | b'+' | b'*' | b'/' | b'%' | b'&' | b'|' | b'^' | b'<' | b'>' | b'!' | b'='
        ) && bytes.get(at + 1) == Some(&b'=')
        {
            return Some((RawLexKind::Operator, at, at + 2));
        }
        for op in ["<<", ">>", "&&", "||"] {
            if text[at..].starts_with(op) {
                return Some((RawLexKind::Operator, at, at + 2));
            }
        }
        if matches!(
            b,
            b'-'
                | b'+'
                | b'*'
                | b'/'
                | b'%'
                | b'&'
                | b'|'
                | b'^'
                | b'~'
                | b'!'
                | b'<'
                | b'>'
                | b'='
                | b'?'
                | b':'
                | b'\\'
        ) {
            return Some((RawLexKind::Operator, at, at + 1));
        }
        if matches!(b, b'(' | b')' | b'{' | b'}' | b'[' | b']') {
            return Some((RawLexKind::Bracket, at, at + 1));
        }
        if matches!(b, b';' | b',') {
            return Some((RawLexKind::Punctuation, at, at + 1));
        }
        at = next_char_boundary(text, at);
    }
    None
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BranchKind {
    If,
    Else,
    Endif,
}

#[derive(Clone)]
struct Token<'a> {
    text: &'a str,
    start: usize,
    end: usize,
    name: bool,
    depth: usize,
    operand: bool,
    branch: Option<BranchKind>,
}

struct LexConditional {
    at: (usize, Option<usize>),
    first: Option<(usize, Option<usize>)>,
}

fn tokenize<'a>(
    text: &'a str,
    classes: &mut [Option<TokenClass>],
    preprocessed: bool,
) -> Vec<Token<'a>> {
    let bytes = text.as_bytes();
    let mut tokens: Vec<Token<'a>> = Vec::new();
    let mut directive_end = 0usize;
    let mut braces: Vec<bool> = Vec::new();
    let mut in_version = false;
    let mut overlay = false;
    let mut expression = false;
    let mut parens = 0usize;
    let mut argument: Option<usize> = None;
    let mut file_argument: Option<usize> = None;
    let mut pattern_end: Option<usize> = None;
    let mut conditionals: Vec<LexConditional> = Vec::new();
    let mut position = 0usize;

    loop {
        if !preprocessed
            && braces.last() == Some(&true)
            && !expression
            && argument.is_none()
            && pattern_end == Some(position)
            && text[position..].starts_with("/*")
        {
            let end = position + 2;
            classes[position..end].fill(Some(TokenClass::Operator));
            tokens.push(Token {
                text: "/*",
                start: position,
                end,
                name: false,
                depth: parens,
                operand: false,
                branch: None,
            });
            pattern_end = Some(end);
            position = end;
            continue;
        }

        if (file_argument.is_some() || tokens.last().map(|t| t.text) == Some("INCLUDE"))
            && let Some((f_start, f_end)) = match_file_name(text, position, preprocessed)
            && f_start >= directive_end
        {
            let fname = &text[f_start..f_end];
            let cls = if is_keyword(fname) {
                TokenClass::Keyword
            } else {
                TokenClass::Identifier
            };
            classes[f_start..f_end].fill(Some(cls));
            tokens.push(Token {
                text: fname,
                start: f_start,
                end: f_end,
                name: true,
                depth: parens,
                operand: true,
                branch: None,
            });
            pattern_end = None;
            position = f_end;
            continue;
        }

        let Some((kind, start, mut end)) = next_raw_token(text, position, preprocessed) else {
            return tokens;
        };

        if matches!(kind, RawLexKind::Directive | RawLexKind::Hash) && start < directive_end {
            classes[start] = Some(TokenClass::Operator);
            position = start + 1;
            continue;
        }

        if matches!(kind, RawLexKind::Directive) {
            classes[start..end].fill(Some(TokenClass::Keyword));
            directive_end = scan_directive_rest(bytes, end);
            let word = text[start + 1..end].trim_start_matches([' ', '\t']);
            let branch = if word.starts_with("if") {
                Some(BranchKind::If)
            } else if word.starts_with("el") {
                Some(BranchKind::Else)
            } else if word == "endif" {
                Some(BranchKind::Endif)
            } else {
                None
            };
            if let Some(br) = branch {
                match br {
                    BranchKind::If => {
                        conditionals.push(LexConditional {
                            at: (parens, file_argument),
                            first: None,
                        });
                    }
                    BranchKind::Else => {
                        if let Some(open) = conditionals.last_mut() {
                            open.first.get_or_insert((parens, file_argument));
                            (parens, file_argument) = open.at;
                        }
                    }
                    BranchKind::Endif => {
                        if let Some(open) = conditionals.pop()
                            && let Some(first) = open.first
                        {
                            (parens, file_argument) = first;
                        }
                    }
                }
                tokens.push(Token {
                    text: word,
                    start,
                    end,
                    name: false,
                    depth: 0,
                    operand: false,
                    branch: Some(br),
                });
            }
            position = end;
            continue;
        }

        if matches!(kind, RawLexKind::Hash) {
            end = scan_preprocessed_hash_comment(text, start);
        }
        if matches!(kind, RawLexKind::Comment | RawLexKind::Hash) {
            classes[start..end].fill(Some(TokenClass::Comment));
            if start < directive_end && end > directive_end {
                directive_end = scan_directive_rest(bytes, end);
            }
            position = end;
            continue;
        }

        let mut spelling = &text[start..end];
        if matches!(kind, RawLexKind::Name)
            && (expression || argument.is_some())
            && let Some(hyphen) = spelling.find('-')
            && hyphen > 0
        {
            spelling = &spelling[..hyphen];
            end = start + hyphen;
        }

        let cls = match kind {
            RawLexKind::String => TokenClass::String,
            RawLexKind::Number => TokenClass::Number,
            RawLexKind::Name => name_class(spelling, is_call_ahead(text, end)),
            RawLexKind::Operator => TokenClass::Operator,
            RawLexKind::Bracket => TokenClass::Bracket,
            _ => TokenClass::Punctuation,
        };
        classes[start..end].fill(Some(cls));
        pattern_end = if !expression && spelling.as_bytes().last().copied().is_some_and(is_pattern_end_char) {
            Some(end)
        } else {
            None
        };
        position = end;

        if start < directive_end {
            continue;
        }

        let depth = parens;
        if is_statement_stop(spelling) {
            expression = false;
            parens = 0;
            argument = None;
            file_argument = None;
        }
        if spelling == "{" {
            if braces.is_empty() {
                in_version = tokens.last().map(|t| t.text) == Some("VERSION");
            }
            braces.push(!braces.is_empty() && !in_version && !overlay);
            overlay = false;
        } else if spelling == "}" {
            braces.pop();
        } else if spelling == "(" {
            let command = tokens.last().map_or("", |t| t.text);
            if argument.is_none() && is_expression_command(command) {
                argument = Some(parens);
            }
            if file_argument.is_none() && is_file_command(command) {
                file_argument = Some(parens);
            }
            parens += 1;
        } else if spelling == ")" {
            parens = parens.saturating_sub(1);
            if argument == Some(parens) {
                argument = None;
            }
            if file_argument == Some(parens) {
                file_argument = None;
            }
        } else if spelling == "," && parens == 0 {
            expression = false;
        } else if spelling == "OVERLAY" && depth == 0 {
            overlay = true;
        } else if is_assignment_op(spelling) {
            expression = true;
        }

        let is_name_tok = matches!(kind, RawLexKind::Name | RawLexKind::String);
        let is_operand = is_name_tok
            || matches!(kind, RawLexKind::Number)
            || spelling == ")"
            || spelling == "]";
        tokens.push(Token {
            text: spelling,
            start,
            end,
            name: is_name_tok,
            depth,
            operand: is_operand,
            branch: None,
        });
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BlockKind {
    Script,
    Sections,
    Overlay,
    Output,
    Memory,
    Phdrs,
    Version,
    Node,
}

impl BlockKind {
    fn from_command(cmd: &str) -> Option<Self> {
        match cmd {
            "SECTIONS" => Some(Self::Sections),
            "MEMORY" => Some(Self::Memory),
            "PHDRS" => Some(Self::Phdrs),
            "VERSION" => Some(Self::Version),
            _ => None,
        }
    }

    fn assigns_symbols(self) -> bool {
        matches!(
            self,
            Self::Script | Self::Sections | Self::Overlay | Self::Output
        )
    }
}

#[derive(Clone, Copy)]
struct FrameNode {
    kind: BlockKind,
    /// `None` means root `entries` list; `Some(entry_id)` means `arena[entry_id].children`.
    container_entry: Option<usize>,
    /// Entry opened by this exact frame, whose `end_offset` closes at `}`.
    own_entry: Option<usize>,
    outer: Option<usize>,
}

struct Branches {
    at: usize,
    first: Option<usize>,
}

struct Walker<'a, 'b> {
    tokens: &'b [Token<'a>],
    classes: &'b mut [Option<TokenClass>],
    preprocessed: bool,
    stops: Vec<usize>,
    skip: Vec<usize>,
    arena: Vec<ArenaEntry>,
    roots: Vec<usize>,
    frames: Vec<FrameNode>,
    conditionals: Vec<Branches>,
    discarding: usize,
    at: usize,
}

impl<'a, 'b> Walker<'a, 'b> {
    fn run(
        tokens: &'b [Token<'a>],
        classes: &'b mut [Option<TokenClass>],
        preprocessed: bool,
    ) -> Vec<TreeEntry> {
        let n = tokens.len();
        let mut stops = vec![n; n];
        let mut skip = vec![0usize; n];
        let mut after: Vec<usize> = Vec::new();
        let mut ends: Vec<usize> = Vec::new();
        let mut stop = n;
        for index in (0..n).rev() {
            let tok = &tokens[index];
            match tok.branch {
                Some(BranchKind::Endif) => {
                    after.push(stop);
                    ends.push(index);
                }
                Some(BranchKind::Else) => {
                    stop = after.last().copied().unwrap_or(stop);
                    skip[index] = ends.last().copied().unwrap_or(index);
                }
                Some(BranchKind::If) => {
                    after.pop();
                    ends.pop();
                }
                None => {}
            }
            if is_statement_stop(tok.text) {
                stop = index;
            }
            stops[index] = stop;
        }

        let mut w = Self {
            tokens,
            classes,
            preprocessed,
            stops,
            skip,
            arena: Vec::new(),
            roots: Vec::new(),
            frames: vec![FrameNode {
                kind: BlockKind::Script,
                container_entry: None,
                own_entry: None,
                outer: None,
            }],
            conditionals: Vec::new(),
            discarding: 0,
            at: 0,
        };

        let mut frame_id = 0usize;
        while w.at < n {
            let frame = w.frames[frame_id];
            let tok = &w.tokens[w.at];
            if let Some(br) = tok.branch {
                w.at += 1;
                frame_id = w.branch(br, frame_id);
            } else if tok.text == "}"
                && let Some(outer_id) = frame.outer
            {
                let tok_end = tok.end;
                w.at += 1;
                frame_id = outer_id;
                if let Some(eid) = frame.own_entry
                    && w.discarding == 0
                {
                    w.arena[eid].entry.end_offset = tok_end;
                }
            } else if tok.text == "{" {
                w.at += 1;
                let new_id = w.frames.len();
                w.frames.push(FrameNode {
                    kind: if frame.kind == BlockKind::Version {
                        BlockKind::Node
                    } else {
                        frame.kind
                    },
                    container_entry: frame.container_entry,
                    own_entry: None,
                    outer: Some(frame_id),
                });
                frame_id = new_id;
            } else {
                let opened = if tok.name {
                    w.handle_name(frame_id)
                } else {
                    None
                };
                if let Some(next_frame) = opened {
                    frame_id = next_frame;
                } else {
                    w.at += 1;
                }
            }
        }

        if let Some(last_tok) = w.tokens.last() {
            let last_end = last_tok.end;
            let mut closed: HashSet<usize> = HashSet::new();
            let mut seeds = vec![Some(frame_id)];
            seeds.extend(w.conditionals.iter().map(|c| c.first));
            for seed in seeds.into_iter().flatten() {
                let mut cur = Some(seed);
                while let Some(fid) = cur
                    && closed.insert(fid)
                {
                    if let Some(eid) = w.frames[fid].own_entry {
                        w.arena[eid].entry.end_offset = last_end;
                    }
                    cur = w.frames[fid].outer;
                }
            }
        }

        build_tree_entries(&w.arena, &w.roots)
    }

    fn branch(&mut self, br: BranchKind, frame_id: usize) -> usize {
        match br {
            BranchKind::If => {
                self.conditionals.push(Branches {
                    at: frame_id,
                    first: None,
                });
                frame_id
            }
            BranchKind::Else => {
                if let Some(cond) = self.conditionals.last_mut() {
                    if cond.first.is_none() {
                        cond.first = Some(frame_id);
                        self.discarding += 1;
                    }
                    cond.at
                } else {
                    frame_id
                }
            }
            BranchKind::Endif => {
                if let Some(cond) = self.conditionals.pop()
                    && let Some(first) = cond.first
                {
                    self.discarding -= 1;
                    first
                } else {
                    frame_id
                }
            }
        }
    }

    fn add_entry(&mut self, container: Option<usize>, entry: LocatedEntry) -> usize {
        let id = self.arena.len();
        self.arena.push(ArenaEntry {
            entry,
            children: Vec::new(),
        });
        if self.discarding == 0 {
            if let Some(parent_id) = container {
                self.arena[parent_id].children.push(id);
            } else {
                self.roots.push(id);
            }
        }
        id
    }

    fn make_entry(
        &self,
        kind: StructureKind,
        tok: &Token<'_>,
        end_offset: usize,
        named: bool,
    ) -> LocatedEntry {
        let label = tok
            .text
            .strip_prefix('"')
            .and_then(|s| s.strip_suffix('"'))
            .unwrap_or(tok.text)
            .to_owned();
        LocatedEntry {
            kind,
            label: label.clone(),
            name: named.then_some(label),
            name_offset: named.then_some(tok.start),
            start_offset: tok.start,
            end_offset,
            ast_kind: if named { "declaration" } else { "command" }.to_owned(),
            meta: None,
        }
    }

    fn declare(&mut self, container: Option<usize>, tok_idx: usize, end_offset: usize) {
        let tok = &self.tokens[tok_idx];
        self.classes[tok.start..tok.end].fill(Some(TokenClass::InterfaceName));
        let entry = self.make_entry(StructureKind::Variable, tok, end_offset, true);
        self.add_entry(container, entry);
    }

    fn open_block(
        &mut self,
        frame_id: usize,
        kind: BlockKind,
        tok_idx: usize,
        named: bool,
    ) -> Option<usize> {
        let brace = self.stops[self.at];
        if self.tokens.get(brace).map(|t| t.text) != Some("{") {
            return None;
        }
        let mut outer = frame_id;
        for index in (self.at + 1)..brace {
            if let Some(br) = self.tokens[index].branch {
                outer = self.branch(br, outer);
            }
        }
        let tok = &self.tokens[tok_idx];
        if named {
            self.classes[tok.start..tok.end].fill(Some(TokenClass::InterfaceName));
        }
        let entry = self.make_entry(StructureKind::Object, tok, tok.end, named);
        let outer_container = self.frames[outer].container_entry;
        let entry_id = self.add_entry(outer_container, entry);
        self.at = brace + 1;
        let new_frame_id = self.frames.len();
        self.frames.push(FrameNode {
            kind,
            container_entry: Some(entry_id),
            own_entry: Some(entry_id),
            outer: Some(outer),
        });
        Some(new_frame_id)
    }

    fn handle_name(&mut self, frame_id: usize) -> Option<usize> {
        let frame = self.frames[frame_id];
        let tok_idx = self.at;
        let tok_text = self.tokens[tok_idx].text;
        let tok_start = self.tokens[tok_idx].start;
        let tok_end = self.tokens[tok_idx].end;
        let tok_depth = self.tokens[tok_idx].depth;
        let next_text = self.tokens.get(tok_idx + 1).map(|t| t.text);
        let statement_start = self.starts_statement(tok_idx);
        let kind = frame.kind;
        let declarable = !is_keyword(tok_text);

        if kind.assigns_symbols()
            && tok_text != "."
            && next_text.is_some_and(is_assignment_op)
            && (statement_start || self.inside_provide())
        {
            self.classes[tok_start..tok_end].fill(Some(TokenClass::Binding));
            let stmt_end = self.statement_end(tok_idx);
            let entry =
                self.make_entry(StructureKind::Variable, &self.tokens[tok_idx], stmt_end, true);
            self.add_entry(frame.container_entry, entry);
            return None;
        }

        if kind == BlockKind::Script
            && next_text == Some("{")
            && let Some(cmd_kind) = BlockKind::from_command(tok_text)
        {
            return self.open_block(frame_id, cmd_kind, tok_idx, false);
        }

        if kind == BlockKind::Sections && tok_text == "OVERLAY" {
            return self.open_block(frame_id, BlockKind::Overlay, tok_idx, false);
        }

        let prev_is_include = tok_idx > 0 && self.tokens[tok_idx - 1].text == "INCLUDE";
        if statement_start
            && declarable
            && !prev_is_include
            && ((kind == BlockKind::Sections && tok_depth == 0 && self.output_section_ahead())
                || (kind == BlockKind::Overlay && next_text == Some("{")))
        {
            return self.open_block(frame_id, BlockKind::Output, tok_idx, true);
        }

        if kind == BlockKind::Version && next_text == Some("{") {
            return self.open_block(frame_id, BlockKind::Node, tok_idx, true);
        }

        if kind == BlockKind::Memory && declarable && self.region_at(tok_idx) {
            let mut end = tok_idx + 1;
            while end < self.tokens.len()
                && self.tokens[end].text != "}"
                && self.tokens[end].branch.is_none()
                && self.tokens[end].text != "INCLUDE"
                && !self.region_at(end)
            {
                end += 1;
            }
            let end_offset = self.tokens[end - 1].end;
            self.declare(frame.container_entry, tok_idx, end_offset);
        } else if kind == BlockKind::Phdrs && is_program_header_type(tok_text) {
            self.classes[tok_start..tok_end].fill(Some(TokenClass::Keyword));
        } else if kind == BlockKind::Phdrs && statement_start && declarable {
            let stmt_end = self.statement_end(tok_idx);
            self.declare(frame.container_entry, tok_idx, stmt_end);
        } else if (kind == BlockKind::Memory
            && matches!(tok_text, "org" | "o" | "len" | "l")
            && next_text == Some("="))
            || (kind == BlockKind::Node
                && ((matches!(tok_text, "global" | "local")
                    && next_text == Some(":")
                    && self.tokens.get(tok_idx + 2).map(|t| t.text) != Some(":")
                    && (tok_idx == 0 || self.tokens[tok_idx - 1].text != ":"))
                    || tok_text == "extern"))
        {
            self.classes[tok_start..tok_end].fill(Some(TokenClass::Keyword));
        }

        None
    }

    fn starts_statement(&self, index: usize) -> bool {
        if index == 0 {
            return true;
        }
        let previous = &self.tokens[index - 1];
        is_statement_stop(previous.text)
            || previous.branch.is_some()
            || (previous.text == "," && self.tokens[index].depth == 0)
            || (self.tokens[index].name && previous.operand)
    }

    fn inside_provide(&self) -> bool {
        self.at >= 2
            && self.tokens[self.at - 1].text == "("
            && is_provider(self.tokens[self.at - 2].text)
    }

    fn output_section_ahead(&self) -> bool {
        let head = &self.tokens[self.at];
        let mut colon = false;
        let mut questions = 0usize;
        let stop = self.stops[self.at];
        let mut index = self.at + 1;
        while index < stop {
            let tok = &self.tokens[index];
            if tok.branch == Some(BranchKind::Else) {
                index = self.skip[index] + 1;
                continue;
            }
            if tok.text == "(" || tok.text == ")" || tok.depth != 0 || tok.branch.is_some() {
                index += 1;
                continue;
            }
            if colon {
                if tok.text == ":"
                    || (!is_keyword(tok.text)
                        && self.tokens.get(index + 1).map(|t| t.text) != Some("("))
                {
                    return false;
                }
            } else if tok.text == "?" {
                questions += 1;
            } else if tok.text == ":" && questions > 0 {
                questions -= 1;
            } else if tok.text == ":" {
                colon = true;
            } else if self.starts_statement(index)
                && (index > self.at + 1
                    || (self.preprocessed
                        && !head.text.starts_with('.')
                        && (tok.text.contains('.')
                            || self.tokens.get(index + 1).map(|t| t.text) != Some("("))))
            {
                return false;
            }
            index += 1;
        }
        colon
    }

    fn region_at(&self, index: usize) -> bool {
        if !self.tokens[index].name || !self.starts_statement(index) {
            return false;
        }
        let mut next = index + 1;
        if self.tokens.get(next).map(|t| t.text) == Some("(") {
            next += 1;
            while self
                .tokens
                .get(next)
                .is_some_and(|t| t.name || t.text == "!")
            {
                next += 1;
            }
            if self.tokens.get(next).map(|t| t.text) != Some(")") {
                return false;
            }
            next += 1;
        }
        self.tokens.get(next).map(|t| t.text) == Some(":")
    }

    fn statement_end(&self, from: usize) -> usize {
        let stop = self.stops[from];
        if self.tokens.get(stop).map(|t| t.text) == Some(";") {
            self.tokens[stop].end
        } else {
            self.tokens[stop - 1].end
        }
    }
}

fn scan(text: &str, file_name: Option<&str>) -> (Vec<Option<TokenClass>>, Vec<TreeEntry>) {
    let mut classes = vec![None; text.len()];
    let preprocessed = file_name.is_some_and(|f| f.ends_with(".S"))
        || preprocessor_line_re().is_match(text);
    let tokens = tokenize(text, &mut classes, preprocessed);
    let entries = Walker::run(&tokens, &mut classes, preprocessed);
    (classes, entries)
}

pub fn linker_script_lines(text: &str, file_name: Option<&str>) -> Vec<Line> {
    lines_from_classes(text, &scan(text, file_name).0)
}

pub fn linker_script_document(text: &str, file_name: Option<&str>) -> Document {
    let (classes, entries) = scan(text, file_name);
    scanned_document(text, &classes, &entries)
}

pub struct LinkerScriptLanguage;

static META: LanguageMetadata = LanguageMetadata {
    extensions: &[".ld", ".lds", ".lds.S", ".ld.S"],
    filenames: &[],
    filename_patterns: &[],
    aliases: &["ld", "lds", "linkerscript"],
    interpreters: &[],
    signatures: &[],
    shared_extensions: &[],
};

impl Language for LinkerScriptLanguage {
    fn id(&self) -> &str {
        "linker-script"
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

    fn parse_document(&self, text: &str, file_name: Option<&str>, _mid_file: bool) -> Document {
        linker_script_document(text, file_name)
    }

    fn highlight_lines(&self, text: &str, file_name: Option<&str>, _mid_file: bool) -> Vec<Line> {
        linker_script_lines(text, file_name)
    }

    fn create_highlighter(&self, text: &str, file_name: Option<&str>) -> Box<dyn Highlighter> {
        let owned = file_name.map(str::to_owned);
        Box::new(RecoloringHighlighter::new(text, move |s| {
            linker_script_lines(s, owned.as_deref())
        }))
    }

    fn hunk_structure(&self, ctx: HunkStructureContext<'_>) -> Vec<StructureNode> {
        remap_structure(ctx)
    }
}

pub fn linker_script_language() -> Arc<dyn Language> {
    static LANG: OnceLock<Arc<dyn Language>> = OnceLock::new();
    LANG.get_or_init(|| Arc::new(LinkerScriptLanguage)).clone()
}
