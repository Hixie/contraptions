use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

use regex::Regex;

use crate::languages::classes::{RecoloringHighlighter, lines_from_classes};
use crate::languages::scanned::common::next_char_boundary;
use crate::languages::{
    Highlighter, HunkStructureContext, Language, LanguageMetadata, SharedExtension,
};
use crate::model::{Document, Line, StructureNode, TokenClass};

fn is_keyword(name: &str) -> bool {
    matches!(
        name,
        "abstract"
            | "allowaccessmodification"
            | "allowobfuscation"
            | "allowoptimization"
            | "allowshrinking"
            | "bridge"
            | "class"
            | "enum"
            | "extends"
            | "final"
            | "implements"
            | "includecode"
            | "includedescriptorclasses"
            | "interface"
            | "mandated"
            | "native"
            | "private"
            | "protected"
            | "public"
            | "return"
            | "static"
            | "strictfp"
            | "synchronized"
            | "synthetic"
            | "transient"
            | "varargs"
            | "volatile"
    )
}

fn is_primitive(mut name: &str) -> bool {
    while let Some(stripped) = name.strip_suffix("[]") {
        name = stripped;
    }
    matches!(
        name,
        "boolean" | "byte" | "char" | "double" | "float" | "int" | "long" | "short" | "void"
    )
}

fn is_name_char(b: u8) -> bool {
    b.is_ascii_alphanumeric()
        || matches!(
            b,
            b'_' | b'$' | b'.' | b'*' | b'?' | b'%' | b'[' | b']'
        )
}

fn is_option_prev_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'$' | b'.' | b'*' | b'?' | b'%')
}

fn is_called(bytes: &[u8], mut at: usize) -> bool {
    while at < bytes.len() && (bytes[at] == b' ' || bytes[at] == b'\t') {
        at += 1;
    }
    bytes.get(at) == Some(&b'(')
}

fn name_class(name: &str, called: bool) -> TokenClass {
    let bytes = name.as_bytes();
    if name == "..."
        || (!bytes.is_empty() && bytes.iter().all(|&b| matches!(b, b'*' | b'?' | b'%')))
    {
        return TokenClass::Operator;
    }
    if is_keyword(name) {
        return TokenClass::Keyword;
    }
    if is_primitive(name) {
        return TokenClass::TypeKeyword;
    }
    if called {
        return TokenClass::CallName;
    }
    if bytes.first().is_some_and(u8::is_ascii_uppercase)
        || bytes
            .iter()
            .any(|&b| matches!(b, b'.' | b'*' | b'?' | b'%' | b'$'))
    {
        TokenClass::TypeName
    } else {
        TokenClass::Identifier
    }
}

pub fn proguard_lines(text: &str) -> Vec<Line> {
    let mut classes = vec![None; text.len()];
    let bytes = text.as_bytes();
    let mut at = 0usize;
    while at < bytes.len() {
        let b = bytes[at];
        if b == b'#' {
            let end = bytes[at..]
                .iter()
                .position(|&x| x == b'\n')
                .map_or(bytes.len(), |rel| at + rel);
            classes[at..end].fill(Some(TokenClass::Comment));
            at = end;
        } else if b == b'\'' || b == b'"' {
            let mut end = at + 1;
            while end < bytes.len() && bytes[end] != b && bytes[end] != b'\n' {
                end = next_char_boundary(text, end);
            }
            if bytes.get(end) == Some(&b) {
                end += 1;
            }
            classes[at..end].fill(Some(TokenClass::String));
            at = end;
        } else if b == b'-'
            && (at == 0 || !is_option_prev_char(bytes[at - 1]))
            && bytes.get(at + 1).is_some_and(u8::is_ascii_alphabetic)
        {
            let mut end = at + 2;
            while end < bytes.len() && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_') {
                end += 1;
            }
            classes[at..end].fill(Some(TokenClass::Keyword));
            at = end;
        } else if b == b'<'
            && bytes
                .get(at + 1)
                .is_some_and(|x| x.is_ascii_alphanumeric() || *x == b'_')
        {
            let mut end = at + 2;
            while end < bytes.len() && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_') {
                end += 1;
            }
            if bytes.get(end) == Some(&b'>') {
                end += 1;
                classes[at..end].fill(Some(TokenClass::Keyword));
                at = end;
            } else {
                at += 1;
            }
        } else if b == b'@' {
            classes[at] = Some(TokenClass::Operator);
            at += 1;
        } else if is_name_char(b) {
            let mut end = at + 1;
            while end < bytes.len() && is_name_char(bytes[end]) {
                end += 1;
            }
            let cls = name_class(&text[at..end], is_called(bytes, end));
            classes[at..end].fill(Some(cls));
            at = end;
        } else if b == b'!' {
            let mut end = at + 1;
            while end < bytes.len() && bytes[end] == b'!' {
                end += 1;
            }
            classes[at..end].fill(Some(TokenClass::Operator));
            at = end;
        } else if matches!(b, b'(' | b')' | b'{' | b'}') {
            classes[at] = Some(TokenClass::Bracket);
            at += 1;
        } else if matches!(b, b';' | b',' | b':') {
            classes[at] = Some(TokenClass::Punctuation);
            at += 1;
        } else {
            at = next_char_boundary(text, at);
        }
    }
    lines_from_classes(text, &classes)
}

pub fn proguard_document(text: &str) -> Document {
    Document {
        text: text.to_owned(),
        lines: proguard_lines(text),
        structure: Vec::new(),
        flat_structure: Vec::new(),
        definitions: HashMap::new(),
    }
}

fn is_proguard_pro(text: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(
            r"(?m)^[ \t]*-(?:keep|dont|assume|printmapping|printseeds|printusage|printconfiguration|apply|adapt|optimizations|optimizationpasses|obfuscationdictionary|classobfuscation|packageobfuscation|repackage|flatten|allowaccess|mergeinterfaces|overloadaggressively|useunique|renamesourcefile|injars|outjars|libraryjars|basedirectory|ignorewarnings|whyareyoukeeping|checkdiscard|identifiernamestring|maximumremovedandroidloglevel|addconfigurationdebugging|skipnonpublic|forceprocessing)[a-z]*(?:[\s,]|$)",
        )
        .unwrap()
    });
    re.is_match(text)
}

pub struct ProguardLanguage;

static META: LanguageMetadata = LanguageMetadata {
    extensions: &[],
    filenames: &["proguard-rules.pro", "consumer-rules.pro"],
    filename_patterns: &[],
    aliases: &["r8"],
    interpreters: &[],
    signatures: &[],
    shared_extensions: &[SharedExtension {
        extension: ".pro",
        content: is_proguard_pro,
    }],
};

impl Language for ProguardLanguage {
    fn id(&self) -> &str {
        "proguard"
    }

    fn metadata(&self) -> &LanguageMetadata {
        &META
    }

    fn comment_lines_are_inert(&self) -> bool {
        true
    }

    fn parse_document(&self, text: &str, _file_name: Option<&str>, _mid_file: bool) -> Document {
        proguard_document(text)
    }

    fn highlight_lines(&self, text: &str, _file_name: Option<&str>, _mid_file: bool) -> Vec<Line> {
        proguard_lines(text)
    }

    fn create_highlighter(&self, text: &str, _file_name: Option<&str>) -> Box<dyn Highlighter> {
        Box::new(RecoloringHighlighter::new(text, proguard_lines))
    }

    fn hunk_structure(&self, _ctx: HunkStructureContext<'_>) -> Vec<StructureNode> {
        Vec::new()
    }
}

pub fn proguard_language() -> Arc<dyn Language> {
    static LANG: OnceLock<Arc<dyn Language>> = OnceLock::new();
    LANG.get_or_init(|| Arc::new(ProguardLanguage)).clone()
}
