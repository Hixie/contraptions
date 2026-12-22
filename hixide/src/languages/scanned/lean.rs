use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

use regex::Regex;

use crate::diffremap::remap_structure;
use crate::languages::classes::{RecoloringHighlighter, is_opening_bracket, lines_from_classes};
use crate::languages::scanned::common::{ArenaEntry, build_tree_entries, next_char_boundary};
use crate::languages::structure::{LocatedEntry, TreeEntry, scanned_document};
use crate::languages::{Highlighter, HunkStructureContext, Language, LanguageMetadata};
use crate::model::{Document, Line, StructureKind, StructureNode, TokenClass};

const IDENTIFIER_PAT: &str = concat!(
    r"(?:[A-Za-z_Α-ΟΡΤ-Ωα-κμ-ωϊ-ϻἀ-῾℀-⅏\x{1D49C}-\x{1D59F}]",
    r"[A-Za-z_Α-ΟΡΤ-Ωα-κμ-ωϊ-ϻἀ-῾℀-⅏\x{1D49C}-\x{1D59F}0-9'!?₀-₉ₐ-ₜᵢ-ᵪⱼ]*|«[^»\n]*»?)",
    r"(?:\.(?:[A-Za-z_Α-ΟΡΤ-Ωα-κμ-ωϊ-ϻἀ-῾℀-⅏\x{1D49C}-\x{1D59F}]",
    r"[A-Za-z_Α-ΟΡΤ-Ωα-κμ-ωϊ-ϻἀ-῾℀-⅏\x{1D49C}-\x{1D59F}0-9'!?₀-₉ₐ-ₜᵢ-ᵪⱼ]*|«[^»\n]*»?))*",
);

fn name_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(&format!(r"\A{IDENTIFIER_PAT}\z")).unwrap())
}

fn token_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        let pat = [
            r"(?<space>\s+)",
            r"(?<lineComment>--[^\n]*)",
            r"(?<blockComment>/-)",
            r#"(?<rawString>r#*")"#,
            &format!(r"(?<word>{IDENTIFIER_PAT})"),
            r"(?<radixNumber>0[xX][0-9a-fA-F_]+|0[bB][01_]+|0[oO][0-7_]+)",
            r"(?<decNumber>[0-9][0-9_]*(?:\.[0-9]+)?(?:[eE][+-]?[0-9]+)?)",
            r#"(?<string>")"#,
            r"(?<char>'(?:\\(?:x[0-9a-fA-F]{2}|u[0-9a-fA-F]{4}|.)|[^\\'\n])')",
            &format!(r"(?<name>`{{1,2}}{IDENTIFIER_PAT})"),
            r"(?<hashCommand>#[a-z_]+!?)",
            r"(?<attribute>@\[)",
            r"(?<bracket>[()\[\]{}⟨⟩⦃⦄⟦⟧])",
            r"(?<punctuation>[,;])",
            r"(?s:(?<operator>.))",
        ]
        .join("|");
        Regex::new(&format!(r"\A(?:{pat})")).unwrap()
    })
}

fn is_value_decl(w: &str) -> bool {
    matches!(
        w,
        "def"
            | "theorem"
            | "lemma"
            | "abbrev"
            | "instance"
            | "example"
            | "axiom"
            | "opaque"
            | "irreducible_def"
    )
}

fn is_type_decl(w: &str) -> bool {
    matches!(w, "structure" | "class" | "inductive" | "coinductive")
}

fn is_scope(w: &str) -> bool {
    matches!(w, "namespace" | "section" | "mutual")
}

fn is_modifier(w: &str) -> bool {
    matches!(
        w,
        "private"
            | "protected"
            | "public"
            | "noncomputable"
            | "partial"
            | "unsafe"
            | "nonrec"
            | "meta"
            | "local"
            | "scoped"
    )
}

fn is_command(w: &str) -> bool {
    matches!(
        w,
        "import"
            | "open"
            | "export"
            | "universe"
            | "variable"
            | "set_option"
            | "attribute"
            | "notation"
            | "infix"
            | "infixl"
            | "infixr"
            | "prefix"
            | "postfix"
            | "macro"
            | "macro_rules"
            | "syntax"
            | "elab"
            | "elab_rules"
            | "declare_syntax_cat"
            | "initialize"
            | "builtin_initialize"
            | "omit"
            | "include"
            | "alias"
            | "run_cmd"
            | "run_elab"
            | "run_meta"
            | "add_decl_doc"
            | "register_option"
            | "seal"
            | "unseal"
    )
}

fn keyword_class(w: &str) -> Option<TokenClass> {
    if is_value_decl(w)
        || is_type_decl(w)
        || is_scope(w)
        || is_modifier(w)
        || is_command(w)
        || matches!(
            w,
            "end" | "where" | "extends" | "deriving" | "termination_by" | "decreasing_by"
        )
    {
        return Some(TokenClass::StorageKeyword);
    }
    if matches!(
        w,
        "fun"
            | "let"
            | "have"
            | "show"
            | "from"
            | "by"
            | "calc"
            | "suffices"
            | "at"
            | "in"
            | "if"
            | "then"
            | "else"
            | "match"
            | "with"
            | "do"
            | "for"
            | "unless"
            | "return"
            | "break"
            | "continue"
            | "try"
            | "catch"
            | "finally"
            | "mut"
            | "using"
    ) {
        return Some(TokenClass::ControlKeyword);
    }
    if matches!(w, "Type" | "Sort" | "Prop") {
        return Some(TokenClass::TypeKeyword);
    }
    if matches!(w, "true" | "false" | "True" | "False") {
        return Some(TokenClass::Boolean);
    }
    if w == "sorry" {
        return Some(TokenClass::Keyword);
    }
    None
}

fn is_unfinished_op(op: &str) -> bool {
    matches!(
        op,
        "=" | ":" | "|" | ">" | "←" | "→" | "↦" | "↔" | "∧" | "∨" | "<" | "$"
    )
}

#[derive(Clone)]
struct Token<'a> {
    start: usize,
    end: usize,
    text: &'a str,
    indent: Option<usize>,
}

struct Scanner<'a> {
    text: &'a str,
    bytes: &'a [u8],
    classes: Vec<Option<TokenClass>>,
    tokens: Vec<Token<'a>>,
    closers: Vec<Option<usize>>,
    open_brackets: Vec<usize>,
    interpolations: Vec<isize>,
    attribute_depth: usize,
    attribute_name: bool,
    attribute_indent: usize,
    line_begin: usize,
    lead: Option<usize>,
}

impl<'a> Scanner<'a> {
    fn new(text: &'a str) -> Self {
        let mut s = Self {
            text,
            bytes: text.as_bytes(),
            classes: vec![None; text.len()],
            tokens: Vec::new(),
            closers: Vec::new(),
            open_brackets: Vec::new(),
            interpolations: Vec::new(),
            attribute_depth: 0,
            attribute_name: false,
            attribute_indent: 0,
            line_begin: 0,
            lead: None,
        };
        let re = token_re();
        let mut at = 0usize;
        while at < s.bytes.len() {
            at = s.next_token(re, at);
        }
        s
    }

    fn next_token(&mut self, re: &Regex, at: usize) -> usize {
        let Some(caps) = re.captures(&self.text[at..]) else {
            return next_char_boundary(self.text, at);
        };
        let m0 = caps.get(0).unwrap();
        let matched_text = m0.as_str();
        let mut end = at + m0.end();

        if caps.name("space").is_some() {
            if let Some(rel_nl) = matched_text.rfind('\n') {
                self.line_begin = at + rel_nl + 1;
                self.lead = None;
            }
            return end;
        }

        let lead = *self
            .lead
            .get_or_insert_with(|| self.text[self.line_begin..at].chars().count());

        if caps.name("lineComment").is_some() {
            self.classes[at..end].fill(Some(TokenClass::Comment));
            return end;
        }
        if caps.name("blockComment").is_some() {
            return self.block_comment(at);
        }

        // After `.`, a decimal digit run is a field projection (`\d+`) rather than a float.
        let is_dec_num = caps.name("decNumber").is_some();
        if is_dec_num && at > 0 && self.bytes[at - 1] == b'.' {
            let mut digits_end = at + 1;
            while digits_end < self.bytes.len() && self.bytes[digits_end].is_ascii_digit() {
                digits_end += 1;
            }
            end = digits_end;
        }
        let tok_slice = &self.text[at..end];

        let prev = self.tokens.last().cloned();
        let indent = if prev
            .as_ref()
            .is_none_or(|p| self.text[p.end..at].contains('\n'))
        {
            Some(lead)
        } else {
            None
        };
        if let Some(ind) = indent
            && ind <= self.attribute_indent
        {
            self.attribute_depth = 0;
            self.attribute_name = false;
        }

        let is_attr = caps.name("attribute").is_some();
        let is_raw_str = caps.name("rawString").is_some();
        let is_str = caps.name("string").is_some();
        let is_bracket = caps.name("bracket").is_some();

        let token_end = if is_raw_str {
            self.raw_string(at, end)
        } else if is_str {
            let prefixed = prev
                .as_ref()
                .is_some_and(|p| p.end == at && matches!(p.text, "s!" | "m!" | "f!"));
            if prefixed && let Some(ref p) = prev {
                self.classes[p.start..at].fill(Some(TokenClass::String));
            }
            let interpolated = prefixed
                || prev
                    .as_ref()
                    .is_some_and(|p| matches!(p.text, "throwError" | "dbg_trace"));
            self.classes[at] = Some(TokenClass::String);
            self.string_body(end, interpolated)
        } else if is_bracket && self.closes_interpolation(tok_slice) {
            self.classes[at..end].fill(Some(TokenClass::Punctuation));
            self.string_body(end, true)
        } else {
            self.code(&caps, is_dec_num, tok_slice, at, end, prev.as_ref(), indent, lead)
        };

        let tok_idx = self.tokens.len();
        self.closers.push(None);
        if is_attr || self.classes[at] == Some(TokenClass::Bracket) {
            let first_ch = tok_slice.chars().next().unwrap_or(')');
            if is_attr || is_opening_bracket(first_ch) {
                self.open_brackets.push(tok_idx);
            } else if let Some(opener) = self.open_brackets.pop() {
                self.closers[opener] = Some(tok_idx);
            }
        }

        self.tokens.push(Token {
            start: at,
            end: token_end,
            text: &self.text[at..token_end],
            indent,
        });
        token_end
    }

    #[allow(clippy::too_many_arguments)]
    fn code(
        &mut self,
        caps: &regex::Captures<'_>,
        is_dec_num: bool,
        tok_slice: &'a str,
        at: usize,
        end: usize,
        previous: Option<&Token<'a>>,
        indent: Option<usize>,
        lead: usize,
    ) -> usize {
        if caps.name("attribute").is_some() {
            self.attribute_indent = lead;
            self.attribute_depth = 1;
            self.attribute_name = true;
            self.classes[at] = Some(TokenClass::Punctuation);
            self.classes[at + 1] = Some(TokenClass::Bracket);
            return end;
        }
        if caps.name("hashCommand").is_some()
            && indent != Some(0)
            && previous.map(|p| p.text) != Some("in")
        {
            self.classes[at] = Some(TokenClass::Operator);
            return at + 1;
        }
        let cls = if caps.name("word").is_some() {
            self.word_class(tok_slice, previous, indent)
        } else if is_dec_num || caps.name("radixNumber").is_some() {
            TokenClass::Number
        } else if caps.name("char").is_some() || caps.name("name").is_some() {
            TokenClass::String
        } else if caps.name("hashCommand").is_some() {
            TokenClass::Keyword
        } else if caps.name("punctuation").is_some() {
            self.attribute_name = self.attribute_depth == 1 && tok_slice == ",";
            TokenClass::Punctuation
        } else if caps.name("bracket").is_some() {
            self.bracket_class(tok_slice, previous, lead)
        } else if tok_slice == "λ" {
            TokenClass::ControlKeyword
        } else {
            TokenClass::Operator
        };
        self.classes[at..end].fill(Some(cls));
        end
    }

    fn word_class(
        &mut self,
        word: &str,
        previous: Option<&Token<'a>>,
        indent: Option<usize>,
    ) -> TokenClass {
        if self.attribute_name && !is_modifier(word) {
            self.attribute_name = false;
            return TokenClass::CallName;
        }
        if let Some(kw) = keyword_class(word) {
            return kw;
        }
        if let Some(prev) = previous
            && indent.is_none()
        {
            let before_prev = self
                .tokens
                .len()
                .checked_sub(2)
                .map(|i| self.tokens[i].text);
            if is_value_decl(prev.text) && before_prev != Some("deriving") {
                return TokenClass::FunctionName;
            }
            if is_type_decl(prev.text) || is_scope(prev.text) || prev.text == "end" {
                return TokenClass::InterfaceName;
            }
        }
        TokenClass::Identifier
    }

    fn bracket_class(
        &mut self,
        bracket: &str,
        previous: Option<&Token<'a>>,
        lead: usize,
    ) -> TokenClass {
        self.attribute_name = false;
        if self.attribute_depth > 0 {
            if bracket == "[" {
                self.attribute_depth += 1;
            } else if bracket == "]" {
                self.attribute_depth -= 1;
            }
        } else if bracket == "[" && previous.map(|p| p.text) == Some("attribute") {
            self.attribute_indent = lead;
            self.attribute_depth = 1;
            self.attribute_name = true;
        }
        TokenClass::Bracket
    }

    fn closes_interpolation(&mut self, bracket: &str) -> bool {
        let Some(top) = self.interpolations.last_mut() else {
            return false;
        };
        if bracket == "{" {
            *top += 1;
            return false;
        }
        if bracket != "}" {
            return false;
        }
        let prev = *top;
        *top -= 1;
        if prev > 0 {
            return false;
        }
        self.interpolations.pop();
        true
    }

    fn block_comment(&mut self, start: usize) -> usize {
        let doc = matches!(self.bytes.get(start + 2), Some(b'-' | b'!'));
        let mut depth = 1usize;
        let mut at = (start + if doc { 3 } else { 2 }).min(self.bytes.len());
        let mut open = self.text[at..].find("/-").map(|r| at + r);
        let mut close = self.text[at..].find("-/").map(|r| at + r);
        while depth > 0
            && let Some(c_pos) = close
        {
            if let Some(o_pos) = open
                && o_pos < c_pos
            {
                depth += 1;
                at = o_pos + 2;
            } else {
                depth -= 1;
                at = c_pos + 2;
            }
            if open.is_some_and(|o| o < at) {
                open = self.text[at..].find("/-").map(|r| at + r);
            }
            if close.is_some_and(|c| c < at) {
                close = self.text[at..].find("-/").map(|r| at + r);
            }
        }
        if depth > 0 {
            at = self.bytes.len();
        }
        let cls = if doc {
            TokenClass::DocComment
        } else {
            TokenClass::Comment
        };
        self.classes[start..at].fill(Some(cls));
        at
    }

    fn raw_string(&mut self, start: usize, from: usize) -> usize {
        let hashes = from - start - 2;
        let needle = format!("\"{}", "#".repeat(hashes));
        let end = self.text[from..]
            .find(&needle)
            .map_or(self.bytes.len(), |rel| from + rel + needle.len());
        self.classes[start..end].fill(Some(TokenClass::String));
        end
    }

    fn string_body(&mut self, from: usize, interpolated: bool) -> usize {
        let mut at = from;
        while at < self.bytes.len() && self.bytes[at] != b'"' {
            if interpolated && self.bytes[at] == b'{' {
                self.classes[from..at].fill(Some(TokenClass::String));
                self.classes[at] = Some(TokenClass::Punctuation);
                self.interpolations.push(0);
                return at + 1;
            }
            if self.bytes[at] == b'\\' && at + 1 < self.bytes.len() {
                at = next_char_boundary(self.text, at + 1);
            } else {
                at = next_char_boundary(self.text, at);
            }
        }
        let end = (at + 1).min(self.bytes.len());
        self.classes[from..end].fill(Some(TokenClass::String));
        end
    }
}

fn is_name(tok: &Token<'_>) -> bool {
    keyword_class(tok.text).is_none() && name_re().is_match(tok.text)
}

fn components(name: &str) -> usize {
    static ESC_RE: OnceLock<Regex> = OnceLock::new();
    let re = ESC_RE.get_or_init(|| Regex::new(r"«[^»]*»?").unwrap());
    re.replace_all(name, "x").split('.').count()
}

fn collapse_ws(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_ws = false;
    for ch in s.chars() {
        if ch.is_whitespace() {
            if !in_ws {
                out.push(' ');
                in_ws = true;
            }
        } else {
            out.push(ch);
            in_ws = false;
        }
    }
    out
}

struct OpenScope {
    id: usize,
    remaining: usize,
}

fn structure_entries(text: &str, scanner: &Scanner<'_>) -> Vec<TreeEntry> {
    let tokens = &scanner.tokens;
    let classes = &scanner.classes;
    let closers = &scanner.closers;

    let mut arena: Vec<ArenaEntry> = Vec::new();
    let mut roots: Vec<usize> = Vec::new();
    let mut scopes: Vec<OpenScope> = Vec::new();
    let mut declaration: Option<usize> = None;
    let mut anonymous: Option<usize> = None;
    let mut prefix_start: Option<usize> = None;
    let mut last_end = 0usize;
    let mut line_indent = 0usize;
    let mut declaration_indent = 0usize;

    let mut line_last = vec![0usize; tokens.len()];
    for at in (0..tokens.len()).rev() {
        line_last[at] = if at + 1 < tokens.len() && tokens[at + 1].indent.is_none() {
            line_last[at + 1]
        } else {
            at
        };
    }

    let closing = |index: usize| -> usize { closers[index].unwrap_or(line_last[index]) };

    let anonymous_label = |keyword: usize, label: &str, limit_end: usize| -> String {
        let last = line_last[keyword];
        let mut end = keyword;
        let mut at = keyword + 1;
        while at <= last && tokens[at].end <= limit_end {
            let tok = &tokens[at];
            if tok.text == "where"
                || (tok.text == ":"
                    && tokens
                        .get(at + 1)
                        .is_some_and(|nxt| nxt.text == "=" && nxt.start == tok.end))
            {
                break;
            }
            end = closers[at].unwrap_or(at).min(last);
            at = end + 1;
        }
        let collapsed = collapse_ws(&text[tokens[keyword].end..tokens[end].end]);
        let trimmed = collapsed.trim();
        let signature = trimmed.strip_suffix(':').unwrap_or(trimmed).trim();
        if signature.is_empty() {
            label.to_owned()
        } else {
            format!("{label} {signature}")
        }
    };

    let close_decl = |arena: &mut [ArenaEntry],
                      declaration: &mut Option<usize>,
                      anonymous: &mut Option<usize>,
                      limit_end: usize| {
        if let Some(decl_id) = declaration.take() {
            arena[decl_id].entry.end_offset = limit_end;
            if let Some(anon_kw) = anonymous.take() {
                let ast_kind = arena[decl_id].entry.ast_kind.clone();
                arena[decl_id].entry.label = anonymous_label(anon_kw, &ast_kind, limit_end);
            }
        }
    };

    let name_after = |index: usize| -> Option<&Token<'_>> {
        let mut at = index + 1;
        if tokens.get(at).map(|t| t.text) == Some("(")
            && tokens.get(at + 1).map(|t| t.text) == Some("priority")
        {
            at = closing(at) + 1;
        }
        let next = tokens.get(at)?;
        (next.indent.is_none() && is_name(next)).then_some(next)
    };

    let is_unfinished = |index: Option<usize>| -> bool {
        let Some(idx) = index else {
            return false;
        };
        let Some(tok) = tokens.get(idx) else {
            return false;
        };
        let cls = tok.end.checked_sub(1).and_then(|i| classes[i]);
        cls == Some(TokenClass::ControlKeyword)
            || tok.text == "where"
            || (cls == Some(TokenClass::Operator) && is_unfinished_op(tok.text))
            || (cls == Some(TokenClass::Punctuation) && tok.text == ",")
            || (cls == Some(TokenClass::Bracket)
                && tok.text.chars().next().is_some_and(is_opening_bracket))
    };

    let mut index = 0usize;
    while index < tokens.len() {
        let token = &tokens[index];
        let word = token.text;
        if let Some(ind) = token.indent {
            line_indent = ind;
        }
        let starts_command_line = token.indent.is_some()
            && (declaration.is_none() || token.indent.unwrap() <= declaration_indent);
        let commanding = starts_command_line
            || prefix_start.is_some()
            || (token.indent.is_none()
                && index > 0
                && tokens[index - 1].text == "in");

        if commanding && (is_modifier(word) || word == "@[") {
            if prefix_start.is_none() {
                close_decl(&mut arena, &mut declaration, &mut anonymous, last_end);
            }
            prefix_start.get_or_insert(token.start);
            if word == "@[" {
                index = closing(index);
            }
            index += 1;
            continue;
        }

        let start = prefix_start.take().unwrap_or(token.start);

        if is_value_decl(word) || is_type_decl(word) {
            if !commanding || (index > 0 && tokens[index - 1].text == "deriving") {
                last_end = token.end;
                index += 1;
                continue;
            }
            close_decl(&mut arena, &mut declaration, &mut anonymous, last_end);
            let mut keyword = word.to_owned();
            if word == "class"
                && let Some(second) = tokens.get(index + 1).map(|t| t.text)
                && (second == "inductive" || second == "abbrev")
            {
                keyword.push(' ');
                keyword.push_str(second);
                index += 1;
            }
            let name = if word == "example" {
                None
            } else {
                name_after(index)
            };
            anonymous = name.is_none().then_some(index);
            let id = arena.len();
            arena.push(ArenaEntry {
                entry: LocatedEntry {
                    kind: if is_type_decl(word) {
                        StructureKind::Class
                    } else {
                        StructureKind::Function
                    },
                    label: match name {
                        None => keyword.clone(),
                        Some(n) => format!("{keyword} {}", n.text),
                    },
                    name: name.map(|n| n.text.to_owned()),
                    name_offset: name.map(|n| n.start),
                    start_offset: start,
                    end_offset: name.unwrap_or(&tokens[index]).end,
                    ast_kind: keyword,
                    meta: None,
                },
                children: Vec::new(),
            });
            declaration_indent = line_indent;
            if let Some(sc) = scopes.last() {
                arena[sc.id].children.push(id);
            } else {
                roots.push(id);
            }
            declaration = Some(id);
        } else if commanding && is_scope(word) {
            close_decl(&mut arena, &mut declaration, &mut anonymous, last_end);
            let name = if word == "mutual" {
                None
            } else {
                name_after(index)
            };
            let end_offset = name.unwrap_or(token).end;
            let remaining = name.map_or(1, |n| components(n.text));
            let id = arena.len();
            arena.push(ArenaEntry {
                entry: LocatedEntry {
                    kind: StructureKind::Object,
                    label: match name {
                        None => word.to_owned(),
                        Some(n) => format!("{word} {}", n.text),
                    },
                    name: name.map(|n| n.text.to_owned()),
                    name_offset: name.map(|n| n.start),
                    start_offset: start,
                    end_offset,
                    ast_kind: word.to_owned(),
                    meta: None,
                },
                children: Vec::new(),
            });
            if let Some(sc) = scopes.last() {
                arena[sc.id].children.push(id);
            } else {
                roots.push(id);
            }
            scopes.push(OpenScope { id, remaining });
            if name.is_some() {
                index += 1;
            }
            last_end = end_offset;
            index += 1;
            continue;
        } else if commanding && word == "end" {
            close_decl(&mut arena, &mut declaration, &mut anonymous, last_end);
            let name = name_after(index);
            let end = name.unwrap_or(token).end;
            let count = name.map_or(1, |n| components(n.text));
            for _ in 0..count {
                let Some(top) = scopes.last_mut() else {
                    break;
                };
                top.remaining -= 1;
                if top.remaining == 0 {
                    let id = top.id;
                    scopes.pop();
                    arena[id].entry.end_offset = end;
                }
            }
            if name.is_some() {
                index += 1;
            }
            last_end = end;
            index += 1;
            continue;
        } else if starts_command_line
            && (is_command(word)
                || (word.starts_with('#')
                    && word
                        .as_bytes()
                        .get(1)
                        .is_some_and(|b| b.is_ascii_lowercase() || *b == b'_'))
                || (word == "deriving"
                    && tokens.get(index + 1).map(|t| t.text) == Some("instance"))
                || (is_name(token) && !is_unfinished(index.checked_sub(1))))
        {
            close_decl(&mut arena, &mut declaration, &mut anonymous, last_end);
        }

        last_end = token.end;
        index += 1;
    }

    close_decl(&mut arena, &mut declaration, &mut anonymous, last_end);
    for sc in scopes {
        arena[sc.id].entry.end_offset = last_end;
    }
    build_tree_entries(&arena, &roots)
}

pub fn lean_lines(text: &str) -> Vec<Line> {
    lines_from_classes(text, &Scanner::new(text).classes)
}

pub fn lean_document(text: &str) -> Document {
    let scanner = Scanner::new(text);
    let entries = structure_entries(text, &scanner);
    scanned_document(text, &scanner.classes, &entries)
}

pub struct LeanLanguage;

static LEAN_META: LanguageMetadata = LanguageMetadata {
    extensions: &[".lean"],
    filenames: &[],
    filename_patterns: &[],
    aliases: &["lean4"],
    interpreters: &[],
    signatures: &[],
    shared_extensions: &[],
};

impl Language for LeanLanguage {
    fn id(&self) -> &str {
        "lean"
    }

    fn metadata(&self) -> &LanguageMetadata {
        &LEAN_META
    }

    fn comment_lines_are_inert(&self) -> bool {
        true
    }

    fn highlight_full_file_on_diff_edit(&self) -> bool {
        true
    }

    fn parse_document(&self, text: &str, _file_name: Option<&str>, _mid_file: bool) -> Document {
        lean_document(text)
    }

    fn highlight_lines(&self, text: &str, _file_name: Option<&str>, _mid_file: bool) -> Vec<Line> {
        lean_lines(text)
    }

    fn create_highlighter(&self, text: &str, _file_name: Option<&str>) -> Box<dyn Highlighter> {
        Box::new(RecoloringHighlighter::new(text, lean_lines))
    }

    fn hunk_structure(&self, ctx: HunkStructureContext<'_>) -> Vec<StructureNode> {
        remap_structure(ctx)
    }
}

pub fn lean_language() -> Arc<dyn Language> {
    static LANG: OnceLock<Arc<dyn Language>> = OnceLock::new();
    LANG.get_or_init(|| Arc::new(LeanLanguage)).clone()
}

pub fn lean_toolchain_lines(text: &str) -> Vec<Line> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(r"\A\s*(?:(?<origin>[^\s:]+)(?<colon>:))?(?<channel>\S*)").unwrap()
    });
    let mut classes = vec![None; text.len()];
    if let Some(caps) = re.captures(text) {
        if let Some(m) = caps.name("origin") {
            classes[m.start()..m.end()].fill(Some(TokenClass::TypeName));
        }
        if let Some(m) = caps.name("colon") {
            classes[m.start()..m.end()].fill(Some(TokenClass::Punctuation));
        }
        if let Some(m) = caps.name("channel") {
            classes[m.start()..m.end()].fill(Some(TokenClass::String));
        }
    }
    lines_from_classes(text, &classes)
}

pub fn lean_toolchain_document(text: &str) -> Document {
    Document {
        text: Arc::from(text),
        lines: lean_toolchain_lines(text),
        structure: Vec::new(),
        flat_structure: Vec::new(),
        definitions: HashMap::new(),
    }
}

pub struct LeanToolchainLanguage;

static TOOLCHAIN_META: LanguageMetadata = LanguageMetadata {
    extensions: &[],
    filenames: &["lean-toolchain"],
    filename_patterns: &[],
    aliases: &[],
    interpreters: &[],
    signatures: &[],
    shared_extensions: &[],
};

impl Language for LeanToolchainLanguage {
    fn id(&self) -> &str {
        "lean-toolchain"
    }

    fn metadata(&self) -> &LanguageMetadata {
        &TOOLCHAIN_META
    }

    fn parse_document(&self, text: &str, _file_name: Option<&str>, _mid_file: bool) -> Document {
        lean_toolchain_document(text)
    }

    fn highlight_lines(&self, text: &str, _file_name: Option<&str>, _mid_file: bool) -> Vec<Line> {
        lean_toolchain_lines(text)
    }

    fn create_highlighter(&self, text: &str, _file_name: Option<&str>) -> Box<dyn Highlighter> {
        Box::new(RecoloringHighlighter::new(text, lean_toolchain_lines))
    }

    fn hunk_structure(&self, _ctx: HunkStructureContext<'_>) -> Vec<StructureNode> {
        Vec::new()
    }
}

pub fn lean_toolchain_language() -> Arc<dyn Language> {
    static LANG: OnceLock<Arc<dyn Language>> = OnceLock::new();
    LANG.get_or_init(|| Arc::new(LeanToolchainLanguage)).clone()
}
