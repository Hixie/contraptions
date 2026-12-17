use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

use regex::Regex;

use crate::diffremap::remap_structure;
use crate::languages::classes::{RecoloringHighlighter, lines_from_classes};
use crate::languages::scanned::common::{ArenaEntry, build_tree_entries, next_char_boundary};
use crate::languages::structure::{LocatedEntry, TreeEntry, scanned_document};
use crate::languages::{Highlighter, HunkStructureContext, Language, LanguageMetadata};
use crate::model::{Document, Line, StructureKind, StructureNode, TokenClass};

fn is_preprocessor_directive(name: &str) -> bool {
    matches!(
        name,
        "define"
            | "elif"
            | "elifdef"
            | "elifndef"
            | "else"
            | "endif"
            | "error"
            | "if"
            | "ifdef"
            | "ifndef"
            | "import"
            | "include"
            | "include_next"
            | "line"
            | "pragma"
            | "undef"
            | "warning"
    )
}

fn is_symbol_directive(name: &str) -> bool {
    matches!(
        name,
        ".align"
            | ".balign"
            | ".bss"
            | ".data"
            | ".file"
            | ".global"
            | ".globl"
            | ".hidden"
            | ".ident"
            | ".local"
            | ".p2align"
            | ".popsection"
            | ".previous"
            | ".pushsection"
            | ".section"
            | ".size"
            | ".text"
            | ".type"
            | ".weak"
    )
}

fn is_go_directive(name: &str) -> bool {
    matches!(name, "TEXT" | "DATA" | "GLOBL" | "PCDATA" | "FUNCDATA")
}

fn is_symbol_type(name: &str) -> bool {
    matches!(
        name,
        "function"
            | "gnu_indirect_function"
            | "gnu_unique_object"
            | "nobits"
            | "note"
            | "notype"
            | "object"
            | "progbits"
            | "tls_object"
    )
}

fn typed_kind(name: &str) -> Option<StructureKind> {
    match name {
        "function" => Some(StructureKind::Function),
        "object" => Some(StructureKind::Variable),
        _ => None,
    }
}

fn is_register(word: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(
            r"\A(?i)(?:[rxyzkfvqdshbw]\d{1,2}[bwdl]?|[re]?[abcd]x|[abcd][lh]|[re]?(?:si|di|bp|sp|ip)|(?:si|di|bp|sp)l|[cdefgs]s|[xw]?zr|wsp|lr|fp|pc|sb|g|tls|[cd]r\d{1,2}|nzcv|fpcr|fpsr|daif(?:set|clr)?|[a-z][a-z0-9_]*_el[0-3])\z",
        )
        .unwrap()
    });
    let base = word.split('.').next().unwrap_or(word);
    re.is_match(base)
}

fn preprocessor_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\A#[^\S\n]*([A-Za-z_][A-Za-z0-9_]*)?").unwrap())
}

fn angle_header_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\A[^\S\n]*(<[^>\n]*>?)").unwrap())
}

fn macro_name_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"\A[^\S\n]*([A-Za-z_][A-Za-z0-9_]*)(\((?:[^)\n\\]|\\\r?\n)*\)?)?").unwrap()
    })
}

fn parameter_token_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?s)[A-Za-z_][A-Za-z0-9_]*|\.\.\.|/\*.*?\*/|[(),\\]").unwrap()
    })
}

fn frame_offset_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\A[+-]\d+\(FP\)").unwrap())
}

fn num_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\A[0-9][\p{L}\p{N}_]*(?:\.[0-9][\p{L}\p{N}_]*)?").unwrap())
}

fn word_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\A[\p{L}_.·∕][\p{L}\p{N}_.·∕]*").unwrap())
}

fn tagged_ident_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\A[@%\\][\p{L}_][\p{L}\p{N}_]*").unwrap())
}

fn skip_non_nl_ws(text: &str, mut at: usize) -> usize {
    while at < text.len() {
        let ch = text[at..].chars().next().unwrap_or('\n');
        if ch != '\n' && ch.is_whitespace() {
            at += ch.len_utf8();
        } else {
            break;
        }
    }
    at
}

fn is_line_continuation(text: &str, offset: usize) -> bool {
    let bytes = text.as_bytes();
    if bytes.get(offset) != Some(&b'\\') {
        return false;
    }
    let mut at = skip_non_nl_ws(text, offset + 1);
    while text[at..].starts_with("/*") {
        let Some(rel_close) = text[at + 2..].find("*/") else {
            return false;
        };
        if text[at + 2..at + 2 + rel_close].contains('\n') {
            return false;
        }
        at = skip_non_nl_ws(text, at + 2 + rel_close + 2);
    }
    if text[at..].starts_with("//") {
        let Some(rel_nl) = bytes[at..].iter().position(|&b| b == b'\n') else {
            return false;
        };
        at += rel_nl;
    }
    bytes.get(at) == Some(&b'\n')
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AsmTokKind {
    Continuation,
    Newline,
    Space,
    LineComment,
    BlockComment,
    String,
    Number,
    Word,
    AtPercentIdent,
    MacroParam,
    Operator,
    Bracket,
    Punctuation,
}

fn next_asm_token(text: &str, offset: usize, in_fn_define: bool) -> Option<(AsmTokKind, usize)> {
    let bytes = text.as_bytes();
    let b = *bytes.get(offset)?;
    if b == b'\\' && is_line_continuation(text, offset) {
        return Some((AsmTokKind::Continuation, offset + 1));
    }
    if b == b'\n' {
        return Some((AsmTokKind::Newline, offset + 1));
    }
    let ch = text[offset..].chars().next().unwrap_or('\0');
    if ch.is_whitespace() {
        return Some((AsmTokKind::Space, skip_non_nl_ws(text, offset)));
    }
    if text[offset..].starts_with("//")
        || (!in_fn_define
            && b == b'#'
            && text[offset + 1..]
                .chars()
                .next()
                .is_none_or(char::is_whitespace))
    {
        let end = bytes[offset..]
            .iter()
            .position(|&x| x == b'\n')
            .map_or(bytes.len(), |rel| offset + rel);
        return Some((AsmTokKind::LineComment, end));
    }
    if text[offset..].starts_with("/*") {
        let end = text[offset + 2..]
            .find("*/")
            .map_or(bytes.len(), |rel| offset + 2 + rel + 2);
        return Some((AsmTokKind::BlockComment, end));
    }
    if b == b'"' {
        let mut end = offset + 1;
        while end < bytes.len() && bytes[end] != b'"' && bytes[end] != b'\n' {
            if bytes[end] == b'\\' && end + 1 < bytes.len() && bytes[end + 1] != b'\n' {
                end = next_char_boundary(text, end + 1);
            } else {
                end = next_char_boundary(text, end);
            }
        }
        if bytes.get(end) == Some(&b'"') {
            end += 1;
        }
        return Some((AsmTokKind::String, end));
    }
    if b == b'\'' {
        let mut end = offset + 1;
        if end < bytes.len() && bytes[end] != b'\n' {
            if bytes[end] == b'\\' {
                if end + 1 < bytes.len() && bytes[end + 1] != b'\n' {
                    end = next_char_boundary(text, end + 1);
                } else {
                    return Some((AsmTokKind::Operator, offset + 1));
                }
            } else {
                end = next_char_boundary(text, end);
            }
            if bytes.get(end) == Some(&b'\'') {
                end += 1;
            }
            return Some((AsmTokKind::String, end));
        }
    }
    if b.is_ascii_digit()
        && let Some(m) = num_re().find(&text[offset..])
    {
        return Some((AsmTokKind::Number, offset + m.end()));
    }
    if let Some(m) = word_re().find(&text[offset..]) {
        let mut end = offset + m.end();
        if text[end..].starts_with("<>") {
            let after_ws = skip_non_nl_ws(text, end + 2);
            if matches!(
                bytes.get(after_ws),
                Some(b'(' | b'+' | b'-' | b',' | b')')
            ) {
                end += 2;
            }
        }
        return Some((AsmTokKind::Word, end));
    }
    if matches!(b, b'@' | b'%')
        && let Some(m) = tagged_ident_re().find(&text[offset..])
    {
        return Some((AsmTokKind::AtPercentIdent, offset + m.end()));
    }
    if b == b'\\'
        && let Some(m) = tagged_ident_re().find(&text[offset..])
    {
        return Some((AsmTokKind::MacroParam, offset + m.end()));
    }
    for op in ["<<", ">>", "->", "@>", "&&", "||"] {
        if text[offset..].starts_with(op) {
            return Some((AsmTokKind::Operator, offset + 2));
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
            | b'$'
            | b'#'
            | b'?'
    ) {
        return Some((AsmTokKind::Operator, offset + 1));
    }
    if matches!(b, b'(' | b')' | b'[' | b']' | b'{' | b'}') {
        return Some((AsmTokKind::Bracket, offset + 1));
    }
    if matches!(b, b',' | b';' | b':') {
        return Some((AsmTokKind::Punctuation, offset + 1));
    }
    None
}

struct Define {
    name: String,
    entry_id: usize,
    parameters: Option<HashMap<String, usize>>,
    functions: HashMap<usize, usize>,
}

struct ArgumentSymbol<'a> {
    name: &'a str,
    offset: usize,
}

fn argument_symbols(
    text: &str,
    open: usize,
    in_fn_define: bool,
    continues: bool,
) -> (Vec<Option<ArgumentSymbol<'_>>>, usize) {
    let mut symbols: Vec<Option<ArgumentSymbol<'_>>> = Vec::new();
    let mut depth = 0isize;
    let mut argument_start = false;
    let mut continued = false;
    let mut offset = open;
    while offset < text.len() {
        let start = offset;
        let tok_opt = next_asm_token(text, offset, in_fn_define);
        let (kind_opt, end) = match tok_opt {
            Some((k, e)) => (Some(k), e),
            None => (None, next_char_boundary(text, offset)),
        };
        let token = &text[start..end];
        offset = end;
        if kind_opt == Some(AsmTokKind::Continuation) {
            continued = true;
            continue;
        }
        if kind_opt == Some(AsmTokKind::Newline) {
            if !continued || !continues {
                break;
            }
            continued = false;
            continue;
        }
        if matches!(
            kind_opt,
            Some(AsmTokKind::Space | AsmTokKind::LineComment | AsmTokKind::BlockComment)
        ) {
            continue;
        }
        if token == ";" {
            break;
        }
        if token == ")" {
            depth -= 1;
            if depth == 0 {
                return (symbols, offset);
            }
        }
        if token == "(" {
            depth += 1;
        }
        if depth == 1 && (token == "(" || token == ",") {
            symbols.push(None);
            argument_start = true;
            continue;
        }
        if argument_start && kind_opt == Some(AsmTokKind::Word) {
            if let Some(last) = symbols.last_mut() {
                *last = Some(ArgumentSymbol {
                    name: token,
                    offset: start,
                });
            }
        }
        argument_start = false;
    }
    (symbols, offset)
}

fn follows_value_marker(bytes: &[u8], offset: usize) -> bool {
    let mut before = offset;
    while before > 0 && (bytes[before - 1] == b' ' || bytes[before - 1] == b'\t') {
        before -= 1;
    }
    before > 0 && matches!(bytes[before - 1], b'=' | b':')
}

struct Scanner<'a> {
    text: &'a str,
    bytes: &'a [u8],
    classes: Vec<Option<TokenClass>>,
    arena: Vec<ArenaEntry>,
    roots: Vec<usize>,
    typed: HashMap<String, StructureKind>,
    macro_functions: HashMap<String, HashMap<usize, usize>>,
    macro_function_names: Vec<(usize, usize)>,
    line_start: bool,
    continued: bool,
    inert: bool,
    statement_start: bool,
    directive: Option<String>,
    directive_start: usize,
    typing: Option<String>,
    macro_header: bool,
    define: Option<Define>,
    gnu_macro: Option<usize>,
    inner_macros: usize,
    pending_macros: Vec<usize>,
    function_id: Option<usize>,
    open_label_id: Option<usize>,
}

impl<'a> Scanner<'a> {
    fn run(text: &'a str) -> (Vec<Option<TokenClass>>, Vec<TreeEntry>) {
        let mut s = Self {
            text,
            bytes: text.as_bytes(),
            classes: vec![None; text.len()],
            arena: Vec::new(),
            roots: Vec::new(),
            typed: HashMap::new(),
            macro_functions: HashMap::new(),
            macro_function_names: Vec::new(),
            line_start: true,
            continued: false,
            inert: false,
            statement_start: true,
            directive: None,
            directive_start: 0,
            typing: None,
            macro_header: false,
            define: None,
            gnu_macro: None,
            inner_macros: 0,
            pending_macros: Vec::new(),
            function_id: None,
            open_label_id: None,
        };
        let mut offset = 0usize;
        while offset < s.bytes.len() {
            offset = s.token(offset);
        }
        s.close_top_level();
        for (start, end) in s.macro_function_names.clone() {
            s.mark(TokenClass::FunctionName, start, end);
        }
        let entries = build_tree_entries(&s.arena, &s.roots);
        (s.classes, entries)
    }

    fn in_fn_define(&self) -> bool {
        self.define
            .as_ref()
            .is_some_and(|d| d.parameters.is_some())
    }

    fn in_macro(&self) -> bool {
        self.define.is_some() || self.gnu_macro.is_some()
    }

    fn mark(&mut self, cls: TokenClass, from: usize, to: usize) {
        self.classes[from..to].fill(Some(cls));
    }

    fn alloc_entry(&mut self, entry: LocatedEntry) -> usize {
        let id = self.arena.len();
        self.arena.push(ArenaEntry {
            entry,
            children: Vec::new(),
        });
        id
    }

    fn token(&mut self, offset: usize) -> usize {
        if self.line_start && self.bytes[offset] == b'#' {
            return self.hash(offset);
        }
        let Some((kind, end)) = next_asm_token(self.text, offset, self.in_fn_define()) else {
            let next = next_char_boundary(self.text, offset);
            self.code(next);
            return next;
        };
        if kind == AsmTokKind::Space {
            return end;
        }
        self.line_start = false;
        match kind {
            AsmTokKind::Continuation => {
                self.classes[offset] = Some(TokenClass::Punctuation);
                self.continued = true;
                return end;
            }
            AsmTokKind::Newline => {
                self.line_break();
                return end;
            }
            AsmTokKind::LineComment | AsmTokKind::BlockComment => {
                self.mark(TokenClass::Comment, offset, end);
                return end;
            }
            AsmTokKind::Word => {
                return self.word(&self.text[offset..end], offset, end);
            }
            AsmTokKind::Number if self.statement_start => {
                if let Some(colon) = self.label(&self.text[offset..end], offset, end) {
                    return colon;
                }
            }
            AsmTokKind::Punctuation if &self.text[offset..end] == ";" => {
                self.mark(TokenClass::Punctuation, offset, end);
                self.code(end);
                self.end_statement();
                return end;
            }
            _ => {}
        }

        self.statement_start = false;
        self.directive = None;
        self.code(end);
        let tok_str = &self.text[offset..end];
        let type_candidate = matches!(kind, AsmTokKind::String | AsmTokKind::AtPercentIdent)
            .then_some(tok_str);
        let is_type = self.read_type(type_candidate);
        let cls = match kind {
            AsmTokKind::String => TokenClass::String,
            AsmTokKind::Number => TokenClass::Number,
            AsmTokKind::AtPercentIdent => {
                if is_type || tok_str.starts_with('@') || is_symbol_type(&tok_str[1..]) {
                    TokenClass::Keyword
                } else {
                    TokenClass::TypeKeyword
                }
            }
            AsmTokKind::MacroParam => TokenClass::Parameter,
            AsmTokKind::Operator => TokenClass::Operator,
            AsmTokKind::Bracket => TokenClass::Bracket,
            _ => TokenClass::Punctuation,
        };
        self.mark(cls, offset, end);
        end
    }

    fn line_break(&mut self) {
        if self.continued {
            self.continued = false;
            if self.define.is_some() {
                self.end_statement();
            }
            return;
        }
        self.line_start = true;
        self.end_statement();
        self.define = None;
    }

    fn hash(&mut self, offset: usize) -> usize {
        let caps = preprocessor_re().captures(&self.text[offset..]);
        let name_opt = caps.as_ref().and_then(|c| c.get(1)).map(|m| m.as_str());
        let Some(name) = name_opt.filter(|n| is_preprocessor_directive(n)) else {
            let end = self.bytes[offset..]
                .iter()
                .position(|&b| b == b'\n')
                .map_or(self.bytes.len(), |rel| offset + rel);
            self.mark(TokenClass::Comment, offset, end);
            return end;
        };
        let mut end = offset + caps.unwrap().get(0).unwrap().end();
        self.mark(TokenClass::StorageKeyword, offset, end);
        self.line_start = false;
        self.statement_start = false;
        if matches!(name, "include" | "include_next" | "import") {
            if let Some(hcaps) = angle_header_re().captures(&self.text[end..]) {
                let m0 = hcaps.get(0).unwrap();
                let m1 = hcaps.get(1).unwrap();
                let new_end = end + m0.end();
                self.mark(TokenClass::String, new_end - m1.as_str().len(), new_end);
                end = new_end;
            }
        } else if name == "define" {
            end = self.read_define(offset, end);
        } else if name == "undef"
            && let Some(mcaps) = macro_name_re().captures(&self.text[end..])
        {
            self.macro_functions.remove(mcaps.get(1).unwrap().as_str());
        }
        self.inert = name != "define";
        end
    }

    fn read_define(&mut self, start: usize, from: usize) -> usize {
        let Some(caps) = macro_name_re().captures(&self.text[from..]) else {
            return from;
        };
        let full_end = from + caps.get(0).unwrap().end();
        let macro_name = caps.get(1).unwrap().as_str();
        let list = caps.get(2).map_or("", |m| m.as_str());
        let name_end = full_end - list.len();
        let mut parameters: HashMap<String, usize> = HashMap::new();
        for m in parameter_token_re().find_iter(list) {
            let tok = m.as_str();
            let b0 = tok.as_bytes()[0];
            let is_param = b0.is_ascii_alphabetic() || b0 == b'_' || b0 == b'.';
            if is_param {
                let key = if tok == "..." { "__VA_ARGS__" } else { tok };
                let pos = parameters.len();
                parameters.entry(key.to_owned()).or_insert(pos);
            }
            let cls = if tok == "(" || tok == ")" {
                TokenClass::Bracket
            } else if is_param {
                TokenClass::Parameter
            } else if tok.starts_with("/*") {
                TokenClass::Comment
            } else {
                TokenClass::Punctuation
            };
            self.mark(cls, name_end + m.start(), name_end + m.end());
        }
        let entry_id = self.list_macro(
            format!("#define {macro_name}"),
            macro_name,
            start,
            name_end,
        );
        if list.is_empty() {
            self.macro_functions.remove(macro_name);
        } else {
            self.macro_functions
                .insert(macro_name.to_owned(), HashMap::new());
        }
        self.define = Some(Define {
            name: macro_name.to_owned(),
            entry_id,
            parameters: (!list.is_empty()).then_some(parameters),
            functions: HashMap::new(),
        });
        self.code(full_end);
        self.statement_start = !list.is_empty();
        full_end
    }

    fn word(&mut self, word: &'a str, start: usize, end: usize) -> usize {
        let is_parameter = self.parameter_of(word).is_some();
        if self.statement_start {
            if let Some(colon) = self.label(word, start, end) {
                return colon;
            }
            self.statement_start = false;
            if is_parameter {
                self.code(end);
                self.mark(TokenClass::Parameter, start, end);
                return end;
            }
            return self.statement_word(word, start, end);
        }
        let directive = self.directive.take();
        let declared = directive
            .as_deref()
            .is_some_and(|d| self.declare_symbol(d, word, start, end));
        self.code(end);
        if declared {
            return end;
        }
        let cls = if self.read_type(Some(word)) {
            TokenClass::Keyword
        } else if (self.macro_header && !follows_value_marker(self.bytes, start))
            || is_parameter
            || frame_offset_re().is_match(&self.text[end..])
        {
            TokenClass::Parameter
        } else if is_register(word) {
            TokenClass::TypeKeyword
        } else {
            TokenClass::Identifier
        };
        self.mark(cls, start, end);
        end
    }

    fn parameter_of(&self, word: &str) -> Option<usize> {
        let stripped = word.strip_suffix("<>").unwrap_or(word);
        let base = stripped.split('.').next().unwrap_or(stripped);
        self.define
            .as_ref()
            .and_then(|d| d.parameters.as_ref())
            .and_then(|p| p.get(base).copied())
    }

    fn add_function(&mut self, position: usize) {
        if let Some(ref mut def) = self.define
            && !def.functions.contains_key(&position)
        {
            let rank = def.functions.len();
            def.functions.insert(position, rank);
            self.macro_functions
                .insert(def.name.clone(), def.functions.clone());
        }
    }

    fn passed_parameter(&self, word: &str, end: usize) -> Option<usize> {
        let after_ws = skip_non_nl_ws(self.text, end);
        if self.text[after_ws..].starts_with("##") {
            return None;
        }
        let stripped = word.strip_suffix("<>").unwrap_or(word);
        self.define
            .as_ref()
            .and_then(|d| d.parameters.as_ref())
            .and_then(|p| p.get(stripped).copied())
    }

    fn statement_word(&mut self, word: &'a str, start: usize, end: usize) -> usize {
        let name = if word.starts_with('.') {
            word.to_ascii_lowercase()
        } else {
            word.to_owned()
        };
        let is_dir = name.starts_with('.') || is_go_directive(&name);
        if matches!(word, "TEXT" | "GLOBL" | "DATA") && !self.in_macro() {
            self.close_top_level();
        }
        let in_gnu_body = self.define.is_none() && self.gnu_macro.is_some();
        if name == ".macro" && in_gnu_body {
            self.inner_macros += 1;
        }
        let open = self.call_open(word, end);
        if let Some(open_pos) = open {
            self.macro_call(word, start, open_pos);
        }
        self.inert = is_symbol_directive(&name);
        if name != ".macro" {
            self.code(end);
        }
        if name == ".endm" && in_gnu_body {
            if self.inner_macros > 0 {
                self.inner_macros -= 1;
            } else {
                self.gnu_macro = None;
            }
        }
        if open.is_some() {
            self.mark(TokenClass::CallName, start, end);
            return end;
        }
        self.mark(
            if is_dir {
                TokenClass::StorageKeyword
            } else {
                TokenClass::Keyword
            },
            start,
            end,
        );
        self.directive = is_dir.then_some(name);
        self.directive_start = start;
        end
    }

    fn call_open(&self, word: &str, end: usize) -> Option<usize> {
        let at = if self.macro_functions.contains_key(word) {
            skip_non_nl_ws(self.text, end)
        } else {
            end
        };
        (self.bytes.get(at) == Some(&b'(')).then_some(at)
    }

    fn label(&mut self, name: &str, start: usize, end: usize) -> Option<usize> {
        let at = skip_non_nl_ws(self.text, end);
        if self.bytes.get(at) != Some(&b':') || self.bytes.get(at + 1) == Some(&b':') {
            return None;
        }
        let colon = at + 1;
        let is_param = self.parameter_of(name).is_some();
        self.mark(
            if is_param {
                TokenClass::Parameter
            } else {
                TokenClass::FunctionName
            },
            start,
            end,
        );
        self.classes[colon - 1] = Some(TokenClass::Punctuation);
        self.add_label(name, start, colon);
        self.code(colon);
        Some(colon)
    }

    fn declare_symbol(
        &mut self,
        directive: &str,
        word: &str,
        start: usize,
        end: usize,
    ) -> bool {
        if directive == ".size" {
            let matches_fn = self
                .function_id
                .is_some_and(|id| self.arena[id].entry.name.as_deref() == Some(word));
            let matches_lbl = self
                .open_label_id
                .is_some_and(|id| self.arena[id].entry.name.as_deref() == Some(word));
            if matches_fn || matches_lbl {
                self.close_top_level();
            }
            return false;
        }
        if self.define.is_some() && matches!(directive, ".type" | ".macro") {
            return false;
        }
        if directive == ".type" {
            self.mark(TokenClass::Identifier, start, end);
            self.typing = Some(word.to_owned());
            return true;
        }
        if directive == ".macro" {
            self.macro_header = true;
            if self.gnu_macro.is_some() {
                self.mark(TokenClass::Binding, start, end);
            } else {
                let id = self.list_macro(
                    format!(".macro {word}"),
                    word,
                    self.directive_start,
                    end,
                );
                self.gnu_macro = Some(id);
            }
            return true;
        }
        if !matches!(directive, "TEXT" | "GLOBL" | "DATA") {
            return false;
        }
        let is_function = directive == "TEXT";
        let is_param = self.parameter_of(word).is_some();
        self.mark(
            if is_param {
                TokenClass::Parameter
            } else if is_function {
                TokenClass::FunctionName
            } else {
                TokenClass::Binding
            },
            start,
            end,
        );
        if is_function
            && let Some(passed) = self.passed_parameter(word, end)
        {
            self.add_function(passed);
        }
        if directive == "DATA" || self.in_macro() {
            return true;
        }
        let id = self.alloc_entry(LocatedEntry {
            kind: if is_function {
                StructureKind::Function
            } else {
                StructureKind::Variable
            },
            label: format!("{directive} {word}"),
            name: Some(word.to_owned()),
            name_offset: Some(start),
            start_offset: self.directive_start,
            end_offset: end,
            ast_kind: directive.to_owned(),
            meta: None,
        });
        self.roots.push(id);
        if is_function {
            self.function_id = Some(id);
        } else {
            self.open_label_id = Some(id);
        }
        true
    }

    fn read_type(&mut self, token: Option<&str>) -> bool {
        let (Some(sym), Some(tok)) = (&self.typing, token) else {
            return false;
        };
        let stripped = tok
            .strip_prefix(['"', '@', '%'])
            .unwrap_or(tok);
        let stripped = stripped.strip_suffix('"').unwrap_or(stripped);
        let Some(kind) = typed_kind(stripped) else {
            return false;
        };
        self.typed.insert(sym.clone(), kind);
        self.typing = None;
        true
    }

    fn add_label(&mut self, name: &str, start: usize, end: usize) {
        if name.as_bytes().first().is_some_and(u8::is_ascii_digit) || self.in_macro() {
            return;
        }
        let kind = self
            .typed
            .get(name)
            .copied()
            .unwrap_or(StructureKind::Statement);
        let id = self.alloc_entry(LocatedEntry {
            kind,
            label: format!("{name}:"),
            name: Some(name.to_owned()),
            name_offset: Some(start),
            start_offset: start,
            end_offset: end,
            ast_kind: "label".to_owned(),
            meta: None,
        });
        if kind == StructureKind::Statement {
            let parent_opt = self.function_id;
            self.settle_macros(parent_opt);
            if let Some(pid) = parent_opt {
                self.arena[pid].children.push(id);
            } else {
                self.roots.push(id);
            }
            self.open_label_id = Some(id);
            return;
        }
        self.close_top_level();
        self.roots.push(id);
        if kind == StructureKind::Function {
            self.function_id = Some(id);
        } else {
            self.open_label_id = Some(id);
        }
    }

    fn macro_call(&mut self, macro_name: &str, start: usize, open: usize) {
        if self
            .define
            .as_ref()
            .is_some_and(|d| d.name == macro_name)
        {
            return;
        }
        let Some(ranks) = self.macro_functions.get(macro_name).cloned() else {
            return;
        };
        if ranks.is_empty() {
            return;
        }
        let (symbols, end) = argument_symbols(
            self.text,
            open,
            self.in_fn_define(),
            self.define.is_none(),
        );
        let mut named: Vec<(usize, String, usize)> = symbols
            .into_iter()
            .enumerate()
            .filter_map(|(pos, sym_opt)| {
                let sym = sym_opt?;
                let &rank = ranks.get(&pos)?;
                Some((rank, sym.name.to_owned(), sym.offset))
            })
            .collect();
        named.sort_by_key(|x| x.0);
        if self.in_macro() {
            for (_, name, off) in named {
                if let Some(passed) = self.passed_parameter(&name, off + name.len()) {
                    self.add_function(passed);
                }
            }
            return;
        }
        if !named.is_empty() {
            self.close_top_level();
        }
        for (_, name, off) in named {
            self.macro_function_names.push((off, off + name.len()));
            let id = self.alloc_entry(LocatedEntry {
                kind: StructureKind::Function,
                label: format!("{macro_name} {name}"),
                name: Some(name),
                name_offset: Some(off),
                start_offset: start,
                end_offset: end,
                ast_kind: macro_name.to_owned(),
                meta: None,
            });
            self.roots.push(id);
            self.function_id = Some(id);
        }
    }

    fn list_macro(&mut self, label: String, name: &str, start: usize, end: usize) -> usize {
        self.mark(TokenClass::Binding, end - name.len(), end);
        let id = self.alloc_entry(LocatedEntry {
            kind: StructureKind::Variable,
            label,
            name: Some(name.to_owned()),
            name_offset: Some(end - name.len()),
            start_offset: start,
            end_offset: end,
            ast_kind: "macro".to_owned(),
            meta: None,
        });
        if self.open_label_id.is_some() || self.function_id.is_some() {
            self.pending_macros.push(id);
        } else {
            self.roots.push(id);
        }
        id
    }

    fn close_top_level(&mut self) {
        self.settle_macros(None);
        self.function_id = None;
        self.open_label_id = None;
    }

    fn settle_macros(&mut self, parent: Option<usize>) {
        if self.pending_macros.is_empty() {
            return;
        }
        let drained: Vec<usize> = self.pending_macros.drain(..).collect();
        if let Some(pid) = parent {
            self.arena[pid].children.extend(drained);
        } else {
            self.roots.extend(drained);
        }
    }

    fn code(&mut self, end: usize) {
        if let Some(macro_id) = self.define.as_ref().map(|d| d.entry_id).or(self.gnu_macro) {
            self.arena[macro_id].entry.end_offset = end;
            return;
        }
        if self.inert {
            return;
        }
        if let Some(open_id) = self.open_label_id.or(self.function_id) {
            self.settle_macros(Some(open_id));
        }
        if let Some(fid) = self.function_id {
            self.arena[fid].entry.end_offset = end;
        }
        if let Some(lid) = self.open_label_id {
            self.arena[lid].entry.end_offset = end;
        }
    }

    fn end_statement(&mut self) {
        self.inert = false;
        self.statement_start = true;
        self.directive = None;
        self.typing = None;
        self.macro_header = false;
    }
}

pub fn assembly_lines(text: &str) -> Vec<Line> {
    lines_from_classes(text, &Scanner::run(text).0)
}

pub fn assembly_document(text: &str) -> Document {
    let (classes, entries) = Scanner::run(text);
    scanned_document(text, &classes, &entries)
}

pub struct AssemblyLanguage;

static META: LanguageMetadata = LanguageMetadata {
    extensions: &[],
    filenames: &[],
    filename_patterns: &[r"(?is)^(?:.{0,3}|.*(?:[^.].{3}|\.[^l].{2}|\.l[^d].|\.ld[^s]))\.s$"],
    aliases: &["asm"],
    interpreters: &[],
    signatures: &[],
    shared_extensions: &[],
};

impl Language for AssemblyLanguage {
    fn id(&self) -> &str {
        "assembly"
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
        assembly_document(text)
    }

    fn highlight_lines(&self, text: &str, _file_name: Option<&str>, _mid_file: bool) -> Vec<Line> {
        assembly_lines(text)
    }

    fn create_highlighter(&self, text: &str, _file_name: Option<&str>) -> Box<dyn Highlighter> {
        Box::new(RecoloringHighlighter::new(text, assembly_lines))
    }

    fn hunk_structure(&self, ctx: HunkStructureContext<'_>) -> Vec<StructureNode> {
        remap_structure(ctx)
    }
}

pub fn assembly_language() -> Arc<dyn Language> {
    static LANG: OnceLock<Arc<dyn Language>> = OnceLock::new();
    LANG.get_or_init(|| Arc::new(AssemblyLanguage)).clone()
}
