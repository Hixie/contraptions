use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use oxc_allocator::Allocator;
use oxc_ast::ast::*;
use oxc_ast::{AstKind, Comment};
use oxc_parser::config::TokensParserConfig;
use oxc_parser::{Kind, ParseOptions, Parser, Token};
use oxc_span::{GetSpan, SourceType, Span as OxcSpan};

use crate::lines::{CodePointColumns, compute_line_starts, line_index_of};
use crate::model::{
    Definition, Document, Line, NodeMeta, SchemaField, SchemaMeta, Span, StructureKind,
    StructureNode, TokenClass, TypeForm, TypeMember, flatten_structure,
};

pub const DEFAULT_FILE_NAME: &str = "source.tsx";

/// Select the `SourceType` matching `file_name`.
/// `.ts`, `.mts`, and `.cts` disable JSX so `<T>(x: T) => x` parses unambiguously;
/// `.tsx`, JavaScript/JSX files, and unnamed transformed buffers enable TSX.
pub fn source_type_for(file_name: Option<&str>) -> SourceType {
    let name = file_name.unwrap_or(DEFAULT_FILE_NAME);
    let lower = name.to_ascii_lowercase();
    if lower.ends_with(".tsx") {
        SourceType::tsx()
    } else if lower.ends_with(".mts") {
        SourceType::ts().with_module(true)
    } else if lower.ends_with(".cts") {
        SourceType::ts().with_commonjs(true)
    } else if lower.ends_with(".ts") {
        SourceType::ts()
    } else {
        SourceType::tsx()
    }
}

pub fn parse_options() -> ParseOptions {
    ParseOptions {
        allow_return_outside_function: true,
        preserve_parens: true,
        ..ParseOptions::default()
    }
}

/// Parse `text` into a full `Document` with syntax spans, structure tree, comments, and definitions.
pub fn parse_document(text: &str, file_name: Option<&str>) -> Document {
    let allocator = Allocator::default();
    let primary_st = source_type_for(file_name);
    let mut parsed = Parser::new(&allocator, text, primary_st)
        .with_options(parse_options())
        .with_config(TokensParserConfig)
        .parse();

    let allocator_fallback;
    if parsed.fatal_error && primary_st.is_jsx() {
        allocator_fallback = Allocator::default();
        let retry = Parser::new(&allocator_fallback, text, primary_st.with_jsx(false))
            .with_options(parse_options())
            .with_config(TokensParserConfig)
            .parse();
        if !retry.fatal_error {
            return build_parsed_document(text, &retry.program, &retry.tokens);
        }
    }

    if parsed.fatal_error {
        return Document::plain(text);
    }

    // Ensure `parsed` lives through `build_parsed_document`.
    let _ = &mut parsed.diagnostics;
    build_parsed_document(text, &parsed.program, &parsed.tokens)
}

/// Highlight `text` into colored `Line`s without constructing the navigation structure tree.
pub fn highlight_document(text: &str, file_name: Option<&str>) -> Vec<Line> {
    let allocator = Allocator::default();
    let primary_st = source_type_for(file_name);
    let parsed = Parser::new(&allocator, text, primary_st)
        .with_options(parse_options())
        .with_config(TokensParserConfig)
        .parse();

    let allocator_fallback;
    if parsed.fatal_error && primary_st.is_jsx() {
        allocator_fallback = Allocator::default();
        let retry = Parser::new(&allocator_fallback, text, primary_st.with_jsx(false))
            .with_options(parse_options())
            .with_config(TokensParserConfig)
            .parse();
        if !retry.fatal_error {
            let flat = FlatAst::build(text, &retry.program);
            let line_starts = compute_line_starts(text);
            return highlight_from_tokens(text, &line_starts, &retry.tokens, &flat);
        }
    }

    if parsed.fatal_error {
        return Document::plain(text).lines;
    }

    let flat = FlatAst::build(text, &parsed.program);
    let line_starts = compute_line_starts(text);
    highlight_from_tokens(text, &line_starts, &parsed.tokens, &flat)
}

/// Re-highlight a single-line edit locally when the change stays strictly inside an unescaped
/// single- or double-quoted string literal, preserving surrounding token colors and bracket depths.
pub fn highlight_line_edit_locally(before: &Line, after: &str) -> Option<Line> {
    let old_text = before.text.as_str();
    if old_text == after {
        return Some(before.clone());
    }
    let old_bytes = old_text.as_bytes();
    let new_bytes = after.as_bytes();
    let min_len = old_bytes.len().min(new_bytes.len());

    let mut prefix = 0usize;
    while prefix < min_len && old_bytes[prefix] == new_bytes[prefix] {
        prefix += 1;
    }
    while prefix > 0 && (!old_text.is_char_boundary(prefix) || !after.is_char_boundary(prefix)) {
        prefix -= 1;
    }

    let mut suffix = 0usize;
    while suffix < min_len - prefix
        && old_bytes[old_bytes.len() - 1 - suffix] == new_bytes[new_bytes.len() - 1 - suffix]
    {
        suffix += 1;
    }
    while suffix > 0
        && (!old_text.is_char_boundary(old_bytes.len() - suffix)
            || !after.is_char_boundary(new_bytes.len() - suffix))
    {
        suffix -= 1;
    }

    let old_end = old_bytes.len() - suffix;
    let new_end = new_bytes.len() - suffix;

    let mut span_start = 0usize;
    for (span_index, span) in before.spans.iter().enumerate() {
        let span_end = span_start + span.text.len();
        if span.cls == TokenClass::String {
            let s_bytes = span.text.as_bytes();
            let quote = s_bytes.first().copied();
            let quoted = matches!(quote, Some(b'\'' | b'"'))
                && s_bytes.len() >= 2
                && s_bytes.last().copied() == quote;
            if quoted {
                let quote_char = char::from(quote.unwrap());
                let content = &span.text[1..span.text.len() - 1];
                let content_start = span_start + 1;
                let content_end = span_end - 1;
                if !content.contains('\\')
                    && prefix >= content_start
                    && old_end <= content_end
                    && prefix <= old_end
                {
                    let inserted = &after[prefix..new_end];
                    if inserted.contains('\\')
                        || inserted.contains(quote_char)
                        || inserted
                            .chars()
                            .any(|c| matches!(c, '\r' | '\n' | '\u{2028}' | '\u{2029}'))
                    {
                        return None;
                    }
                    let rel_start = prefix - span_start;
                    let rel_end = old_end - span_start;
                    let mut new_span_text =
                        String::with_capacity(rel_start + inserted.len() + span.text.len() - rel_end);
                    new_span_text.push_str(&span.text[..rel_start]);
                    new_span_text.push_str(inserted);
                    new_span_text.push_str(&span.text[rel_end..]);

                    let old_cols = span.text.chars().count();
                    let new_cols = new_span_text.chars().count();

                    let mut new_spans = Vec::with_capacity(before.spans.len());
                    for (idx, current) in before.spans.iter().enumerate() {
                        if idx == span_index {
                            let mut updated = current.clone();
                            if updated.exact_definition_name().is_some() {
                                let inner = &new_span_text[1..new_span_text.len() - 1];
                                updated.set_exact_definition_name(Some(inner.to_owned()));
                                updated.set_exact_definition_display_name(Some(
                                    quoted_definition_display_name(inner),
                                ));
                            }
                            updated.text = new_span_text.clone();
                            new_spans.push(updated);
                        } else if idx > span_index {
                            let mut shifted = current.clone();
                            shifted.col = (shifted.col + new_cols).saturating_sub(old_cols);
                            new_spans.push(shifted);
                        } else {
                            new_spans.push(current.clone());
                        }
                    }

                    let mut out = before.clone();
                    out.text = after.to_owned();
                    out.spans = new_spans;
                    return Some(out);
                }
            }
        }
        span_start = span_end;
    }
    None
}

fn build_parsed_document<'a>(
    text: &'a str,
    program: &'a Program<'a>,
    tokens: &[Token],
) -> Document {
    let line_starts = compute_line_starts(text);
    let flat = FlatAst::build(text, program);
    let lines = highlight_from_tokens(text, &line_starts, tokens, &flat);

    let columns = CodePointColumns::new(text, line_starts.clone());
    let mut definitions: HashMap<String, Vec<Definition>> = HashMap::new();
    let mut structure = build_structure_tree(text, &flat, &line_starts, &columns, &mut definitions);

    insert_comments(
        &mut structure,
        &program.comments,
        text,
        &line_starts,
        &columns,
    );
    let flat_structure = flatten_structure(&structure);

    Document {
        text: Arc::from(text),
        lines,
        structure,
        flat_structure,
        definitions,
    }
}

// ============================================================================
// Iterative Flattened AST Index
// ============================================================================

struct FlatNode<'a> {
    kind: AstKind<'a>,
    span: OxcSpan,
    parent: Option<usize>,
    children: Vec<usize>,
}

struct FlatAst<'a> {
    nodes: Vec<FlatNode<'a>>,
    schema_set: HashSet<(u32, u32)>,
    ident_by_span: HashMap<(u32, u32), usize>,
    call_targets: HashMap<(u32, u32), (String, String)>,
}

impl<'a> FlatAst<'a> {
    fn build(text: &'a str, program: &'a Program<'a>) -> Self {
        let mut nodes = Vec::new();
        nodes.push(FlatNode {
            kind: AstKind::Program(program),
            span: program.span,
            parent: None,
            children: Vec::new(),
        });

        let mut root_kids = Vec::new();
        push_direct_children(AstKind::Program(program), &mut root_kids);

        let mut stack: Vec<(usize, AstKind<'a>)> = Vec::with_capacity(root_kids.len());
        for kid in root_kids.into_iter().rev() {
            stack.push((0, kid));
        }

        while let Some((parent_idx, kind)) = stack.pop() {
            let idx = nodes.len();
            nodes[parent_idx].children.push(idx);
            let span = kind.span();
            nodes.push(FlatNode {
                kind,
                span,
                parent: Some(parent_idx),
                children: Vec::new(),
            });

            let mut kids = Vec::new();
            push_direct_children(kind, &mut kids);
            for kid in kids.into_iter().rev() {
                stack.push((idx, kid));
            }
        }

        let mut schema_set = HashSet::new();
        let mut ident_by_span = HashMap::new();
        let mut call_targets = HashMap::new();

        for (idx, node) in nodes.iter().enumerate() {
            match node.kind {
                AstKind::TSSatisfiesExpression(sat) => {
                    let ty_span = sat.type_annotation.span();
                    let ty_text = slice_span(text, ty_span);
                    if ty_text.contains("Schema")
                        && let Some(obj) = unwrap_to_object(&sat.expression)
                    {
                        schema_set.insert((obj.span.start, obj.span.end));
                    }
                }
                AstKind::BindingIdentifier(_)
                | AstKind::IdentifierReference(_)
                | AstKind::IdentifierName(_)
                | AstKind::LabelIdentifier(_)
                | AstKind::PrivateIdentifier(_)
                | AstKind::JSXIdentifier(_)
                | AstKind::TSIndexSignatureName(_) => {
                    ident_by_span
                        .entry((node.span.start, node.span.end))
                        .or_insert(idx);
                }
                AstKind::StaticMemberExpression(mem) => {
                    if is_callee_of_call(idx, &nodes) {
                        let name = mem.property.name.as_str().to_owned();
                        call_targets.insert(
                            (mem.property.span.start, mem.property.span.end),
                            (name.clone(), name),
                        );
                    }
                }
                AstKind::PrivateFieldExpression(mem) => {
                    if is_callee_of_call(idx, &nodes) {
                        let name = format!("#{}", mem.field.name.as_str());
                        call_targets.insert(
                            (mem.field.span.start, mem.field.span.end),
                            (name.clone(), name),
                        );
                    }
                }
                AstKind::ComputedMemberExpression(mem) => {
                    if is_callee_of_call(idx, &nodes)
                        && let Some((tok_span, name, display)) =
                            computed_call_target(&mem.expression, text)
                    {
                        call_targets.insert((tok_span.start, tok_span.end), (name, display));
                    }
                }
                _ => {}
            }
        }

        Self {
            nodes,
            schema_set,
            ident_by_span,
            call_targets,
        }
    }

    fn find_child_by_span(&self, parent_idx: usize, span: OxcSpan) -> Option<usize> {
        self.nodes[parent_idx]
            .children
            .iter()
            .copied()
            .find(|&cid| self.nodes[cid].span == span)
    }

    fn find_descendant_by_span(&self, start_idx: usize, span: OxcSpan) -> Option<usize> {
        let mut stack = vec![start_idx];
        while let Some(idx) = stack.pop() {
            let node = &self.nodes[idx];
            if node.span == span && idx != start_idx {
                return Some(idx);
            }
            for &cid in node.children.iter().rev() {
                let cspan = self.nodes[cid].span;
                if cspan.start <= span.start && span.end <= cspan.end {
                    stack.push(cid);
                }
            }
        }
        None
    }
}

fn slice_span(text: &str, span: OxcSpan) -> &str {
    let start = (span.start as usize).min(text.len());
    let end = (span.end as usize).min(text.len()).max(start);
    &text[start..end]
}

fn unwrap_to_object<'a>(mut expr: &'a Expression<'a>) -> Option<&'a ObjectExpression<'a>> {
    loop {
        match expr {
            Expression::ParenthesizedExpression(p) => expr = &p.expression,
            Expression::TSAsExpression(p) => expr = &p.expression,
            Expression::TSSatisfiesExpression(p) => expr = &p.expression,
            Expression::ObjectExpression(obj) => return Some(obj),
            _ => return None,
        }
    }
}

fn peel_expr<'a>(mut expr: &'a Expression<'a>) -> &'a Expression<'a> {
    loop {
        match expr {
            Expression::ParenthesizedExpression(p) => expr = &p.expression,
            Expression::TSAsExpression(p) => expr = &p.expression,
            Expression::TSSatisfiesExpression(p) => expr = &p.expression,
            Expression::TSNonNullExpression(p) => expr = &p.expression,
            Expression::TSTypeAssertion(p) => expr = &p.expression,
            _ => return expr,
        }
    }
}

fn is_callee_of_call(mut expr_idx: usize, nodes: &[FlatNode<'_>]) -> bool {
    while let Some(p_idx) = nodes[expr_idx].parent {
        let expr_span = nodes[expr_idx].span;
        match nodes[p_idx].kind {
            AstKind::ParenthesizedExpression(p) if p.expression.span() == expr_span => {
                expr_idx = p_idx;
            }
            AstKind::TSAsExpression(p) if p.expression.span() == expr_span => {
                expr_idx = p_idx;
            }
            AstKind::TSSatisfiesExpression(p) if p.expression.span() == expr_span => {
                expr_idx = p_idx;
            }
            AstKind::TSNonNullExpression(p) if p.expression.span() == expr_span => {
                expr_idx = p_idx;
            }
            AstKind::TSTypeAssertion(p) if p.expression.span() == expr_span => {
                expr_idx = p_idx;
            }
            AstKind::TSInstantiationExpression(p) if p.expression.span() == expr_span => {
                expr_idx = p_idx;
            }
            AstKind::ChainExpression(_) => {
                expr_idx = p_idx;
            }
            AstKind::CallExpression(call) => {
                return call.callee.span() == expr_span;
            }
            AstKind::NewExpression(new_expr) => {
                return new_expr.callee.span() == expr_span;
            }
            _ => return false,
        }
    }
    false
}

fn computed_call_target(
    arg: &Expression<'_>,
    text: &str,
) -> Option<(OxcSpan, String, String)> {
    match arg {
        Expression::StringLiteral(s) => {
            let val = s.value.as_str().to_owned();
            let display = quoted_definition_display_name(&val);
            Some((s.span, val, display))
        }
        Expression::TemplateLiteral(t) if t.expressions.is_empty() && t.quasis.len() == 1 => {
            let q = &t.quasis[0];
            let val = q
                .value
                .cooked
                .as_deref()
                .unwrap_or(q.value.raw.as_str())
                .to_owned();
            let display = quoted_definition_display_name(&val);
            Some((t.span, val, display))
        }
        Expression::NumericLiteral(n) => {
            let num_text = numeric_literal_text(n, text);
            Some((n.span, num_text.clone(), num_text))
        }
        Expression::UnaryExpression(u)
            if matches!(
                u.operator,
                UnaryOperator::UnaryPlus | UnaryOperator::UnaryNegation
            ) =>
        {
            if let Expression::NumericLiteral(n) = &u.argument {
                let sign = if u.operator == UnaryOperator::UnaryNegation {
                    "-"
                } else {
                    "+"
                };
                let name = format!("{sign}{}", numeric_literal_text(n, text));
                Some((n.span, name.clone(), name))
            } else {
                None
            }
        }
        _ => None,
    }
}

fn numeric_literal_text(n: &NumericLiteral<'_>, text: &str) -> String {
    if n.value.fract() == 0.0 && n.value.is_finite() && n.value.abs() < 9_007_199_254_740_991.0 {
        format!("{}", n.value as i64)
    } else {
        slice_span(text, n.span).to_owned()
    }
}

pub fn quoted_definition_display_name(value: &str) -> String {
    serde_json::to_string(value)
        .unwrap_or_else(|_| format!("\"{value}\""))
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029")
}

// ============================================================================
// Direct AST Child Enumeration (Iterative-Friendly)
// ============================================================================

fn expr_to_ast_kind<'a>(expr: &'a Expression<'a>) -> AstKind<'a> {
    match expr {
        Expression::BooleanLiteral(n) => AstKind::BooleanLiteral(n),
        Expression::NullLiteral(n) => AstKind::NullLiteral(n),
        Expression::NumericLiteral(n) => AstKind::NumericLiteral(n),
        Expression::BigIntLiteral(n) => AstKind::BigIntLiteral(n),
        Expression::RegExpLiteral(n) => AstKind::RegExpLiteral(n),
        Expression::StringLiteral(n) => AstKind::StringLiteral(n),
        Expression::TemplateLiteral(n) => AstKind::TemplateLiteral(n),
        Expression::Identifier(n) => AstKind::IdentifierReference(n),
        Expression::Super(n) => AstKind::Super(n),
        Expression::ArrayExpression(n) => AstKind::ArrayExpression(n),
        Expression::ArrowFunctionExpression(n) => AstKind::ArrowFunctionExpression(n),
        Expression::AssignmentExpression(n) => AstKind::AssignmentExpression(n),
        Expression::AwaitExpression(n) => AstKind::AwaitExpression(n),
        Expression::BinaryExpression(n) => AstKind::BinaryExpression(n),
        Expression::CallExpression(n) => AstKind::CallExpression(n),
        Expression::ChainExpression(n) => chain_element_to_ast_kind(&n.expression),
        Expression::ClassExpression(n) => AstKind::Class(n),
        Expression::ConditionalExpression(n) => AstKind::ConditionalExpression(n),
        Expression::FunctionExpression(n) => AstKind::Function(n),
        Expression::ImportExpression(n) => AstKind::ImportExpression(n),
        Expression::LogicalExpression(n) => AstKind::LogicalExpression(n),
        Expression::NewExpression(n) => AstKind::NewExpression(n),
        Expression::ObjectExpression(n) => AstKind::ObjectExpression(n),
        Expression::ParenthesizedExpression(n) => AstKind::ParenthesizedExpression(n),
        Expression::SequenceExpression(n) => AstKind::SequenceExpression(n),
        Expression::TaggedTemplateExpression(n) => AstKind::TaggedTemplateExpression(n),
        Expression::ThisExpression(n) => AstKind::ThisExpression(n),
        Expression::UnaryExpression(n) => AstKind::UnaryExpression(n),
        Expression::UpdateExpression(n) => AstKind::UpdateExpression(n),
        Expression::YieldExpression(n) => AstKind::YieldExpression(n),
        Expression::PrivateInExpression(n) => AstKind::PrivateInExpression(n),
        Expression::ImportMeta(n) => AstKind::ImportMeta(n),
        Expression::NewTarget(n) => AstKind::NewTarget(n),
        Expression::JSXElement(n) => AstKind::JSXElement(n),
        Expression::JSXFragment(n) => AstKind::JSXFragment(n),
        Expression::TSAsExpression(n) => AstKind::TSAsExpression(n),
        Expression::TSSatisfiesExpression(n) => AstKind::TSSatisfiesExpression(n),
        Expression::TSTypeAssertion(n) => AstKind::TSTypeAssertion(n),
        Expression::TSNonNullExpression(n) => AstKind::TSNonNullExpression(n),
        Expression::TSInstantiationExpression(n) => AstKind::TSInstantiationExpression(n),
        Expression::V8IntrinsicExpression(n) => AstKind::V8IntrinsicExpression(n),
        Expression::ComputedMemberExpression(n) => AstKind::ComputedMemberExpression(n),
        Expression::StaticMemberExpression(n) => AstKind::StaticMemberExpression(n),
        Expression::PrivateFieldExpression(n) => AstKind::PrivateFieldExpression(n),
    }
}

fn chain_element_to_ast_kind<'a>(el: &'a ChainElement<'a>) -> AstKind<'a> {
    match el {
        ChainElement::CallExpression(n) => AstKind::CallExpression(n),
        ChainElement::TSNonNullExpression(n) => AstKind::TSNonNullExpression(n),
        ChainElement::ComputedMemberExpression(n) => AstKind::ComputedMemberExpression(n),
        ChainElement::StaticMemberExpression(n) => AstKind::StaticMemberExpression(n),
        ChainElement::PrivateFieldExpression(n) => AstKind::PrivateFieldExpression(n),
    }
}

fn stmt_to_ast_kind<'a>(stmt: &'a Statement<'a>) -> AstKind<'a> {
    match stmt {
        Statement::BlockStatement(n) => AstKind::BlockStatement(n),
        Statement::BreakStatement(n) => AstKind::BreakStatement(n),
        Statement::ContinueStatement(n) => AstKind::ContinueStatement(n),
        Statement::DebuggerStatement(n) => AstKind::DebuggerStatement(n),
        Statement::DoWhileStatement(n) => AstKind::DoWhileStatement(n),
        Statement::EmptyStatement(n) => AstKind::EmptyStatement(n),
        Statement::ExpressionStatement(n) => AstKind::ExpressionStatement(n),
        Statement::ForInStatement(n) => AstKind::ForInStatement(n),
        Statement::ForOfStatement(n) => AstKind::ForOfStatement(n),
        Statement::ForStatement(n) => AstKind::ForStatement(n),
        Statement::IfStatement(n) => AstKind::IfStatement(n),
        Statement::LabeledStatement(n) => AstKind::LabeledStatement(n),
        Statement::ReturnStatement(n) => AstKind::ReturnStatement(n),
        Statement::SwitchStatement(n) => AstKind::SwitchStatement(n),
        Statement::ThrowStatement(n) => AstKind::ThrowStatement(n),
        Statement::TryStatement(n) => AstKind::TryStatement(n),
        Statement::WhileStatement(n) => AstKind::WhileStatement(n),
        Statement::WithStatement(n) => AstKind::WithStatement(n),
        Statement::VariableDeclaration(n) => AstKind::VariableDeclaration(n),
        Statement::FunctionDeclaration(n) => AstKind::Function(n),
        Statement::ClassDeclaration(n) => AstKind::Class(n),
        Statement::TSTypeAliasDeclaration(n) => AstKind::TSTypeAliasDeclaration(n),
        Statement::TSInterfaceDeclaration(n) => AstKind::TSInterfaceDeclaration(n),
        Statement::TSEnumDeclaration(n) => AstKind::TSEnumDeclaration(n),
        Statement::TSExternalModuleDeclaration(n) => AstKind::TSExternalModuleDeclaration(n),
        Statement::TSNamespaceDeclaration(n) => AstKind::TSNamespaceDeclaration(n),
        Statement::TSGlobalDeclaration(n) => AstKind::TSGlobalDeclaration(n),
        Statement::TSImportEqualsDeclaration(n) => AstKind::TSImportEqualsDeclaration(n),
        Statement::ImportDeclaration(n) => AstKind::ImportDeclaration(n),
        Statement::ExportAllDeclaration(n) => AstKind::ExportAllDeclaration(n),
        Statement::ExportDefaultDeclaration(n) => AstKind::ExportDefaultDeclaration(n),
        Statement::ExportDeclaration(n) => AstKind::ExportDeclaration(n),
        Statement::ExportNamedDeclaration(n) => AstKind::ExportNamedDeclaration(n),
        Statement::ExportFromDeclaration(n) => AstKind::ExportFromDeclaration(n),
        Statement::TSExportAssignment(n) => AstKind::TSExportAssignment(n),
        Statement::TSNamespaceExportDeclaration(n) => AstKind::TSNamespaceExportDeclaration(n),
    }
}

fn decl_to_ast_kind<'a>(decl: &'a Declaration<'a>) -> AstKind<'a> {
    match decl {
        Declaration::VariableDeclaration(n) => AstKind::VariableDeclaration(n),
        Declaration::FunctionDeclaration(n) => AstKind::Function(n),
        Declaration::ClassDeclaration(n) => AstKind::Class(n),
        Declaration::TSTypeAliasDeclaration(n) => AstKind::TSTypeAliasDeclaration(n),
        Declaration::TSInterfaceDeclaration(n) => AstKind::TSInterfaceDeclaration(n),
        Declaration::TSEnumDeclaration(n) => AstKind::TSEnumDeclaration(n),
        Declaration::TSExternalModuleDeclaration(n) => AstKind::TSExternalModuleDeclaration(n),
        Declaration::TSNamespaceDeclaration(n) => AstKind::TSNamespaceDeclaration(n),
        Declaration::TSGlobalDeclaration(n) => AstKind::TSGlobalDeclaration(n),
        Declaration::TSImportEqualsDeclaration(n) => AstKind::TSImportEqualsDeclaration(n),
    }
}

fn binding_pattern_to_ast_kind<'a>(pat: &'a BindingPattern<'a>) -> AstKind<'a> {
    match pat {
        BindingPattern::BindingIdentifier(n) => AstKind::BindingIdentifier(n),
        BindingPattern::ObjectPattern(n) => AstKind::ObjectPattern(n),
        BindingPattern::ArrayPattern(n) => AstKind::ArrayPattern(n),
        BindingPattern::AssignmentPattern(n) => AstKind::AssignmentPattern(n),
    }
}

fn property_key_to_ast_kind<'a>(key: &'a PropertyKey<'a>) -> AstKind<'a> {
    match key {
        PropertyKey::StaticIdentifier(n) => AstKind::IdentifierName(n),
        PropertyKey::PrivateIdentifier(n) => AstKind::PrivateIdentifier(n),
        _ => expr_to_ast_kind(key.to_expression()),
    }
}

fn assignment_target_to_ast_kind<'a>(target: &'a AssignmentTarget<'a>) -> AstKind<'a> {
    match target {
        AssignmentTarget::AssignmentTargetIdentifier(n) => AstKind::IdentifierReference(n),
        AssignmentTarget::TSAsExpression(n) => AstKind::TSAsExpression(n),
        AssignmentTarget::TSSatisfiesExpression(n) => AstKind::TSSatisfiesExpression(n),
        AssignmentTarget::TSNonNullExpression(n) => AstKind::TSNonNullExpression(n),
        AssignmentTarget::TSTypeAssertion(n) => AstKind::TSTypeAssertion(n),
        AssignmentTarget::ComputedMemberExpression(n) => AstKind::ComputedMemberExpression(n),
        AssignmentTarget::StaticMemberExpression(n) => AstKind::StaticMemberExpression(n),
        AssignmentTarget::PrivateFieldExpression(n) => AstKind::PrivateFieldExpression(n),
        AssignmentTarget::ArrayAssignmentTarget(n) => AstKind::ArrayAssignmentTarget(n),
        AssignmentTarget::ObjectAssignmentTarget(n) => AstKind::ObjectAssignmentTarget(n),
    }
}

fn simple_assignment_target_to_ast_kind<'a>(target: &'a SimpleAssignmentTarget<'a>) -> AstKind<'a> {
    match target {
        SimpleAssignmentTarget::AssignmentTargetIdentifier(n) => AstKind::IdentifierReference(n),
        SimpleAssignmentTarget::TSAsExpression(n) => AstKind::TSAsExpression(n),
        SimpleAssignmentTarget::TSSatisfiesExpression(n) => AstKind::TSSatisfiesExpression(n),
        SimpleAssignmentTarget::TSNonNullExpression(n) => AstKind::TSNonNullExpression(n),
        SimpleAssignmentTarget::TSTypeAssertion(n) => AstKind::TSTypeAssertion(n),
        SimpleAssignmentTarget::ComputedMemberExpression(n) => {
            AstKind::ComputedMemberExpression(n)
        }
        SimpleAssignmentTarget::StaticMemberExpression(n) => AstKind::StaticMemberExpression(n),
        SimpleAssignmentTarget::PrivateFieldExpression(n) => AstKind::PrivateFieldExpression(n),
    }
}

fn assignment_target_maybe_default_to_ast_kind<'a>(
    t: &'a AssignmentTargetMaybeDefault<'a>,
) -> AstKind<'a> {
    match t {
        AssignmentTargetMaybeDefault::AssignmentTargetWithDefault(n) => {
            AstKind::AssignmentTargetWithDefault(n)
        }
        _ => assignment_target_to_ast_kind(t.to_assignment_target()),
    }
}

fn ts_type_to_ast_kind<'a>(ty: &'a TSType<'a>) -> AstKind<'a> {
    match ty {
        TSType::TSAnyKeyword(n) => AstKind::TSAnyKeyword(n),
        TSType::TSBigIntKeyword(n) => AstKind::TSBigIntKeyword(n),
        TSType::TSBooleanKeyword(n) => AstKind::TSBooleanKeyword(n),
        TSType::TSIntrinsicKeyword(n) => AstKind::TSIntrinsicKeyword(n),
        TSType::TSNeverKeyword(n) => AstKind::TSNeverKeyword(n),
        TSType::TSNullKeyword(n) => AstKind::TSNullKeyword(n),
        TSType::TSNumberKeyword(n) => AstKind::TSNumberKeyword(n),
        TSType::TSObjectKeyword(n) => AstKind::TSObjectKeyword(n),
        TSType::TSStringKeyword(n) => AstKind::TSStringKeyword(n),
        TSType::TSSymbolKeyword(n) => AstKind::TSSymbolKeyword(n),
        TSType::TSUndefinedKeyword(n) => AstKind::TSUndefinedKeyword(n),
        TSType::TSUnknownKeyword(n) => AstKind::TSUnknownKeyword(n),
        TSType::TSVoidKeyword(n) => AstKind::TSVoidKeyword(n),
        TSType::TSThisType(n) => AstKind::TSThisType(n),
        TSType::TSArrayType(n) => AstKind::TSArrayType(n),
        TSType::TSConditionalType(n) => AstKind::TSConditionalType(n),
        TSType::TSConstructorType(n) => AstKind::TSConstructorType(n),
        TSType::TSFunctionType(n) => AstKind::TSFunctionType(n),
        TSType::TSImportType(n) => AstKind::TSImportType(n),
        TSType::TSIndexedAccessType(n) => AstKind::TSIndexedAccessType(n),
        TSType::TSInferType(n) => AstKind::TSInferType(n),
        TSType::TSIntersectionType(n) => AstKind::TSIntersectionType(n),
        TSType::TSLiteralType(n) => AstKind::TSLiteralType(n),
        TSType::TSMappedType(n) => AstKind::TSMappedType(n),
        TSType::TSNamedTupleMember(n) => AstKind::TSNamedTupleMember(n),
        TSType::TSTemplateLiteralType(n) => AstKind::TSTemplateLiteralType(n),
        TSType::TSTupleType(n) => AstKind::TSTupleType(n),
        TSType::TSTypeLiteral(n) => AstKind::TSTypeLiteral(n),
        TSType::TSTypeOperatorType(n) => AstKind::TSTypeOperator(n),
        TSType::TSTypePredicate(n) => AstKind::TSTypePredicate(n),
        TSType::TSTypeQuery(n) => AstKind::TSTypeQuery(n),
        TSType::TSTypeReference(n) => AstKind::TSTypeReference(n),
        TSType::TSUnionType(n) => AstKind::TSUnionType(n),
        TSType::TSParenthesizedType(n) => AstKind::TSParenthesizedType(n),
        TSType::JSDocNullableType(n) => AstKind::JSDocNullableType(n),
        TSType::JSDocNonNullableType(n) => AstKind::JSDocNonNullableType(n),
        TSType::JSDocUnknownType(n) => AstKind::JSDocUnknownType(n),
    }
}

fn ts_type_name_to_ast_kind<'a>(tn: &'a TSTypeName<'a>) -> AstKind<'a> {
    match tn {
        TSTypeName::IdentifierReference(n) => AstKind::IdentifierReference(n),
        TSTypeName::QualifiedName(n) => AstKind::TSQualifiedName(n),
        TSTypeName::ThisExpression(n) => AstKind::ThisExpression(n),
    }
}

fn ts_signature_to_ast_kind<'a>(sig: &'a TSSignature<'a>) -> AstKind<'a> {
    match sig {
        TSSignature::TSIndexSignature(n) => AstKind::TSIndexSignature(n),
        TSSignature::TSPropertySignature(n) => AstKind::TSPropertySignature(n),
        TSSignature::TSCallSignatureDeclaration(n) => AstKind::TSCallSignatureDeclaration(n),
        TSSignature::TSConstructSignatureDeclaration(n) => {
            AstKind::TSConstructSignatureDeclaration(n)
        }
        TSSignature::TSMethodSignature(n) => AstKind::TSMethodSignature(n),
    }
}

fn class_element_to_ast_kind<'a>(el: &'a ClassElement<'a>) -> AstKind<'a> {
    match el {
        ClassElement::StaticBlock(n) => AstKind::StaticBlock(n),
        ClassElement::MethodDefinition(n) => AstKind::MethodDefinition(n),
        ClassElement::PropertyDefinition(n) => AstKind::PropertyDefinition(n),
        ClassElement::AccessorProperty(n) => AstKind::AccessorProperty(n),
        ClassElement::TSIndexSignature(n) => AstKind::TSIndexSignature(n),
    }
}

fn module_export_name_to_ast_kind<'a>(name: &'a ModuleExportName<'a>) -> AstKind<'a> {
    match name {
        ModuleExportName::IdentifierName(n) => AstKind::IdentifierName(n),
        ModuleExportName::IdentifierReference(n) => AstKind::IdentifierReference(n),
        ModuleExportName::StringLiteral(n) => AstKind::StringLiteral(n),
    }
}

fn push_formal_params<'a>(params: &'a FormalParameters<'a>, out: &mut Vec<AstKind<'a>>) {
    for item in &params.items {
        out.push(AstKind::FormalParameter(item));
    }
    if let Some(rest) = &params.rest {
        out.push(AstKind::FormalParameterRest(rest));
    }
}

fn push_type_params<'a>(
    tp: &'a Option<oxc_allocator::Box<'a, TSTypeParameterDeclaration<'a>>>,
    out: &mut Vec<AstKind<'a>>,
) {
    if let Some(decl) = tp {
        for p in &decl.params {
            out.push(AstKind::TSTypeParameter(p));
        }
    }
}

fn push_type_args<'a>(
    ta: &'a Option<oxc_allocator::Box<'a, TSTypeParameterInstantiation<'a>>>,
    out: &mut Vec<AstKind<'a>>,
) {
    if let Some(inst) = ta {
        for p in &inst.params {
            out.push(ts_type_to_ast_kind(p));
        }
    }
}

fn push_jsx_element_name<'a>(name: &'a JSXElementName<'a>, out: &mut Vec<AstKind<'a>>) {
    match name {
        JSXElementName::Identifier(n) => out.push(AstKind::JSXIdentifier(n)),
        JSXElementName::IdentifierReference(n) => out.push(AstKind::IdentifierReference(n)),
        JSXElementName::NamespacedName(n) => out.push(AstKind::JSXNamespacedName(n)),
        JSXElementName::MemberExpression(n) => out.push(AstKind::JSXMemberExpression(n)),
        JSXElementName::ThisExpression(n) => out.push(AstKind::ThisExpression(n)),
    }
}

fn push_direct_children<'a>(kind: AstKind<'a>, out: &mut Vec<AstKind<'a>>) {
    match kind {
        AstKind::Program(p) => {
            if let Some(hb) = &p.hashbang {
                out.push(AstKind::Hashbang(hb));
            }
            for d in &p.directives {
                out.push(AstKind::Directive(d));
            }
            for s in &p.body {
                out.push(stmt_to_ast_kind(s));
            }
        }
        AstKind::Directive(d) => out.push(AstKind::StringLiteral(&d.expression)),
        AstKind::BlockStatement(b) => {
            for s in &b.body {
                out.push(stmt_to_ast_kind(s));
            }
        }
        AstKind::FunctionBody(b) => {
            for d in &b.directives {
                out.push(AstKind::Directive(d));
            }
            for s in &b.statements {
                out.push(stmt_to_ast_kind(s));
            }
        }
        AstKind::VariableDeclaration(vd) => {
            for d in &vd.declarations {
                out.push(AstKind::VariableDeclarator(d));
            }
        }
        AstKind::VariableDeclarator(vd) => {
            out.push(binding_pattern_to_ast_kind(&vd.id));
            if let Some(ta) = &vd.type_annotation {
                out.push(ts_type_to_ast_kind(&ta.type_annotation));
            }
            if let Some(init) = &vd.init {
                out.push(expr_to_ast_kind(init));
            }
        }
        AstKind::ExpressionStatement(es) => out.push(expr_to_ast_kind(&es.expression)),
        AstKind::IfStatement(s) => {
            out.push(expr_to_ast_kind(&s.test));
            out.push(stmt_to_ast_kind(&s.consequent));
            if let Some(alt) = &s.alternate {
                out.push(stmt_to_ast_kind(alt));
            }
        }
        AstKind::DoWhileStatement(s) => {
            out.push(stmt_to_ast_kind(&s.body));
            out.push(expr_to_ast_kind(&s.test));
        }
        AstKind::WhileStatement(s) => {
            out.push(expr_to_ast_kind(&s.test));
            out.push(stmt_to_ast_kind(&s.body));
        }
        AstKind::ForStatement(s) => {
            if let Some(init) = &s.init {
                match init {
                    ForStatementInit::VariableDeclaration(vd) => {
                        out.push(AstKind::VariableDeclaration(vd));
                    }
                    _ => out.push(expr_to_ast_kind(init.to_expression())),
                }
            }
            if let Some(test) = &s.test {
                out.push(expr_to_ast_kind(test));
            }
            if let Some(update) = &s.update {
                out.push(expr_to_ast_kind(update));
            }
            out.push(stmt_to_ast_kind(&s.body));
        }
        AstKind::ForInStatement(s) => {
            match &s.left {
                ForStatementLeft::VariableDeclaration(vd) => {
                    out.push(AstKind::VariableDeclaration(vd));
                }
                _ => out.push(assignment_target_to_ast_kind(s.left.to_assignment_target())),
            }
            out.push(expr_to_ast_kind(&s.right));
            out.push(stmt_to_ast_kind(&s.body));
        }
        AstKind::ForOfStatement(s) => {
            match &s.left {
                ForStatementLeft::VariableDeclaration(vd) => {
                    out.push(AstKind::VariableDeclaration(vd));
                }
                _ => out.push(assignment_target_to_ast_kind(s.left.to_assignment_target())),
            }
            out.push(expr_to_ast_kind(&s.right));
            out.push(stmt_to_ast_kind(&s.body));
        }
        AstKind::ContinueStatement(s) => {
            if let Some(lbl) = &s.label {
                out.push(AstKind::LabelIdentifier(lbl));
            }
        }
        AstKind::BreakStatement(s) => {
            if let Some(lbl) = &s.label {
                out.push(AstKind::LabelIdentifier(lbl));
            }
        }
        AstKind::ReturnStatement(s) => {
            if let Some(arg) = &s.argument {
                out.push(expr_to_ast_kind(arg));
            }
        }
        AstKind::WithStatement(s) => {
            out.push(expr_to_ast_kind(&s.object));
            out.push(stmt_to_ast_kind(&s.body));
        }
        AstKind::SwitchStatement(s) => {
            out.push(expr_to_ast_kind(&s.discriminant));
            for c in &s.cases {
                out.push(AstKind::SwitchCase(c));
            }
        }
        AstKind::SwitchCase(c) => {
            if let Some(t) = &c.test {
                out.push(expr_to_ast_kind(t));
            }
            for s in &c.consequent {
                out.push(stmt_to_ast_kind(s));
            }
        }
        AstKind::LabeledStatement(s) => {
            out.push(AstKind::LabelIdentifier(&s.label));
            out.push(stmt_to_ast_kind(&s.body));
        }
        AstKind::ThrowStatement(s) => out.push(expr_to_ast_kind(&s.argument)),
        AstKind::TryStatement(s) => {
            out.push(AstKind::BlockStatement(&s.block));
            if let Some(h) = &s.handler {
                out.push(AstKind::CatchClause(h));
            }
            if let Some(f) = &s.finalizer {
                out.push(AstKind::BlockStatement(f));
            }
        }
        AstKind::CatchClause(c) => {
            if let Some(p) = &c.param {
                out.push(AstKind::CatchParameter(p));
            }
            out.push(AstKind::BlockStatement(&c.body));
        }
        AstKind::CatchParameter(p) => {
            out.push(binding_pattern_to_ast_kind(&p.pattern));
            if let Some(ta) = &p.type_annotation {
                out.push(ts_type_to_ast_kind(&ta.type_annotation));
            }
        }
        AstKind::Function(f) => {
            if let Some(id) = &f.id {
                out.push(AstKind::BindingIdentifier(id));
            }
            push_type_params(&f.type_parameters, out);
            if let Some(tp) = &f.this_param {
                out.push(AstKind::TSThisParameter(tp));
            }
            push_formal_params(&f.params, out);
            if let Some(rt) = &f.return_type {
                out.push(ts_type_to_ast_kind(&rt.type_annotation));
            }
            if let Some(body) = &f.body {
                out.push(AstKind::FunctionBody(body));
            }
        }
        AstKind::ArrowFunctionExpression(f) => {
            push_type_params(&f.type_parameters, out);
            push_formal_params(&f.params, out);
            if let Some(rt) = &f.return_type {
                out.push(ts_type_to_ast_kind(&rt.type_annotation));
            }
            match &f.body {
                ArrowFunctionBody::FunctionBody(b) => out.push(AstKind::FunctionBody(b)),
                _ => out.push(expr_to_ast_kind(f.body.to_expression())),
            }
        }
        AstKind::FormalParameters(fp) => push_formal_params(fp, out),
        AstKind::FormalParameter(p) => {
            for d in &p.decorators {
                out.push(AstKind::Decorator(d));
            }
            out.push(binding_pattern_to_ast_kind(&p.pattern));
            if let Some(ta) = &p.type_annotation {
                out.push(ts_type_to_ast_kind(&ta.type_annotation));
            }
            if let Some(init) = &p.initializer {
                out.push(expr_to_ast_kind(init));
            }
        }
        AstKind::FormalParameterRest(r) => {
            for d in &r.decorators {
                out.push(AstKind::Decorator(d));
            }
            out.push(AstKind::BindingRestElement(&r.rest));
            if let Some(ta) = &r.type_annotation {
                out.push(ts_type_to_ast_kind(&ta.type_annotation));
            }
        }
        AstKind::TSThisParameter(tp) => {
            if let Some(ta) = &tp.type_annotation {
                out.push(ts_type_to_ast_kind(&ta.type_annotation));
            }
        }
        AstKind::ObjectPattern(p) => {
            for prop in &p.properties {
                out.push(AstKind::BindingProperty(prop));
            }
            if let Some(rest) = &p.rest {
                out.push(AstKind::BindingRestElement(rest));
            }
        }
        AstKind::BindingProperty(p) => {
            if !p.shorthand {
                out.push(property_key_to_ast_kind(&p.key));
            }
            out.push(binding_pattern_to_ast_kind(&p.value));
        }
        AstKind::ArrayPattern(p) => {
            for el in p.elements.iter().flatten() {
                out.push(binding_pattern_to_ast_kind(el));
            }
            if let Some(rest) = &p.rest {
                out.push(AstKind::BindingRestElement(rest));
            }
        }
        AstKind::AssignmentPattern(p) => {
            out.push(binding_pattern_to_ast_kind(&p.left));
            out.push(expr_to_ast_kind(&p.right));
        }
        AstKind::BindingRestElement(r) => out.push(binding_pattern_to_ast_kind(&r.argument)),
        AstKind::Class(c) => {
            for d in &c.decorators {
                out.push(AstKind::Decorator(d));
            }
            if let Some(id) = &c.id {
                out.push(AstKind::BindingIdentifier(id));
            }
            push_type_params(&c.type_parameters, out);
            if let Some(h) = &c.heritage {
                out.push(expr_to_ast_kind(&h.expression));
                push_type_args(&h.type_arguments, out);
            }
            for imp in &c.implements {
                out.push(AstKind::TSClassImplements(imp));
            }
            for el in &c.body.body {
                out.push(class_element_to_ast_kind(el));
            }
        }
        AstKind::ClassBody(b) => {
            for el in &b.body {
                out.push(class_element_to_ast_kind(el));
            }
        }
        AstKind::StaticBlock(b) => {
            for s in &b.body {
                out.push(stmt_to_ast_kind(s));
            }
        }
        AstKind::MethodDefinition(m) => {
            for d in &m.decorators {
                out.push(AstKind::Decorator(d));
            }
            out.push(property_key_to_ast_kind(&m.key));
            push_type_params(&m.value.type_parameters, out);
            if let Some(tp) = &m.value.this_param {
                out.push(AstKind::TSThisParameter(tp));
            }
            push_formal_params(&m.value.params, out);
            if let Some(rt) = &m.value.return_type {
                out.push(ts_type_to_ast_kind(&rt.type_annotation));
            }
            if let Some(body) = &m.value.body {
                out.push(AstKind::FunctionBody(body));
            }
        }
        AstKind::PropertyDefinition(p) => {
            for d in &p.decorators {
                out.push(AstKind::Decorator(d));
            }
            out.push(property_key_to_ast_kind(&p.key));
            if let Some(ta) = &p.type_annotation {
                out.push(ts_type_to_ast_kind(&ta.type_annotation));
            }
            if let Some(val) = &p.value {
                out.push(expr_to_ast_kind(val));
            }
        }
        AstKind::AccessorProperty(p) => {
            for d in &p.decorators {
                out.push(AstKind::Decorator(d));
            }
            out.push(property_key_to_ast_kind(&p.key));
            if let Some(ta) = &p.type_annotation {
                out.push(ts_type_to_ast_kind(&ta.type_annotation));
            }
            if let Some(val) = &p.value {
                out.push(expr_to_ast_kind(val));
            }
        }
        AstKind::Decorator(d) => out.push(expr_to_ast_kind(&d.expression)),
        AstKind::ArrayExpression(a) => {
            for el in &a.elements {
                match el {
                    ArrayExpressionElement::SpreadElement(s) => out.push(AstKind::SpreadElement(s)),
                    ArrayExpressionElement::Elision(_) => {}
                    _ => out.push(expr_to_ast_kind(el.to_expression())),
                }
            }
        }
        AstKind::ObjectExpression(o) => {
            for prop in &o.properties {
                match prop {
                    ObjectPropertyKind::ObjectProperty(p) => out.push(AstKind::ObjectProperty(p)),
                    ObjectPropertyKind::SpreadProperty(s) => out.push(AstKind::SpreadElement(s)),
                }
            }
        }
        AstKind::ObjectProperty(p) => {
            if p.shorthand {
                out.push(expr_to_ast_kind(&p.value));
            } else if (p.method || p.kind != PropertyKind::Init)
                && let Expression::FunctionExpression(f) = &p.value
            {
                out.push(property_key_to_ast_kind(&p.key));
                push_type_params(&f.type_parameters, out);
                if let Some(tp) = &f.this_param {
                    out.push(AstKind::TSThisParameter(tp));
                }
                push_formal_params(&f.params, out);
                if let Some(rt) = &f.return_type {
                    out.push(ts_type_to_ast_kind(&rt.type_annotation));
                }
                if let Some(body) = &f.body {
                    out.push(AstKind::FunctionBody(body));
                }
            } else {
                out.push(property_key_to_ast_kind(&p.key));
                out.push(expr_to_ast_kind(&p.value));
            }
        }
        AstKind::SpreadElement(s) => out.push(expr_to_ast_kind(&s.argument)),
        AstKind::TemplateLiteral(t) => {
            for (i, expr) in t.expressions.iter().enumerate() {
                if let Some(q) = t.quasis.get(i)
                    && q.span.end > q.span.start
                {
                    out.push(AstKind::TemplateElement(q));
                }
                out.push(expr_to_ast_kind(expr));
            }
            if !t.expressions.is_empty()
                && let Some(last) = t.quasis.last()
                && last.span.end > last.span.start
            {
                out.push(AstKind::TemplateElement(last));
            }
        }
        AstKind::TaggedTemplateExpression(t) => {
            out.push(expr_to_ast_kind(&t.tag));
            push_type_args(&t.type_arguments, out);
            out.push(AstKind::TemplateLiteral(&t.quasi));
        }
        AstKind::ComputedMemberExpression(m) => {
            out.push(expr_to_ast_kind(&m.object));
            out.push(expr_to_ast_kind(&m.expression));
        }
        AstKind::StaticMemberExpression(m) => {
            out.push(expr_to_ast_kind(&m.object));
            out.push(AstKind::IdentifierName(&m.property));
        }
        AstKind::PrivateFieldExpression(m) => {
            out.push(expr_to_ast_kind(&m.object));
            out.push(AstKind::PrivateIdentifier(&m.field));
        }
        AstKind::CallExpression(c) => {
            out.push(expr_to_ast_kind(&c.callee));
            push_type_args(&c.type_arguments, out);
            for arg in &c.arguments {
                match arg {
                    Argument::SpreadElement(s) => out.push(AstKind::SpreadElement(s)),
                    _ => out.push(expr_to_ast_kind(arg.to_expression())),
                }
            }
        }
        AstKind::NewExpression(n) => {
            out.push(expr_to_ast_kind(&n.callee));
            push_type_args(&n.type_arguments, out);
            for arg in &n.arguments {
                match arg {
                    Argument::SpreadElement(s) => out.push(AstKind::SpreadElement(s)),
                    _ => out.push(expr_to_ast_kind(arg.to_expression())),
                }
            }
        }
        AstKind::UpdateExpression(u) => {
            out.push(simple_assignment_target_to_ast_kind(&u.argument));
        }
        AstKind::UnaryExpression(u) => out.push(expr_to_ast_kind(&u.argument)),
        AstKind::BinaryExpression(b) => {
            out.push(expr_to_ast_kind(&b.left));
            out.push(expr_to_ast_kind(&b.right));
        }
        AstKind::PrivateInExpression(b) => {
            out.push(AstKind::PrivateIdentifier(&b.left));
            out.push(expr_to_ast_kind(&b.right));
        }
        AstKind::LogicalExpression(l) => {
            out.push(expr_to_ast_kind(&l.left));
            out.push(expr_to_ast_kind(&l.right));
        }
        AstKind::ConditionalExpression(c) => {
            out.push(expr_to_ast_kind(&c.test));
            out.push(expr_to_ast_kind(&c.consequent));
            out.push(expr_to_ast_kind(&c.alternate));
        }
        AstKind::AssignmentExpression(a) => {
            out.push(assignment_target_to_ast_kind(&a.left));
            out.push(expr_to_ast_kind(&a.right));
        }
        AstKind::ArrayAssignmentTarget(a) => {
            for el in a.elements.iter().flatten() {
                out.push(assignment_target_maybe_default_to_ast_kind(el));
            }
            if let Some(rest) = &a.rest {
                out.push(AstKind::AssignmentTargetRest(rest));
            }
        }
        AstKind::ObjectAssignmentTarget(o) => {
            for prop in &o.properties {
                match prop {
                    AssignmentTargetProperty::AssignmentTargetPropertyIdentifier(p) => {
                        out.push(AstKind::AssignmentTargetPropertyIdentifier(p));
                    }
                    AssignmentTargetProperty::AssignmentTargetPropertyProperty(p) => {
                        out.push(AstKind::AssignmentTargetPropertyProperty(p));
                    }
                }
            }
            if let Some(rest) = &o.rest {
                out.push(AstKind::AssignmentTargetRest(rest));
            }
        }
        AstKind::AssignmentTargetRest(r) => out.push(assignment_target_to_ast_kind(&r.target)),
        AstKind::AssignmentTargetWithDefault(d) => {
            out.push(assignment_target_to_ast_kind(&d.binding));
            out.push(expr_to_ast_kind(&d.init));
        }
        AstKind::AssignmentTargetPropertyIdentifier(p) => {
            out.push(AstKind::IdentifierReference(&p.binding));
            if let Some(init) = &p.init {
                out.push(expr_to_ast_kind(init));
            }
        }
        AstKind::AssignmentTargetPropertyProperty(p) => {
            out.push(property_key_to_ast_kind(&p.name));
            out.push(assignment_target_maybe_default_to_ast_kind(&p.binding));
        }
        AstKind::SequenceExpression(s) => {
            for e in &s.expressions {
                out.push(expr_to_ast_kind(e));
            }
        }
        AstKind::AwaitExpression(a) => out.push(expr_to_ast_kind(&a.argument)),
        AstKind::YieldExpression(y) => {
            if let Some(arg) = &y.argument {
                out.push(expr_to_ast_kind(arg));
            }
        }
        AstKind::ChainExpression(c) => out.push(chain_element_to_ast_kind(&c.expression)),
        AstKind::ParenthesizedExpression(p) => out.push(expr_to_ast_kind(&p.expression)),
        AstKind::ImportExpression(i) => {
            out.push(expr_to_ast_kind(&i.source));
            if let Some(opts) = &i.options {
                out.push(expr_to_ast_kind(opts));
            }
        }
        AstKind::ImportDeclaration(i) => {
            if let Some(specs) = &i.specifiers {
                for spec in specs {
                    match spec {
                        ImportDeclarationSpecifier::ImportSpecifier(s) => {
                            out.push(AstKind::ImportSpecifier(s));
                        }
                        ImportDeclarationSpecifier::ImportDefaultSpecifier(s) => {
                            out.push(AstKind::ImportDefaultSpecifier(s));
                        }
                        ImportDeclarationSpecifier::ImportNamespaceSpecifier(s) => {
                            out.push(AstKind::ImportNamespaceSpecifier(s));
                        }
                    }
                }
            }
            out.push(AstKind::StringLiteral(&i.source));
        }
        AstKind::ImportSpecifier(s) => {
            if s.imported.span() != s.local.span {
                out.push(module_export_name_to_ast_kind(&s.imported));
            }
            out.push(AstKind::BindingIdentifier(&s.local));
        }
        AstKind::ImportDefaultSpecifier(s) => out.push(AstKind::BindingIdentifier(&s.local)),
        AstKind::ImportNamespaceSpecifier(s) => out.push(AstKind::BindingIdentifier(&s.local)),
        AstKind::ExportDeclaration(e) => out.push(decl_to_ast_kind(&e.declaration)),
        AstKind::ExportNamedDeclaration(e) => {
            for s in &e.specifiers {
                out.push(AstKind::ExportSpecifier(s));
            }
        }
        AstKind::ExportFromDeclaration(e) => {
            for s in &e.specifiers {
                out.push(AstKind::ExportSpecifier(s));
            }
            out.push(AstKind::StringLiteral(&e.source));
        }
        AstKind::ExportAllDeclaration(e) => {
            if let Some(exp) = &e.exported {
                out.push(module_export_name_to_ast_kind(exp));
            }
            out.push(AstKind::StringLiteral(&e.source));
        }
        AstKind::ExportSpecifier(s) => {
            out.push(module_export_name_to_ast_kind(&s.local));
            if s.exported.span() != s.local.span() {
                out.push(module_export_name_to_ast_kind(&s.exported));
            }
        }
        AstKind::ExportDefaultDeclaration(e) => match &e.declaration {
            ExportDefaultDeclarationKind::FunctionDeclaration(f) => out.push(AstKind::Function(f)),
            ExportDefaultDeclarationKind::ClassDeclaration(c) => out.push(AstKind::Class(c)),
            ExportDefaultDeclarationKind::TSInterfaceDeclaration(i) => {
                out.push(AstKind::TSInterfaceDeclaration(i));
            }
            _ => out.push(expr_to_ast_kind(e.declaration.to_expression())),
        },
        AstKind::TSExportAssignment(e) => out.push(expr_to_ast_kind(&e.expression)),
        AstKind::TSNamespaceExportDeclaration(e) => out.push(AstKind::IdentifierName(&e.id)),
        AstKind::TSImportEqualsDeclaration(e) => {
            out.push(AstKind::BindingIdentifier(&e.id));
            match &e.module_reference {
                TSModuleReference::ExternalModuleReference(r) => {
                    out.push(AstKind::TSExternalModuleReference(r));
                }
                TSModuleReference::IdentifierReference(r) => {
                    out.push(AstKind::IdentifierReference(r));
                }
                TSModuleReference::QualifiedName(r) => out.push(AstKind::TSQualifiedName(r)),
            }
        }
        AstKind::TSExternalModuleReference(r) => out.push(AstKind::StringLiteral(&r.expression)),
        AstKind::TSAsExpression(e) => {
            out.push(expr_to_ast_kind(&e.expression));
            out.push(ts_type_to_ast_kind(&e.type_annotation));
        }
        AstKind::TSSatisfiesExpression(e) => {
            out.push(expr_to_ast_kind(&e.expression));
            out.push(ts_type_to_ast_kind(&e.type_annotation));
        }
        AstKind::TSTypeAssertion(e) => {
            out.push(ts_type_to_ast_kind(&e.type_annotation));
            out.push(expr_to_ast_kind(&e.expression));
        }
        AstKind::TSNonNullExpression(e) => out.push(expr_to_ast_kind(&e.expression)),
        AstKind::TSInstantiationExpression(e) => {
            out.push(expr_to_ast_kind(&e.expression));
            for p in &e.type_arguments.params {
                out.push(ts_type_to_ast_kind(p));
            }
        }
        AstKind::TSTypeAnnotation(ta) => out.push(ts_type_to_ast_kind(&ta.type_annotation)),
        AstKind::TSTypeAliasDeclaration(d) => {
            out.push(AstKind::BindingIdentifier(&d.id));
            push_type_params(&d.type_parameters, out);
            out.push(ts_type_to_ast_kind(&d.type_annotation));
        }
        AstKind::TSInterfaceDeclaration(d) => {
            out.push(AstKind::BindingIdentifier(&d.id));
            push_type_params(&d.type_parameters, out);
            for ext in &d.extends {
                out.push(AstKind::TSInterfaceHeritage(ext));
            }
            for sig in &d.body.body {
                out.push(ts_signature_to_ast_kind(sig));
            }
        }
        AstKind::TSInterfaceBody(b) => {
            for sig in &b.body {
                out.push(ts_signature_to_ast_kind(sig));
            }
        }
        AstKind::TSInterfaceHeritage(h) => {
            out.push(ts_type_name_to_ast_kind(&h.type_name));
            push_type_args(&h.type_arguments, out);
        }
        AstKind::TSClassImplements(h) => {
            out.push(ts_type_name_to_ast_kind(&h.expression));
            push_type_args(&h.type_arguments, out);
        }
        AstKind::TSEnumDeclaration(e) => {
            out.push(AstKind::BindingIdentifier(&e.id));
            for m in &e.body.members {
                out.push(AstKind::TSEnumMember(m));
            }
        }
        AstKind::TSEnumBody(b) => {
            for m in &b.members {
                out.push(AstKind::TSEnumMember(m));
            }
        }
        AstKind::TSEnumMember(m) => {
            match &m.id {
                TSEnumMemberName::Identifier(id) => out.push(AstKind::IdentifierName(id)),
                TSEnumMemberName::String(s) | TSEnumMemberName::ComputedString(s) => {
                    out.push(AstKind::StringLiteral(s));
                }
                TSEnumMemberName::ComputedTemplateString(t) => {
                    out.push(AstKind::TemplateLiteral(t));
                }
            }
            if let Some(init) = &m.initializer {
                out.push(expr_to_ast_kind(init));
            }
        }
        AstKind::TSTypeReference(r) => {
            out.push(ts_type_name_to_ast_kind(&r.type_name));
            push_type_args(&r.type_arguments, out);
        }
        AstKind::TSQualifiedName(q) => {
            out.push(ts_type_name_to_ast_kind(&q.left));
            out.push(AstKind::IdentifierName(&q.right));
        }
        AstKind::TSTypeParameter(tp) => {
            out.push(AstKind::BindingIdentifier(&tp.name));
            if let Some(c) = &tp.constraint {
                out.push(ts_type_to_ast_kind(c));
            }
            if let Some(d) = &tp.default {
                out.push(ts_type_to_ast_kind(d));
            }
        }
        AstKind::TSTypeParameterDeclaration(d) => {
            for p in &d.params {
                out.push(AstKind::TSTypeParameter(p));
            }
        }
        AstKind::TSTypeParameterInstantiation(i) => {
            for p in &i.params {
                out.push(ts_type_to_ast_kind(p));
            }
        }
        AstKind::TSTypeLiteral(l) => {
            for sig in &l.members {
                out.push(ts_signature_to_ast_kind(sig));
            }
        }
        AstKind::TSPropertySignature(s) => {
            out.push(property_key_to_ast_kind(&s.key));
            if let Some(ta) = &s.type_annotation {
                out.push(ts_type_to_ast_kind(&ta.type_annotation));
            }
        }
        AstKind::TSMethodSignature(s) => {
            out.push(property_key_to_ast_kind(&s.key));
            push_type_params(&s.type_parameters, out);
            if let Some(tp) = &s.this_param {
                out.push(AstKind::TSThisParameter(tp));
            }
            push_formal_params(&s.params, out);
            if let Some(rt) = &s.return_type {
                out.push(ts_type_to_ast_kind(&rt.type_annotation));
            }
        }
        AstKind::TSCallSignatureDeclaration(s) => {
            push_type_params(&s.type_parameters, out);
            if let Some(tp) = &s.this_param {
                out.push(AstKind::TSThisParameter(tp));
            }
            push_formal_params(&s.params, out);
            if let Some(rt) = &s.return_type {
                out.push(ts_type_to_ast_kind(&rt.type_annotation));
            }
        }
        AstKind::TSConstructSignatureDeclaration(s) => {
            push_type_params(&s.type_parameters, out);
            push_formal_params(&s.params, out);
            if let Some(rt) = &s.return_type {
                out.push(ts_type_to_ast_kind(&rt.type_annotation));
            }
        }
        AstKind::TSIndexSignature(s) => {
            out.push(AstKind::TSIndexSignatureName(&s.parameter));
            out.push(ts_type_to_ast_kind(&s.type_annotation.type_annotation));
        }
        AstKind::TSIndexSignatureName(n) => {
            out.push(ts_type_to_ast_kind(&n.type_annotation.type_annotation));
        }
        AstKind::TSUnionType(u) => {
            for t in &u.types {
                out.push(ts_type_to_ast_kind(t));
            }
        }
        AstKind::TSIntersectionType(i) => {
            for t in &i.types {
                out.push(ts_type_to_ast_kind(t));
            }
        }
        AstKind::TSParenthesizedType(p) => out.push(ts_type_to_ast_kind(&p.type_annotation)),
        AstKind::TSTypeOperator(o) => out.push(ts_type_to_ast_kind(&o.type_annotation)),
        AstKind::TSArrayType(a) => out.push(ts_type_to_ast_kind(&a.element_type)),
        AstKind::TSIndexedAccessType(i) => {
            out.push(ts_type_to_ast_kind(&i.object_type));
            out.push(ts_type_to_ast_kind(&i.index_type));
        }
        AstKind::TSTupleType(t) => {
            for el in &t.element_types {
                match el {
                    TSTupleElement::TSOptionalType(o) => out.push(AstKind::TSOptionalType(o)),
                    TSTupleElement::TSRestType(r) => out.push(AstKind::TSRestType(r)),
                    _ => out.push(ts_type_to_ast_kind(el.to_ts_type())),
                }
            }
        }
        AstKind::TSNamedTupleMember(m) => {
            out.push(AstKind::IdentifierName(&m.label));
            match &m.element_type {
                TSTupleElement::TSOptionalType(o) => out.push(AstKind::TSOptionalType(o)),
                TSTupleElement::TSRestType(r) => out.push(AstKind::TSRestType(r)),
                _ => out.push(ts_type_to_ast_kind(m.element_type.to_ts_type())),
            }
        }
        AstKind::TSOptionalType(o) => out.push(ts_type_to_ast_kind(&o.type_annotation)),
        AstKind::TSRestType(r) => out.push(ts_type_to_ast_kind(&r.type_annotation)),
        AstKind::TSConditionalType(c) => {
            out.push(ts_type_to_ast_kind(&c.check_type));
            out.push(ts_type_to_ast_kind(&c.extends_type));
            out.push(ts_type_to_ast_kind(&c.true_type));
            out.push(ts_type_to_ast_kind(&c.false_type));
        }
        AstKind::TSInferType(i) => out.push(AstKind::TSTypeParameter(&i.type_parameter)),
        AstKind::TSTypeQuery(q) => {
            match &q.expr_name {
                TSTypeQueryExprName::TSImportType(im) => out.push(AstKind::TSImportType(im)),
                _ => out.push(ts_type_name_to_ast_kind(q.expr_name.to_ts_type_name())),
            }
            push_type_args(&q.type_arguments, out);
        }
        AstKind::TSImportType(i) => {
            out.push(AstKind::StringLiteral(&i.source));
            if let Some(opts) = &i.options {
                out.push(AstKind::ObjectExpression(opts));
            }
            if let Some(qual) = &i.qualifier {
                match qual {
                    TSImportTypeQualifier::Identifier(id) => out.push(AstKind::IdentifierName(id)),
                    TSImportTypeQualifier::QualifiedName(qn) => {
                        out.push(AstKind::TSImportTypeQualifiedName(qn));
                    }
                }
            }
            push_type_args(&i.type_arguments, out);
        }
        AstKind::TSImportTypeQualifiedName(q) => {
            match &q.left {
                TSImportTypeQualifier::Identifier(id) => out.push(AstKind::IdentifierName(id)),
                TSImportTypeQualifier::QualifiedName(qn) => {
                    out.push(AstKind::TSImportTypeQualifiedName(qn));
                }
            }
            out.push(AstKind::IdentifierName(&q.right));
        }
        AstKind::TSFunctionType(f) => {
            push_type_params(&f.type_parameters, out);
            if let Some(tp) = &f.this_param {
                out.push(AstKind::TSThisParameter(tp));
            }
            push_formal_params(&f.params, out);
            out.push(ts_type_to_ast_kind(&f.return_type.type_annotation));
        }
        AstKind::TSConstructorType(c) => {
            push_type_params(&c.type_parameters, out);
            push_formal_params(&c.params, out);
            out.push(ts_type_to_ast_kind(&c.return_type.type_annotation));
        }
        AstKind::TSMappedType(m) => {
            out.push(AstKind::BindingIdentifier(&m.key));
            out.push(ts_type_to_ast_kind(&m.constraint));
            if let Some(nt) = &m.name_type {
                out.push(ts_type_to_ast_kind(nt));
            }
            if let Some(ta) = &m.type_annotation {
                out.push(ts_type_to_ast_kind(ta));
            }
        }
        AstKind::TSTemplateLiteralType(t) => {
            for ty in &t.types {
                out.push(ts_type_to_ast_kind(ty));
            }
        }
        AstKind::TSLiteralType(l) => match &l.literal {
            TSLiteral::BooleanLiteral(b) => out.push(AstKind::BooleanLiteral(b)),
            TSLiteral::NumericLiteral(n) => out.push(AstKind::NumericLiteral(n)),
            TSLiteral::BigIntLiteral(n) => out.push(AstKind::BigIntLiteral(n)),
            TSLiteral::StringLiteral(s) => out.push(AstKind::StringLiteral(s)),
            TSLiteral::TemplateLiteral(t) => out.push(AstKind::TemplateLiteral(t)),
            TSLiteral::UnaryExpression(u) => out.push(AstKind::UnaryExpression(u)),
        },
        AstKind::TSTypePredicate(p) => {
            match &p.parameter_name {
                TSTypePredicateName::Identifier(id) => out.push(AstKind::IdentifierName(id)),
                TSTypePredicateName::This(th) => out.push(AstKind::TSThisType(th)),
            }
            if let Some(ta) = &p.type_annotation {
                out.push(ts_type_to_ast_kind(&ta.type_annotation));
            }
        }
        AstKind::TSNamespaceDeclaration(n) => {
            out.push(AstKind::BindingIdentifier(&n.id));
            match &n.body {
                TSNamespaceDeclarationBody::TSNamespaceDeclaration(inner) => {
                    out.push(AstKind::TSNamespaceDeclaration(inner));
                }
                TSNamespaceDeclarationBody::TSModuleBlock(b) => out.push(AstKind::TSModuleBlock(b)),
            }
        }
        AstKind::TSExternalModuleDeclaration(n) => {
            out.push(AstKind::StringLiteral(&n.id));
            if let Some(b) = &n.body {
                out.push(AstKind::TSModuleBlock(b));
            }
        }
        AstKind::TSGlobalDeclaration(n) => out.push(AstKind::TSModuleBlock(&n.body)),
        AstKind::TSModuleBlock(b) => {
            for d in &b.directives {
                out.push(AstKind::Directive(d));
            }
            for s in &b.body {
                out.push(stmt_to_ast_kind(s));
            }
        }
        AstKind::JSDocNullableType(t) => out.push(ts_type_to_ast_kind(&t.type_annotation)),
        AstKind::JSDocNonNullableType(t) => out.push(ts_type_to_ast_kind(&t.type_annotation)),
        AstKind::JSXElement(el) => {
            out.push(AstKind::JSXOpeningElement(&el.opening_element));
            for ch in &el.children {
                push_jsx_child(ch, out);
            }
            if let Some(cl) = &el.closing_element {
                out.push(AstKind::JSXClosingElement(cl));
            }
        }
        AstKind::JSXOpeningElement(op) => {
            push_jsx_element_name(&op.name, out);
            push_type_args(&op.type_arguments, out);
            for attr in &op.attributes {
                match attr {
                    JSXAttributeItem::Attribute(a) => out.push(AstKind::JSXAttribute(a)),
                    JSXAttributeItem::SpreadAttribute(s) => {
                        out.push(AstKind::JSXSpreadAttribute(s));
                    }
                }
            }
        }
        AstKind::JSXClosingElement(cl) => push_jsx_element_name(&cl.name, out),
        AstKind::JSXFragment(fr) => {
            out.push(AstKind::JSXOpeningFragment(&fr.opening_fragment));
            for ch in &fr.children {
                push_jsx_child(ch, out);
            }
            out.push(AstKind::JSXClosingFragment(&fr.closing_fragment));
        }
        AstKind::JSXNamespacedName(n) => {
            out.push(AstKind::JSXIdentifier(&n.namespace));
            out.push(AstKind::JSXIdentifier(&n.name));
        }
        AstKind::JSXMemberExpression(m) => {
            match &m.object {
                JSXMemberExpressionObject::IdentifierReference(r) => {
                    out.push(AstKind::IdentifierReference(r));
                }
                JSXMemberExpressionObject::MemberExpression(me) => {
                    out.push(AstKind::JSXMemberExpression(me));
                }
                JSXMemberExpressionObject::ThisExpression(th) => {
                    out.push(AstKind::ThisExpression(th));
                }
            }
            out.push(AstKind::JSXIdentifier(&m.property));
        }
        AstKind::JSXAttribute(a) => {
            match &a.name {
                JSXAttributeName::Identifier(id) => out.push(AstKind::JSXIdentifier(id)),
                JSXAttributeName::NamespacedName(ns) => out.push(AstKind::JSXNamespacedName(ns)),
            }
            if let Some(v) = &a.value {
                match v {
                    JSXAttributeValue::StringLiteral(s) => out.push(AstKind::StringLiteral(s)),
                    JSXAttributeValue::ExpressionContainer(c) => {
                        out.push(AstKind::JSXExpressionContainer(c));
                    }
                    JSXAttributeValue::Element(e) => out.push(AstKind::JSXElement(e)),
                    JSXAttributeValue::Fragment(f) => out.push(AstKind::JSXFragment(f)),
                }
            }
        }
        AstKind::JSXSpreadAttribute(s) => out.push(expr_to_ast_kind(&s.argument)),
        AstKind::JSXExpressionContainer(c) => match &c.expression {
            JSXExpression::EmptyExpression(e) => out.push(AstKind::JSXEmptyExpression(e)),
            _ => out.push(expr_to_ast_kind(c.expression.to_expression())),
        },
        AstKind::JSXSpreadChild(s) => out.push(expr_to_ast_kind(&s.expression)),
        AstKind::V8IntrinsicExpression(v) => {
            out.push(AstKind::IdentifierName(&v.name));
            for arg in &v.arguments {
                match arg {
                    Argument::SpreadElement(s) => out.push(AstKind::SpreadElement(s)),
                    _ => out.push(expr_to_ast_kind(arg.to_expression())),
                }
            }
        }
        AstKind::WithClause(w) => {
            for entry in &w.with_entries {
                out.push(AstKind::ImportAttribute(entry));
            }
        }
        AstKind::ImportAttribute(a) => {
            match &a.key {
                ImportAttributeKey::Identifier(id) => out.push(AstKind::IdentifierName(id)),
                ImportAttributeKey::StringLiteral(s) => out.push(AstKind::StringLiteral(s)),
            }
            out.push(AstKind::StringLiteral(&a.value));
        }
        // Leaf AST nodes.
        AstKind::IdentifierName(_)
        | AstKind::IdentifierReference(_)
        | AstKind::BindingIdentifier(_)
        | AstKind::LabelIdentifier(_)
        | AstKind::PrivateIdentifier(_)
        | AstKind::JSXIdentifier(_)
        | AstKind::JSXText(_)
        | AstKind::JSXOpeningFragment(_)
        | AstKind::JSXClosingFragment(_)
        | AstKind::JSXEmptyExpression(_)
        | AstKind::ThisExpression(_)
        | AstKind::Super(_)
        | AstKind::Elision(_)
        | AstKind::TemplateElement(_)
        | AstKind::ImportMeta(_)
        | AstKind::NewTarget(_)
        | AstKind::Hashbang(_)
        | AstKind::EmptyStatement(_)
        | AstKind::DebuggerStatement(_)
        | AstKind::BooleanLiteral(_)
        | AstKind::NullLiteral(_)
        | AstKind::NumericLiteral(_)
        | AstKind::StringLiteral(_)
        | AstKind::BigIntLiteral(_)
        | AstKind::RegExpLiteral(_)
        | AstKind::TSAnyKeyword(_)
        | AstKind::TSStringKeyword(_)
        | AstKind::TSBooleanKeyword(_)
        | AstKind::TSNumberKeyword(_)
        | AstKind::TSNeverKeyword(_)
        | AstKind::TSIntrinsicKeyword(_)
        | AstKind::TSUnknownKeyword(_)
        | AstKind::TSNullKeyword(_)
        | AstKind::TSUndefinedKeyword(_)
        | AstKind::TSVoidKeyword(_)
        | AstKind::TSSymbolKeyword(_)
        | AstKind::TSThisType(_)
        | AstKind::TSObjectKeyword(_)
        | AstKind::TSBigIntKeyword(_)
        | AstKind::JSDocUnknownType(_) => {}
    }
}

fn push_jsx_child<'a>(ch: &'a JSXChild<'a>, out: &mut Vec<AstKind<'a>>) {
    match ch {
        JSXChild::Text(t) => {
            if t.span.end > t.span.start {
                out.push(AstKind::JSXText(t));
            }
        }
        JSXChild::Element(e) => out.push(AstKind::JSXElement(e)),
        JSXChild::Fragment(f) => out.push(AstKind::JSXFragment(f)),
        JSXChild::ExpressionContainer(c) => out.push(AstKind::JSXExpressionContainer(c)),
        JSXChild::Spread(s) => out.push(AstKind::JSXSpreadChild(s)),
    }
}

// ============================================================================
// Lexical + AST Token Highlighting
// ============================================================================

struct GlobalSpan {
    start: usize,
    end: usize,
    cls: TokenClass,
    bracket_depth: Option<usize>,
    exact_definition_name: Option<String>,
    exact_definition_display_name: Option<String>,
}

fn is_bracket_kind(kind: Kind) -> bool {
    matches!(
        kind,
        Kind::LParen | Kind::RParen | Kind::LBrack | Kind::RBrack | Kind::LCurly | Kind::RCurly
    )
}

fn is_open_bracket_kind(kind: Kind) -> bool {
    matches!(kind, Kind::LParen | Kind::LBrack | Kind::LCurly)
}

fn highlight_from_tokens(
    text: &str,
    line_starts: &[usize],
    tokens: &[Token],
    flat: &FlatAst<'_>,
) -> Vec<Line> {
    let mut global_spans: Vec<GlobalSpan> = Vec::with_capacity(tokens.len() * 2 + 2);
    let mut prev_end = 0usize;
    let mut depth = 0usize;

    for tok in tokens {
        let start = tok.start() as usize;
        let end = (tok.end() as usize).min(text.len());
        if end <= start || start < prev_end {
            continue;
        }
        if start > prev_end {
            classify_trivia(text, prev_end, start, &mut global_spans);
        }

        let kind = tok.kind();
        if kind == Kind::JSXText {
            classify_jsx_text(text, start, end, &mut global_spans);
            prev_end = end;
            continue;
        }

        let mut bracket_depth = None;
        let cls = if is_bracket_kind(kind) {
            if is_open_bracket_kind(kind) {
                bracket_depth = Some(depth);
                depth += 1;
            } else {
                depth = depth.saturating_sub(1);
                bracket_depth = Some(depth);
            }
            TokenClass::Bracket
        } else {
            classify_non_bracket_token(tok, text, flat)
        };

        let target = flat.call_targets.get(&(tok.start(), tok.end()));
        global_spans.push(GlobalSpan {
            start,
            end,
            cls,
            bracket_depth,
            exact_definition_name: target.map(|t| t.0.clone()),
            exact_definition_display_name: target.map(|t| t.1.clone()),
        });
        prev_end = end;
    }

    if prev_end < text.len() {
        classify_trivia(text, prev_end, text.len(), &mut global_spans);
    }

    spans_to_lines(text, line_starts, &global_spans)
}

fn classify_jsx_text(text: &str, start: usize, end: usize, out: &mut Vec<GlobalSpan>) {
    let slice = &text[start..end];
    let mut iter = slice.char_indices().peekable();
    while let Some((rel, ch)) = iter.next() {
        let is_ws = ch.is_whitespace();
        let mut seg_end = rel + ch.len_utf8();
        while let Some(&(nrel, nch)) = iter.peek() {
            if nch.is_whitespace() != is_ws {
                break;
            }
            iter.next();
            seg_end = nrel + nch.len_utf8();
        }
        out.push(GlobalSpan {
            start: start + rel,
            end: start + seg_end,
            cls: if is_ws {
                TokenClass::Whitespace
            } else {
                TokenClass::Plain
            },
            bracket_depth: None,
            exact_definition_name: None,
            exact_definition_display_name: None,
        });
    }
}

fn classify_trivia(text: &str, start: usize, end: usize, out: &mut Vec<GlobalSpan>) {
    let bytes = text.as_bytes();
    let mut i = start;
    while i < end {
        if i + 1 < end && bytes[i] == b'/' && bytes[i + 1] == b'/' {
            let mut j = i + 2;
            while j < end && bytes[j] != b'\n' {
                j += 1;
            }
            out.push(GlobalSpan {
                start: i,
                end: j,
                cls: TokenClass::Comment,
                bracket_depth: None,
                exact_definition_name: None,
                exact_definition_display_name: None,
            });
            i = j;
        } else if i + 1 < end && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            let mut j = i + 2;
            while j + 1 < end && !(bytes[j] == b'*' && bytes[j + 1] == b'/') {
                j += 1;
            }
            j = end.min(j + 2);
            let is_doc = i + 3 < end && bytes[i + 2] == b'*' && bytes[i + 3] != b'/';
            out.push(GlobalSpan {
                start: i,
                end: j,
                cls: if is_doc {
                    TokenClass::DocComment
                } else {
                    TokenClass::Comment
                },
                bracket_depth: None,
                exact_definition_name: None,
                exact_definition_display_name: None,
            });
            i = j;
        } else {
            let mut j = i;
            while j < end {
                if j + 1 < end
                    && bytes[j] == b'/'
                    && (bytes[j + 1] == b'/' || bytes[j + 1] == b'*')
                {
                    break;
                }
                j += 1;
            }
            out.push(GlobalSpan {
                start: i,
                end: j,
                cls: TokenClass::Whitespace,
                bracket_depth: None,
                exact_definition_name: None,
                exact_definition_display_name: None,
            });
            i = j;
        }
    }
}

fn classify_non_bracket_token(tok: &Token, text: &str, flat: &FlatAst<'_>) -> TokenClass {
    let kind = tok.kind();

    if let Some(&ident_idx) = flat.ident_by_span.get(&(tok.start(), tok.end())) {
        let is_as_const = kind == Kind::Const
            && flat.nodes[ident_idx]
                .parent
                .is_some_and(|p| matches!(flat.nodes[p].kind, AstKind::TSTypeReference(_)));
        let is_class_constructor = kind == Kind::Constructor
            && flat.nodes[ident_idx].parent.is_some_and(|p| {
                matches!(
                    flat.nodes[p].kind,
                    AstKind::MethodDefinition(m) if m.kind == MethodDefinitionKind::Constructor
                )
            });
        if !is_as_const && !is_class_constructor {
            return classify_identifier(ident_idx, text, flat);
        }
    }

    match kind {
        Kind::HashbangComment => TokenClass::Comment,
        Kind::True | Kind::False => TokenClass::Boolean,
        Kind::Null => TokenClass::Keyword,
        Kind::String
        | Kind::Number
        | Kind::Boolean
        | Kind::Any
        | Kind::Unknown
        | Kind::Object
        | Kind::Void
        | Kind::Never
        | Kind::Symbol
        | Kind::BigInt
        | Kind::Undefined => TokenClass::TypeKeyword,
        Kind::Const
        | Kind::Let
        | Kind::Var
        | Kind::Function
        | Kind::Class
        | Kind::Interface
        | Kind::Enum
        | Kind::Import
        | Kind::Export
        | Kind::Type
        | Kind::Namespace
        | Kind::Module
        | Kind::Declare
        | Kind::Abstract
        | Kind::Readonly
        | Kind::Static
        | Kind::Public
        | Kind::Private
        | Kind::Protected
        | Kind::Async => TokenClass::StorageKeyword,
        Kind::Return
        | Kind::If
        | Kind::Else
        | Kind::For
        | Kind::While
        | Kind::Do
        | Kind::Switch
        | Kind::Case
        | Kind::Default
        | Kind::Break
        | Kind::Continue
        | Kind::Throw
        | Kind::Try
        | Kind::Catch
        | Kind::Finally
        | Kind::Await
        | Kind::Yield
        | Kind::New
        | Kind::In
        | Kind::Of
        | Kind::Instanceof
        | Kind::Typeof
        | Kind::Delete => TokenClass::ControlKeyword,
        k if k.is_any_keyword() => TokenClass::Keyword,
        Kind::Semicolon | Kind::Comma | Kind::Dot | Kind::QuestionDot | Kind::Colon => {
            TokenClass::Punctuation
        }
        Kind::Str => TokenClass::String,
        k if k.is_number() => TokenClass::Number,
        Kind::RegExp => TokenClass::Regex,
        Kind::NoSubstitutionTemplate
        | Kind::TemplateHead
        | Kind::TemplateMiddle
        | Kind::TemplateTail => TokenClass::Template,
        Kind::Ident | Kind::PrivateIdentifier => TokenClass::Identifier,
        Kind::Amp
        | Kind::Amp2
        | Kind::Amp2Eq
        | Kind::AmpEq
        | Kind::Bang
        | Kind::Caret
        | Kind::CaretEq
        | Kind::Dot3
        | Kind::Eq
        | Kind::Eq2
        | Kind::Eq3
        | Kind::GtEq
        | Kind::LAngle
        | Kind::LtEq
        | Kind::Minus
        | Kind::Minus2
        | Kind::MinusEq
        | Kind::Neq
        | Kind::Neq2
        | Kind::Percent
        | Kind::PercentEq
        | Kind::Pipe
        | Kind::Pipe2
        | Kind::Pipe2Eq
        | Kind::PipeEq
        | Kind::Plus
        | Kind::Plus2
        | Kind::PlusEq
        | Kind::Question
        | Kind::Question2
        | Kind::Question2Eq
        | Kind::RAngle
        | Kind::ShiftLeft
        | Kind::ShiftLeftEq
        | Kind::ShiftRight
        | Kind::ShiftRight3
        | Kind::ShiftRight3Eq
        | Kind::ShiftRightEq
        | Kind::Slash
        | Kind::SlashEq
        | Kind::Star
        | Kind::Star2
        | Kind::Star2Eq
        | Kind::StarEq
        | Kind::Tilde
        | Kind::Arrow
        | Kind::At => TokenClass::Operator,
        _ => TokenClass::Plain,
    }
}

fn classify_identifier(ident_idx: usize, text: &str, flat: &FlatAst<'_>) -> TokenClass {
    let ident_span = flat.nodes[ident_idx].span;
    let Some(parent_idx) = flat.nodes[ident_idx].parent else {
        return TokenClass::Identifier;
    };

    if is_type_position(ident_idx, flat) {
        return TokenClass::TypeName;
    }

    match flat.nodes[parent_idx].kind {
        AstKind::Function(f) if f.id.as_ref().is_some_and(|id| id.span == ident_span) => {
            TokenClass::FunctionName
        }
        AstKind::MethodDefinition(m)
            if !m.computed
                && m.kind != MethodDefinitionKind::Constructor
                && m.key.span() == ident_span =>
        {
            TokenClass::FunctionName
        }
        AstKind::TSMethodSignature(m) if !m.computed && m.key.span() == ident_span => {
            TokenClass::FunctionName
        }
        AstKind::TSInterfaceDeclaration(d) if d.id.span == ident_span => TokenClass::InterfaceName,
        AstKind::Class(c) if c.id.as_ref().is_some_and(|id| id.span == ident_span) => {
            TokenClass::TypeName
        }
        AstKind::Class(c)
            if c.heritage
                .as_ref()
                .is_some_and(|h| h.expression.span() == ident_span) =>
        {
            TokenClass::TypeName
        }
        AstKind::TSTypeAliasDeclaration(d) if d.id.span == ident_span => TokenClass::TypeName,
        AstKind::TSEnumDeclaration(d) if d.id.span == ident_span => TokenClass::TypeName,
        AstKind::FormalParameter(p) if p.pattern.span() == ident_span => TokenClass::Parameter,
        AstKind::BindingRestElement(r) if r.argument.span() == ident_span => {
            if flat.nodes[parent_idx]
                .parent
                .is_some_and(|gp| matches!(flat.nodes[gp].kind, AstKind::FormalParameterRest(_)))
            {
                TokenClass::Parameter
            } else {
                TokenClass::Binding
            }
        }
        AstKind::VariableDeclarator(d) if d.id.span() == ident_span => TokenClass::Binding,
        AstKind::CatchParameter(p) if p.pattern.span() == ident_span => TokenClass::Binding,
        AstKind::BindingProperty(p) if p.value.span() == ident_span => TokenClass::Binding,
        AstKind::ArrayPattern(_) => TokenClass::Binding,
        AstKind::AssignmentPattern(p) if p.left.span() == ident_span => TokenClass::Binding,
        AstKind::ObjectProperty(p) => {
            if p.shorthand {
                TokenClass::Identifier
            } else if !p.computed && p.key.span() == ident_span {
                if p.method || p.kind != PropertyKind::Init {
                    TokenClass::FunctionName
                } else if in_schema(parent_idx, text, flat) {
                    TokenClass::SchemaKey
                } else {
                    TokenClass::PropertyName
                }
            } else {
                TokenClass::Identifier
            }
        }
        AstKind::TSPropertySignature(p) if !p.computed && p.key.span() == ident_span => {
            TokenClass::PropertyName
        }
        AstKind::PropertyDefinition(p) if !p.computed && p.key.span() == ident_span => {
            TokenClass::PropertyName
        }
        AstKind::AccessorProperty(p) if !p.computed && p.key.span() == ident_span => {
            TokenClass::PropertyName
        }
        AstKind::TSEnumMember(m) if m.id.span() == ident_span => TokenClass::PropertyName,
        AstKind::StaticMemberExpression(m) if m.property.span == ident_span => {
            TokenClass::PropertyName
        }
        AstKind::PrivateFieldExpression(m) if m.field.span == ident_span => {
            TokenClass::PropertyName
        }
        AstKind::CallExpression(c) if c.callee.span() == ident_span => TokenClass::CallName,
        AstKind::NewExpression(n) if n.callee.span() == ident_span => TokenClass::CallName,
        _ => TokenClass::Identifier,
    }
}

fn is_type_position(ident_idx: usize, flat: &FlatAst<'_>) -> bool {
    let mut cur = flat.nodes[ident_idx].parent;
    while let Some(idx) = cur {
        match flat.nodes[idx].kind {
            AstKind::TSQualifiedName(_) | AstKind::TSImportTypeQualifiedName(_) => {
                cur = flat.nodes[idx].parent;
            }
            AstKind::TSTypeReference(_)
            | AstKind::TSTypeParameter(_)
            | AstKind::TSTypeParameterDeclaration(_)
            | AstKind::TSTypeQuery(_)
            | AstKind::TSInterfaceHeritage(_)
            | AstKind::TSClassImplements(_)
            | AstKind::TSTypePredicate(_)
            | AstKind::TSImportType(_)
            | AstKind::TSMappedType(_)
            | AstKind::TSNamedTupleMember(_)
            | AstKind::TSLiteralType(_) => return true,
            _ => return false,
        }
    }
    false
}

fn in_schema(start_idx: usize, text: &str, flat: &FlatAst<'_>) -> bool {
    let mut cur = flat.nodes[start_idx].parent;
    while let Some(idx) = cur {
        match flat.nodes[idx].kind {
            AstKind::ObjectExpression(obj) => {
                if flat.schema_set.contains(&(obj.span.start, obj.span.end)) {
                    return true;
                }
            }
            AstKind::TSSatisfiesExpression(sat) => {
                return slice_span(text, sat.type_annotation.span()).contains("Schema");
            }
            AstKind::Function(_)
            | AstKind::ArrowFunctionExpression(_)
            | AstKind::MethodDefinition(_) => return false,
            AstKind::ObjectProperty(p) if p.method || p.kind != PropertyKind::Init => return false,
            _ => {}
        }
        cur = flat.nodes[idx].parent;
    }
    false
}

fn spans_to_lines(text: &str, line_starts: &[usize], spans: &[GlobalSpan]) -> Vec<Line> {
    let count = line_starts.len();
    let mut line_spans: Vec<Vec<Span>> = (0..count).map(|_| Vec::new()).collect();
    let mut line_col = vec![0usize; count];

    for span in spans {
        let mut li = line_index_of(line_starts, span.start);
        let mut pos = span.start;
        while pos < span.end && li < count {
            let line_end = if li + 1 < count {
                line_starts[li + 1] - 1
            } else {
                text.len()
            };
            let seg_end = span.end.min(line_end);
            let shown = seg_end > pos || (line_starts[li] == line_end && span.cls.is_comment());
            if shown {
                let seg_text = &text[pos..seg_end];
                let mut model_span = Span::simple(line_col[li], seg_text, span.cls);
                model_span.set_bracket_depth(span.bracket_depth);
                if pos == span.start {
                    model_span.set_exact_definition_name(span.exact_definition_name.clone());
                    model_span.set_exact_definition_display_name(
                        span.exact_definition_display_name.clone(),
                    );
                }
                line_col[li] += seg_text.chars().count();
                line_spans[li].push(model_span);
            }
            pos = line_end + 1;
            li += 1;
        }
    }

    let mut out = Vec::with_capacity(count);
    for (li, spans_for_line) in line_spans.into_iter().enumerate() {
        let line_end = if li + 1 < count {
            line_starts[li + 1] - 1
        } else {
            text.len()
        };
        out.push(Line::with_spans(&text[line_starts[li]..line_end], spans_for_line));
    }
    out
}

// ============================================================================
// Iterative StructureNode Tree Construction & Metadata Extraction
// ============================================================================

struct Desc {
    kind: StructureKind,
    label: String,
    name: Option<String>,
    name_offset: Option<usize>,
    recurse_into: Vec<usize>,
    meta: Option<NodeMeta>,
    override_ast_kind: Option<&'static str>,
}

fn build_structure_tree(
    text: &str,
    flat: &FlatAst<'_>,
    line_starts: &[usize],
    columns: &CodePointColumns,
    definitions: &mut HashMap<String, Vec<Definition>>,
) -> Vec<StructureNode> {
    enum Step {
        Build { idx: usize, depth: usize },
        Finish { mark: usize },
    }

    let mut stack: Vec<Step> = Vec::new();
    for &child_idx in flat.nodes[0].children.iter().rev() {
        let sp = flat.nodes[child_idx].span;
        if sp.end > sp.start {
            stack.push(Step::Build {
                idx: child_idx,
                depth: 0,
            });
        }
    }

    let mut built: Vec<StructureNode> = Vec::new();

    while let Some(step) = stack.pop() {
        match step {
            Step::Build { idx, depth } => {
                let base_span = flat.nodes[idx].span;
                let mut layers = vec![idx];
                let mut inner = idx;
                loop {
                    let kids = &flat.nodes[inner].children;
                    if kids.len() == 1 && flat.nodes[kids[0]].span == base_span {
                        inner = kids[0];
                        layers.push(inner);
                    } else {
                        break;
                    }
                }

                let mut desc = describe_merged(&layers, text, flat);

                // Merge any chosen child whose span matches `base_span` so no two
                // StructureNodes ever cover the same `[start_offset, end_offset)`.
                loop {
                    if desc.recurse_into.len() == 1 {
                        let only = desc.recurse_into[0];
                        if flat.nodes[only].span == base_span {
                            if !layers.contains(&only) {
                                layers.push(only);
                            }
                            desc.recurse_into = flat.nodes[only].children.clone();
                            continue;
                        }
                    }
                    break;
                }

                let start = base_span.start as usize;
                let end = base_span.end as usize;
                let start_line = line_index_of(line_starts, start);
                let end_probe = if end > start { end - 1 } else { start };
                let end_line = line_index_of(line_starts, end_probe);

                let mut ast_kinds = Vec::with_capacity(layers.len());
                for (li, &layer_idx) in layers.iter().enumerate() {
                    let kind_name = if li == 0
                        && let Some(ov) = desc.override_ast_kind
                    {
                        ov
                    } else {
                        syntax_kind_name(flat.nodes[layer_idx].kind, layer_idx, flat)
                    };
                    if !ast_kinds.iter().any(|k: &String| k == kind_name) {
                        ast_kinds.push(kind_name.to_owned());
                    }
                }

                if let Some(ref name) = desc.name {
                    definitions
                        .entry(name.clone())
                        .or_default()
                        .push(Definition {
                            name: name.clone(),
                            kind: desc.kind,
                            start_line,
                            end_line,
                            start_offset: start,
                            end_offset: end,
                        });
                }

                let mark = built.len();
                built.push(StructureNode {
                    kind: desc.kind,
                    label: desc.label,
                    name: desc.name,
                    name_offset: desc.name_offset,
                    start_line,
                    end_line,
                    start_col: columns.column_of(start_line, start),
                    end_col: columns.column_of(end_line, end),
                    start_offset: start,
                    end_offset: end,
                    depth,
                    children: Vec::new(),
                    meta: desc.meta.map(Arc::new),
                    ast_kinds,
                });

                let valid_children: Vec<usize> = desc
                    .recurse_into
                    .into_iter()
                    .filter(|&cid| {
                        let sp = flat.nodes[cid].span;
                        sp.end > sp.start && sp != base_span
                    })
                    .collect();

                if !valid_children.is_empty() {
                    stack.push(Step::Finish { mark });
                    for cid in valid_children.into_iter().rev() {
                        stack.push(Step::Build {
                            idx: cid,
                            depth: depth + 1,
                        });
                    }
                }
            }
            Step::Finish { mark } => {
                let children = built.split_off(mark + 1);
                built[mark].children = children;
            }
        }
    }

    built
}

fn describe_merged(layers: &[usize], text: &str, flat: &FlatAst<'_>) -> Desc {
    for &layer_idx in layers {
        if let Some(d) = classify_node(layer_idx, text, flat) {
            return d;
        }
    }
    let innermost = *layers.last().unwrap();
    Desc {
        kind: StructureKind::Node,
        label: generic_label(flat.nodes[innermost].kind, text, innermost, flat),
        name: None,
        name_offset: None,
        recurse_into: flat.nodes[innermost].children.clone(),
        meta: None,
        override_ast_kind: None,
    }
}

fn classify_node(idx: usize, text: &str, flat: &FlatAst<'_>) -> Option<Desc> {
    let kind = flat.nodes[idx].kind;
    match kind {
        AstKind::ImportDeclaration(imp) => Some(Desc {
            kind: StructureKind::Import,
            label: span_first_line(text, imp.span, 48),
            name: None,
            name_offset: None,
            recurse_into: Vec::new(),
            meta: Some(import_meta(imp, text)),
            override_ast_kind: None,
        }),
        AstKind::TSImportEqualsDeclaration(imp) => Some(Desc {
            kind: StructureKind::Import,
            label: span_first_line(text, imp.span, 48),
            name: None,
            name_offset: None,
            recurse_into: Vec::new(),
            meta: None,
            override_ast_kind: None,
        }),
        AstKind::ExportDeclaration(ed) => classify_exported_declaration(idx, &ed.declaration, text, flat),
        AstKind::ExportDefaultDeclaration(ed) => match &ed.declaration {
            ExportDefaultDeclarationKind::FunctionDeclaration(f) => {
                let fn_idx = flat.find_child_by_span(idx, f.span).unwrap_or(idx);
                let mut d = classify_function_decl(fn_idx, f, text, flat);
                d.override_ast_kind = Some("FunctionDeclaration");
                Some(d)
            }
            ExportDefaultDeclarationKind::ClassDeclaration(c) => {
                let cls_idx = flat.find_child_by_span(idx, c.span).unwrap_or(idx);
                let mut d = classify_class_decl(cls_idx, c, flat);
                d.override_ast_kind = Some("ClassDeclaration");
                Some(d)
            }
            ExportDefaultDeclarationKind::TSInterfaceDeclaration(i) => {
                let mut d = classify_interface_decl(i, text);
                d.override_ast_kind = Some("InterfaceDeclaration");
                Some(d)
            }
            _ => {
                let expr = ed.declaration.to_expression();
                let expr_idx = flat.find_child_by_span(idx, expr.span());
                Some(Desc {
                    kind: StructureKind::Export,
                    label: span_first_line(text, ed.span, 48),
                    name: None,
                    name_offset: None,
                    recurse_into: expr_idx.into_iter().collect(),
                    meta: None,
                    override_ast_kind: None,
                })
            }
        },
        AstKind::TSExportAssignment(ea) => {
            let expr_idx = flat.find_child_by_span(idx, ea.expression.span());
            Some(Desc {
                kind: StructureKind::Export,
                label: span_first_line(text, ea.span, 48),
                name: None,
                name_offset: None,
                recurse_into: expr_idx.into_iter().collect(),
                meta: None,
                override_ast_kind: None,
            })
        }
        AstKind::ExportNamedDeclaration(_)
        | AstKind::ExportFromDeclaration(_)
        | AstKind::ExportAllDeclaration(_)
        | AstKind::TSNamespaceExportDeclaration(_) => Some(Desc {
            kind: StructureKind::Export,
            label: span_first_line(text, kind.span(), 48),
            name: None,
            name_offset: None,
            recurse_into: Vec::new(),
            meta: None,
            override_ast_kind: None,
        }),
        AstKind::Function(f) => {
            if matches!(
                f.r#type,
                FunctionType::FunctionDeclaration | FunctionType::TSDeclareFunction
            ) {
                Some(classify_function_decl(idx, f, text, flat))
            } else {
                Some(classify_closure_fn(idx, f, text, flat))
            }
        }
        AstKind::MethodDefinition(m) => {
            let is_ctor = m.kind == MethodDefinitionKind::Constructor;
            let raw_name = if is_ctor {
                "constructor".to_owned()
            } else {
                property_key_text(&m.key, text)
            };
            let body_idx = m
                .value
                .body
                .as_ref()
                .and_then(|b| flat.find_child_by_span(idx, b.span));
            Some(Desc {
                kind: StructureKind::Method,
                label: format!("ƒ {raw_name}"),
                name: if is_ctor { None } else { Some(raw_name) },
                name_offset: if is_ctor {
                    None
                } else {
                    Some(m.key.span().start as usize)
                },
                recurse_into: body_idx.into_iter().collect(),
                meta: Some(closure_meta_from_function(&m.value, text)),
                override_ast_kind: None,
            })
        }
        AstKind::ObjectProperty(p) if p.method || p.kind != PropertyKind::Init => {
            let raw_name = property_key_text(&p.key, text);
            let (recurse_into, meta) = if let Expression::FunctionExpression(f) = &p.value {
                let body_idx = f
                    .body
                    .as_ref()
                    .and_then(|b| flat.find_child_by_span(idx, b.span));
                (
                    body_idx.into_iter().collect(),
                    Some(closure_meta_from_function(f, text)),
                )
            } else {
                (Vec::new(), None)
            };
            Some(Desc {
                kind: StructureKind::Method,
                label: format!("ƒ {raw_name}"),
                name: Some(raw_name),
                name_offset: Some(p.key.span().start as usize),
                recurse_into,
                meta,
                override_ast_kind: None,
            })
        }
        AstKind::Class(c) if c.r#type == ClassType::ClassDeclaration => {
            Some(classify_class_decl(idx, c, flat))
        }
        AstKind::TSInterfaceDeclaration(i) => Some(classify_interface_decl(i, text)),
        AstKind::TSTypeAliasDeclaration(t) => Some(classify_type_alias_decl(t, text)),
        AstKind::TSEnumDeclaration(e) => Some(classify_enum_decl(e)),
        AstKind::TSNamespaceDeclaration(n) => {
            let name = n.id.name.as_str().to_owned();
            let body_span = n.body.span();
            let body_idx = flat.find_child_by_span(idx, body_span);
            Some(Desc {
                kind: StructureKind::Class,
                label: format!("namespace {name}"),
                name: Some(name),
                name_offset: Some(n.id.span.start as usize),
                recurse_into: body_idx.into_iter().collect(),
                meta: None,
                override_ast_kind: None,
            })
        }
        AstKind::TSExternalModuleDeclaration(n) => {
            let label = format!("namespace {}", span_first_line(text, n.id.span, 24));
            let body_idx = n
                .body
                .as_ref()
                .and_then(|b| flat.find_child_by_span(idx, b.span));
            Some(Desc {
                kind: StructureKind::Class,
                label,
                name: None,
                name_offset: None,
                recurse_into: body_idx.into_iter().collect(),
                meta: None,
                override_ast_kind: None,
            })
        }
        AstKind::VariableDeclaration(vd) => {
            let in_for_header = flat.nodes[idx].parent.is_some_and(|p| {
                matches!(
                    flat.nodes[p].kind,
                    AstKind::ForStatement(_)
                        | AstKind::ForInStatement(_)
                        | AstKind::ForOfStatement(_)
                )
            });
            if in_for_header {
                return None;
            }
            if vd.declarations.len() == 1 {
                let decl = &vd.declarations[0];
                let decl_idx = flat.find_child_by_span(idx, decl.span).unwrap_or(idx);
                Some(binding_desc(decl_idx, decl, text, flat))
            } else {
                None
            }
        }
        AstKind::VariableDeclarator(decl) => {
            let single_parent = flat.nodes[idx].parent.is_some_and(|p| {
                matches!(
                    flat.nodes[p].kind,
                    AstKind::VariableDeclaration(vd) if vd.declarations.len() == 1
                )
            });
            if single_parent {
                None
            } else {
                Some(binding_desc(idx, decl, text, flat))
            }
        }
        AstKind::ExpressionStatement(es) => Some(expression_statement_desc(idx, &es.expression, text, flat)),
        AstKind::ReturnStatement(ret) => {
            let expr_idx = ret
                .argument
                .as_ref()
                .and_then(|a| flat.find_child_by_span(idx, a.span()));
            Some(Desc {
                kind: StructureKind::Return,
                label: format!("return{}", return_suffix(ret.argument.as_ref(), text)),
                name: None,
                name_offset: None,
                recurse_into: expr_idx.into_iter().collect(),
                meta: None,
                override_ast_kind: None,
            })
        }
        AstKind::ThrowStatement(th) => {
            let expr_idx = flat.find_child_by_span(idx, th.argument.span());
            Some(Desc {
                kind: StructureKind::Statement,
                label: format!("throw {}", span_first_line(text, th.argument.span(), 40)),
                name: None,
                name_offset: None,
                recurse_into: expr_idx.into_iter().collect(),
                meta: None,
                override_ast_kind: None,
            })
        }
        AstKind::IfStatement(s) => Some(Desc {
            kind: StructureKind::Control,
            label: format!("if ({})", span_first_line(text, s.test.span(), 32)),
            name: None,
            name_offset: None,
            recurse_into: flat.nodes[idx].children.clone(),
            meta: None,
            override_ast_kind: None,
        }),
        AstKind::WhileStatement(s) => Some(Desc {
            kind: StructureKind::Control,
            label: format!("while ({})", span_first_line(text, s.test.span(), 32)),
            name: None,
            name_offset: None,
            recurse_into: flat.nodes[idx].children.clone(),
            meta: None,
            override_ast_kind: None,
        }),
        AstKind::DoWhileStatement(_) => Some(Desc {
            kind: StructureKind::Control,
            label: "do … while".to_owned(),
            name: None,
            name_offset: None,
            recurse_into: flat.nodes[idx].children.clone(),
            meta: None,
            override_ast_kind: None,
        }),
        AstKind::SwitchStatement(s) => Some(Desc {
            kind: StructureKind::Control,
            label: format!(
                "switch ({})",
                span_first_line(text, s.discriminant.span(), 32)
            ),
            name: None,
            name_offset: None,
            recurse_into: flat.nodes[idx].children.clone(),
            meta: None,
            override_ast_kind: None,
        }),
        AstKind::ForStatement(_) => Some(Desc {
            kind: StructureKind::Control,
            label: "for (…)".to_owned(),
            name: None,
            name_offset: None,
            recurse_into: flat.nodes[idx].children.clone(),
            meta: None,
            override_ast_kind: None,
        }),
        AstKind::ForOfStatement(_) => Some(Desc {
            kind: StructureKind::Control,
            label: "for (… of …)".to_owned(),
            name: None,
            name_offset: None,
            recurse_into: flat.nodes[idx].children.clone(),
            meta: None,
            override_ast_kind: None,
        }),
        AstKind::ForInStatement(_) => Some(Desc {
            kind: StructureKind::Control,
            label: "for (… in …)".to_owned(),
            name: None,
            name_offset: None,
            recurse_into: flat.nodes[idx].children.clone(),
            meta: None,
            override_ast_kind: None,
        }),
        AstKind::TryStatement(_) => Some(Desc {
            kind: StructureKind::Control,
            label: "try".to_owned(),
            name: None,
            name_offset: None,
            recurse_into: flat.nodes[idx].children.clone(),
            meta: None,
            override_ast_kind: None,
        }),
        AstKind::LabeledStatement(s) => {
            let stmt_idx = flat.find_child_by_span(idx, s.body.span());
            Some(Desc {
                kind: StructureKind::Statement,
                label: format!("{}:", s.label.name.as_str()),
                name: None,
                name_offset: None,
                recurse_into: stmt_idx.into_iter().collect(),
                meta: None,
                override_ast_kind: None,
            })
        }
        AstKind::BreakStatement(_)
        | AstKind::ContinueStatement(_)
        | AstKind::EmptyStatement(_)
        | AstKind::DebuggerStatement(_) => Some(Desc {
            kind: StructureKind::Statement,
            label: span_first_line(text, kind.span(), 32),
            name: None,
            name_offset: None,
            recurse_into: Vec::new(),
            meta: None,
            override_ast_kind: None,
        }),
        AstKind::WithStatement(_) | AstKind::Directive(_) => Some(Desc {
            kind: StructureKind::Statement,
            label: span_first_line(text, kind.span(), 40),
            name: None,
            name_offset: None,
            recurse_into: flat.nodes[idx].children.clone(),
            meta: None,
            override_ast_kind: None,
        }),
        AstKind::ArrowFunctionExpression(arrow) => Some(classify_closure_arrow(idx, arrow, text, flat)),
        AstKind::ObjectExpression(obj)
            if flat.schema_set.contains(&(obj.span.start, obj.span.end)) =>
        {
            Some(Desc {
                kind: StructureKind::Schema,
                label: format!("schema {{{}}}", object_keys(obj)),
                name: None,
                name_offset: None,
                recurse_into: Vec::new(),
                meta: Some(NodeMeta::Schema(parse_schema_object(obj, text))),
                override_ast_kind: None,
            })
        }
        _ => None,
    }
}

fn classify_exported_declaration(
    export_idx: usize,
    decl: &Declaration<'_>,
    text: &str,
    flat: &FlatAst<'_>,
) -> Option<Desc> {
    let decl_span = decl.span();
    let decl_idx = flat.find_child_by_span(export_idx, decl_span).unwrap_or(export_idx);
    match decl {
        Declaration::VariableDeclaration(vd) => {
            if vd.declarations.len() == 1 {
                let d0 = &vd.declarations[0];
                let d0_idx = flat.find_child_by_span(decl_idx, d0.span).unwrap_or(decl_idx);
                let mut desc = binding_desc(d0_idx, d0, text, flat);
                desc.override_ast_kind = Some("VariableStatement");
                Some(desc)
            } else {
                Some(Desc {
                    kind: StructureKind::Node,
                    label: span_first_line(text, flat.nodes[export_idx].span, 48),
                    name: None,
                    name_offset: None,
                    recurse_into: flat.nodes[decl_idx].children.clone(),
                    meta: None,
                    override_ast_kind: Some("VariableStatement"),
                })
            }
        }
        Declaration::FunctionDeclaration(f) => {
            let mut d = classify_function_decl(decl_idx, f, text, flat);
            d.override_ast_kind = Some("FunctionDeclaration");
            Some(d)
        }
        Declaration::ClassDeclaration(c) => {
            let mut d = classify_class_decl(decl_idx, c, flat);
            d.override_ast_kind = Some("ClassDeclaration");
            Some(d)
        }
        Declaration::TSInterfaceDeclaration(i) => {
            let mut d = classify_interface_decl(i, text);
            d.override_ast_kind = Some("InterfaceDeclaration");
            Some(d)
        }
        Declaration::TSTypeAliasDeclaration(t) => {
            let mut d = classify_type_alias_decl(t, text);
            d.override_ast_kind = Some("TypeAliasDeclaration");
            Some(d)
        }
        Declaration::TSEnumDeclaration(e) => {
            let mut d = classify_enum_decl(e);
            d.override_ast_kind = Some("EnumDeclaration");
            Some(d)
        }
        _ => classify_node(decl_idx, text, flat),
    }
}

fn classify_function_decl(
    fn_idx: usize,
    f: &Function<'_>,
    text: &str,
    flat: &FlatAst<'_>,
) -> Desc {
    let name = f
        .id
        .as_ref()
        .map_or_else(|| "ƒ".to_owned(), |id| id.name.as_str().to_owned());
    let name_offset = f.id.as_ref().map(|id| id.span.start as usize);
    let body_idx = f
        .body
        .as_ref()
        .and_then(|b| flat.find_child_by_span(fn_idx, b.span));
    Desc {
        kind: StructureKind::Function,
        label: format!("ƒ {name}"),
        name: Some(name),
        name_offset,
        recurse_into: body_idx.into_iter().collect(),
        meta: Some(closure_meta_from_function(f, text)),
        override_ast_kind: None,
    }
}

fn classify_closure_fn(
    fn_idx: usize,
    f: &Function<'_>,
    text: &str,
    flat: &FlatAst<'_>,
) -> Desc {
    let body_idx = f
        .body
        .as_ref()
        .and_then(|b| flat.find_child_by_span(fn_idx, b.span));
    Desc {
        kind: StructureKind::Closure,
        label: format!("λ{}", param_list(&f.params, text)),
        name: None,
        name_offset: None,
        recurse_into: body_idx.into_iter().collect(),
        meta: Some(closure_meta_from_function(f, text)),
        override_ast_kind: None,
    }
}

fn classify_closure_arrow(
    arrow_idx: usize,
    arrow: &ArrowFunctionExpression<'_>,
    text: &str,
    flat: &FlatAst<'_>,
) -> Desc {
    let body_span = arrow.body.span();
    let body_idx = flat.find_child_by_span(arrow_idx, body_span);
    Desc {
        kind: StructureKind::Closure,
        label: format!("λ{}", param_list(&arrow.params, text)),
        name: None,
        name_offset: None,
        recurse_into: body_idx.into_iter().collect(),
        meta: Some(closure_meta_from_arrow(arrow, text)),
        override_ast_kind: None,
    }
}

fn classify_class_decl(cls_idx: usize, c: &Class<'_>, flat: &FlatAst<'_>) -> Desc {
    let name = c
        .id
        .as_ref()
        .map_or_else(|| "class".to_owned(), |id| id.name.as_str().to_owned());
    let name_offset = c.id.as_ref().map(|id| id.span.start as usize);
    let member_indices: Vec<usize> = c
        .body
        .body
        .iter()
        .filter_map(|el| flat.find_child_by_span(cls_idx, el.span()))
        .collect();
    Desc {
        kind: StructureKind::Class,
        label: format!("class {name}"),
        name: Some(name),
        name_offset,
        recurse_into: member_indices,
        meta: None,
        override_ast_kind: None,
    }
}

fn classify_interface_decl(i: &TSInterfaceDeclaration<'_>, text: &str) -> Desc {
    let name = i.id.name.as_str().to_owned();
    Desc {
        kind: StructureKind::Interface,
        label: format!("interface {name}"),
        name: Some(name),
        name_offset: Some(i.id.span.start as usize),
        recurse_into: Vec::new(),
        meta: Some(NodeMeta::Type {
            form: TypeForm::Interface,
            members: members_of(&i.body.body, text),
            alias_text: None,
        }),
        override_ast_kind: None,
    }
}

fn classify_type_alias_decl(t: &TSTypeAliasDeclaration<'_>, text: &str) -> Desc {
    let name = t.id.name.as_str().to_owned();
    let meta = if let TSType::TSTypeLiteral(lit) = &t.type_annotation {
        NodeMeta::Type {
            form: TypeForm::Alias,
            members: members_of(&lit.members, text),
            alias_text: None,
        }
    } else {
        NodeMeta::Type {
            form: TypeForm::Alias,
            members: Vec::new(),
            alias_text: Some(span_first_line(text, t.type_annotation.span(), 64)),
        }
    };
    Desc {
        kind: StructureKind::TypeAlias,
        label: format!("type {name}"),
        name: Some(name),
        name_offset: Some(t.id.span.start as usize),
        recurse_into: Vec::new(),
        meta: Some(meta),
        override_ast_kind: None,
    }
}

fn classify_enum_decl(e: &TSEnumDeclaration<'_>) -> Desc {
    let name = e.id.name.as_str().to_owned();
    Desc {
        kind: StructureKind::TypeAlias,
        label: format!("enum {name}"),
        name: Some(name),
        name_offset: Some(e.id.span.start as usize),
        recurse_into: Vec::new(),
        meta: None,
        override_ast_kind: None,
    }
}

fn binding_desc(
    decl_idx: usize,
    decl: &VariableDeclarator<'_>,
    text: &str,
    flat: &FlatAst<'_>,
) -> Desc {
    let name = binding_pattern_name(&decl.id, text);
    let name_offset = Some(decl.id.span().start as usize);
    let Some(init) = &decl.init else {
        return Desc {
            kind: StructureKind::Variable,
            label: name,
            name: Some(binding_pattern_name(&decl.id, text)),
            name_offset,
            recurse_into: Vec::new(),
            meta: Some(variable_meta(decl, text)),
            override_ast_kind: None,
        };
    };

    let peeled = peel_expr(init);
    match peeled {
        Expression::ArrowFunctionExpression(arrow) => {
            let arrow_idx = flat
                .find_descendant_by_span(decl_idx, arrow.span)
                .unwrap_or(decl_idx);
            let body_idx = flat.find_child_by_span(arrow_idx, arrow.body.span());
            Desc {
                kind: StructureKind::Closure,
                label: format!("λ {name}"),
                name: Some(name),
                name_offset,
                recurse_into: body_idx.into_iter().collect(),
                meta: Some(closure_meta_from_arrow(arrow, text)),
                override_ast_kind: None,
            }
        }
        Expression::FunctionExpression(f) => {
            let fn_idx = flat
                .find_descendant_by_span(decl_idx, f.span)
                .unwrap_or(decl_idx);
            let body_idx = f
                .body
                .as_ref()
                .and_then(|b| flat.find_child_by_span(fn_idx, b.span));
            Desc {
                kind: StructureKind::Closure,
                label: format!("λ {name}"),
                name: Some(name),
                name_offset,
                recurse_into: body_idx.into_iter().collect(),
                meta: Some(closure_meta_from_function(f, text)),
                override_ast_kind: None,
            }
        }
        Expression::CallExpression(call) => {
            let callee = callee_name(&call.callee, text);
            let call_idx = flat.find_descendant_by_span(decl_idx, call.span);
            Desc {
                kind: StructureKind::Variable,
                label: format!("{name} = {callee}(…)"),
                name: Some(name),
                name_offset,
                recurse_into: call_idx.into_iter().collect(),
                meta: Some(variable_meta(decl, text)),
                override_ast_kind: None,
            }
        }
        Expression::ObjectExpression(obj) => {
            if flat.schema_set.contains(&(obj.span.start, obj.span.end)) {
                Desc {
                    kind: StructureKind::Schema,
                    label: format!("schema {name} {{{}}}", object_keys(obj)),
                    name: Some(name),
                    name_offset,
                    recurse_into: Vec::new(),
                    meta: Some(NodeMeta::Schema(parse_schema_object(obj, text))),
                    override_ast_kind: None,
                }
            } else {
                let obj_idx = flat.find_descendant_by_span(decl_idx, obj.span);
                Desc {
                    kind: StructureKind::Object,
                    label: format!("{name} {{{}}}", object_keys(obj)),
                    name: Some(name),
                    name_offset,
                    recurse_into: obj_idx.into_iter().collect(),
                    meta: None,
                    override_ast_kind: None,
                }
            }
        }
        _ => {
            let init_idx = flat.find_child_by_span(decl_idx, init.span());
            Desc {
                kind: StructureKind::Variable,
                label: name.clone(),
                name: Some(name),
                name_offset,
                recurse_into: init_idx.into_iter().collect(),
                meta: Some(variable_meta(decl, text)),
                override_ast_kind: None,
            }
        }
    }
}

fn expression_statement_desc(
    stmt_idx: usize,
    expr: &Expression<'_>,
    text: &str,
    flat: &FlatAst<'_>,
) -> Desc {
    let peeled = peel_expr(expr);
    match peeled {
        Expression::ArrowFunctionExpression(arrow) => {
            let arrow_idx = flat
                .find_descendant_by_span(stmt_idx, arrow.span)
                .unwrap_or(stmt_idx);
            let body_idx = flat.find_child_by_span(arrow_idx, arrow.body.span());
            Desc {
                kind: StructureKind::Closure,
                label: format!("λ{}", param_list(&arrow.params, text)),
                name: None,
                name_offset: None,
                recurse_into: body_idx.into_iter().collect(),
                meta: Some(closure_meta_from_arrow(arrow, text)),
                override_ast_kind: None,
            }
        }
        Expression::FunctionExpression(f) => {
            let fn_idx = flat
                .find_descendant_by_span(stmt_idx, f.span)
                .unwrap_or(stmt_idx);
            let body_idx = f
                .body
                .as_ref()
                .and_then(|b| flat.find_child_by_span(fn_idx, b.span));
            Desc {
                kind: StructureKind::Closure,
                label: format!("λ{}", param_list(&f.params, text)),
                name: None,
                name_offset: None,
                recurse_into: body_idx.into_iter().collect(),
                meta: Some(closure_meta_from_function(f, text)),
                override_ast_kind: None,
            }
        }
        _ => {
            let expr_idx = flat.find_child_by_span(stmt_idx, expr.span());
            Desc {
                kind: StructureKind::Statement,
                label: span_first_line(text, expr.span(), 48),
                name: None,
                name_offset: None,
                recurse_into: expr_idx.into_iter().collect(),
                meta: None,
                override_ast_kind: None,
            }
        }
    }
}

fn generic_label(kind: AstKind<'_>, text: &str, idx: usize, flat: &FlatAst<'_>) -> String {
    match kind {
        AstKind::CallExpression(call) => {
            let name = match &call.callee {
                Expression::StaticMemberExpression(m) => format!(".{}", m.property.name.as_str()),
                Expression::PrivateFieldExpression(m) => format!(".#{}", m.field.name.as_str()),
                Expression::Identifier(id) => id.name.as_str().to_owned(),
                other => span_first_line(text, other.span(), 24),
            };
            format!("{name}(…)")
        }
        AstKind::NewExpression(new_expr) => {
            let name = match &new_expr.callee {
                Expression::StaticMemberExpression(m) => format!(".{}", m.property.name.as_str()),
                Expression::PrivateFieldExpression(m) => format!(".#{}", m.field.name.as_str()),
                Expression::Identifier(id) => id.name.as_str().to_owned(),
                other => span_first_line(text, other.span(), 24),
            };
            format!("new {name}(…)")
        }
        AstKind::StaticMemberExpression(m) => format!(".{}", m.property.name.as_str()),
        AstKind::PrivateFieldExpression(m) => format!(".#{}", m.field.name.as_str()),
        AstKind::ComputedMemberExpression(m) => {
            format!("{}[…]", span_first_line(text, m.object.span(), 24))
        }
        AstKind::ObjectProperty(p) => format!("{}:", property_key_text(&p.key, text)),
        AstKind::IdentifierReference(id) => id.name.as_str().to_owned(),
        AstKind::BindingIdentifier(id) => id.name.as_str().to_owned(),
        AstKind::IdentifierName(id) => id.name.as_str().to_owned(),
        AstKind::LabelIdentifier(id) => id.name.as_str().to_owned(),
        AstKind::PrivateIdentifier(id) => format!("#{}", id.name.as_str()),
        other => {
            let line = span_first_line(text, other.span(), 48);
            if line.is_empty() {
                syntax_kind_name(other, idx, flat).to_owned()
            } else {
                line
            }
        }
    }
}

fn syntax_kind_name(kind: AstKind<'_>, idx: usize, flat: &FlatAst<'_>) -> &'static str {
    match kind {
        AstKind::Program(_) => "SourceFile",
        AstKind::IdentifierName(_)
        | AstKind::IdentifierReference(_)
        | AstKind::BindingIdentifier(_)
        | AstKind::LabelIdentifier(_)
        | AstKind::TSIndexSignatureName(_) => "Identifier",
        AstKind::PrivateIdentifier(_) => "PrivateIdentifier",
        AstKind::ThisExpression(_) => "ThisKeyword",
        AstKind::Super(_) => "SuperKeyword",
        AstKind::ArrayExpression(_) => "ArrayLiteralExpression",
        AstKind::ObjectExpression(_) => "ObjectLiteralExpression",
        AstKind::ObjectProperty(p) => {
            if p.method {
                "MethodDeclaration"
            } else if p.kind == PropertyKind::Get {
                "GetAccessor"
            } else if p.kind == PropertyKind::Set {
                "SetAccessor"
            } else if p.shorthand {
                "ShorthandPropertyAssignment"
            } else {
                "PropertyAssignment"
            }
        }
        AstKind::TemplateLiteral(t) => {
            if t.expressions.is_empty() {
                "NoSubstitutionTemplateLiteral"
            } else {
                "TemplateExpression"
            }
        }
        AstKind::TaggedTemplateExpression(_) => "TaggedTemplateExpression",
        AstKind::TemplateElement(_) => "TemplateSpan",
        AstKind::ComputedMemberExpression(_) => "ElementAccessExpression",
        AstKind::StaticMemberExpression(_) | AstKind::PrivateFieldExpression(_) => {
            "PropertyAccessExpression"
        }
        AstKind::CallExpression(_) => "CallExpression",
        AstKind::NewExpression(_) => "NewExpression",
        AstKind::SpreadElement(_) => "SpreadElement",
        AstKind::UpdateExpression(u) => {
            if u.prefix {
                "PrefixUnaryExpression"
            } else {
                "PostfixUnaryExpression"
            }
        }
        AstKind::UnaryExpression(_) => "PrefixUnaryExpression",
        AstKind::BinaryExpression(_)
        | AstKind::LogicalExpression(_)
        | AstKind::AssignmentExpression(_)
        | AstKind::SequenceExpression(_)
        | AstKind::PrivateInExpression(_) => "BinaryExpression",
        AstKind::ConditionalExpression(_) => "ConditionalExpression",
        AstKind::AwaitExpression(_) => "AwaitExpression",
        AstKind::YieldExpression(_) => "YieldExpression",
        AstKind::ParenthesizedExpression(_) => "ParenthesizedExpression",
        AstKind::BlockStatement(_) | AstKind::FunctionBody(_) => "Block",
        AstKind::VariableDeclaration(_) => {
            let in_for = flat.nodes[idx].parent.is_some_and(|p| {
                matches!(
                    flat.nodes[p].kind,
                    AstKind::ForStatement(_)
                        | AstKind::ForInStatement(_)
                        | AstKind::ForOfStatement(_)
                )
            });
            if in_for {
                "VariableDeclarationList"
            } else {
                "VariableStatement"
            }
        }
        AstKind::VariableDeclarator(_) => "VariableDeclaration",
        AstKind::EmptyStatement(_) => "EmptyStatement",
        AstKind::ExpressionStatement(_) | AstKind::Directive(_) => "ExpressionStatement",
        AstKind::IfStatement(_) => "IfStatement",
        AstKind::DoWhileStatement(_) => "DoStatement",
        AstKind::WhileStatement(_) => "WhileStatement",
        AstKind::ForStatement(_) => "ForStatement",
        AstKind::ForInStatement(_) => "ForInStatement",
        AstKind::ForOfStatement(_) => "ForOfStatement",
        AstKind::ContinueStatement(_) => "ContinueStatement",
        AstKind::BreakStatement(_) => "BreakStatement",
        AstKind::ReturnStatement(_) => "ReturnStatement",
        AstKind::WithStatement(_) => "WithStatement",
        AstKind::SwitchStatement(_) => "SwitchStatement",
        AstKind::SwitchCase(_) => "CaseClause",
        AstKind::LabeledStatement(_) => "LabeledStatement",
        AstKind::ThrowStatement(_) => "ThrowStatement",
        AstKind::TryStatement(_) => "TryStatement",
        AstKind::CatchClause(_) => "CatchClause",
        AstKind::CatchParameter(_) => "VariableDeclaration",
        AstKind::DebuggerStatement(_) => "DebuggerStatement",
        AstKind::ObjectPattern(_) => "ObjectBindingPattern",
        AstKind::ArrayPattern(_) => "ArrayBindingPattern",
        AstKind::BindingProperty(_) | AstKind::AssignmentPattern(_) | AstKind::BindingRestElement(_) => {
            "BindingElement"
        }
        AstKind::Function(f) => match f.r#type {
            FunctionType::FunctionExpression | FunctionType::TSEmptyBodyFunctionExpression => {
                "FunctionExpression"
            }
            FunctionType::FunctionDeclaration | FunctionType::TSDeclareFunction => {
                "FunctionDeclaration"
            }
        },
        AstKind::FormalParameter(_) | AstKind::FormalParameterRest(_) | AstKind::TSThisParameter(_) => {
            "Parameter"
        }
        AstKind::ArrowFunctionExpression(_) => "ArrowFunction",
        AstKind::Class(c) => match c.r#type {
            ClassType::ClassDeclaration => "ClassDeclaration",
            ClassType::ClassExpression => "ClassExpression",
        },
        AstKind::MethodDefinition(m) => match m.kind {
            MethodDefinitionKind::Constructor => "Constructor",
            MethodDefinitionKind::Get => "GetAccessor",
            MethodDefinitionKind::Set => "SetAccessor",
            MethodDefinitionKind::Method => "MethodDeclaration",
        },
        AstKind::PropertyDefinition(_) | AstKind::AccessorProperty(_) => "PropertyDeclaration",
        AstKind::StaticBlock(_) => "ClassStaticBlockDeclaration",
        AstKind::ImportDeclaration(_) => "ImportDeclaration",
        AstKind::ImportSpecifier(_) => "ImportSpecifier",
        AstKind::ImportDefaultSpecifier(_) => "ImportClause",
        AstKind::ImportNamespaceSpecifier(_) => "NamespaceImport",
        AstKind::ExportDeclaration(_)
        | AstKind::ExportNamedDeclaration(_)
        | AstKind::ExportFromDeclaration(_)
        | AstKind::ExportAllDeclaration(_) => "ExportDeclaration",
        AstKind::ExportDefaultDeclaration(_) | AstKind::TSExportAssignment(_) => "ExportAssignment",
        AstKind::ExportSpecifier(_) => "ExportSpecifier",
        AstKind::BooleanLiteral(b) => {
            if b.value {
                "TrueKeyword"
            } else {
                "FalseKeyword"
            }
        }
        AstKind::NullLiteral(_) => "NullKeyword",
        AstKind::NumericLiteral(_) => "NumericLiteral",
        AstKind::StringLiteral(_) => "StringLiteral",
        AstKind::BigIntLiteral(_) => "BigIntLiteral",
        AstKind::RegExpLiteral(_) => "RegularExpressionLiteral",
        AstKind::JSXElement(_) => "JsxElement",
        AstKind::JSXOpeningElement(_) => "JsxOpeningElement",
        AstKind::JSXClosingElement(_) => "JsxClosingElement",
        AstKind::JSXFragment(_) => "JsxFragment",
        AstKind::JSXOpeningFragment(_) => "JsxOpeningFragment",
        AstKind::JSXClosingFragment(_) => "JsxClosingFragment",
        AstKind::JSXExpressionContainer(_) => "JsxExpression",
        AstKind::JSXAttribute(_) => "JsxAttribute",
        AstKind::JSXSpreadAttribute(_) => "JsxSpreadAttribute",
        AstKind::JSXIdentifier(_) => "Identifier",
        AstKind::JSXText(_) => "JsxText",
        AstKind::TSEnumDeclaration(_) => "EnumDeclaration",
        AstKind::TSEnumMember(_) => "EnumMember",
        AstKind::TSTypeReference(_) => "TypeReference",
        AstKind::TSQualifiedName(_) | AstKind::TSImportTypeQualifiedName(_) => "QualifiedName",
        AstKind::TSTypeParameter(_) => "TypeParameter",
        AstKind::TSTypeAliasDeclaration(_) => "TypeAliasDeclaration",
        AstKind::TSInterfaceDeclaration(_) => "InterfaceDeclaration",
        AstKind::TSPropertySignature(_) => "PropertySignature",
        AstKind::TSMethodSignature(_) => "MethodSignature",
        AstKind::TSIndexSignature(_) => "IndexSignature",
        AstKind::TSCallSignatureDeclaration(_) => "CallSignature",
        AstKind::TSConstructSignatureDeclaration(_) => "ConstructSignature",
        AstKind::TSInterfaceHeritage(_) | AstKind::TSClassImplements(_) => {
            "ExpressionWithTypeArguments"
        }
        AstKind::TSTypeLiteral(_) => "TypeLiteral",
        AstKind::TSUnionType(_) => "UnionType",
        AstKind::TSIntersectionType(_) => "IntersectionType",
        AstKind::TSArrayType(_) => "ArrayType",
        AstKind::TSTupleType(_) => "TupleType",
        AstKind::TSNamedTupleMember(_) => "NamedTupleMember",
        AstKind::TSOptionalType(_) => "OptionalType",
        AstKind::TSRestType(_) => "RestType",
        AstKind::TSConditionalType(_) => "ConditionalType",
        AstKind::TSInferType(_) => "InferType",
        AstKind::TSTypeQuery(_) => "TypeQuery",
        AstKind::TSImportType(_) => "ImportType",
        AstKind::TSFunctionType(_) => "FunctionType",
        AstKind::TSConstructorType(_) => "ConstructorType",
        AstKind::TSMappedType(_) => "MappedType",
        AstKind::TSTemplateLiteralType(_) => "TemplateLiteralType",
        AstKind::TSLiteralType(_) => "LiteralType",
        AstKind::TSParenthesizedType(_) => "ParenthesizedType",
        AstKind::TSTypeOperator(_) => "TypeOperator",
        AstKind::TSIndexedAccessType(_) => "IndexedAccessType",
        AstKind::TSTypePredicate(_) => "TypePredicate",
        AstKind::TSAsExpression(_) => "AsExpression",
        AstKind::TSSatisfiesExpression(_) => "SatisfiesExpression",
        AstKind::TSTypeAssertion(_) => "TypeAssertionExpression",
        AstKind::TSNonNullExpression(_) => "NonNullExpression",
        AstKind::TSInstantiationExpression(_) => "ExpressionWithTypeArguments",
        AstKind::TSImportEqualsDeclaration(_) => "ImportEqualsDeclaration",
        AstKind::TSExternalModuleReference(_) => "ExternalModuleReference",
        AstKind::TSNamespaceDeclaration(_)
        | AstKind::TSExternalModuleDeclaration(_)
        | AstKind::TSGlobalDeclaration(_) => "ModuleDeclaration",
        AstKind::TSModuleBlock(_) => "ModuleBlock",
        AstKind::TSNamespaceExportDeclaration(_) => "NamespaceExportDeclaration",
        AstKind::Decorator(_) => "Decorator",
        AstKind::TSAnyKeyword(_) => "AnyKeyword",
        AstKind::TSStringKeyword(_) => "StringKeyword",
        AstKind::TSBooleanKeyword(_) => "BooleanKeyword",
        AstKind::TSNumberKeyword(_) => "NumberKeyword",
        AstKind::TSNeverKeyword(_) => "NeverKeyword",
        AstKind::TSIntrinsicKeyword(_) => "IntrinsicKeyword",
        AstKind::TSUnknownKeyword(_) => "UnknownKeyword",
        AstKind::TSNullKeyword(_) => "NullKeyword",
        AstKind::TSUndefinedKeyword(_) => "UndefinedKeyword",
        AstKind::TSVoidKeyword(_) => "VoidKeyword",
        AstKind::TSSymbolKeyword(_) => "SymbolKeyword",
        AstKind::TSThisType(_) => "ThisType",
        AstKind::TSObjectKeyword(_) => "ObjectKeyword",
        AstKind::TSBigIntKeyword(_) => "BigIntKeyword",
        _ => "Node",
    }
}

// ============================================================================
// Metadata Extractors
// ============================================================================

fn import_meta(imp: &ImportDeclaration<'_>, _text: &str) -> NodeMeta {
    let module = imp.source.value.as_str().to_owned();
    let mut names = Vec::new();
    if let Some(specs) = &imp.specifiers {
        for spec in specs {
            match spec {
                ImportDeclarationSpecifier::ImportDefaultSpecifier(d) => {
                    names.push(d.local.name.as_str().to_owned());
                }
                ImportDeclarationSpecifier::ImportNamespaceSpecifier(ns) => {
                    names.push(format!("* as {}", ns.local.name.as_str()));
                }
                ImportDeclarationSpecifier::ImportSpecifier(named) => {
                    names.push(named.local.name.as_str().to_owned());
                }
            }
        }
    }
    NodeMeta::Import { names, module }
}

fn members_of(sigs: &[TSSignature<'_>], text: &str) -> Vec<TypeMember> {
    let mut out = Vec::new();
    for sig in sigs {
        match sig {
            TSSignature::TSPropertySignature(p) => {
                out.push(TypeMember {
                    name: property_key_text(&p.key, text),
                    ty: p
                        .type_annotation
                        .as_ref()
                        .map_or_else(|| "any".to_owned(), |ta| {
                            span_first_line(text, ta.type_annotation.span(), 40)
                        }),
                    optional: p.optional,
                });
            }
            TSSignature::TSMethodSignature(m) => {
                out.push(TypeMember {
                    name: property_key_text(&m.key, text),
                    ty: "() => …".to_owned(),
                    optional: m.optional,
                });
            }
            TSSignature::TSIndexSignature(idx) => {
                out.push(TypeMember {
                    name: "[index]".to_owned(),
                    ty: span_first_line(text, idx.type_annotation.type_annotation.span(), 32),
                    optional: false,
                });
            }
            _ => {}
        }
    }
    out
}

fn parse_schema_object(obj: &ObjectExpression<'_>, text: &str) -> SchemaMeta {
    let props = read_schema_props(obj);
    let mut fields = Vec::new();
    if let Some(properties_obj) = props.properties {
        for prop_kind in &properties_obj.properties {
            let ObjectPropertyKind::ObjectProperty(p) = prop_kind else {
                continue;
            };
            if p.shorthand || p.method || p.kind != PropertyKind::Init {
                continue;
            }
            let Expression::ObjectExpression(field_obj) = &p.value else {
                continue;
            };
            let fname = match &p.key {
                PropertyKey::StaticIdentifier(id) => id.name.as_str().to_owned(),
                PropertyKey::StringLiteral(s) => s.value.as_str().to_owned(),
                other => slice_span(text, other.span()).to_owned(),
            };
            let (ty, nested_fields) = schema_field_type(field_obj, text);
            fields.push(SchemaField {
                required: props.required.iter().any(|r| r == &fname),
                name: fname,
                ty,
                fields: nested_fields,
            });
        }
    }
    let root_type = props.ty.unwrap_or_else(|| {
        if props.items.is_some() || props.prefix_items.is_some() {
            "array".to_owned()
        } else if props.properties.is_some() {
            "object".to_owned()
        } else {
            "any".to_owned()
        }
    });
    SchemaMeta {
        root_type,
        required: props.required,
        fields,
    }
}

fn schema_field_type(
    obj: &ObjectExpression<'_>,
    text: &str,
) -> (String, Vec<SchemaField>) {
    let props = read_schema_props(obj);
    if props.ty.as_deref() == Some("array") {
        if let Some(prefix_items) = props.prefix_items {
            let mut slots: Vec<String> = prefix_items
                .elements
                .iter()
                .map(|el| match el {
                    ArrayExpressionElement::ObjectExpression(slot_obj) => {
                        schema_field_type(slot_obj, text).0
                    }
                    _ => "any".to_owned(),
                })
                .collect();
            if let Some(items_obj) = props.items {
                let (it_ty, _) = schema_field_type(items_obj, text);
                slots.push(format!("...{it_ty}[]"));
            } else if !props.items_false {
                slots.push("...unknown[]".to_owned());
            }
            return (format!("[{}]", slots.join(", ")), Vec::new());
        }
        if let Some(items_obj) = props.items {
            let (it_ty, it_fields) = schema_field_type(items_obj, text);
            return (format!("{it_ty}[]"), it_fields);
        }
        return ("array".to_owned(), Vec::new());
    }
    if props.ty.as_deref() == Some("object") && props.properties.is_some() {
        return ("object".to_owned(), parse_schema_object(obj, text).fields);
    }
    let Some(explicit_ty) = props.ty else {
        for key in ["anyOf", "oneOf", "allOf", "enum", "const"] {
            if has_schema_prop(obj, key) {
                return (key.to_owned(), Vec::new());
            }
        }
        return ("any".to_owned(), Vec::new());
    };
    (explicit_ty, Vec::new())
}

struct SchemaProps<'a> {
    ty: Option<String>,
    properties: Option<&'a ObjectExpression<'a>>,
    required: Vec<String>,
    items: Option<&'a ObjectExpression<'a>>,
    items_false: bool,
    prefix_items: Option<&'a ArrayExpression<'a>>,
}

fn read_schema_props<'a>(obj: &'a ObjectExpression<'a>) -> SchemaProps<'a> {
    let mut out = SchemaProps {
        ty: None,
        properties: None,
        required: Vec::new(),
        items: None,
        items_false: false,
        prefix_items: None,
    };
    for prop_kind in &obj.properties {
        let ObjectPropertyKind::ObjectProperty(p) = prop_kind else {
            continue;
        };
        if p.shorthand || p.method || p.kind != PropertyKind::Init {
            continue;
        }
        let key = match &p.key {
            PropertyKey::StaticIdentifier(id) => Some(id.name.as_str()),
            PropertyKey::StringLiteral(s) => Some(s.value.as_str()),
            _ => None,
        };
        match (key, &p.value) {
            (Some("type"), Expression::StringLiteral(s)) => {
                out.ty = Some(s.value.as_str().to_owned());
            }
            (Some("properties"), Expression::ObjectExpression(o)) => {
                out.properties = Some(o);
            }
            (Some("items"), Expression::ObjectExpression(o)) => {
                out.items = Some(o);
            }
            (Some("items"), Expression::BooleanLiteral(b)) if !b.value => {
                out.items_false = true;
            }
            (Some("prefixItems"), Expression::ArrayExpression(arr)) => {
                out.prefix_items = Some(arr);
            }
            (Some("required"), Expression::ArrayExpression(arr)) => {
                for el in &arr.elements {
                    if let ArrayExpressionElement::StringLiteral(s) = el {
                        out.required.push(s.value.as_str().to_owned());
                    }
                }
            }
            _ => {}
        }
    }
    out
}

fn has_schema_prop(obj: &ObjectExpression<'_>, target_key: &str) -> bool {
    obj.properties.iter().any(|pk| {
        let ObjectPropertyKind::ObjectProperty(p) = pk else {
            return false;
        };
        match &p.key {
            PropertyKey::StaticIdentifier(id) => id.name.as_str() == target_key,
            PropertyKey::StringLiteral(s) => s.value.as_str() == target_key,
            _ => false,
        }
    })
}

fn closure_meta_from_function(f: &Function<'_>, text: &str) -> NodeMeta {
    NodeMeta::Closure {
        params: param_names(&f.params, text),
        returns: f
            .body
            .as_ref()
            .map_or_else(Vec::new, |b| returned_keys_from_block(b)),
        signature: signature_text(&f.params, f.return_type.as_deref(), text),
    }
}

fn closure_meta_from_arrow(arrow: &ArrowFunctionExpression<'_>, text: &str) -> NodeMeta {
    let returns = match &arrow.body {
        ArrowFunctionBody::FunctionBody(b) => returned_keys_from_block(b),
        _ => {
            let mut e = arrow.body.to_expression();
            while let Expression::ParenthesizedExpression(p) = e {
                e = &p.expression;
            }
            if let Expression::ObjectExpression(obj) = e {
                object_key_list(obj)
            } else {
                Vec::new()
            }
        }
    };
    NodeMeta::Closure {
        params: param_names(&arrow.params, text),
        returns,
        signature: signature_text(&arrow.params, arrow.return_type.as_deref(), text),
    }
}

fn param_names(params: &FormalParameters<'_>, text: &str) -> Vec<String> {
    let mut names = Vec::new();
    for p in &params.items {
        match &p.pattern {
            BindingPattern::ObjectPattern(obj_pat) => {
                for prop in &obj_pat.properties {
                    names.push(slice_span(text, prop.value.span()).trim().to_owned());
                }
                if let Some(rest) = &obj_pat.rest {
                    names.push(slice_span(text, rest.argument.span()).trim().to_owned());
                }
            }
            other => {
                names.push(slice_span(text, other.span()).trim().to_owned());
            }
        }
    }
    if let Some(rest) = &params.rest {
        names.push(slice_span(text, rest.rest.argument.span()).trim().to_owned());
    }
    names
}

fn signature_text(
    params: &FormalParameters<'_>,
    return_type: Option<&TSTypeAnnotation<'_>>,
    text: &str,
) -> Option<String> {
    let typed = params.items.iter().any(|p| p.type_annotation.is_some())
        || params
            .rest
            .as_ref()
            .is_some_and(|r| r.type_annotation.is_some())
        || return_type.is_some();
    if !typed {
        return None;
    }
    let mut parts = Vec::new();
    for p in &params.items {
        let name = binding_pattern_name(&p.pattern, text);
        let opt = if p.optional { "?" } else { "" };
        let ty = p
            .type_annotation
            .as_ref()
            .map_or_else(String::new, |ta| {
                format!(
                    ": {}",
                    normalize_type(slice_span(text, ta.type_annotation.span()))
                )
            });
        let init = if p.initializer.is_some() && p.type_annotation.is_none() {
            " = …"
        } else {
            ""
        };
        parts.push(format!("{name}{opt}{ty}{init}"));
    }
    if let Some(rest) = &params.rest {
        let name = binding_pattern_name(&rest.rest.argument, text);
        let ty = rest
            .type_annotation
            .as_ref()
            .map_or_else(String::new, |ta| {
                format!(
                    ": {}",
                    normalize_type(slice_span(text, ta.type_annotation.span()))
                )
            });
        parts.push(format!("...{name}{ty}"));
    }
    let ret = return_type.map_or_else(String::new, |rt| {
        format!(
            " → {}",
            normalize_type(slice_span(text, rt.type_annotation.span()))
        )
    });
    Some(format!("({}){ret}", parts.join(", ")))
}

fn returned_keys_from_block(body: &FunctionBody<'_>) -> Vec<String> {
    let mut stack: Vec<&Statement<'_>> = body.statements.iter().rev().collect();
    while let Some(stmt) = stack.pop() {
        match stmt {
            Statement::ReturnStatement(ret) => {
                if let Some(mut expr) = ret.argument.as_ref() {
                    while let Expression::ParenthesizedExpression(p) = expr {
                        expr = &p.expression;
                    }
                    if let Expression::ObjectExpression(obj) = expr {
                        return object_key_list(obj);
                    }
                }
            }
            Statement::BlockStatement(b) => {
                for s in b.body.iter().rev() {
                    stack.push(s);
                }
            }
            Statement::IfStatement(s) => {
                if let Some(alt) = &s.alternate {
                    stack.push(alt);
                }
                stack.push(&s.consequent);
            }
            Statement::ForStatement(s) => stack.push(&s.body),
            Statement::ForInStatement(s) => stack.push(&s.body),
            Statement::ForOfStatement(s) => stack.push(&s.body),
            Statement::WhileStatement(s) => stack.push(&s.body),
            Statement::DoWhileStatement(s) => stack.push(&s.body),
            Statement::LabeledStatement(s) => stack.push(&s.body),
            Statement::WithStatement(s) => stack.push(&s.body),
            Statement::SwitchStatement(s) => {
                for c in s.cases.iter().rev() {
                    for cs in c.consequent.iter().rev() {
                        stack.push(cs);
                    }
                }
            }
            Statement::TryStatement(t) => {
                if let Some(f) = &t.finalizer {
                    for s in f.body.iter().rev() {
                        stack.push(s);
                    }
                }
                if let Some(h) = &t.handler {
                    for s in h.body.body.iter().rev() {
                        stack.push(s);
                    }
                }
                for s in t.block.body.iter().rev() {
                    stack.push(s);
                }
            }
            // Do not descend into nested function or class declarations.
            _ => {}
        }
    }
    Vec::new()
}

fn object_key_list(obj: &ObjectExpression<'_>) -> Vec<String> {
    let mut keys = Vec::new();
    for pk in &obj.properties {
        let ObjectPropertyKind::ObjectProperty(p) = pk else {
            continue;
        };
        if p.shorthand
            && let PropertyKey::StaticIdentifier(id) = &p.key
        {
            keys.push(id.name.as_str().to_owned());
        } else {
            match &p.key {
                PropertyKey::StaticIdentifier(id) => keys.push(id.name.as_str().to_owned()),
                PropertyKey::StringLiteral(s) => keys.push(s.value.as_str().to_owned()),
                _ => {}
            }
        }
    }
    keys
}

fn variable_meta(decl: &VariableDeclarator<'_>, text: &str) -> NodeMeta {
    let binds_to = match &decl.init {
        None => "(uninitialized)".to_owned(),
        Some(init) => span_first_line(text, init.span(), 56),
    };
    let type_text = if let Some(ta) = &decl.type_annotation {
        Some(normalize_type(slice_span(text, ta.type_annotation.span())))
    } else {
        decl.init
            .as_ref()
            .and_then(|init| infer_syntactic_expr_type(init, text))
    };
    NodeMeta::Variable {
        binds_to,
        type_text,
    }
}

fn infer_syntactic_expr_type(mut expr: &Expression<'_>, text: &str) -> Option<String> {
    loop {
        match expr {
            Expression::TSSatisfiesExpression(s) => {
                return Some(normalize_type(slice_span(text, s.type_annotation.span())));
            }
            Expression::TSTypeAssertion(a) => {
                return Some(normalize_type(slice_span(text, a.type_annotation.span())));
            }
            Expression::TSAsExpression(a) => {
                let raw = slice_span(text, a.type_annotation.span()).trim();
                if raw == "const" {
                    expr = &a.expression;
                    continue;
                }
                return Some(normalize_type(raw));
            }
            Expression::ParenthesizedExpression(p) => expr = &p.expression,
            Expression::TSNonNullExpression(p) => expr = &p.expression,
            Expression::NewExpression(n) => {
                let base = slice_span(text, n.callee.span());
                let args = if let Some(ta) = &n.type_arguments
                    && !ta.params.is_empty()
                {
                    let inner: Vec<String> = ta
                        .params
                        .iter()
                        .map(|t| normalize_type(slice_span(text, t.span())))
                        .collect();
                    format!("<{}>", inner.join(", "))
                } else {
                    String::new()
                };
                return Some(normalize_type(&format!("{base}{args}")));
            }
            Expression::StringLiteral(_) | Expression::TemplateLiteral(_) => {
                return Some("string".to_owned());
            }
            Expression::NumericLiteral(_) => return Some("number".to_owned()),
            Expression::BigIntLiteral(_) => return Some("bigint".to_owned()),
            Expression::RegExpLiteral(_) => return Some("RegExp".to_owned()),
            Expression::BooleanLiteral(_) => return Some("boolean".to_owned()),
            Expression::NullLiteral(_) => return Some("null".to_owned()),
            Expression::Identifier(id) if id.name.as_str() == "undefined" => {
                return Some("undefined".to_owned());
            }
            _ => return None,
        }
    }
}

pub fn normalize_type(raw: &str) -> String {
    let collapsed = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    let compact = collapsed.replace("; }", " }");
    let trimmed = compact.trim();
    if trimmed.chars().count() > 72 {
        let head: String = trimmed.chars().take(71).collect();
        format!("{head}…")
    } else {
        trimmed.to_owned()
    }
}

// ============================================================================
// Comment Insertion (Iterative Two-Pass Binary-Search Placement)
// ============================================================================

fn insert_comments(
    roots: &mut Vec<StructureNode>,
    comments: &[Comment],
    text: &str,
    line_starts: &[usize],
    columns: &CodePointColumns,
) {
    if comments.is_empty() {
        return;
    }

    for c in comments {
        let start = c.span.start as usize;
        let end = (c.span.end as usize).min(text.len());
        if end <= start {
            continue;
        }
        let raw_text = &text[start..end];
        let start_line = line_index_of(line_starts, start);
        let end_line = line_index_of(line_starts, end - 1);
        let label = first_line(raw_text.trim(), 56);

        let mut list: &mut Vec<StructureNode> = roots;
        let mut depth = 0usize;
        while let Some(host_idx) = containing_child_index(list, start) {
            depth = list[host_idx].depth + 1;
            list = &mut list[host_idx].children;
        }

        let insert_pos = list.partition_point(|n| n.start_offset <= start);
        list.insert(
            insert_pos,
            StructureNode {
                kind: StructureKind::Comment,
                label,
                name: None,
                name_offset: None,
                start_line,
                end_line,
                start_col: columns.column_of(start_line, start),
                end_col: columns.column_of(end_line, end),
                start_offset: start,
                end_offset: end,
                depth,
                children: Vec::new(),
                meta: None,
                ast_kinds: vec!["Comment".to_owned()],
            },
        );
    }
}

fn containing_child_index(list: &[StructureNode], pos: usize) -> Option<usize> {
    let idx = list.partition_point(|n| n.start_offset <= pos);
    if idx == 0 {
        return None;
    }
    let candidate = idx - 1;
    let node = &list[candidate];
    (node.kind != StructureKind::Comment && pos < node.end_offset).then_some(candidate)
}

// ============================================================================
// Formatting Helpers
// ============================================================================

fn param_list(params: &FormalParameters<'_>, text: &str) -> String {
    let mut parts: Vec<String> = params
        .items
        .iter()
        .map(|p| binding_pattern_name(&p.pattern, text))
        .collect();
    if let Some(rest) = &params.rest {
        parts.push(format!(
            "...{}",
            binding_pattern_name(&rest.rest.argument, text)
        ));
    }
    if parts.is_empty() {
        "()".to_owned()
    } else {
        format!("({})", parts.join(", "))
    }
}

fn object_keys(obj: &ObjectExpression<'_>) -> String {
    let mut keys = Vec::new();
    for pk in &obj.properties {
        let ObjectPropertyKind::ObjectProperty(p) = pk else {
            continue;
        };
        if let PropertyKey::StaticIdentifier(id) = &p.key {
            keys.push(id.name.as_str());
        }
    }
    let shown: String = keys.iter().take(4).copied().collect::<Vec<_>>().join(", ");
    if keys.len() > 4 {
        format!("{shown}, …")
    } else {
        shown
    }
}

fn return_suffix(expr: Option<&Expression<'_>>, text: &str) -> String {
    let Some(raw) = expr else {
        return String::new();
    };
    let peeled = peel_expr(raw);
    if let Expression::ObjectExpression(obj) = peeled {
        let keys = object_keys(obj);
        if keys.is_empty() {
            " {}".to_owned()
        } else {
            format!(" {{ {keys} }}")
        }
    } else {
        format!(" {}", span_first_line(text, raw.span(), 32))
    }
}

fn callee_name(callee: &Expression<'_>, text: &str) -> String {
    match callee {
        Expression::Identifier(id) => id.name.as_str().to_owned(),
        Expression::StaticMemberExpression(m) => m.property.name.as_str().to_owned(),
        Expression::PrivateFieldExpression(m) => format!("#{}", m.field.name.as_str()),
        other => span_first_line(text, other.span(), 16),
    }
}

fn binding_pattern_name(pat: &BindingPattern<'_>, text: &str) -> String {
    match pat {
        BindingPattern::BindingIdentifier(id) => id.name.as_str().to_owned(),
        other => span_first_line(text, other.span(), 24),
    }
}

fn property_key_text(key: &PropertyKey<'_>, text: &str) -> String {
    match key {
        PropertyKey::StaticIdentifier(id) => id.name.as_str().to_owned(),
        PropertyKey::PrivateIdentifier(id) => format!("#{}", id.name.as_str()),
        other => span_first_line(text, other.span(), 24),
    }
}

fn span_first_line(text: &str, span: OxcSpan, max_chars: usize) -> String {
    let start = (span.start as usize).min(text.len());
    let end = (span.end as usize).min(text.len()).max(start);
    let slice = &text[start..end];
    let line_end = slice.find('\n').unwrap_or(slice.len());
    first_line(&slice[..line_end], max_chars)
}

fn first_line(text: &str, max_chars: usize) -> String {
    let first = text.split('\n').next().unwrap_or("").trim();
    if first.chars().count() > max_chars {
        let head: String = first.chars().take(max_chars.saturating_sub(1)).collect();
        format!("{head}…")
    } else {
        first.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"// transformed: /index.ts
const define = undefined;

// transformed: /app.ts
import { __cfHelpers } from "commonfabric";
import { pattern, lift } from "commonfabric";
const __cfLift_1 = __cfHelpers.lift<{
    token: string;
}, string>({
    type: "object",
    properties: {
        token: {
            type: "string"
        }
    },
    required: ["token"]
} as const satisfies __cfHelpers.JSONSchema, {
    type: "string"
} as const satisfies __cfHelpers.JSONSchema, ({ token }) => {
    return `url:${token}`;
});
export const myPattern = pattern((input) => {
    const t = input.key("token");
    return { url: __cfLift_1({ token: t }) };
}, {
    type: "object"
} as const satisfies __cfHelpers.JSONSchema);
type Foo = {
    a: number;
    b: string;
};
interface Bar {
    x: number;
}
"#;

    const RICH: &str = r#"// transformed: /app.ts
function f(token) {
    if (token) {
        return { url: __cfLift_1({ token }) };
    }
    Object.freeze(f);
    throw new Error("x");
}
const __cfHardenFn = (h) => h;
__cfHardenFn(f);
export const p = pattern((input) => {
    const t = input.key("token");
    for (const k of t) {
        log(k);
    }
    return { url: t };
}, { type: "object" } as const satisfies __cfHelpers.JSONSchema);"#;

    const TS_PARSER_REGRESSION: &str = r#"export const identity = <T>(value: T): T => {
  return value;
};
class Tx {
  #floor = 0;
  set(mode: number): void {
    if (mode < this.#floor) {}
  }
}
"#;

    fn classes_of(doc: &Document, token: &str) -> HashSet<TokenClass> {
        let mut set = HashSet::new();
        for line in &doc.lines {
            for span in &line.spans {
                if span.text == token {
                    set.insert(span.cls);
                }
            }
        }
        set
    }

    #[test]
    fn spans_reconstruct_every_line_and_document_verbatim() {
        let doc = parse_document(SAMPLE, None);
        for (i, line) in doc.lines.iter().enumerate() {
            let recon: String = line.spans.iter().map(|s| s.text.as_str()).collect();
            assert_eq!(recon, line.text, "line {i}");
        }
        let whole = doc
            .lines
            .iter()
            .map(|l| l.spans.iter().map(|s| s.text.as_str()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(whole, SAMPLE);
    }

    #[test]
    fn classifies_call_names_bindings_keywords_booleans_and_null() {
        let doc = parse_document(SAMPLE, None);
        assert!(classes_of(&doc, "lift").contains(&TokenClass::PropertyName));
        assert!(classes_of(&doc, "pattern").contains(&TokenClass::CallName));
        assert!(classes_of(&doc, "__cfLift_1").contains(&TokenClass::Binding));

        let lit_doc = parse_document("const a = true; const b = false; const c = null;\n", None);
        assert!(classes_of(&lit_doc, "true").contains(&TokenClass::Boolean));
        assert!(classes_of(&lit_doc, "false").contains(&TokenClass::Boolean));
        assert!(classes_of(&lit_doc, "null").contains(&TokenClass::Keyword));
        assert!(!classes_of(&lit_doc, "null").contains(&TokenClass::Boolean));
    }

    #[test]
    fn schema_keys_differ_from_ordinary_identifiers_and_storage_keywords() {
        let doc = parse_document(SAMPLE, None);
        let type_classes = classes_of(&doc, "type");
        assert!(type_classes.contains(&TokenClass::SchemaKey));
        assert!(type_classes.contains(&TokenClass::StorageKeyword));
        assert!(classes_of(&doc, "properties").contains(&TokenClass::SchemaKey));

        let non_schema = parse_document("const plain = { type: \"object\", properties: {} };\n", None);
        assert!(classes_of(&non_schema, "type").contains(&TokenClass::PropertyName));
        assert!(!classes_of(&non_schema, "type").contains(&TokenClass::SchemaKey));
    }

    #[test]
    fn type_positions_strings_brackets_and_comments_are_classified() {
        let doc = parse_document(SAMPLE, None);
        assert!(classes_of(&doc, "Foo").contains(&TokenClass::TypeName));
        assert!(classes_of(&doc, "Bar").contains(&TokenClass::InterfaceName));
        assert!(classes_of(&doc, "JSONSchema").contains(&TokenClass::TypeName));
        assert!(classes_of(&doc, "string").contains(&TokenClass::TypeKeyword));
        assert!(classes_of(&doc, "number").contains(&TokenClass::TypeKeyword));
        assert!(classes_of(&doc, "\"object\"").contains(&TokenClass::String));

        let saw_bracket = doc
            .lines
            .iter()
            .flat_map(|l| &l.spans)
            .any(|s| s.cls == TokenClass::Bracket && s.bracket_depth().is_some());
        assert!(saw_bracket);

        let comment_line = doc
            .lines
            .iter()
            .find(|l| l.text.starts_with("// transformed: /index.ts"))
            .unwrap();
        assert_eq!(comment_line.spans[0].cls, TokenClass::Comment);
    }

    #[test]
    fn structure_tree_includes_bindings_schemas_closures_and_definitions() {
        let doc = parse_document(SAMPLE, None);
        let flat_labels: Vec<String> = doc
            .flat_structure
            .iter()
            .map(|n| format!("{}:{}", n.kind.as_str(), n.label))
            .collect();
        assert!(
            flat_labels
                .iter()
                .any(|l| l.starts_with("variable:myPattern = pattern(…)"))
        );
        assert!(
            flat_labels
                .iter()
                .any(|l| l.starts_with("variable:__cfLift_1 ="))
        );
        assert!(flat_labels.iter().any(|l| l.starts_with("schema:")));
        assert!(flat_labels.iter().any(|l| l.starts_with("closure:")));

        assert!(doc.definitions.contains_key("myPattern"));
        assert!(doc.definitions.contains_key("__cfLift_1"));
        assert!(doc.definitions.contains_key("Foo"));
        assert!(doc.definitions.contains_key("Bar"));
        let foo = &doc.definitions["Foo"][0];
        assert_eq!(foo.kind, StructureKind::TypeAlias);
        assert!(foo.end_line > foo.start_line);
    }

    #[test]
    fn tuple_prefix_items_and_closed_tuples_match_schema_parity() {
        let open_doc = parse_document(
            r#"const __cfLift_1 = lift({
    type: "object",
    properties: {
        pair: { type: "array", prefixItems: [{ type: "string" }, { type: "number" }] },
        rest: { type: "array", prefixItems: [{ type: "string" }], items: { type: "boolean" } }
    }
} as const satisfies __cfHelpers.JSONSchema);"#,
            None,
        );
        let schema = open_doc
            .flat_structure
            .iter()
            .find_map(|n| match n.meta.as_deref() {
                Some(NodeMeta::Schema(s)) => Some(s),
                _ => None,
            })
            .unwrap();
        let pair = schema.fields.iter().find(|f| f.name == "pair").unwrap();
        assert_eq!(pair.ty, "[string, number, ...unknown[]]");
        let rest = schema.fields.iter().find(|f| f.name == "rest").unwrap();
        assert_eq!(rest.ty, "[string, ...boolean[]]");

        let closed_doc = parse_document(
            r#"const __cfLift_1 = lift({
    type: "object",
    properties: {
        closed: { type: "array", prefixItems: [{ type: "string" }], items: false },
        loose: { type: "array", prefixItems: [true] }
    }
} as const satisfies __cfHelpers.JSONSchema);"#,
            None,
        );
        let schema2 = closed_doc
            .flat_structure
            .iter()
            .find_map(|n| match n.meta.as_deref() {
                Some(NodeMeta::Schema(s)) => Some(s),
                _ => None,
            })
            .unwrap();
        let closed = schema2.fields.iter().find(|f| f.name == "closed").unwrap();
        assert_eq!(closed.ty, "[string]");
        let loose = schema2.fields.iter().find(|f| f.name == "loose").unwrap();
        assert_eq!(loose.ty, "[any, ...unknown[]]");
    }

    #[test]
    fn no_two_structure_nodes_share_the_same_range() {
        for src in [SAMPLE, RICH, "foo()\nconst x = a as B\n"] {
            let doc = parse_document(src, Some("m.ts"));
            let mut seen = HashSet::new();
            for n in &doc.flat_structure {
                let key = (n.start_offset, n.end_offset);
                assert!(
                    seen.insert(key),
                    "duplicate structure range [{}, {}) for {:?}",
                    n.start_offset,
                    n.end_offset,
                    n.label
                );
            }
        }
    }

    #[test]
    fn return_control_expression_and_throw_statements_are_reachable() {
        let doc = parse_document(RICH, None);
        let kinds: Vec<String> = doc
            .flat_structure
            .iter()
            .map(|n| format!("{}:{}", n.kind.as_str(), n.label))
            .collect();
        assert!(kinds.iter().any(|k| k.starts_with("return:return { url }")));
        assert!(kinds.iter().any(|k| k.starts_with("control:if (token)")));
        assert!(kinds.iter().any(|k| k.starts_with("control:for (… of …)")));
        assert!(
            kinds
                .iter()
                .any(|k| k.starts_with("statement:Object.freeze(f)"))
        );
        assert!(kinds.iter().any(|k| k.starts_with("statement:throw ")));
    }

    #[test]
    fn jsx_ts_mode_jsdoc_comments_and_exact_range_merging() {
        let jsx_blob = r#"// transformed: /app.tsx
export default pattern((_) => {
    const x = input.key("x");
    return {
        [UI]: (<cf-vstack gap="3">
        {x && <p>none</p>}
      </cf-vstack>),
    };
}, { type: "object" } as const satisfies __cfHelpers.JSONSchema);"#;
        let jsx_doc = parse_document(jsx_blob, None);
        let exp = jsx_doc
            .flat_structure
            .iter()
            .find(|n| n.kind == StructureKind::Export)
            .unwrap();
        assert_eq!(exp.end_line, jsx_blob.lines().count() - 1);
        let ret = jsx_doc
            .flat_structure
            .iter()
            .find(|n| n.kind == StructureKind::Return)
            .unwrap();
        let close_line = jsx_blob
            .lines()
            .position(|l| l.contains("</cf-vstack>"))
            .unwrap();
        assert!(ret.end_line >= close_line);

        let ts_doc = parse_document(TS_PARSER_REGRESSION, Some("fixture.ts"));
        assert!(ts_doc.flat_structure.iter().any(|n| {
            n.kind == StructureKind::Closure && n.name.as_deref() == Some("identity")
        }));
        assert!(classes_of(&ts_doc, "value").contains(&TokenClass::Parameter));

        let tsx_doc = parse_document(TS_PARSER_REGRESSION, Some("fixture.tsx"));
        assert_eq!(
            tsx_doc
                .lines
                .iter()
                .map(|l| l.spans.iter().map(|s| s.text.as_str()).collect::<String>())
                .collect::<Vec<_>>()
                .join("\n"),
            TS_PARSER_REGRESSION
        );
        assert_eq!(
            highlight_document(TS_PARSER_REGRESSION, Some("fixture.tsx")),
            tsx_doc.lines
        );

        let jsdoc = "/**\n * Builds a pager {@link Document} from a diff.\n */\nconst x = 1;\n";
        let jsdoc_lines = highlight_document(jsdoc, Some("m.ts"));
        for line in &jsdoc_lines[..=2] {
            for s in &line.spans {
                assert_eq!(s.cls, TokenClass::DocComment);
            }
        }

        let merged_doc = parse_document("const x = a as B;\n", Some("m.ts"));
        let merged = merged_doc
            .flat_structure
            .iter()
            .find(|n| n.ast_kinds.len() > 1)
            .unwrap();
        assert!(merged.ast_kinds.iter().any(|k| k == "TypeReference"));
        assert!(merged.ast_kinds.iter().any(|k| k == "Identifier"));

        let chain_doc = parse_document("const main = make().name(\"x\").run(1, 2);\n", Some("m.ts"));
        assert!(chain_doc.flat_structure.iter().any(|n| {
            n.kind == StructureKind::Node
                && n.ast_kinds.iter().any(|k| k == "CallExpression")
                && n.label == ".run(…)"
        }));
        assert!(chain_doc.flat_structure.iter().any(|n| n.label == ".name(…)"));
        assert!(chain_doc.flat_structure.iter().any(|n| n.label == "make(…)"));
        assert!(
            chain_doc
                .flat_structure
                .iter()
                .any(|n| n.ast_kinds.iter().any(|k| k == "StringLiteral"))
        );
        assert!(
            chain_doc
                .flat_structure
                .iter()
                .filter(|n| n.ast_kinds.iter().any(|k| k == "NumericLiteral"))
                .count()
                >= 2
        );

        let mid_comment = parse_document("const x = a()\n  // step\n  .b();\n", Some("m.ts"));
        assert!(mid_comment.flat_structure.iter().any(|n| {
            n.kind == StructureKind::Comment && n.label == "// step"
        }));
    }

    #[test]
    fn recognized_folds_suppress_raw_ast_children_and_local_line_edits_work() {
        let cases = [
            ("import { Command, Other } from \"x\";\n", StructureKind::Import),
            ("type Foo = {\n  a: number;\n  b: string;\n};\n", StructureKind::TypeAlias),
            ("interface Bar {\n  x: number;\n}\n", StructureKind::Interface),
            (
                "const s = { type: \"object\", properties: { token: { type: \"string\" } } } as const satisfies __cfHelpers.JSONSchema;\n",
                StructureKind::Schema,
            ),
        ];
        for (src, kind) in cases {
            let doc = parse_document(src, Some("m.ts"));
            let node = doc.structure.iter().find(|n| n.kind == kind).unwrap();
            assert!(node.children.is_empty(), "{kind:?} must fold to a leaf");
        }

        let before = &highlight_document("const msg = \"hello\"; // tail", Some("m.ts"))[0];
        let edited =
            highlight_line_edit_locally(before, "const msg = \"hello world\"; // tail").unwrap();
        assert_eq!(edited.text, "const msg = \"hello world\"; // tail");
        let recon: String = edited.spans.iter().map(|s| s.text.as_str()).collect();
        assert_eq!(recon, edited.text);
        assert_eq!(edited.spans.last().unwrap().cls, TokenClass::Comment);

        // Escapes or closing quotes inside the edited slice reject local re-highlighting.
        assert!(
            highlight_line_edit_locally(before, "const msg = \"hello\" + \"!\"; // tail").is_none()
        );
        assert!(
            highlight_line_edit_locally(before, "const msg = \"hello\\n\"; // tail").is_none()
        );
    }
}
