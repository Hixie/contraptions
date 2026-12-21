use std::sync::{Arc, OnceLock};

use regex::Regex;

use crate::diffremap::remap_structure;
use crate::languages::classes::{RecoloringHighlighter, lines_from_classes};
use crate::languages::evidence::first_content_line_offset;
use crate::languages::structure::{LocatedEntry, TreeEntry, scanned_document};
use crate::languages::{
    Highlighter, HunkStructureContext, Language, LanguageMetadata, SharedExtension,
};
use crate::model::{Document, Line, StructureKind, StructureNode, TokenClass};

fn host_line_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\A[^\s=]*[^\s=:]\s+(?:[^\s=]+=|#)").unwrap())
}

fn word_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r#"(?:[^\s"']|"(?:[^"\\]|\\.)*"?|'[^']*'?)+"#).unwrap())
}

fn quoted_or_comment_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r#""(?:[^"\\]|\\.)*"?|'[^']*'?|#|\n"#).unwrap())
}

fn skip_space(line: &str, from: usize) -> (usize, usize) {
    let mut at = from;
    let mut count = 0usize;
    while at < line.len() {
        let ch = line[at..].chars().next().unwrap_or('x');
        if ch.is_whitespace() {
            at += ch.len_utf8();
            count += 1;
        } else {
            break;
        }
    }
    (at, count)
}

fn comment_start(s: &str) -> usize {
    for m in quoted_or_comment_re().find_iter(s) {
        if m.as_str() == "#" {
            return m.start();
        }
    }
    s.len()
}

struct Scanner {
    classes: Vec<Option<TokenClass>>,
    entries: Vec<TreeEntry>,
    section_idx: Option<usize>,
    /// `(section_idx_or_none, entry_idx)` of the active key.
    active_key: Option<(Option<usize>, usize)>,
    key_indent_bytes: usize,
    key_indent_chars: usize,
}

impl Scanner {
    fn run(text: &str) -> (Vec<Option<TokenClass>>, Vec<TreeEntry>) {
        let mut s = Self {
            classes: vec![None; text.len()],
            entries: Vec::new(),
            section_idx: None,
            active_key: None,
            key_indent_bytes: 0,
            key_indent_chars: 0,
        };
        let bytes = text.as_bytes();
        let mut start = 0usize;
        loop {
            let feed = bytes[start..].iter().position(|&b| b == b'\n');
            let next = feed.map_or(bytes.len(), |rel| start + rel);
            let end = if feed.is_some() && next > start && bytes[next - 1] == b'\r' {
                next - 1
            } else {
                next
            };
            s.line(&text[start..end], start);
            if feed.is_none() {
                break;
            }
            start = next + 1;
        }
        (s.classes, s.entries)
    }

    fn mark(&mut self, cls: TokenClass, at: usize, from: usize, to: usize) {
        self.classes[at + from..at + to].fill(Some(cls));
    }

    fn line(&mut self, line: &str, at: usize) {
        let (indent, indent_chars) = skip_space(line, 0);
        if indent == line.len() {
            return;
        }
        let first = line.as_bytes()[indent];
        if first == b';' || first == b'#' {
            self.mark(TokenClass::Comment, at, indent, line.len());
            return;
        }
        if self.active_key.is_some() && indent_chars > self.key_indent_chars {
            self.mark(TokenClass::String, at, indent, line.len());
            self.extend_active(at + line.len());
            return;
        }
        self.active_key = None;
        if first == b'[' {
            self.section_header(line, at, indent);
            return;
        }
        self.key_indent_bytes = indent;
        self.key_indent_chars = indent_chars;
        let rest = &line[indent..];
        if host_line_re().is_match(rest) {
            let ws_rel = rest.find(char::is_whitespace).unwrap_or(rest.len());
            self.host_line(line, at, indent + ws_rel);
            return;
        }
        let delimiter = rest.find(['=', ':']);
        let key_end = delimiter.map_or(line.len(), |d| indent + d);
        let name = line[indent..key_end].trim_end();
        self.mark(TokenClass::PropertyName, at, indent, indent + name.len());
        if key_end < line.len() {
            self.classes[at + key_end] = Some(TokenClass::Operator);
            let (val_start, _) = skip_space(line, key_end + 1);
            self.mark(TokenClass::String, at, val_start, line.len());
        }
        self.add_key(name, line, at);
    }

    fn section_header(&mut self, line: &str, at: usize, indent: usize) {
        let close = line.rfind(']');
        let name_end = match close {
            Some(c) if c > indent => c,
            _ => line.len(),
        };
        self.classes[at + indent] = Some(TokenClass::Bracket);
        self.mark(TokenClass::InterfaceName, at, indent + 1, name_end);
        if name_end < line.len() {
            self.classes[at + name_end] = Some(TokenClass::Bracket);
        }
        let name = line[indent + 1..name_end].to_owned();
        let idx = self.entries.len();
        self.entries.push(TreeEntry {
            entry: LocatedEntry {
                kind: StructureKind::Object,
                label: format!("[{name}]"),
                name: Some(name),
                name_offset: Some(at + indent + 1),
                start_offset: at + indent,
                end_offset: at + line.len(),
                ast_kind: "section".to_owned(),
                meta: None,
            },
            children: Vec::new(),
        });
        self.section_idx = Some(idx);
    }

    fn host_line(&mut self, line: &str, at: usize, host_end: usize) {
        let indent = self.key_indent_bytes;
        self.mark(TokenClass::PropertyName, at, indent, host_end);
        let comment = host_end + comment_start(&line[host_end..]);
        self.mark(TokenClass::Comment, at, comment, line.len());
        for m in word_re().find_iter(&line[host_end..comment]) {
            let word = m.as_str();
            let Some(equals) = word.find('=') else {
                continue;
            };
            let start = host_end + m.start();
            self.mark(TokenClass::PropertyName, at, start, start + equals);
            self.classes[at + start + equals] = Some(TokenClass::Operator);
            self.mark(
                TokenClass::String,
                at,
                start + equals + 1,
                start + word.len(),
            );
        }
        self.add_key(&line[indent..host_end], line, at);
    }

    fn add_key(&mut self, name: &str, line: &str, at: usize) {
        if name.is_empty() {
            return;
        }
        let start = at + self.key_indent_bytes;
        let end = at + line.len();
        let key_entry = TreeEntry {
            entry: LocatedEntry {
                kind: StructureKind::Variable,
                label: name.to_owned(),
                name: Some(name.to_owned()),
                name_offset: Some(start),
                start_offset: start,
                end_offset: end,
                ast_kind: "key".to_owned(),
                meta: None,
            },
            children: Vec::new(),
        };
        if let Some(sec_idx) = self.section_idx {
            let child_idx = self.entries[sec_idx].children.len();
            self.entries[sec_idx].children.push(key_entry);
            self.active_key = Some((Some(sec_idx), child_idx));
        } else {
            let idx = self.entries.len();
            self.entries.push(key_entry);
            self.active_key = Some((None, idx));
        }
        self.extend_active(end);
    }

    fn extend_active(&mut self, end: usize) {
        if let Some((sec_opt, key_idx)) = self.active_key {
            if let Some(sec_idx) = sec_opt {
                self.entries[sec_idx].children[key_idx].entry.end_offset = end;
            } else {
                self.entries[key_idx].entry.end_offset = end;
            }
        }
        if let Some(sec_idx) = self.section_idx {
            self.entries[sec_idx].entry.end_offset = end;
        }
    }
}

pub fn ini_lines(text: &str) -> Vec<Line> {
    lines_from_classes(text, &Scanner::run(text).0)
}

pub fn ini_document(text: &str) -> Document {
    let (classes, entries) = Scanner::run(text);
    scanned_document(text, &classes, &entries)
}

fn check_ini_section_first(text: &str, reject_systemd_units: bool) -> bool {
    static JSON_ARRAY_HEAD: OnceLock<Regex> = OnceLock::new();
    static UNIT_HEAD: OnceLock<Regex> = OnceLock::new();
    let json_head =
        JSON_ARRAY_HEAD.get_or_init(|| Regex::new(r"\A(?:true|false|null)\s*[,\]]").unwrap());
    let unit_head = UNIT_HEAD.get_or_init(|| {
        Regex::new(
            r"\A(?:Unit|Install|Service|Socket|Timer|Mount|Automount|Swap|Path|Slice|Scope)\]",
        )
        .unwrap()
    });

    let Some(mut at) = first_content_line_offset(text, ";#") else {
        return false;
    };
    while at < text.len() {
        let ch = text[at..].chars().next().unwrap_or('\n');
        if ch != '\n' && ch.is_whitespace() {
            at += ch.len_utf8();
        } else {
            break;
        }
    }
    if text.as_bytes().get(at) != Some(&b'[') {
        return false;
    }
    let inside = &text[at + 1..];
    if json_head.is_match(inside) {
        return false;
    }
    if reject_systemd_units && unit_head.is_match(inside) {
        return false;
    }
    let Some(first) = inside.chars().next() else {
        return false;
    };
    !first.is_whitespace()
        && !first.is_ascii_digit()
        && !matches!(first, '[' | ']' | '{' | '}' | '"' | '-')
}

fn is_ini_cfg(text: &str) -> bool {
    check_ini_section_first(text, false)
}

fn is_ini_conf(text: &str) -> bool {
    check_ini_section_first(text, true)
}

pub struct IniLanguage;

static META: LanguageMetadata = LanguageMetadata {
    extensions: &[".ini"],
    filenames: &[
        "ansible.cfg",
        ".ansible.cfg",
        "setup.cfg",
        ".codespellrc",
        ".coveragerc",
        ".flake8",
        ".pylintrc",
        "pylintrc",
    ],
    filename_patterns: &[],
    aliases: &["dosini", "cfg"],
    interpreters: &[],
    signatures: &[],
    shared_extensions: &[
        SharedExtension {
            extension: ".cfg",
            content: is_ini_cfg,
        },
        SharedExtension {
            extension: ".conf",
            content: is_ini_conf,
        },
    ],
};

impl Language for IniLanguage {
    fn id(&self) -> &str {
        "ini"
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
        ini_document(text)
    }

    fn highlight_lines(&self, text: &str, _file_name: Option<&str>, _mid_file: bool) -> Vec<Line> {
        ini_lines(text)
    }

    fn create_highlighter(&self, text: &str, _file_name: Option<&str>) -> Box<dyn Highlighter> {
        Box::new(RecoloringHighlighter::new(text, ini_lines))
    }

    fn hunk_structure(&self, ctx: HunkStructureContext<'_>) -> Vec<StructureNode> {
        remap_structure(ctx)
    }
}

pub fn ini_language() -> Arc<dyn Language> {
    static LANG: OnceLock<Arc<dyn Language>> = OnceLock::new();
    LANG.get_or_init(|| Arc::new(IniLanguage)).clone()
}
