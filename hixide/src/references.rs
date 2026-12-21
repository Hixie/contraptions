use std::collections::HashSet;

use crate::lines::compute_line_starts;
use crate::model::{Document, LineBg, StructureKind, StructureNode, TokenClass};

/// One identifier occurrence of a symbol in a document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reference {
    pub line: usize,
    pub col: usize,
    pub cls: TokenClass,
    pub line_text: String,
    pub inside: bool,
}

/// An outgoing dependency from a structure node to a declaration elsewhere in the document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Dependency {
    pub name: String,
    pub kind: StructureKind,
    pub line: usize,
    pub start_offset: usize,
    pub use_offset: usize,
}

/// An identifier use site inside a structure node, identified by name and UTF-8 byte offset.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IdentUse {
    pub name: String,
    pub display_name: Option<String>,
    pub use_offset: usize,
    pub exact_definition_only: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IdentUseCollection {
    pub uses: Vec<IdentUse>,
    pub total: usize,
}

/// Every identifier occurrence of `name` in `doc` in document order.
pub fn find_references(
    doc: &Document,
    name: &str,
    within: Option<&StructureNode>,
) -> Vec<Reference> {
    let mut refs = Vec::new();
    for (line, doc_line) in doc.lines.iter().enumerate() {
        for span in &doc_line.spans {
            if span.text != name
                || !span.cls.is_identifier_occurrence()
                || span.exact_definition_name.is_some()
            {
                continue;
            }
            let inside = within.is_some_and(|w| {
                line >= w.start_line
                    && line <= w.end_line
                    && (line != w.start_line || span.col >= w.start_col)
                    && (line != w.end_line || span.col < w.end_col)
            });
            refs.push(Reference {
                line,
                col: span.col,
                cls: span.cls,
                line_text: doc_line.text.clone(),
                inside,
            });
        }
    }
    refs
}

/// Named declarations that `node` refers to outside its own byte range, in first-use order.
pub fn find_dependencies(doc: &Document, node: &StructureNode) -> Vec<Dependency> {
    let line_starts = compute_line_starts(&doc.text);
    let mut seen: HashSet<String> = HashSet::new();
    let mut out = Vec::new();

    for line in node.start_line..=node.end_line {
        let Some(row) = doc.lines.get(line) else {
            continue;
        };
        if row.bg == Some(LineBg::Del) {
            continue;
        }
        let mut byte_offset = line_starts.get(line).copied().unwrap_or(0);
        for span in &row.spans {
            let span_offset = byte_offset;
            byte_offset += span.text.len();
            if line == node.start_line && span.col < node.start_col {
                continue;
            }
            if line == node.end_line && span.col >= node.end_col {
                continue;
            }
            if !span.cls.is_identifier_occurrence() || span.exact_definition_name.is_some() {
                continue;
            }
            let text = &span.text;
            if node.name.as_deref() == Some(text.as_str()) || seen.contains(text) {
                continue;
            }
            let Some(defs) = doc.definitions.get(text) else {
                continue;
            };
            if let Some(external) = defs
                .iter()
                .find(|d| d.start_offset < node.start_offset || d.start_offset >= node.end_offset)
            {
                seen.insert(text.clone());
                out.push(Dependency {
                    name: text.clone(),
                    kind: external.kind,
                    line: external.start_line,
                    start_offset: external.start_offset,
                    use_offset: span_offset,
                });
            }
        }
    }
    out
}

/// All identifier use sites inside `node`, in source order.
pub fn collect_ident_uses(doc: &Document, node: &StructureNode) -> Vec<IdentUse> {
    collect_ident_uses_bounded(doc, node, usize::MAX).uses
}

/// Collect at most `limit` identifier use sites inside `node` while counting all eligible sites.
pub fn collect_ident_uses_bounded(
    doc: &Document,
    node: &StructureNode,
    limit: usize,
) -> IdentUseCollection {
    let line_starts = compute_line_starts(&doc.text);
    let mut seen: HashSet<String> = HashSet::new();
    let mut uses = Vec::new();
    let mut total = 0usize;

    for line in node.start_line..=node.end_line {
        let Some(row) = doc.lines.get(line) else {
            continue;
        };
        if row.bg == Some(LineBg::Del) {
            continue;
        }
        let mut byte_offset = line_starts.get(line).copied().unwrap_or(0);
        for span in &row.spans {
            let span_offset = byte_offset;
            byte_offset += span.text.len();
            if line == node.start_line && span.col < node.start_col {
                continue;
            }
            if line == node.end_line && span.col >= node.end_col {
                continue;
            }
            if !span.cls.is_identifier_occurrence() && span.exact_definition_name.is_none() {
                continue;
            }
            let exact_definition_only = span.exact_definition_name.is_some();
            let text = span
                .exact_definition_name
                .as_deref()
                .unwrap_or(&span.text);
            let display_name = span
                .exact_definition_display_name
                .as_deref()
                .unwrap_or(text);
            let dedupe_by_name = !exact_definition_only;
            if Some(span_offset) == node.name_offset || (dedupe_by_name && seen.contains(text)) {
                continue;
            }
            if dedupe_by_name {
                seen.insert(text.to_owned());
            }
            total += 1;
            if uses.len() < limit {
                uses.push(if exact_definition_only {
                    IdentUse {
                        name: text.to_owned(),
                        display_name: Some(display_name.to_owned()),
                        use_offset: span_offset,
                        exact_definition_only: true,
                    }
                } else {
                    IdentUse {
                        name: text.to_owned(),
                        display_name: None,
                        use_offset: span_offset,
                        exact_definition_only: false,
                    }
                });
            }
        }
    }
    IdentUseCollection { uses, total }
}

/// Ancestor chain of `node` from outermost ancestor down to direct parent.
pub fn ancestors_of(flat: &[StructureNode], node: &StructureNode) -> Vec<StructureNode> {
    let Some(idx) = flat.iter().position(|n| {
        std::ptr::eq(n, node)
            || (n.start_offset == node.start_offset
                && n.end_offset == node.end_offset
                && n.depth == node.depth
                && n.kind == node.kind
                && n.label == node.label)
    }) else {
        return Vec::new();
    };
    let mut chain = Vec::new();
    let mut depth = node.depth;
    for i in (0..idx).rev() {
        if depth == 0 {
            break;
        }
        if flat[i].depth < depth {
            chain.push(flat[i].clone());
            depth = flat[i].depth;
        }
    }
    chain.reverse();
    chain
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use crate::model::{Definition, Line, Span};

    fn ident(col: usize, text: &str, cls: TokenClass) -> Span {
        Span::simple(col, text, cls)
    }

    struct NodeSpan {
        lines: (usize, usize),
        cols: (usize, usize),
        offsets: (usize, usize),
    }

    fn make_node(name: Option<&str>, span: NodeSpan, depth: usize) -> StructureNode {
        StructureNode {
            kind: StructureKind::Function,
            label: name.unwrap_or("node").to_owned(),
            name: name.map(str::to_owned),
            name_offset: None,
            start_line: span.lines.0,
            end_line: span.lines.1,
            start_col: span.cols.0,
            end_col: span.cols.1,
            start_offset: span.offsets.0,
            end_offset: span.offsets.1,
            depth,
            children: Vec::new(),
            meta: None,
            ast_kinds: Vec::new(),
        }
    }

    #[test]
    fn find_references_respects_boundary_columns_and_token_classes() {
        let doc = Document {
            text: "bar  bar\nbar  bar".to_owned(),
            lines: vec![
                Line::with_spans(
                    "bar  bar",
                    vec![
                        ident(0, "bar", TokenClass::Identifier),
                        Span::simple(3, "  ", TokenClass::Whitespace),
                        ident(5, "bar", TokenClass::Identifier),
                    ],
                ),
                Line::with_spans(
                    "bar  bar",
                    vec![
                        ident(0, "bar", TokenClass::Identifier),
                        Span::simple(3, "  ", TokenClass::Whitespace),
                        ident(5, "bar", TokenClass::PropertyName),
                    ],
                ),
            ],
            structure: Vec::new(),
            flat_structure: Vec::new(),
            definitions: HashMap::new(),
        };
        let within = make_node(
            Some("y"),
            NodeSpan {
                lines: (0, 1),
                cols: (5, 5),
                offsets: (5, 14),
            },
            0,
        );
        let refs = find_references(&doc, "bar", Some(&within));
        let summary: Vec<(usize, usize, bool)> =
            refs.iter().map(|r| (r.line, r.col, r.inside)).collect();
        assert_eq!(summary, vec![(0, 0, false), (0, 5, true), (1, 0, true)]);
    }

    #[test]
    fn find_dependencies_and_collect_ident_uses() {
        let text = "const helper = 1;\nfunction run() { return helper + worker.call(); }";
        let mut definitions = HashMap::new();
        definitions.insert(
            "helper".to_owned(),
            vec![Definition {
                name: "helper".to_owned(),
                kind: StructureKind::Variable,
                start_line: 0,
                end_line: 0,
                start_offset: 0,
                end_offset: 17,
            }],
        );
        let mut exact_call = Span::simple(40, "call", TokenClass::PropertyName);
        exact_call.exact_definition_name = Some("call".to_owned());
        exact_call.exact_definition_display_name = Some("worker.call".to_owned());

        let doc = Document {
            text: text.to_owned(),
            lines: vec![
                Line::with_spans(
                    "const helper = 1;",
                    vec![
                        Span::simple(0, "const ", TokenClass::StorageKeyword),
                        ident(6, "helper", TokenClass::Binding),
                        Span::simple(12, " = 1;", TokenClass::Plain),
                    ],
                ),
                Line::with_spans(
                    "function run() { return helper + worker.call(); }",
                    vec![
                        Span::simple(0, "function ", TokenClass::Keyword),
                        ident(9, "run", TokenClass::FunctionName),
                        Span::simple(12, "() { return ", TokenClass::Plain),
                        ident(24, "helper", TokenClass::Identifier),
                        Span::simple(30, " + ", TokenClass::Plain),
                        ident(33, "worker", TokenClass::Identifier),
                        Span::simple(39, ".", TokenClass::Punctuation),
                        exact_call,
                        Span::simple(44, "(); }", TokenClass::Plain),
                    ],
                ),
            ],
            structure: Vec::new(),
            flat_structure: Vec::new(),
            definitions,
        };
        let mut fn_node = make_node(
            Some("run"),
            NodeSpan {
                lines: (1, 1),
                cols: (0, 49),
                offsets: (18, text.len()),
            },
            0,
        );
        fn_node.name_offset = Some(18 + 9);

        let deps = find_dependencies(&doc, &fn_node);
        assert_eq!(deps.len(), 1);
        assert_eq!(deps[0].name, "helper");
        assert_eq!(deps[0].kind, StructureKind::Variable);

        let bounded = collect_ident_uses_bounded(&doc, &fn_node, 2);
        assert_eq!(bounded.total, 3);
        assert_eq!(bounded.uses.len(), 2);
        let all = collect_ident_uses(&doc, &fn_node);
        assert_eq!(all.len(), 3);
        assert!(all[2].exact_definition_only);
        assert_eq!(all[2].display_name.as_deref(), Some("worker.call"));
    }

    #[test]
    fn ancestors_of_returns_outermost_to_parent() {
        let mut root = make_node(
            Some("sec"),
            NodeSpan {
                lines: (0, 20),
                cols: (0, 0),
                offsets: (0, 200),
            },
            0,
        );
        let mut mid = make_node(
            Some("fn"),
            NodeSpan {
                lines: (1, 15),
                cols: (0, 0),
                offsets: (10, 150),
            },
            1,
        );
        let leaf = make_node(
            Some("lam"),
            NodeSpan {
                lines: (3, 10),
                cols: (0, 0),
                offsets: (30, 100),
            },
            2,
        );
        mid.children.push(leaf.clone());
        root.children.push(mid.clone());

        let flat = crate::model::flatten_structure(std::slice::from_ref(&root));
        assert!(ancestors_of(&flat, &root).is_empty());
        assert_eq!(ancestors_of(&flat, &mid), vec![flat[0].clone()]);
        assert_eq!(
            ancestors_of(&flat, &leaf),
            vec![flat[0].clone(), flat[1].clone()]
        );
    }
}
