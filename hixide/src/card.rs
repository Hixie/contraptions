use std::collections::{HashMap, HashSet};

use crate::ansi::cp_len;
use crate::display::{shown_cells, truncate};
use crate::languages::{DefTarget, Semantics};
use crate::model::{
    Document, Line, LineBg, NodeMeta, SchemaField, SchemaMeta, Span, StructureKind, StructureNode,
    TokenClass,
};
use crate::references::{
    Dependency, IdentUse, ancestors_of, collect_ident_uses_bounded, find_dependencies,
    find_references,
};

/// Selectable cross-reference row in an info card that navigates or expands when activated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CardTarget {
    pub card_line: usize,
    pub dest_line: usize,
    pub dest_col: usize,
    pub def_offset: Option<usize>,
    pub def_end_offset: Option<usize>,
    pub file_path: Option<String>,
    pub expand: bool,
}

#[derive(Debug, Clone)]
struct TargetRel {
    rel_line: usize,
    dest_line: usize,
    dest_col: usize,
    def_offset: Option<usize>,
    def_end_offset: Option<usize>,
    file_path: Option<String>,
    expand: bool,
}

struct Section {
    lines: Vec<Line>,
    targets: Vec<TargetRel>,
}

impl Section {
    fn empty() -> Self {
        Self {
            lines: Vec::new(),
            targets: Vec::new(),
        }
    }
}

/// Complete Enter info card for a structure node, alongside its verbatim source slice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeekCard {
    pub title: String,
    pub info: Vec<Line>,
    pub source: Vec<Line>,
    pub targets: Vec<CardTarget>,
}

const MAX_CHILDREN: usize = 14;
const MAX_USES: usize = 10;
const MAX_DEPS: usize = 10;
const MAX_EXTERNAL: usize = 8;
const MAX_SEMANTIC_USES: usize = 40;
const INLINE_MAX: usize = 56;

/// Assemble the structured info card for `node` in `doc`.
pub fn build_peek_card(
    doc: &Document,
    node: &StructureNode,
    semantics: Option<&dyn Semantics>,
    expanded: bool,
) -> PeekCard {
    let mut info: Vec<Line> = Vec::new();
    let mut targets: Vec<CardTarget> = Vec::new();

    let inferred_type = match node.name_offset {
        Some(off) if is_value_binding(node.kind) => semantics.and_then(|s| s.type_at(off)),
        _ => None,
    };
    let syntactic_type = match node.meta.as_deref() {
        Some(NodeMeta::Variable { type_text, .. }) => type_text.clone(),
        _ => None,
    };
    let type_text = inferred_type.or(syntactic_type);

    let collected = if let Some(sem) = semantics {
        if crate::pager::has_pending_termination_signal() {
            crate::references::IdentUseCollection {
                uses: Vec::new(),
                total: 0,
            }
        } else {
            let cap = if expanded {
                usize::MAX
            } else if sem.is_external_rpc() {
                8
            } else {
                MAX_SEMANTIC_USES
            };
            collect_ident_uses_bounded(doc, node, cap)
        }
    } else {
        crate::references::IdentUseCollection {
            uses: Vec::new(),
            total: 0,
        }
    };
    let ident_uses = collected.uses;
    let deferred_ident_uses = collected.total - ident_uses.len();

    let mut resolved_defs: HashMap<usize, Vec<DefTarget>> = HashMap::new();
    if let Some(sem) = semantics {
        for u in &ident_uses {
            if crate::pager::has_pending_termination_signal() {
                break;
            }
            resolved_defs
                .entry(u.use_offset)
                .or_insert_with(|| sem.definition_of(u.use_offset));
        }
    }
    let lookup_defs: Option<&HashMap<usize, Vec<DefTarget>>> =
        semantics.map(|_| &resolved_defs);

    let append = |section: Section, info: &mut Vec<Line>, targets: &mut Vec<CardTarget>| {
        if section.lines.is_empty() {
            return;
        }
        let base = info.len();
        for t in section.targets {
            targets.push(CardTarget {
                card_line: base + t.rel_line,
                dest_line: t.dest_line,
                dest_col: t.dest_col,
                def_offset: t.def_offset,
                def_end_offset: t.def_end_offset,
                file_path: t.file_path,
                expand: t.expand,
            });
        }
        info.extend(section.lines);
        info.push(blank_line());
    };

    info.push(meta_line(node));
    if node.ast_kinds.len() > 1 {
        let joined = node.ast_kinds.join(" · ");
        info.push(row(&[
            ("merges  ", TokenClass::Comment),
            (&joined, TokenClass::TypeName),
        ]));
    }
    if let Some(ref tt) = type_text {
        info.push(row(&[
            ("type  ", TokenClass::Comment),
            (tt, TokenClass::TypeKeyword),
        ]));
    }
    if let Some(crumb) = breadcrumb(doc, node) {
        info.push(crumb);
    }
    info.push(blank_line());

    let detail = detail_section(node);
    if !detail.is_empty() {
        info.extend(detail);
        info.push(blank_line());
    }

    append(outline_section(doc, node, expanded), &mut info, &mut targets);
    append(uses_section(doc, node, expanded), &mut info, &mut targets);
    let (deps_section_val, deferred_deps) =
        deps_section(doc, node, lookup_defs, &ident_uses, expanded);
    append(deps_section_val, &mut info, &mut targets);
    append(
        external_section(lookup_defs, &ident_uses, expanded),
        &mut info,
        &mut targets,
    );
    append(
        deferred_definitions_section(deferred_ident_uses, deferred_deps),
        &mut info,
        &mut targets,
    );

    while info.last().is_some_and(|l| l.text.is_empty()) {
        info.pop();
    }

    let src_end = (node.end_line + 1).min(doc.lines.len());
    let src_start = node.start_line.min(src_end);
    let source = doc.lines[src_start..src_end].to_vec();

    PeekCard {
        title: card_title(node),
        info,
        source,
        targets,
    }
}

fn card_title(node: &StructureNode) -> String {
    if matches!(node.kind, StructureKind::Node | StructureKind::Comment) {
        let k = if !node.ast_kinds.is_empty() {
            node.ast_kinds.join(" + ")
        } else {
            node.kind.as_str().to_owned()
        };
        format!("{k}  {}", node.label)
    } else {
        format!("{}  {}", node.kind.as_str(), node.label)
    }
}

fn meta_line(node: &StructureNode) -> Line {
    let span = node.end_line.saturating_sub(node.start_line) + 1;
    let range_str = format!("lines {}–{}", node.start_line + 1, node.end_line + 1);
    let count_str = format!("  ·  {span} line{}", if span == 1 { "" } else { "s" });
    row(&[
        (&range_str, TokenClass::Comment),
        (&count_str, TokenClass::Comment),
    ])
}

fn breadcrumb(doc: &Document, node: &StructureNode) -> Option<Line> {
    let chain = ancestors_of(&doc.flat_structure, node);
    if chain.is_empty() {
        return None;
    }
    let labels: Vec<String> = chain.iter().map(crumb_label).collect();
    let mut parts: Vec<(&str, TokenClass)> = vec![("path  ", TokenClass::Comment)];
    for (i, label) in labels.iter().enumerate() {
        if i > 0 {
            parts.push((" › ", TokenClass::Punctuation));
        }
        parts.push((label.as_str(), TokenClass::CallName));
    }
    Some(row(&parts))
}

fn is_value_binding(kind: StructureKind) -> bool {
    matches!(kind, StructureKind::Variable | StructureKind::Object)
}

fn detail_section(node: &StructureNode) -> Vec<Line> {
    let Some(meta) = node.meta.as_deref() else {
        return Vec::new();
    };
    match meta {
        NodeMeta::Schema(schema) => schema_section("schema", schema),
        NodeMeta::Type {
            form,
            members,
            alias_text,
        } => {
            if members.is_empty() {
                if let Some(alias) = alias_text.as_deref().filter(|s| !s.is_empty()) {
                    vec![row(&[
                        ("= ", TokenClass::Operator),
                        (alias, TokenClass::TypeName),
                    ])]
                } else {
                    Vec::new()
                }
            } else {
                let mut out = vec![heading(&format!(
                    "{} · {} members",
                    form.as_str(),
                    members.len()
                ))];
                for m in members {
                    out.push(row(&[
                        ("  ", TokenClass::Plain),
                        (&m.name, TokenClass::PropertyName),
                        (if m.optional { "?" } else { "" }, TokenClass::Comment),
                        (": ", TokenClass::Punctuation),
                        (&m.ty, TokenClass::TypeKeyword),
                    ]));
                }
                out
            }
        }
        NodeMeta::Closure {
            params,
            returns,
            signature,
        } => {
            let mut out = Vec::new();
            if let Some(sig) = signature.as_deref().filter(|s| !s.is_empty()) {
                out.push(row(&[
                    ("signature  ", TokenClass::Comment),
                    (sig, TokenClass::TypeKeyword),
                ]));
            }
            let params_str = if params.is_empty() {
                "( )".to_owned()
            } else {
                format!("( {} )", params.join(", "))
            };
            out.push(row(&[
                ("params  ", TokenClass::Comment),
                (&params_str, TokenClass::Parameter),
            ]));
            if !returns.is_empty() {
                let ret_str = format!("{{ {} }}", returns.join(", "));
                out.push(row(&[
                    ("returns  ", TokenClass::Comment),
                    (&ret_str, TokenClass::PropertyName),
                ]));
            }
            out
        }
        NodeMeta::Variable { binds_to, .. } => vec![row(&[
            ("binds to  ", TokenClass::Comment),
            (binds_to, TokenClass::Identifier),
        ])],
        NodeMeta::Import { names, module } => {
            let imported = if names.is_empty() {
                "(side-effect)".to_owned()
            } else {
                names.join(", ")
            };
            let quoted = format!("\"{module}\"");
            vec![
                row(&[
                    ("imports  ", TokenClass::Comment),
                    (&imported, TokenClass::TypeName),
                ]),
                row(&[
                    ("from  ", TokenClass::Comment),
                    (&quoted, TokenClass::String),
                ]),
            ]
        }
    }
}

fn outline_children<'a>(doc: &'a Document, node: &'a StructureNode) -> Vec<&'a StructureNode> {
    let mut out = Vec::new();
    if !node.children.is_empty() {
        let mut stack: Vec<&StructureNode> = node.children.iter().rev().collect();
        while let Some(child) = stack.pop() {
            if matches!(child.kind, StructureKind::Node | StructureKind::Comment) {
                for grand in child.children.iter().rev() {
                    stack.push(grand);
                }
            } else {
                out.push(child);
            }
        }
        return out;
    }

    let Some(idx) = doc.flat_structure.iter().position(|n| {
        n.start_offset == node.start_offset
            && n.end_offset == node.end_offset
            && n.depth == node.depth
            && n.kind == node.kind
            && n.label == node.label
    }) else {
        return out;
    };

    let mut skip_above_depth: Option<usize> = None;
    for desc in &doc.flat_structure[idx + 1..] {
        if desc.depth <= node.depth {
            break;
        }
        if let Some(sd) = skip_above_depth {
            if desc.depth > sd {
                continue;
            }
            skip_above_depth = None;
        }
        if !matches!(desc.kind, StructureKind::Node | StructureKind::Comment) {
            out.push(desc);
            skip_above_depth = Some(desc.depth);
        }
    }
    out
}

fn push_more(lines: &mut Vec<Line>, targets: &mut Vec<TargetRel>, n: usize) {
    targets.push(TargetRel {
        rel_line: lines.len(),
        dest_line: 0,
        dest_col: 0,
        def_offset: None,
        def_end_offset: None,
        file_path: None,
        expand: true,
    });
    let more_str = format!("{n} more");
    lines.push(row(&[
        ("  … ", TokenClass::Comment),
        (&more_str, TokenClass::Comment),
    ]));
}

fn outline_section(doc: &Document, node: &StructureNode, expanded: bool) -> Section {
    let children = outline_children(doc, node);
    if children.is_empty() {
        return Section::empty();
    }
    let mut lines = vec![heading(&format!("outline · {}", children.len()))];
    let mut targets = Vec::new();
    let limit = if expanded {
        children.len()
    } else {
        MAX_CHILDREN.min(children.len())
    };
    for child in &children[..limit] {
        let g = glyph(child.kind);
        let prefix = if child.label.starts_with(g) {
            String::new()
        } else {
            format!("{g} ")
        };
        let range = format!("  [{}–{}]", child.start_line + 1, child.end_line + 1);
        targets.push(TargetRel {
            rel_line: lines.len(),
            dest_line: child.start_line,
            dest_col: child.start_col,
            def_offset: Some(child.start_offset),
            def_end_offset: Some(child.end_offset),
            file_path: None,
            expand: false,
        });
        lines.push(row(&[
            ("  ", TokenClass::Plain),
            (&prefix, TokenClass::Punctuation),
            (&child.label, TokenClass::Identifier),
            (&range, TokenClass::Comment),
        ]));
    }
    if children.len() > limit {
        push_more(&mut lines, &mut targets, children.len() - limit);
    }
    Section { lines, targets }
}

fn uses_section(doc: &Document, node: &StructureNode, expanded: bool) -> Section {
    let Some(ref name) = node.name else {
        return Section::empty();
    };
    let refs = find_references(doc, name, Some(node));
    let uses: Vec<_> = refs
        .iter()
        .filter(|r| !r.inside && doc.lines.get(r.line).and_then(|l| l.bg) != Some(LineBg::Del))
        .collect();
    if uses.is_empty() && refs.len() <= 1 {
        return Section::empty();
    }

    let mut lines = vec![heading(&format!("uses · {}", uses.len()))];
    let mut targets = Vec::new();
    if let Some(declared) = refs.iter().find(|r| r.inside) {
        let line_str = format!("line {}", declared.line + 1);
        lines.push(row(&[
            ("  declared  ", TokenClass::Comment),
            (&line_str, TokenClass::Number),
        ]));
    }
    let limit = if expanded {
        uses.len()
    } else {
        MAX_USES.min(uses.len())
    };
    for u in &uses[..limit] {
        targets.push(TargetRel {
            rel_line: lines.len(),
            dest_line: u.line,
            dest_col: u.col,
            def_offset: None,
            def_end_offset: None,
            file_path: None,
            expand: false,
        });
        let num_str = (u.line + 1).to_string();
        let ctx = trim_context(&u.line_text);
        lines.push(row(&[
            ("  line ", TokenClass::Comment),
            (&num_str, TokenClass::Number),
            ("  ", TokenClass::Plain),
            (&ctx, TokenClass::Identifier),
        ]));
    }
    if uses.len() > limit {
        push_more(&mut lines, &mut targets, uses.len() - limit);
    }
    Section { lines, targets }
}

struct DepCandidate {
    use_offset: usize,
    name: String,
    display_name: String,
    kind: StructureKind,
    dest_line: usize,
    dest_col: usize,
    def_offset: usize,
    def_end_offset: Option<usize>,
    definition_offset: usize,
}

fn deps_section(
    doc: &Document,
    node: &StructureNode,
    lookup_defs: Option<&HashMap<usize, Vec<DefTarget>>>,
    ident_uses: &[IdentUse],
    expanded: bool,
) -> (Section, usize) {
    let deps = find_dependencies(doc, node);
    let processed_offsets: Option<HashSet<usize>> =
        lookup_defs.map(|_| ident_uses.iter().map(|u| u.use_offset).collect());

    let mut candidates: Vec<DepCandidate> = Vec::new();
    let mut deferred_dependencies = 0usize;

    for d in deps {
        if let Some(ref set) = processed_offsets
            && !set.contains(&d.use_offset)
        {
            deferred_dependencies += 1;
            continue;
        }
        let jump = dependency_jump(doc, &d, lookup_defs);
        if jump.external {
            continue;
        }
        candidates.push(DepCandidate {
            use_offset: d.use_offset,
            name: d.name.clone(),
            display_name: d.name,
            kind: d.kind,
            dest_line: jump.dest_line,
            dest_col: 0,
            def_offset: jump.def_offset,
            def_end_offset: jump.def_end_offset,
            definition_offset: jump.def_offset,
        });
    }

    if let Some(def_map) = lookup_defs {
        for u in ident_uses {
            if !u.exact_definition_only {
                continue;
            }
            let Some(defs) = def_map.get(&u.use_offset) else {
                continue;
            };
            let Some(in_blob) = defs.iter().find(|t| t.blob_offset.is_some()) else {
                continue;
            };
            let Some(blob_offset) = in_blob.blob_offset else {
                continue;
            };
            if blob_offset >= node.start_offset && blob_offset < node.end_offset {
                continue;
            }
            let target_node = enclosing_node(doc, blob_offset);
            candidates.push(DepCandidate {
                use_offset: u.use_offset,
                name: u.name.clone(),
                display_name: u.display_name.clone().unwrap_or_else(|| u.name.clone()),
                kind: target_node.map_or(StructureKind::Node, |n| n.kind),
                dest_line: in_blob.line,
                dest_col: in_blob
                    .col
                    .unwrap_or_else(|| target_node.map_or(0, |n| n.start_col)),
                def_offset: target_node.map_or(blob_offset, |n| n.start_offset),
                def_end_offset: target_node.map(|n| n.end_offset),
                definition_offset: blob_offset,
            });
        }
    }

    candidates.sort_by_key(|c| c.use_offset);

    let mut rows: Vec<Line> = Vec::new();
    let mut targets: Vec<TargetRel> = Vec::new();
    let mut seen_targets: HashSet<String> = HashSet::new();
    let mut more = 0usize;

    for c in candidates {
        let key = format!("{}\0{}", c.name, c.definition_offset);
        if !seen_targets.insert(key) {
            continue;
        }
        if !expanded && rows.len() >= MAX_DEPS {
            more += 1;
            continue;
        }
        targets.push(TargetRel {
            rel_line: rows.len() + 1,
            dest_line: c.dest_line,
            dest_col: c.dest_col,
            def_offset: Some(c.def_offset),
            def_end_offset: c.def_end_offset,
            file_path: None,
            expand: false,
        });
        let num_str = (c.dest_line + 1).to_string();
        rows.push(row(&[
            ("  ", TokenClass::Plain),
            (&c.display_name, TokenClass::CallName),
            ("  ", TokenClass::Plain),
            (c.kind.as_str(), TokenClass::Comment),
            ("  line ", TokenClass::Comment),
            (&num_str, TokenClass::Number),
        ]));
    }

    if rows.is_empty() {
        return (Section::empty(), deferred_dependencies);
    }
    let mut lines = Vec::with_capacity(rows.len() + 2);
    lines.push(heading(&format!("depends on · {}", rows.len())));
    lines.extend(rows);
    if more > 0 {
        push_more(&mut lines, &mut targets, more);
    }
    (Section { lines, targets }, deferred_dependencies)
}

struct DepJump {
    dest_line: usize,
    def_offset: usize,
    def_end_offset: Option<usize>,
    external: bool,
}

fn dependency_jump(
    doc: &Document,
    dep: &Dependency,
    lookup_defs: Option<&HashMap<usize, Vec<DefTarget>>>,
) -> DepJump {
    if let Some(def_map) = lookup_defs
        && let Some(defs) = def_map.get(&dep.use_offset)
    {
        if let Some(in_blob) = defs.iter().find(|t| t.blob_offset.is_some())
            && let Some(blob_offset) = in_blob.blob_offset
        {
            return match enclosing_node(doc, blob_offset) {
                Some(n) => DepJump {
                    dest_line: n.start_line,
                    def_offset: n.start_offset,
                    def_end_offset: Some(n.end_offset),
                    external: false,
                },
                None => DepJump {
                    dest_line: in_blob.line,
                    def_offset: blob_offset,
                    def_end_offset: None,
                    external: false,
                },
            };
        }
        if defs
            .iter()
            .any(|t| t.file_path.as_deref().is_some_and(|p| !p.is_empty()))
        {
            return DepJump {
                dest_line: dep.line,
                def_offset: dep.start_offset,
                def_end_offset: None,
                external: true,
            };
        }
    }
    DepJump {
        dest_line: dep.line,
        def_offset: dep.start_offset,
        def_end_offset: None,
        external: false,
    }
}

fn external_section(
    lookup_defs: Option<&HashMap<usize, Vec<DefTarget>>>,
    ident_uses: &[IdentUse],
    expanded: bool,
) -> Section {
    let Some(def_map) = lookup_defs else {
        return Section::empty();
    };
    let mut rows: Vec<Line> = Vec::new();
    let mut targets: Vec<TargetRel> = Vec::new();
    let mut seen_targets: HashSet<String> = HashSet::new();
    let mut more = 0usize;

    for u in ident_uses {
        let Some(defs) = def_map.get(&u.use_offset) else {
            continue;
        };
        if defs.iter().any(|t| t.blob_offset.is_some()) {
            continue;
        }
        let Some(ext) = defs
            .iter()
            .find(|t| t.file_path.as_deref().is_some_and(|p| !p.is_empty()))
        else {
            continue;
        };
        let file_path = ext.file_path.as_deref().unwrap_or("");
        let loc_key = match ext.file_offset {
            Some(off) => off.to_string(),
            None => format!("line:{}:col:{}", ext.line, ext.col.unwrap_or(0)),
        };
        let target_key = format!("{}\0{file_path}\0{loc_key}", u.name);
        if !seen_targets.insert(target_key) {
            continue;
        }
        if !expanded && rows.len() >= MAX_EXTERNAL {
            more += 1;
            continue;
        }
        targets.push(TargetRel {
            rel_line: rows.len() + 1,
            dest_line: ext.line,
            dest_col: ext.col.unwrap_or(0),
            def_offset: None,
            def_end_offset: None,
            file_path: Some(file_path.to_owned()),
            expand: false,
        });
        let display = u.display_name.as_deref().unwrap_or(&u.name);
        let base = file_path
            .rsplit(['/', '\\'])
            .find(|s| !s.is_empty())
            .unwrap_or(file_path);
        let line_suffix = format!(":{}", ext.line + 1);
        rows.push(row(&[
            ("  ", TokenClass::Plain),
            (display, TokenClass::CallName),
            ("  ", TokenClass::Comment),
            (base, TokenClass::TypeName),
            (&line_suffix, TokenClass::Number),
        ]));
    }

    if rows.is_empty() {
        return Section::empty();
    }
    let mut lines = Vec::with_capacity(rows.len() + 2);
    lines.push(heading(&format!("defined elsewhere · {}", rows.len())));
    lines.extend(rows);
    if more > 0 {
        push_more(&mut lines, &mut targets, more);
    }
    Section { lines, targets }
}

fn deferred_definitions_section(count: usize, possible_dependencies: usize) -> Section {
    if count == 0 {
        return Section::empty();
    }
    let possible = if possible_dependencies == 0 {
        String::new()
    } else {
        format!(
            " · {possible_dependencies} possible {}",
            if possible_dependencies == 1 {
                "dependency"
            } else {
                "dependencies"
            }
        )
    };
    let detail = format!(
        "{count} remaining use{}{possible}",
        if count == 1 { "" } else { "s" }
    );
    Section {
        lines: vec![
            heading("definition lookup"),
            row(&[
                ("  … inspect ", TokenClass::Comment),
                (&detail, TokenClass::Comment),
            ]),
        ],
        targets: vec![TargetRel {
            rel_line: 1,
            dest_line: 0,
            dest_col: 0,
            def_offset: None,
            def_end_offset: None,
            file_path: None,
            expand: true,
        }],
    }
}

fn enclosing_node<'a>(doc: &'a Document, offset: usize) -> Option<&'a StructureNode> {
    let mut best: Option<&'a StructureNode> = None;
    for n in &doc.flat_structure {
        if matches!(n.kind, StructureKind::Node | StructureKind::Comment) {
            continue;
        }
        if offset >= n.start_offset && offset < n.end_offset {
            let span = n.end_offset - n.start_offset;
            if best.is_none_or(|b| span < b.end_offset - b.start_offset) {
                best = Some(n);
            }
        }
    }
    best
}

type OwnedPart = (String, TokenClass);

fn schema_section(label: &str, schema: &SchemaMeta) -> Vec<Line> {
    let inline = inline_schema_parts(schema);
    let mut candidate = Vec::with_capacity(inline.len() + 1);
    candidate.push((format!("{label}  "), TokenClass::Comment));
    candidate.extend(inline);
    if parts_len(&candidate) <= INLINE_MAX {
        return vec![row_owned(&candidate)];
    }
    let mut out = vec![heading(label)];
    out.extend(schema_multiline(schema, 1));
    out
}

fn inline_schema_parts(schema: &SchemaMeta) -> Vec<OwnedPart> {
    if schema.fields.is_empty() && schema.root_type != "object" {
        return vec![(schema.root_type.clone(), TokenClass::TypeKeyword)];
    }
    object_inline_parts(&schema.fields)
}

fn object_inline_parts(fields: &[SchemaField]) -> Vec<OwnedPart> {
    if fields.is_empty() {
        return vec![("{}".to_owned(), TokenClass::Bracket)];
    }
    let mut parts = vec![("{ ".to_owned(), TokenClass::Bracket)];
    for (i, f) in fields.iter().enumerate() {
        if i > 0 {
            parts.push(("; ".to_owned(), TokenClass::Punctuation));
        }
        parts.push((f.name.clone(), TokenClass::SchemaKey));
        if !f.required {
            parts.push(("?".to_owned(), TokenClass::Comment));
        }
        parts.push((": ".to_owned(), TokenClass::Punctuation));
        parts.extend(field_type_inline_parts(f));
    }
    parts.push((" }".to_owned(), TokenClass::Bracket));
    parts
}

fn field_type_inline_parts(field: &SchemaField) -> Vec<OwnedPart> {
    if !field.fields.is_empty() {
        let mut inner = object_inline_parts(&field.fields);
        if field.ty.ends_with("[]") {
            inner.push(("[]".to_owned(), TokenClass::Operator));
        }
        return inner;
    }
    vec![(field.ty.clone(), TokenClass::TypeKeyword)]
}

fn parts_len(parts: &[OwnedPart]) -> usize {
    parts.iter().map(|(t, _)| shown_cells(t).len()).sum()
}

fn schema_multiline(schema: &SchemaMeta, indent: usize) -> Vec<Line> {
    if schema.fields.is_empty() && schema.root_type != "object" {
        let p = pad(indent);
        return vec![row(&[
            (&p, TokenClass::Plain),
            (&schema.root_type, TokenClass::TypeKeyword),
        ])];
    }
    object_multiline(&schema.fields, indent)
}

fn object_multiline(fields: &[SchemaField], indent: usize) -> Vec<Line> {
    let p = pad(indent);
    let mut lines = vec![row(&[(&p, TokenClass::Plain), ("{", TokenClass::Bracket)])];
    for f in fields {
        lines.extend(field_multiline(f, indent + 1));
    }
    lines.push(row(&[(&p, TokenClass::Plain), ("}", TokenClass::Bracket)]));
    lines
}

fn field_multiline(field: &SchemaField, indent: usize) -> Vec<Line> {
    let mut head: Vec<OwnedPart> = vec![
        (pad(indent), TokenClass::Plain),
        (field.name.clone(), TokenClass::SchemaKey),
    ];
    if !field.required {
        head.push(("?".to_owned(), TokenClass::Comment));
    }
    head.push((": ".to_owned(), TokenClass::Punctuation));

    if !field.fields.is_empty() {
        let inline = field_type_inline_parts(field);
        let mut combined = head.clone();
        combined.extend(inline);
        if parts_len(&combined) <= INLINE_MAX {
            return vec![row_owned(&combined)];
        }
        let mut open_parts = head;
        open_parts.push(("{".to_owned(), TokenClass::Bracket));
        let mut out = vec![row_owned(&open_parts)];
        for child in &field.fields {
            out.extend(field_multiline(child, indent + 1));
        }
        let p = pad(indent);
        let closer = if field.ty.ends_with("[]") { "}[]" } else { "}" };
        out.push(row(&[(&p, TokenClass::Plain), (closer, TokenClass::Bracket)]));
        return out;
    }

    head.push((field.ty.clone(), TokenClass::TypeKeyword));
    vec![row_owned(&head)]
}

fn pad(indent: usize) -> String {
    "  ".repeat(indent)
}

fn blank_line() -> Line {
    Line::default()
}

fn row(parts: &[(&str, TokenClass)]) -> Line {
    let mut col = 0usize;
    let mut text = String::new();
    let mut spans = Vec::new();
    for &(t, cls) in parts {
        if t.is_empty() {
            continue;
        }
        spans.push(Span::simple(col, t, cls));
        col += cp_len(t);
        text.push_str(t);
    }
    Line::with_spans(text, spans)
}

fn row_owned(parts: &[OwnedPart]) -> Line {
    let borrowed: Vec<(&str, TokenClass)> = parts.iter().map(|(s, c)| (s.as_str(), *c)).collect();
    row(&borrowed)
}

fn heading(text: &str) -> Line {
    let upper = text.to_uppercase();
    row(&[(&upper, TokenClass::SectionHeader)])
}

fn crumb_label(node: &StructureNode) -> String {
    if node.kind == StructureKind::Section {
        let base = node
            .label
            .strip_prefix('▸')
            .map_or(node.label.as_str(), str::trim_start);
        let tail = base.rsplit('/').next().unwrap_or(base);
        return if tail.is_empty() {
            base.to_owned()
        } else {
            tail.to_owned()
        };
    }
    node.label.clone()
}

fn trim_context(text: &str) -> String {
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    truncate(&collapsed, INLINE_MAX, true)
}

fn glyph(kind: StructureKind) -> &'static str {
    match kind {
        StructureKind::Section => "▸",
        StructureKind::Closure => "λ",
        StructureKind::Schema => "▦",
        StructureKind::Function | StructureKind::Method => "ƒ",
        StructureKind::Interface | StructureKind::TypeAlias | StructureKind::Class => "𝑻",
        StructureKind::Import => "⇤",
        StructureKind::Return => "⏎",
        StructureKind::Control => "⎇",
        StructureKind::Hunk => "±",
        _ => "·",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use crate::model::{Definition, TypeForm, TypeMember};

    struct FakeSemantics<F: Fn(usize) -> Vec<DefTarget> + Send + Sync> {
        ty: Option<String>,
        defs: F,
    }

    impl<F: Fn(usize) -> Vec<DefTarget> + Send + Sync> Semantics for FakeSemantics<F> {
        fn type_at(&self, _offset: usize) -> Option<String> {
            self.ty.clone()
        }

        fn definition_of(&self, offset: usize) -> Vec<DefTarget> {
            (self.defs)(offset)
        }

        fn file_lines(&self, _file_path: &str) -> Option<Vec<Line>> {
            None
        }
    }

    #[test]
    fn card_title_merges_breadcrumb_and_details() {
        let sec = StructureNode {
            kind: StructureKind::Section,
            label: "▸ pkg/src/app.ts".to_owned(),
            name: None,
            name_offset: None,
            start_line: 0,
            end_line: 3,
            start_col: 0,
            end_col: 10,
            start_offset: 0,
            end_offset: 50,
            depth: 0,
            children: Vec::new(),
            meta: None,
            ast_kinds: Vec::new(),
        };
        let merged = StructureNode {
            kind: StructureKind::Node,
            label: "B".to_owned(),
            name: None,
            name_offset: None,
            start_line: 1,
            end_line: 1,
            start_col: 10,
            end_col: 11,
            start_offset: 20,
            end_offset: 21,
            depth: 1,
            children: Vec::new(),
            meta: None,
            ast_kinds: vec!["TypeReference".to_owned(), "Identifier".to_owned()],
        };
        let doc = Document {
            text: Arc::from("// app.ts\nconst x = a as B;\n"),
            lines: vec![
                Line::plain("// app.ts"),
                Line::plain("const x = a as B;"),
            ],
            structure: vec![sec.clone()],
            flat_structure: vec![sec, merged.clone()],
            definitions: HashMap::new(),
        };
        let card = build_peek_card(&doc, &merged, None, false);
        assert_eq!(card.title, "TypeReference + Identifier  B");
        let text: String = card
            .info
            .iter()
            .map(|l| l.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("merges  TypeReference · Identifier"));
        assert!(text.contains("path  app.ts"));
        assert_eq!(card.source, vec![Line::plain("const x = a as B;")]);
    }

    #[test]
    fn card_schema_inline_and_multiline_and_type_details() {
        let narrow_schema = SchemaMeta {
            root_type: "object".to_owned(),
            required: vec!["token".to_owned()],
            fields: vec![
                SchemaField {
                    name: "token".to_owned(),
                    ty: "string".to_owned(),
                    required: true,
                    fields: Vec::new(),
                },
                SchemaField {
                    name: "pending".to_owned(),
                    ty: "boolean".to_owned(),
                    required: false,
                    fields: Vec::new(),
                },
            ],
        };
        let inline_lines = schema_section("schema", &narrow_schema);
        assert_eq!(inline_lines.len(), 1);
        assert_eq!(
            inline_lines[0].text,
            "schema  { token: string; pending?: boolean }"
        );

        let wide_key = "漢".repeat(20);
        let wide_schema = SchemaMeta {
            root_type: "object".to_owned(),
            required: vec![wide_key.clone()],
            fields: vec![SchemaField {
                name: wide_key.clone(),
                ty: "object[]".to_owned(),
                required: true,
                fields: vec![SchemaField {
                    name: "value".to_owned(),
                    ty: "string".to_owned(),
                    required: true,
                    fields: Vec::new(),
                }],
            }],
        };
        let multi = schema_section("schema", &wide_schema);
        let multi_text: Vec<&str> = multi.iter().map(|l| l.text.as_str()).collect();
        assert_eq!(multi_text[0], "SCHEMA");
        assert!(multi_text.contains(&format!("    {wide_key}: {{").as_str()));
        assert!(multi_text.contains(&"      value: string"));
        assert!(multi_text.contains(&"    }[]"));

        let iface = StructureNode {
            kind: StructureKind::Interface,
            label: "interface Bar".to_owned(),
            name: Some("Bar".to_owned()),
            name_offset: Some(10),
            start_line: 0,
            end_line: 0,
            start_col: 0,
            end_col: 20,
            start_offset: 0,
            end_offset: 20,
            depth: 0,
            children: Vec::new(),
            meta: Some(Arc::new(NodeMeta::Type {
                form: TypeForm::Interface,
                members: vec![TypeMember {
                    name: "x".to_owned(),
                    ty: "number".to_owned(),
                    optional: true,
                }],
                alias_text: None,
            })),
            ast_kinds: Vec::new(),
        };
        let doc = Document::plain("interface Bar { x?: number }");
        let card = build_peek_card(&doc, &iface, None, false);
        let text: Vec<&str> = card.info.iter().map(|l| l.text.as_str()).collect();
        assert!(text.contains(&"INTERFACE · 1 MEMBERS"));
        assert!(text.contains(&"  x?: number"));
    }

    #[test]
    fn card_outline_uses_deps_external_and_deferred_expansion() {
        let mut lines = Vec::new();
        let mut text = String::new();
        let mut definitions = HashMap::new();
        lines.push(Line::with_spans(
            "const target = 1;",
            vec![
                Span::simple(0, "const ", TokenClass::StorageKeyword),
                Span::simple(6, "target", TokenClass::Binding),
                Span::simple(12, " = 1;", TokenClass::Plain),
            ],
        ));
        text.push_str("const target = 1;\n");
        definitions.insert(
            "target".to_owned(),
            vec![Definition {
                name: "target".to_owned(),
                kind: StructureKind::Variable,
                start_line: 0,
                end_line: 0,
                start_offset: 0,
                end_offset: 17,
            }],
        );

        let fn_start = text.len();
        let mut use_spans = Vec::new();
        let mut line_str = String::from("function f() { return target");
        use_spans.push(Span::simple(0, "function ", TokenClass::Keyword));
        use_spans.push(Span::simple(9, "f", TokenClass::FunctionName));
        use_spans.push(Span::simple(10, "() { return ", TokenClass::Plain));
        use_spans.push(Span::simple(22, "target", TokenClass::Identifier));
        let mut col = cp_len(&line_str);
        for i in 0..41 {
            let piece = format!(" + ext{i}");
            use_spans.push(Span::simple(col, " + ", TokenClass::Operator));
            col += 3;
            let ident = format!("ext{i}");
            use_spans.push(Span::simple(col, ident.clone(), TokenClass::Identifier));
            col += cp_len(&ident);
            line_str.push_str(&piece);
        }
        line_str.push_str("; }");
        use_spans.push(Span::simple(col, "; }", TokenClass::Plain));
        text.push_str(&line_str);
        lines.push(Line::with_spans(&line_str, use_spans));

        let target_node = StructureNode {
            kind: StructureKind::Variable,
            label: "target = 1".to_owned(),
            name: Some("target".to_owned()),
            name_offset: Some(6),
            start_line: 0,
            end_line: 0,
            start_col: 0,
            end_col: 17,
            start_offset: 0,
            end_offset: 17,
            depth: 0,
            children: Vec::new(),
            meta: Some(Arc::new(NodeMeta::Variable {
                binds_to: "1".to_owned(),
                type_text: Some("number".to_owned()),
            })),
            ast_kinds: Vec::new(),
        };

        let mut children = Vec::new();
        for i in 0..16 {
            children.push(StructureNode {
                kind: StructureKind::Interface,
                label: format!("Child{i}"),
                name: None,
                name_offset: None,
                start_line: 1,
                end_line: 1,
                start_col: 0,
                end_col: 5,
                start_offset: fn_start + i,
                end_offset: fn_start + i + 1,
                depth: 1,
                children: Vec::new(),
                meta: None,
                ast_kinds: Vec::new(),
            });
        }

        let fn_node = StructureNode {
            kind: StructureKind::Function,
            label: "ƒ f".to_owned(),
            name: Some("f".to_owned()),
            name_offset: Some(fn_start + 9),
            start_line: 1,
            end_line: 1,
            start_col: 0,
            end_col: cp_len(&line_str),
            start_offset: fn_start,
            end_offset: text.len(),
            depth: 0,
            children,
            meta: Some(Arc::new(NodeMeta::Closure {
                params: Vec::new(),
                returns: vec!["ok".to_owned()],
                signature: Some("() -> number".to_owned()),
            })),
            ast_kinds: Vec::new(),
        };

        let doc = Document {
            text: Arc::from(text),
            lines,
            structure: vec![target_node.clone(), fn_node.clone()],
            flat_structure: vec![target_node.clone(), fn_node.clone()],
            definitions,
        };

        let target_card = build_peek_card(&doc, &target_node, None, false);
        let target_info = target_card
            .info
            .iter()
            .map(|l| l.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(target_info.contains("type  number"));
        assert!(target_info.contains("binds to  1"));
        assert!(target_info.contains("USES · 1"));

        let calls = AtomicUsize::new(0);
        let sem = FakeSemantics {
            ty: None,
            defs: |off| {
                calls.fetch_add(1, Ordering::Relaxed);
                if off == fn_start + 22 {
                    vec![DefTarget {
                        name: "target".to_owned(),
                        blob_offset: Some(6),
                        file_path: None,
                        file_offset: None,
                        line: 0,
                        col: Some(0),
                        preview: "const target = 1;".to_owned(),
                    }]
                } else {
                    vec![DefTarget {
                        name: "ext".to_owned(),
                        blob_offset: None,
                        file_path: Some("/work/external.ts".to_owned()),
                        file_offset: Some(off),
                        line: 9,
                        col: Some(0),
                        preview: "export const ext = 1;".to_owned(),
                    }]
                }
            },
        };

        let collapsed = build_peek_card(&doc, &fn_node, Some(&sem), false);
        assert_eq!(calls.load(Ordering::Relaxed), 40);
        let collapsed_text = collapsed
            .info
            .iter()
            .map(|l| l.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(collapsed_text.contains("OUTLINE · 16"));
        assert!(collapsed_text.contains("2 more"));
        assert!(collapsed_text.contains("DEPENDS ON · 1"));
        assert!(collapsed_text.contains("DEFINED ELSEWHERE · 8"));
        assert!(collapsed_text.contains("31 more"));
        assert!(collapsed_text.contains("2 remaining uses"));
        assert!(collapsed.targets.iter().any(|t| t.expand));

        for line in &collapsed.info {
            let mut c = 0usize;
            for s in &line.spans {
                assert_eq!(s.col, c);
                c += cp_len(&s.text);
            }
            let joined: String = line.spans.iter().map(|s| s.text.as_str()).collect();
            assert_eq!(joined, line.text);
        }

        let expanded = build_peek_card(&doc, &fn_node, Some(&sem), true);
        assert!(!expanded.targets.iter().any(|t| t.expand));
    }

    #[test]
    fn card_external_rpc_caps_collapsed_lookups_at_eight_and_expands_all_uses() {
        struct ExternalRpcSemantics<F: Fn(usize) -> Vec<DefTarget> + Send + Sync> {
            defs: F,
        }

        impl<F: Fn(usize) -> Vec<DefTarget> + Send + Sync> Semantics for ExternalRpcSemantics<F> {
            fn type_at(&self, _offset: usize) -> Option<String> {
                None
            }

            fn definition_of(&self, offset: usize) -> Vec<DefTarget> {
                (self.defs)(offset)
            }

            fn file_lines(&self, _file_path: &str) -> Option<Vec<Line>> {
                None
            }

            fn is_external_rpc(&self) -> bool {
                true
            }
        }

        let mut spans = vec![
            Span::simple(0, "fn ", TokenClass::Keyword),
            Span::simple(3, "work", TokenClass::FunctionName),
            Span::simple(7, "() { ", TokenClass::Plain),
        ];
        let mut line_str = String::from("fn work() { ");
        let mut col = cp_len(&line_str);
        for i in 0..12 {
            if i > 0 {
                spans.push(Span::simple(col, " + ", TokenClass::Operator));
                col += 3;
                line_str.push_str(" + ");
            }
            let ident = format!("rpc{i}");
            spans.push(Span::simple(col, ident.clone(), TokenClass::Identifier));
            col += cp_len(&ident);
            line_str.push_str(&ident);
        }
        spans.push(Span::simple(col, " }", TokenClass::Plain));
        line_str.push_str(" }");

        let fn_node = StructureNode {
            kind: StructureKind::Function,
            label: "ƒ work".to_owned(),
            name: Some("work".to_owned()),
            name_offset: Some(3),
            start_line: 0,
            end_line: 0,
            start_col: 0,
            end_col: cp_len(&line_str),
            start_offset: 0,
            end_offset: line_str.len(),
            depth: 0,
            children: Vec::new(),
            meta: None,
            ast_kinds: Vec::new(),
        };
        let doc = Document {
            text: Arc::from(line_str.as_str()),
            lines: vec![Line::with_spans(&line_str, spans)],
            structure: vec![fn_node.clone()],
            flat_structure: vec![fn_node.clone()],
            definitions: HashMap::new(),
        };

        let calls = AtomicUsize::new(0);
        let rpc_sem = ExternalRpcSemantics {
            defs: |off| {
                calls.fetch_add(1, Ordering::Relaxed);
                vec![DefTarget {
                    name: format!("rpc_{off}"),
                    blob_offset: None,
                    file_path: Some(format!("/work/mod_{off}.rs")),
                    file_offset: Some(off),
                    line: 3,
                    col: Some(0),
                    preview: "pub fn rpc() {}".to_owned(),
                }]
            },
        };

        let collapsed = build_peek_card(&doc, &fn_node, Some(&rpc_sem), false);
        assert_eq!(calls.load(Ordering::Relaxed), 8);
        let collapsed_text = collapsed
            .info
            .iter()
            .map(|l| l.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(collapsed_text.contains("DEFINED ELSEWHERE · 8"));
        assert!(collapsed_text.contains("4 remaining uses"));
        assert!(collapsed.targets.iter().any(|t| t.expand));

        calls.store(0, Ordering::Relaxed);
        let expanded = build_peek_card(&doc, &fn_node, Some(&rpc_sem), true);
        assert_eq!(calls.load(Ordering::Relaxed), 12);
        let expanded_text = expanded
            .info
            .iter()
            .map(|l| l.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(expanded_text.contains("DEFINED ELSEWHERE · 12"));
        assert!(!expanded_text.contains("remaining use"));
        assert!(!expanded.targets.iter().any(|t| t.expand));
    }
}
