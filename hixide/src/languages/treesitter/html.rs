use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

use crate::diffremap::remap_structure;
use crate::languages::classes::classes_from_lines;
use crate::languages::treesitter::adapter::{
    EmbeddedClasses, EmbeddedColoring, EmbeddedStretch, EmbeddedUpdater, StructureEntry,
    SyntaxNode, TreeSitterGrammar, collapse_whitespace, create_highlighter, descendants_of_type,
    highlight_lines, named_children, node_text, parse_document, token_classes,
};
use crate::languages::treesitter::css::{CSS_GRAMMAR, css_language};
use crate::languages::{
    Highlighter, HunkStructureContext, Language, LanguageMetadata, lookup_language_by_name,
};
use crate::model::{Document, Line, StructureKind, StructureNode};

const HIGHLIGHT_QUERY: &str = r#"
(comment) @comment
(doctype) @keyword
[(tag_name) (erroneous_end_tag_name)] @typeName
(attribute_name) @propertyName
[(attribute_value) (quoted_attribute_value)] @string
(entity) @keyword
"=" @operator
["<" ">" "</" "/>" "<!"] @punctuation
"#;

static STRUCTURE_PARENTS: &[&str] = &["document", "element", "ERROR"];

const ASCII_WHITESPACE: &[char] = &['\t', '\n', '\x0C', '\r', ' '];

/// Sorted WHATWG legacy semicolonless named character references allowed in HTML attributes.
static LEGACY_ATTRIBUTE_ENTITIES: &[&[u8]] = &[
    b"AElig", b"AMP", b"Aacute", b"Acirc", b"Agrave", b"Aring", b"Atilde", b"Auml", b"COPY",
    b"Ccedil", b"ETH", b"Eacute", b"Ecirc", b"Egrave", b"Euml", b"GT", b"Iacute", b"Icirc",
    b"Igrave", b"Iuml", b"LT", b"Ntilde", b"Oacute", b"Ocirc", b"Ograve", b"Oslash", b"Otilde",
    b"Ouml", b"QUOT", b"REG", b"THORN", b"Uacute", b"Ucirc", b"Ugrave", b"Uuml", b"Yacute",
    b"aacute", b"acirc", b"acute", b"aelig", b"agrave", b"amp", b"aring", b"atilde", b"auml",
    b"brvbar", b"ccedil", b"cedil", b"cent", b"copy", b"curren", b"deg", b"divide", b"eacute",
    b"ecirc", b"egrave", b"eth", b"euml", b"frac12", b"frac14", b"frac34", b"gt", b"iacute",
    b"icirc", b"iexcl", b"igrave", b"iquest", b"iuml", b"laquo", b"lt", b"macr", b"micro",
    b"middot", b"nbsp", b"not", b"ntilde", b"oacute", b"ocirc", b"ograve", b"ordf", b"ordm",
    b"oslash", b"otilde", b"ouml", b"para", b"plusmn", b"pound", b"quot", b"raquo", b"reg",
    b"sect", b"shy", b"sup1", b"sup2", b"sup3", b"szlig", b"thorn", b"times", b"uacute", b"ucirc",
    b"ugrave", b"uml", b"uuml", b"yacute", b"yen", b"yuml",
];

static C1_REPLACEMENTS: [u32; 32] = [
    8364, 0, 8218, 402, 8222, 8230, 8224, 8225, 710, 8240, 352, 8249, 338, 0, 381, 0, 0, 8216,
    8217, 8220, 8221, 8226, 8211, 8212, 732, 8482, 353, 8250, 339, 0, 382, 376,
];

fn replace_html_code_point(cp: u32) -> char {
    if cp == 0 || (0xD800..=0xDFFF).contains(&cp) || cp > 0x10FFFF {
        return '\u{FFFD}';
    }
    if (128..=159).contains(&cp) {
        let mapped = C1_REPLACEMENTS[(cp - 128) as usize];
        if mapped != 0 {
            return char::from_u32(mapped).unwrap_or('\u{FFFD}');
        }
    }
    char::from_u32(cp).unwrap_or('\u{FFFD}')
}

fn parse_u32_clamped(digits: &[u8], radix: u32) -> u32 {
    let mut acc: u64 = 0;
    for &b in digits {
        let d = match b {
            b'0'..=b'9' => (b - b'0') as u64,
            b'a'..=b'f' => (b - b'a' + 10) as u64,
            b'A'..=b'F' => (b - b'A' + 10) as u64,
            _ => break,
        };
        acc = (acc * (radix as u64) + d).min(0x11_0000);
    }
    acc as u32
}

fn lookup_named_entity(name: &[u8]) -> Option<&'static str> {
    html_escape::NAMED_ENTITIES
        .binary_search_by(|(entity_name, _)| (*entity_name).cmp(name))
        .ok()
        .map(|idx| html_escape::NAMED_ENTITIES[idx].1)
}

struct DecodedAttribute {
    text: String,
    read_as: Vec<usize>,
}

fn decode_attribute(written: &str) -> DecodedAttribute {
    let bytes = written.as_bytes();
    let mut text = String::with_capacity(bytes.len());
    let mut read_as = Vec::with_capacity(bytes.len());
    let mut copied = 0usize;
    let mut i = 0usize;

    let copy_plain = |from: usize, to: usize, text: &mut String, read_as: &mut Vec<usize>| {
        for at in from..to {
            read_as.push(text.len() + at - from);
        }
        text.push_str(&written[from..to]);
    };

    while i < bytes.len() {
        if bytes[i] == b'&' && i + 1 < bytes.len() {
            let mut matched: Option<(usize, String)> = None;
            if bytes[i + 1] == b'#' {
                if i + 2 < bytes.len() && matches!(bytes[i + 2], b'x' | b'X') {
                    let mut j = i + 3;
                    while j < bytes.len() && bytes[j].is_ascii_hexdigit() {
                        j += 1;
                    }
                    if j > i + 3 {
                        let ref_end = if j < bytes.len() && bytes[j] == b';' {
                            j + 1
                        } else {
                            j
                        };
                        let ch = replace_html_code_point(parse_u32_clamped(&bytes[i + 3..j], 16));
                        matched = Some((ref_end, ch.to_string()));
                    }
                } else {
                    let mut j = i + 2;
                    while j < bytes.len() && bytes[j].is_ascii_digit() {
                        j += 1;
                    }
                    if j > i + 2 {
                        let ref_end = if j < bytes.len() && bytes[j] == b';' {
                            j + 1
                        } else {
                            j
                        };
                        let ch = replace_html_code_point(parse_u32_clamped(&bytes[i + 2..j], 10));
                        matched = Some((ref_end, ch.to_string()));
                    }
                }
            } else if bytes[i + 1].is_ascii_alphabetic() {
                let mut j = i + 2;
                while j < bytes.len() && bytes[j].is_ascii_alphanumeric() {
                    j += 1;
                }
                let name = &bytes[i + 1..j];
                if j < bytes.len() && bytes[j] == b';' {
                    if let Some(decoded) = lookup_named_entity(name) {
                        matched = Some((j + 1, decoded.to_owned()));
                    }
                } else if (j == bytes.len() || bytes[j] != b'=')
                    && LEGACY_ATTRIBUTE_ENTITIES.binary_search(&name).is_ok()
                    && let Some(decoded) = lookup_named_entity(name)
                {
                    matched = Some((j, decoded.to_owned()));
                }
            }

            if let Some((ref_end, replacement)) = matched {
                copy_plain(copied, i, &mut text, &mut read_as);
                for _ in i..ref_end {
                    read_as.push(text.len());
                }
                text.push_str(&replacement);
                copied = ref_end;
                i = ref_end;
                continue;
            }
        }
        i += 1;
    }

    copy_plain(copied, bytes.len(), &mut text, &mut read_as);
    DecodedAttribute { text, read_as }
}

fn is_javascript_type(ty: &str) -> bool {
    matches!(
        ty,
        "module"
            | "application/ecmascript"
            | "application/javascript"
            | "application/x-ecmascript"
            | "application/x-javascript"
            | "text/ecmascript"
            | "text/javascript"
            | "text/javascript1.0"
            | "text/javascript1.1"
            | "text/javascript1.2"
            | "text/javascript1.3"
            | "text/javascript1.4"
            | "text/javascript1.5"
            | "text/jscript"
            | "text/livescript"
            | "text/x-ecmascript"
            | "text/x-javascript"
    )
}

fn is_handled_event(event: &str) -> bool {
    matches!(
        event,
        "abort"
            | "afterprint"
            | "animationcancel"
            | "animationend"
            | "animationiteration"
            | "animationstart"
            | "auxclick"
            | "beforeinput"
            | "beforematch"
            | "beforeprint"
            | "beforetoggle"
            | "beforeunload"
            | "begin"
            | "blur"
            | "cancel"
            | "canplay"
            | "canplaythrough"
            | "change"
            | "click"
            | "close"
            | "command"
            | "contextlost"
            | "contextmenu"
            | "contextrestored"
            | "copy"
            | "cuechange"
            | "cut"
            | "dblclick"
            | "drag"
            | "dragend"
            | "dragenter"
            | "dragleave"
            | "dragover"
            | "dragstart"
            | "drop"
            | "durationchange"
            | "emptied"
            | "end"
            | "ended"
            | "error"
            | "focus"
            | "formdata"
            | "fullscreenchange"
            | "fullscreenerror"
            | "gotpointercapture"
            | "hashchange"
            | "input"
            | "invalid"
            | "keydown"
            | "keypress"
            | "keyup"
            | "languagechange"
            | "load"
            | "loadeddata"
            | "loadedmetadata"
            | "loadstart"
            | "lostpointercapture"
            | "message"
            | "messageerror"
            | "mousedown"
            | "mouseenter"
            | "mouseleave"
            | "mousemove"
            | "mouseout"
            | "mouseover"
            | "mouseup"
            | "offline"
            | "online"
            | "orientationchange"
            | "pagehide"
            | "pagereveal"
            | "pageshow"
            | "pageswap"
            | "paste"
            | "pause"
            | "play"
            | "playing"
            | "pointercancel"
            | "pointerdown"
            | "pointerenter"
            | "pointerleave"
            | "pointermove"
            | "pointerout"
            | "pointerover"
            | "pointerrawupdate"
            | "pointerup"
            | "popstate"
            | "progress"
            | "ratechange"
            | "rejectionhandled"
            | "repeat"
            | "reset"
            | "resize"
            | "scroll"
            | "scrollend"
            | "scrollsnapchange"
            | "scrollsnapchanging"
            | "securitypolicyviolation"
            | "seeked"
            | "seeking"
            | "select"
            | "selectionchange"
            | "selectstart"
            | "slotchange"
            | "stalled"
            | "storage"
            | "submit"
            | "suspend"
            | "timeupdate"
            | "toggle"
            | "touchcancel"
            | "touchend"
            | "touchmove"
            | "touchstart"
            | "transitioncancel"
            | "transitionend"
            | "transitionrun"
            | "transitionstart"
            | "unhandledrejection"
            | "unload"
            | "volumechange"
            | "waiting"
            | "webkitanimationend"
            | "webkitanimationiteration"
            | "webkitanimationstart"
            | "webkittransitionend"
            | "wheel"
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Colorer {
    JavaScript,
    Json,
    Css,
    Declarations,
}

impl Colorer {
    fn as_str(self) -> &'static str {
        match self {
            Self::JavaScript => "javaScript",
            Self::Json => "json",
            Self::Css => "css",
            Self::Declarations => "declarations",
        }
    }
}

fn ts_language() -> tree_sitter::Language {
    tree_sitter_html::LANGUAGE.into()
}

fn value_node(attribute: SyntaxNode<'_>) -> Option<SyntaxNode<'_>> {
    let value = attribute.named_child(1)?;
    if value.kind() == "quoted_attribute_value" {
        value.named_child(0)
    } else {
        Some(value)
    }
}

fn attribute_value(tag: SyntaxNode<'_>, name: &str, source: &str) -> Option<String> {
    for attribute in named_children(tag) {
        let Some(attr_name) = attribute.named_child(0) else {
            continue;
        };
        if node_text(attr_name, source).to_ascii_lowercase() != name {
            continue;
        }
        let raw = value_node(attribute)
            .map(|v| node_text(v, source))
            .unwrap_or("");
        return Some(decode_attribute(raw).text);
    }
    None
}

fn script_colorer(tag: SyntaxNode<'_>, source: &str) -> Option<Colorer> {
    let ty = attribute_value(tag, "type", source);
    let language = attribute_value(tag, "language", source);
    let value = if ty.as_deref() == Some("")
        || (ty.is_none() && language.as_deref().unwrap_or("").is_empty())
    {
        "text/javascript".to_owned()
    } else if let Some(ref t) = ty {
        t.trim_matches(ASCII_WHITESPACE).to_ascii_lowercase()
    } else {
        format!("text/{}", language.as_deref().unwrap_or("")).to_ascii_lowercase()
    };

    if is_javascript_type(&value) {
        return Some(Colorer::JavaScript);
    }
    let essence = value
        .split(';')
        .next()
        .unwrap_or("")
        .trim_matches(ASCII_WHITESPACE);
    if value == "importmap"
        || value == "speculationrules"
        || essence == "application/json"
        || essence == "text/json"
        || essence.ends_with("+json")
    {
        Some(Colorer::Json)
    } else {
        None
    }
}

fn embedded_colorer(node: SyntaxNode<'_>, source: &str) -> Option<Colorer> {
    if node.kind() == "attribute" {
        let name = node
            .named_child(0)
            .map(|n| node_text(n, source).to_ascii_lowercase())
            .unwrap_or_default();
        if name == "style" {
            return Some(Colorer::Declarations);
        }
        if let Some(event) = name.strip_prefix("on")
            && is_handled_event(event)
        {
            return Some(Colorer::JavaScript);
        }
        return None;
    }

    let tag = node.prev_named_sibling()?;
    if tag.kind() != "start_tag" {
        return None;
    }
    let tag_name = tag
        .named_child(0)
        .map(|n| node_text(n, source).to_ascii_lowercase())
        .unwrap_or_default();
    if tag_name == "script" {
        return script_colorer(tag, source);
    }
    if tag_name == "style" {
        let ty = attribute_value(tag, "type", source)
            .map(|t| t.to_ascii_lowercase())
            .unwrap_or_default();
        if ty.is_empty() || ty == "text/css" {
            return Some(Colorer::Css);
        }
    }
    None
}

struct HighlighterUpdater(Box<dyn Highlighter>);

impl EmbeddedUpdater for HighlighterUpdater {
    fn update(mut self: Box<Self>, text: &str) -> EmbeddedColoring {
        let classes: EmbeddedClasses = classes_from_lines(self.0.update(text)).into();
        EmbeddedColoring {
            classes,
            updater: Some(self),
        }
    }
}

fn highlighted_from_box(highlighter: Box<dyn Highlighter>) -> EmbeddedColoring {
    let classes: EmbeddedClasses = classes_from_lines(highlighter.lines()).into();
    EmbeddedColoring {
        classes,
        updater: Some(Box::new(HighlighterUpdater(highlighter))),
    }
}

#[cfg(test)]
thread_local! {
    static TEST_HOST_LOOKUP: std::cell::RefCell<Option<Arc<dyn Fn(&str) -> Option<Arc<dyn Language>> + Send + Sync>>> =
        const { std::cell::RefCell::new(None) };
}

fn resolve_host_language(name: &str) -> Option<Arc<dyn Language>> {
    #[cfg(test)]
    if let Some(found) = TEST_HOST_LOOKUP.with(|cell| cell.borrow().as_ref().and_then(|f| f(name)))
    {
        return Some(found);
    }
    lookup_language_by_name(name).or_else(|| if name == "css" { Some(css_language()) } else { None })
}

fn color_with_colorer(colorer: Colorer, text: &str, editing: bool) -> Option<EmbeddedColoring> {
    match colorer {
        Colorer::JavaScript => {
            let lang = resolve_host_language("typescript")?;
            if editing {
                Some(highlighted_from_box(
                    lang.create_highlighter(text, Some("script.js")),
                ))
            } else {
                let lines = lang.highlight_lines(text, Some("script.js"), false);
                Some(EmbeddedColoring {
                    classes: classes_from_lines(&lines).into(),
                    updater: None,
                })
            }
        }
        Colorer::Json => {
            let lang = resolve_host_language("json")?;
            if editing {
                Some(highlighted_from_box(lang.create_highlighter(text, None)))
            } else {
                let lines = lang.highlight_lines(text, None, false);
                Some(EmbeddedColoring {
                    classes: classes_from_lines(&lines).into(),
                    updater: None,
                })
            }
        }
        Colorer::Css => {
            if let Some(lang) = lookup_language_by_name("css") {
                if editing {
                    Some(highlighted_from_box(lang.create_highlighter(text, None)))
                } else {
                    let lines = lang.highlight_lines(text, None, false);
                    Some(EmbeddedColoring {
                        classes: classes_from_lines(&lines).into(),
                        updater: None,
                    })
                }
            } else if editing {
                Some(highlighted_from_box(create_highlighter(&CSS_GRAMMAR, text)))
            } else {
                Some(EmbeddedColoring {
                    classes: token_classes(&CSS_GRAMMAR, text).into(),
                    updater: None,
                })
            }
        }
        Colorer::Declarations => {
            let wrapped = format!("x{{{text}}}");
            let full = if let Some(lang) = lookup_language_by_name("css") {
                classes_from_lines(&lang.highlight_lines(&wrapped, None, false))
            } else {
                token_classes(&CSS_GRAMMAR, &wrapped)
            };
            let slice = full.get(2..2 + text.len())?.to_vec();
            Some(EmbeddedColoring {
                classes: slice.into(),
                updater: None,
            })
        }
    }
}

fn as_written(coloring: EmbeddedColoring, read_as: &[usize]) -> EmbeddedColoring {
    let mapped: Vec<_> = read_as
        .iter()
        .map(|&offset| coloring.classes.get(offset).copied().flatten())
        .collect();
    EmbeddedColoring {
        classes: mapped.into(),
        updater: coloring.updater,
    }
}

fn embedded_stretches(root: SyntaxNode<'_>, source: &str) -> Vec<EmbeddedStretch> {
    let mut counts: HashMap<Colorer, usize> = HashMap::new();
    let mut out = Vec::new();

    for node in descendants_of_type(root, &["raw_text", "attribute"], None) {
        let value = if node.kind() == "attribute" {
            value_node(node)
        } else {
            Some(node)
        };
        let Some(value) = value else {
            continue;
        };
        let Some(colorer) = embedded_colorer(node, source) else {
            continue;
        };
        let written = node_text(value, source);
        let (decoded_text, read_as) = if node.kind() == "attribute" {
            let d = decode_attribute(written);
            (d.text, Some(d.read_as))
        } else {
            (written.to_owned(), None)
        };
        let ordinal = counts.get(&colorer).copied().unwrap_or(0);
        counts.insert(colorer, ordinal + 1);
        let key = format!("{}\n{written}", colorer.as_str());
        let slot = format!("{}\n{ordinal}", colorer.as_str());

        out.push(EmbeddedStretch {
            start: value.start_byte(),
            end: value.end_byte(),
            key,
            slot,
            color: Box::new(move |editing, earlier| {
                let colored = match earlier.and_then(|e| e.updater) {
                    Some(updater) => Some(updater.update(&decoded_text)),
                    None => color_with_colorer(colorer, &decoded_text, editing),
                }?;
                Some(match read_as {
                    Some(ref map) => as_written(colored, map),
                    None => colored,
                })
            }),
        });
    }

    out
}

fn structure_entry<'tree>(node: SyntaxNode<'tree>, source: &str) -> Option<StructureEntry<'tree>> {
    if !node.kind().ends_with("element") {
        return None;
    }
    let tag = node.named_child(0)?;
    let name = tag.named_child(0)?;
    if name.kind() != "tag_name" {
        return None;
    }
    let id = [
        attribute_value(tag, "id", source),
        attribute_value(tag, "name", source),
    ]
    .into_iter()
    .flatten()
    .map(|v| collapse_whitespace(&v))
    .find(|v| !v.is_empty());

    let tag_text = node_text(name, source);
    let label = match id {
        Some(id) => format!("{tag_text} {id}"),
        None => tag_text.to_owned(),
    };
    Some(StructureEntry {
        kind: StructureKind::Object,
        label,
        name: None,
        name_offset: None,
        extent: None,
    })
}

pub static HTML_GRAMMAR: TreeSitterGrammar = TreeSitterGrammar::new(
    "html",
    ts_language,
    HIGHLIGHT_QUERY,
    Some(STRUCTURE_PARENTS),
    structure_entry,
    None,
    None,
    None,
    Some(embedded_stretches),
);

static HTML_META: LanguageMetadata = LanguageMetadata {
    extensions: &[".html", ".htm"],
    filenames: &[],
    filename_patterns: &[],
    aliases: &[],
    interpreters: &[],
    signatures: &[],
    shared_extensions: &[],
};

pub struct HtmlLanguage;

impl Language for HtmlLanguage {
    fn id(&self) -> &str {
        "html"
    }

    fn metadata(&self) -> &LanguageMetadata {
        &HTML_META
    }

    fn highlight_full_file_on_diff_edit(&self) -> bool {
        true
    }

    fn parse_document(&self, text: &str, _file_name: Option<&str>, _mid_file: bool) -> Document {
        parse_document(&HTML_GRAMMAR, text)
    }

    fn highlight_lines(&self, text: &str, _file_name: Option<&str>, _mid_file: bool) -> Vec<Line> {
        highlight_lines(&HTML_GRAMMAR, text)
    }

    fn create_highlighter(&self, text: &str, _file_name: Option<&str>) -> Box<dyn Highlighter> {
        create_highlighter(&HTML_GRAMMAR, text)
    }

    fn hunk_structure(&self, ctx: HunkStructureContext<'_>) -> Vec<StructureNode> {
        remap_structure(ctx)
    }
}

pub fn html_language() -> Arc<dyn Language> {
    static INSTANCE: OnceLock<Arc<dyn Language>> = OnceLock::new();
    INSTANCE.get_or_init(|| Arc::new(HtmlLanguage)).clone()
}

#[cfg(test)]
pub(crate) fn with_test_host_lookup<R>(
    lookup: impl Fn(&str) -> Option<Arc<dyn Language>> + Send + Sync + 'static,
    f: impl FnOnce() -> R,
) -> R {
    struct Guard;
    impl Drop for Guard {
        fn drop(&mut self) {
            TEST_HOST_LOOKUP.with(|cell| *cell.borrow_mut() = None);
        }
    }
    TEST_HOST_LOOKUP.with(|cell| *cell.borrow_mut() = Some(Arc::new(lookup)));
    let _guard = Guard;
    f()
}
