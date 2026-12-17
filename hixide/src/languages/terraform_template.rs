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
            r#"\A(?s:(\s+)|(")|(#|//)|(/\*)|<<-?([\p{ID_Start}_][\p{ID_Continue}-]*)\r?\n|(=>|==|!=|<=|>=|&&|\|\||\.\.\.|\.\*|\[\*\]|[!\-+*/%<>=?:~])|([{}()\[\]])|([.,])|(0x[0-9a-zA-Z]+|([0-9]+)(?:\.[0-9]+(?:[eE][+-]?[0-9]+)?)?)|([\p{ID_Start}_](?:[\p{ID_Continue}-]|::)*)|.)"#,
        )
        .expect("terraform template token regex")
    })
}

fn matching_opener(bracket: &str) -> Option<char> {
    match bracket {
        "}" => Some('{'),
        ")" => Some('('),
        "]" => Some('['),
        _ => None,
    }
}

fn is_directive(word: &str) -> bool {
    matches!(word, "if" | "else" | "endif" | "for" | "endfor")
}

fn is_namespace(word: &str) -> bool {
    matches!(
        word,
        "count" | "data" | "each" | "local" | "module" | "path" | "self" | "terraform" | "var"
    )
}

fn is_fixed_namespace(word: &str) -> bool {
    matches!(word, "count" | "each" | "path" | "self" | "terraform")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LoopStage {
    Binding,
    Iterating,
    Body,
}

#[derive(Debug, Clone, Copy)]
struct Loop {
    stage: LoopStage,
    depth: usize,
    conditionals: usize,
}

#[derive(Debug, Clone, Copy)]
struct PendingName {
    start: usize,
    end: usize,
    call: bool,
    key: bool,
}

#[derive(Debug, Clone)]
struct Reference {
    first: String,
    length: usize,
}

struct ExpressionFrame {
    directive: bool,
    brackets: Vec<char>,
    braces: usize,
    loops: Vec<Loop>,
    previous: Option<String>,
    value_end: bool,
    line_break: bool,
    name: Option<PendingName>,
    reference: Option<Reference>,
}

impl ExpressionFrame {
    fn new(directive: bool) -> Self {
        Self {
            directive,
            brackets: Vec::new(),
            braces: 0,
            loops: Vec::new(),
            previous: None,
            value_end: false,
            line_break: false,
            name: None,
            reference: None,
        }
    }
}

enum Frame {
    Expression(ExpressionFrame),
    Quoted,
    Heredoc { delimiter: String },
}

fn escape_at(bytes: &[u8], at: usize) -> bool {
    at + 2 < bytes.len()
        && (bytes[at] == b'$' || bytes[at] == b'%')
        && bytes[at + 1] == bytes[at]
        && bytes[at + 2] == b'{'
}

fn line_end(text: &str, at: usize) -> usize {
    text[at..].find('\n').map_or(text.len(), |rel| at + rel)
}

fn name_class(frame: &mut ExpressionFrame, word: &str, at: usize) -> TokenClass {
    let prev_ref = frame.reference.take();
    let previous = frame.previous.as_deref();
    let loop_depth = frame.loops.last().map(|l| l.depth);
    let depth = frame.brackets.len();
    let key = frame.brackets.last() == Some(&'{')
        && loop_depth != Some(depth)
        && (matches!(previous, Some("{" | ",")) || (frame.line_break && frame.value_end));

    if previous == Some(".") {
        let Some(reference) = prev_ref else {
            return TokenClass::PropertyName;
        };
        let next_len = reference.length + 1;
        let first = reference.first;
        let cls = if reference.length == 1 {
            if is_fixed_namespace(&first) {
                TokenClass::PropertyName
            } else {
                TokenClass::Identifier
            }
        } else if reference.length == 2 && first == "data" {
            TokenClass::Identifier
        } else {
            TokenClass::PropertyName
        };
        frame.reference = Some(Reference {
            first,
            length: next_len,
        });
        return cls;
    }

    if word == "true" || word == "false" {
        return TokenClass::Boolean;
    }
    if word == "null" {
        return TokenClass::Keyword;
    }

    frame.name = Some(PendingName {
        start: at,
        end: at + word.len(),
        call: false,
        key,
    });

    let first = frame.directive && previous.is_none();
    if word == "for" && (first || matches!(previous, Some("[" | "{"))) {
        frame.loops.push(Loop {
            stage: LoopStage::Binding,
            depth,
            conditionals: 0,
        });
        return TokenClass::ControlKeyword;
    }
    if word == "in"
        && let Some(lp) = frame.loops.last_mut()
        && lp.stage == LoopStage::Binding
    {
        lp.stage = LoopStage::Iterating;
        return TokenClass::ControlKeyword;
    }
    if (first && is_directive(word))
        || (word == "if"
            && frame
                .loops
                .last()
                .is_some_and(|l| l.stage == LoopStage::Body && l.depth == depth))
    {
        return TokenClass::ControlKeyword;
    }
    if frame
        .loops
        .last()
        .is_some_and(|l| l.stage == LoopStage::Binding)
    {
        return TokenClass::Parameter;
    }

    frame.name = Some(PendingName {
        start: at,
        end: at + word.len(),
        call: true,
        key,
    });
    frame.reference = Some(Reference {
        first: word.to_owned(),
        length: 1,
    });
    if is_namespace(word) {
        TokenClass::Keyword
    } else {
        TokenClass::Identifier
    }
}

fn scan_sequence(
    text: &str,
    start: usize,
    classes: &mut [Option<TokenClass>],
    last_close: Option<usize>,
) -> usize {
    let bytes = text.as_bytes();
    classes[start..start + 2].fill(Some(TokenClass::Punctuation));
    let mut frames = vec![Frame::Expression(ExpressionFrame::new(
        bytes[start] == b'%',
    ))];
    let mut i = start + 2;
    let re = token_regex();

    while i < text.len() {
        let b = bytes[i];
        let next = bytes.get(i + 1).copied();

        match frames.last().expect("non-empty frames") {
            Frame::Heredoc { delimiter } => {
                if i > 0 && bytes[i - 1] == b'\n' {
                    let end = line_end(text, i);
                    if text[i..end].trim() == delimiter {
                        classes[i..end].fill(Some(TokenClass::String));
                        frames.pop();
                        i = end;
                        continue;
                    }
                }
                if escape_at(bytes, i) {
                    classes[i..i + 3].fill(Some(TokenClass::String));
                    i += 3;
                } else if (b == b'$' || b == b'%') && next == Some(b'{') {
                    classes[i..i + 2].fill(Some(TokenClass::Punctuation));
                    frames.push(Frame::Expression(ExpressionFrame::new(b == b'%')));
                    i += 2;
                } else {
                    let ch_len = text[i..].chars().next().map_or(1, char::len_utf8);
                    classes[i..i + ch_len].fill(Some(TokenClass::String));
                    i += ch_len;
                }
                continue;
            }
            Frame::Quoted => {
                if b == b'\n' {
                    frames.pop();
                } else if escape_at(bytes, i) {
                    classes[i..i + 3].fill(Some(TokenClass::String));
                    i += 3;
                } else if (b == b'$' || b == b'%') && next == Some(b'{') {
                    classes[i..i + 2].fill(Some(TokenClass::Punctuation));
                    frames.push(Frame::Expression(ExpressionFrame::new(b == b'%')));
                    i += 2;
                } else {
                    let length = if b == b'\\' && next != Some(b'\n') {
                        1 + text
                            .get(i + 1..)
                            .and_then(|s| s.chars().next())
                            .map_or(0, char::len_utf8)
                    } else {
                        text[i..].chars().next().map_or(1, char::len_utf8)
                    };
                    classes[i..i + length].fill(Some(TokenClass::String));
                    if b == b'"' {
                        frames.pop();
                    }
                    i += length;
                }
                continue;
            }
            Frame::Expression(_) => {}
        }

        let caps = re.captures(&text[i..]).expect("fallback matches any char");
        let token = caps.get(0).expect("full match").as_str();
        let mut end = i + token.len();

        let space = caps.get(1).map(|m| m.as_str());
        let quote = caps.get(2).map(|m| m.as_str());
        let line_comment = caps.get(3).map(|m| m.as_str());
        let block_comment = caps.get(4).map(|m| m.as_str());
        let heredoc = caps.get(5).map(|m| m.as_str());
        let operator = caps.get(6).map(|m| m.as_str());
        let bracket = caps.get(7).map(|m| m.as_str());
        let mark = caps.get(8).map(|m| m.as_str());
        let number = caps.get(9).map(|m| m.as_str());
        let digits = caps.get(10).map(|m| m.as_str());
        let name = caps.get(11).map(|m| m.as_str());

        let block_close = if block_comment.is_some() && last_close.is_some_and(|lc| lc >= i + 2) {
            text[i + 2..].find("*/").map(|rel| i + 2 + rel)
        } else {
            None
        };

        let Frame::Expression(frame) = frames.last_mut().expect("expression frame") else {
            unreachable!()
        };

        if space.is_some() || line_comment.is_some() || block_close.is_some() {
            if space.is_none() {
                end = if line_comment.is_some() {
                    line_end(text, i)
                } else {
                    block_close.unwrap() + 2
                };
                classes[i..end].fill(Some(TokenClass::Comment));
            }
            if text[i..end].contains('\n') {
                frame.line_break = true;
            }
            i = end;
            continue;
        }

        let mut push_frame: Option<Frame> = None;
        let depth = frame.brackets.len();
        let mut cls: Option<TokenClass> = None;

        if quote.is_some() {
            cls = Some(TokenClass::String);
            push_frame = Some(Frame::Quoted);
        } else if let Some(delim) = heredoc {
            cls = Some(TokenClass::String);
            push_frame = Some(Frame::Heredoc {
                delimiter: delim.to_owned(),
            });
        } else if b == b'}' && frame.braces == 0 {
            classes[i] = Some(TokenClass::Punctuation);
            frames.pop();
            if frames.is_empty() {
                return end;
            }
            i = end;
            continue;
        } else if operator == Some(":")
            && frame.loops.last().is_some_and(|l| l.depth == depth)
        {
            let lp = frame.loops.last_mut().unwrap();
            if lp.stage == LoopStage::Iterating && lp.conditionals == 0 {
                cls = Some(TokenClass::Punctuation);
                lp.stage = LoopStage::Body;
            } else {
                cls = Some(TokenClass::Operator);
                if lp.conditionals > 0 {
                    lp.conditionals -= 1;
                }
            }
        } else if block_comment.is_some() {
            cls = Some(TokenClass::Operator);
            end = i + 1;
        } else if let Some(op) = operator {
            cls = Some(TokenClass::Operator);
            if op == "?"
                && let Some(lp) = frame.loops.last_mut()
                && lp.stage == LoopStage::Iterating
                && lp.depth == depth
            {
                lp.conditionals += 1;
            }
        } else if let Some(br) = bracket {
            cls = Some(TokenClass::Bracket);
            let bch = br.chars().next().expect("bracket char");
            match matching_opener(br) {
                None => {
                    frame.brackets.push(bch);
                    if bch == '{' {
                        frame.braces += 1;
                    }
                }
                Some(_) if bch == '}' => {
                    while frame.brackets.pop() != Some('{') {}
                    frame.braces -= 1;
                }
                Some(opener) => {
                    if frame.brackets.last() == Some(&opener) {
                        frame.brackets.pop();
                    }
                }
            }
            let open_len = frame.brackets.len();
            while frame.loops.last().is_some_and(|l| l.depth > open_len) {
                frame.loops.pop();
            }
        } else if mark.is_some() {
            cls = Some(TokenClass::Punctuation);
        } else if number.is_some() {
            cls = Some(TokenClass::Number);
            if frame.previous.as_deref() == Some(".")
                && let Some(d) = digits
            {
                end = i + d.len();
            }
        } else if let Some(nm) = name {
            cls = Some(name_class(frame, nm, i));
        }

        if let Some(c) = cls {
            classes[i..end].fill(Some(c));
        }

        if let Some(before) = frame.name
            && before.start != i
        {
            frame.name = None;
            if bracket == Some("(") && before.call {
                classes[before.start..before.end].fill(Some(TokenClass::CallName));
            } else if matches!(operator, Some("=" | ":")) && before.key {
                classes[before.start..before.end].fill(Some(TokenClass::PropertyName));
            }
        }

        if name.is_none() && mark != Some(".") {
            frame.reference = None;
        }
        if operator != Some("~") {
            frame.previous = Some(text[i..end].to_owned());
            frame.value_end = name.is_some()
                || number.is_some()
                || quote.is_some()
                || heredoc.is_some()
                || bracket.is_some_and(|br| matching_opener(br).is_some())
                || matches!(operator, Some(".*" | "[*]"));
            frame.line_break = false;
        }

        if let Some(pf) = push_frame {
            frames.push(pf);
        }
        i = end;
    }

    text.len()
}

pub fn scan_terraform_template(text: &str) -> TemplateScan {
    let bytes = text.as_bytes();
    let mut regions = Vec::new();
    let mut classes = vec![None; text.len()];
    let last_close = text.rfind("*/");
    let mut i = 0usize;

    while i < bytes.len() {
        let b = bytes[i];
        if b != b'$' && b != b'%' {
            i += 1;
            continue;
        }
        if escape_at(bytes, i) {
            regions.push(TemplateRegion {
                start: i,
                end: i + 1,
                fill: '_',
            });
            classes[i] = Some(TokenClass::Punctuation);
            i += 3;
        } else if bytes.get(i + 1) == Some(&b'{') {
            let end = scan_sequence(text, i, &mut classes, last_close);
            regions.push(TemplateRegion {
                start: i,
                end,
                fill: if b == b'$' { '_' } else { ' ' },
            });
            i = end;
        } else {
            i += 1;
        }
    }

    TemplateScan { regions, classes }
}

pub static TERRAFORM_TEMPLATE_SYNTAX: TemplateSyntax = TemplateSyntax::new(
    "terraform-template",
    &[".tftpl"],
    &["tftpl"],
    scan_terraform_template,
);

pub fn terraform_template_language() -> Arc<dyn Language> {
    static INSTANCE: OnceLock<Arc<dyn Language>> = OnceLock::new();
    INSTANCE
        .get_or_init(|| template_language(TERRAFORM_TEMPLATE_SYNTAX, plain_text_language()))
        .clone()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::languages::json::json_language;

    fn regions_of(source: &str) -> Vec<(String, char)> {
        TERRAFORM_TEMPLATE_SYNTAX
            .scan(source)
            .regions
            .into_iter()
            .map(|r| (source[r.start..r.end].to_owned(), r.fill))
            .collect()
    }

    #[test]
    fn scans_interpolations_directives_escapes_strings_and_heredocs() {
        assert_eq!(
            regions_of("URL=\"${url}\"\n%{ if on ~}\necho \"$${HOME}\" %%{x}\n%{~ endif }\n"),
            vec![
                ("${url}".into(), '_'),
                ("%{ if on ~}".into(), ' '),
                ("$".into(), '_'),
                ("%".into(), '_'),
                ("%{~ endif }".into(), ' '),
            ]
        );
        assert_eq!(regions_of("echo $HOME 50% $(date) %d $ %"), vec![]);
        assert_eq!(
            TERRAFORM_TEMPLATE_SYNTAX.scan("$$${x}").regions,
            vec![TemplateRegion {
                start: 1,
                end: 2,
                fill: '_',
            }]
        );

        for seq in [
            r#"${ {a = "}"}["a"] }"#,
            r#"${ "a\"}" }"#,
            r#"${ "${ "}" }" }"#,
            r#"${ "$${" }"#,
            "${ f(1) # }\n}",
            "${ f(1) // }\n}",
            "${ f(/* } */ 1) }",
            "${ <<EOT\n}\n${ \"}\" }\nEOT\n}",
            "${ <<-EOT\n  }\n  EOT\n}",
            "%{ for k, v in {a = 1} ~}",
            "${ /* }",
        ] {
            let input = format!("{seq}tail}}");
            let expected_fill = if seq.starts_with('$') { '_' } else { ' ' };
            assert_eq!(
                regions_of(&input),
                vec![(seq.to_owned(), expected_fill)],
                "{seq}"
            );
        }
    }

    #[test]
    fn colors_hcl_expressions_and_layers_over_json() {
        let source =
            "A=\"${upper(var.name)}\" $${B}\n%{ for h in data.aws_ami.ami.ids ~}\n${h}\n%{ endfor }";
        let scan = TERRAFORM_TEMPLATE_SYNTAX.scan(source);
        let class_at = |needle: &str| scan.classes[source.find(needle).unwrap()];

        assert_eq!(class_at("${upper"), Some(TokenClass::Punctuation));
        assert_eq!(class_at("upper"), Some(TokenClass::CallName));
        assert_eq!(class_at("var."), Some(TokenClass::Keyword));
        assert_eq!(class_at("name)"), Some(TokenClass::Identifier));
        assert_eq!(class_at("$${B}"), Some(TokenClass::Punctuation));
        assert_eq!(class_at("for h"), Some(TokenClass::ControlKeyword));
        assert_eq!(class_at("h in"), Some(TokenClass::Parameter));
        assert_eq!(class_at("in data"), Some(TokenClass::ControlKeyword));
        assert_eq!(class_at("data."), Some(TokenClass::Keyword));
        assert_eq!(class_at("aws_ami"), Some(TokenClass::Identifier));
        assert_eq!(class_at("ami.ids"), Some(TokenClass::Identifier));
        assert_eq!(class_at("ids ~}"), Some(TokenClass::PropertyName));
        assert_eq!(class_at("endfor"), Some(TokenClass::ControlKeyword));

        let tftpl_json = template_language(TERRAFORM_TEMPLATE_SYNTAX, json_language());
        assert_eq!(tftpl_json.id(), "terraform-template-json");
        let doc = tftpl_json.parse_document("{\"${key}\": ${val}}\n", Some("cfg.json.tftpl"), false);
        assert_eq!(doc.flat_structure.len(), 1);
        assert_eq!(doc.flat_structure[0].label, "${key}");
    }
}
