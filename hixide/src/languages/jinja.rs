use std::sync::{Arc, OnceLock};

use regex::Regex;

use crate::languages::Language;
use crate::languages::plain_text::plain_text_language;
use crate::languages::template::{
    TemplateRegion, TemplateScan, TemplateSyntax, template_language,
};
use crate::model::TokenClass;

fn token_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r#"\A(?s:(\s+)|("(?:[^"\\]|\\.)*"|'(?:[^'\\]|\\.)*')|([0-9][0-9_]*(?:\.[0-9][0-9_]*)?(?:[eE][+-]?[0-9]+)?)|([\p{ID_Start}_][\p{ID_Continue}]*)|(//|\*\*|==|!=|<=|>=|[-+*/%~<>=|!])|([()\[\]{}])|([.,:])|(.))"#,
        )
        .expect("jinja token regex")
    })
}

fn end_raw_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\{%[-+]?\s*endraw\s*[-+]?%\}").expect("jinja endraw regex"))
}

fn matching_open(close: &str) -> Option<char> {
    match close {
        ")" => Some('('),
        "]" => Some('['),
        "}" => Some('{'),
        _ => None,
    }
}

fn is_control_keyword(name: &str) -> bool {
    matches!(
        name,
        "break"
            | "continue"
            | "elif"
            | "else"
            | "endfor"
            | "endif"
            | "for"
            | "if"
            | "recursive"
    )
}

fn is_keyword(name: &str) -> bool {
    matches!(
        name,
        "and"
            | "as"
            | "autoescape"
            | "block"
            | "call"
            | "context"
            | "do"
            | "endautoescape"
            | "endblock"
            | "endcall"
            | "endfilter"
            | "endmacro"
            | "endraw"
            | "endset"
            | "endtrans"
            | "endwith"
            | "extends"
            | "filter"
            | "from"
            | "ignore"
            | "import"
            | "in"
            | "include"
            | "is"
            | "macro"
            | "missing"
            | "none"
            | "None"
            | "not"
            | "or"
            | "pluralize"
            | "raw"
            | "required"
            | "scoped"
            | "set"
            | "trans"
            | "with"
            | "without"
    )
}

fn is_boolean(name: &str) -> bool {
    matches!(name, "true" | "false" | "True" | "False")
}

fn is_binding_tag(name: &str) -> bool {
    matches!(name, "for" | "set" | "with")
}

fn is_declaring_tag(name: &str) -> bool {
    matches!(name, "block" | "macro")
}

fn find_opener(text: &str, from: usize) -> Option<(usize, u8)> {
    let bytes = text.as_bytes();
    let mut i = from;
    while i + 1 < bytes.len() {
        if bytes[i] == b'{' && matches!(bytes[i + 1], b'{' | b'%' | b'#') {
            return Some((i, bytes[i + 1]));
        }
        i += 1;
    }
    None
}

pub fn scan_jinja(text: &str) -> TemplateScan {
    let mut regions = Vec::new();
    let mut classes = vec![None; text.len()];
    let mut at = 0usize;

    while let Some((start, kind)) = find_opener(text, at) {
        if kind == b'#' {
            let end = text[start + 2..]
                .find("#}")
                .map_or(text.len(), |rel| start + 2 + rel + 2);
            classes[start..end].fill(Some(TokenClass::Comment));
            regions.push(TemplateRegion {
                start,
                end,
                fill: ' ',
            });
            at = end;
            continue;
        }

        let close = if kind == b'{' { "}}" } else { "%}" };
        let fill = if kind == b'{' { '_' } else { ' ' };
        let (end, tag) = scan_tag(text, &mut classes, start, close);
        regions.push(TemplateRegion { start, end, fill });
        at = end;
        if tag.as_deref() == Some("raw") {
            at = end_raw_regex()
                .find(&text[end..])
                .map_or(text.len(), |m| end + m.start());
        }
    }

    TemplateScan { regions, classes }
}

fn scan_tag(
    text: &str,
    classes: &mut [Option<TokenClass>],
    start: usize,
    close: &str,
) -> (usize, Option<String>) {
    let bytes = text.as_bytes();
    let statement = close == "%}";
    let mut at = start + 2;
    if matches!(bytes.get(at), Some(b'-' | b'+')) {
        at += 1;
    }
    classes[start..at].fill(Some(TokenClass::Template));

    let mut tag: Option<String> = None;
    let mut open: Vec<char> = Vec::new();
    let mut previous = "";
    let mut testing = false;
    let mut binding = false;
    let mut declaring = false;
    let re = token_regex();

    while at < text.len() {
        if open.last() != Some(&'{') {
            let marker = usize::from(matches!(bytes.get(at), Some(b'-' | b'+')));
            if text[at + marker..].starts_with(close) {
                let end = at + marker + close.len();
                classes[at..end].fill(Some(TokenClass::Template));
                return (end, tag);
            }
        }

        let Some(caps) = re.captures(&text[at..]) else {
            return (text.len(), tag);
        };
        let word = caps.get(0).expect("full match").as_str();
        let end = at + word.len();
        if caps.get(1).is_some() {
            at = end;
            continue;
        }

        let name = caps.get(4).map(|m| m.as_str());
        let tested = testing;
        let negation = tested && name == Some("not");
        testing = name == Some("is") || negation;

        let cls = if caps.get(2).is_some() {
            Some(TokenClass::String)
        } else if caps.get(3).is_some() {
            Some(TokenClass::Number)
        } else if negation {
            Some(TokenClass::Keyword)
        } else if let Some(nm) = name {
            let c = if tested {
                TokenClass::CallName
            } else {
                name_class(text, nm, end, previous, binding, declaring)
            };
            if statement && tag.is_none() {
                tag = Some(nm.to_owned());
                binding = is_binding_tag(nm);
                declaring = is_declaring_tag(nm);
            } else {
                declaring = false;
                if nm == "in" {
                    binding = false;
                }
            }
            Some(c)
        } else if let Some(op) = caps.get(5).map(|m| m.as_str()) {
            if op == "=" {
                binding = false;
            }
            Some(TokenClass::Operator)
        } else if let Some(br) = caps.get(6).map(|m| m.as_str()) {
            let bch = br.chars().next().expect("bracket char");
            if matches!(bch, '(' | '[' | '{') {
                open.push(bch);
            } else if matching_open(br) == open.last().copied() {
                open.pop();
            }
            Some(TokenClass::Bracket)
        } else if let Some(punct) = caps.get(7).map(|m| m.as_str()) {
            if tag.as_deref() == Some("with") && punct == "," && open.is_empty() {
                binding = true;
            }
            Some(TokenClass::Punctuation)
        } else {
            None
        };

        if let Some(c) = cls {
            classes[at..end].fill(Some(c));
        }
        previous = word;
        at = end;
    }

    (text.len(), tag)
}

fn name_class(
    text: &str,
    name: &str,
    end: usize,
    previous: &str,
    binding: bool,
    declaring: bool,
) -> TokenClass {
    if previous == "." {
        return TokenClass::PropertyName;
    }
    if previous == "|" {
        return TokenClass::CallName;
    }
    if is_control_keyword(name) {
        return TokenClass::ControlKeyword;
    }
    if is_keyword(name) {
        return TokenClass::Keyword;
    }
    if is_boolean(name) {
        return TokenClass::Boolean;
    }
    if declaring {
        return TokenClass::FunctionName;
    }
    if binding {
        return TokenClass::Binding;
    }
    if text[end..].trim_start().starts_with('(') {
        TokenClass::CallName
    } else {
        TokenClass::Identifier
    }
}

pub static JINJA_SYNTAX: TemplateSyntax = TemplateSyntax::new(
    "jinja",
    &[".j2", ".jinja2", ".jinja"],
    &["jinja2", "j2"],
    scan_jinja,
);

pub fn jinja_language() -> Arc<dyn Language> {
    static INSTANCE: OnceLock<Arc<dyn Language>> = OnceLock::new();
    INSTANCE
        .get_or_init(|| template_language(JINJA_SYNTAX, plain_text_language()))
        .clone()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::languages::json::json_language;
    use crate::languages::markdown::markdown_language;
    use crate::languages::template::template_host_name;

    fn spans(source: &str) -> Vec<String> {
        jinja_language()
            .highlight_lines(source, None, false)
            .into_iter()
            .flat_map(|l| l.spans)
            .filter(|s| s.cls != TokenClass::Whitespace)
            .map(|s| format!("{}:{}", s.cls.as_str(), s.text))
            .collect()
    }

    fn regions(source: &str) -> Vec<(String, char)> {
        JINJA_SYNTAX
            .scan(source)
            .regions
            .into_iter()
            .map(|r| (source[r.start..r.end].to_owned(), r.fill))
            .collect()
    }

    #[test]
    fn scans_regions_delimiters_raw_blocks_and_nested_braces() {
        assert_eq!(
            regions("a {{ b }} {% if c %}d{% endif %} {# e #}"),
            vec![
                ("{{ b }}".into(), '_'),
                ("{% if c %}".into(), ' '),
                ("{% endif %}".into(), ' '),
                ("{# e #}".into(), ' '),
            ]
        );
        assert_eq!(
            regions("{{ {'a': {'b': 1}} }}x"),
            vec![("{{ {'a': {'b': 1}} }}".into(), '_')]
        );
        assert_eq!(
            regions("{% raw %}{{ kept }}{%- endraw -%} {{ v }}"),
            vec![
                ("{% raw %}".into(), ' '),
                ("{%- endraw -%}".into(), ' '),
                ("{{ v }}".into(), '_'),
            ]
        );
        assert_eq!(
            template_host_name(JINJA_SYNTAX, "a/run.sh.J2"),
            Some("a/run.sh")
        );
        assert_eq!(template_host_name(JINJA_SYNTAX, "run.sh"), None);
    }

    #[test]
    fn highlights_jinja_expressions_tags_filters_and_tests() {
        assert_eq!(
            spans("{% if a is not defined %} {{ café | default(1, true) }} {% endif %}"),
            vec![
                "template:{%",
                "controlKeyword:if",
                "identifier:a",
                "keyword:is",
                "keyword:not",
                "callName:defined",
                "template:%}",
                "template:{{",
                "identifier:café",
                "operator:|",
                "callName:default",
                "bracket:(",
                "number:1",
                "punctuation:,",
                "boolean:true",
                "bracket:)",
                "template:}}",
                "template:{%",
                "controlKeyword:endif",
                "template:%}",
            ]
        );
        assert_eq!(
            spans("{% with a = f(1, 2), b = 3 %}"),
            vec![
                "template:{%",
                "keyword:with",
                "binding:a",
                "operator:=",
                "callName:f",
                "bracket:(",
                "number:1",
                "punctuation:,",
                "number:2",
                "bracket:)",
                "punctuation:,",
                "binding:b",
                "operator:=",
                "number:3",
                "template:%}",
            ]
        );
    }

    #[test]
    fn layers_over_json_literal_values_and_markdown_structure() {
        let jinja_json = template_language(JINJA_SYNTAX, json_language());
        assert_eq!(jinja_json.id(), "jinja-json");
        let doc = jinja_json.parse_document("{\"10999\": {\"{{x}}\": {{ val }}}}\n", None, false);
        let labels: Vec<&str> = doc.flat_structure.iter().map(|n| n.label.as_str()).collect();
        assert_eq!(labels, vec!["10999", "{{x}}"]);

        let jinja_md = template_language(JINJA_SYNTAX, markdown_language());
        let md_doc = jinja_md.parse_document("# {{ title }} notes\ntext\n", None, false);
        assert_eq!(md_doc.flat_structure[0].label, "# {{ title }} notes");
    }
}
