use crate::languages::HunkStructureContext;
use crate::lines::line_index_of;
use crate::model::{Definition, StructureKind, StructureNode};

fn code_start_bytes(
    source_line: usize,
    ctx: &HunkStructureContext<'_>,
) -> usize {
    let Some(&diff_line) = ctx.line_to_diff.get(&source_line) else {
        return 0;
    };
    let raw = ctx.raw_lines.get(diff_line).copied().unwrap_or("");
    if raw.is_empty() {
        return 0;
    }
    let marker_bytes = raw.chars().next().map_or(0, char::len_utf8);
    let bom_bytes = if ctx.source_omits_utf8_bom
        && source_line == 0
        && raw[marker_bytes..].starts_with('\u{FEFF}')
    {
        '\u{FEFF}'.len_utf8()
    } else {
        0
    };
    marker_bytes + bom_bytes
}

fn is_literal_shape(node: &StructureNode) -> bool {
    node.ast_kinds.iter().any(|k| {
        matches!(
            k.as_str(),
            "ObjectLiteralExpression"
                | "ArrayLiteralExpression"
                | "PropertyAssignment"
                | "ShorthandPropertyAssignment"
        )
    })
}

fn diff_offset_of(source_line: usize, offset: usize, ctx: &HunkStructureContext<'_>) -> usize {
    let diff_line = ctx.line_to_diff[&source_line];
    let rel = code_start_bytes(source_line, ctx)
        + offset.saturating_sub(ctx.source_line_starts[source_line]);
    let clamped = rel.min(ctx.raw_lines[diff_line].len());
    ctx.diff_line_starts[diff_line] + clamped
}

fn remap_name_offset(node: &StructureNode, ctx: &HunkStructureContext<'_>) -> Option<usize> {
    let name_offset = node.name_offset?;
    let n = line_index_of(ctx.source_line_starts, name_offset);
    if !ctx.line_to_diff.contains_key(&n) {
        return None;
    }
    Some(diff_offset_of(n, name_offset, ctx))
}

fn register_definition(
    node: &StructureNode,
    start_line: usize,
    end_line: usize,
    start_offset: usize,
    end_offset: usize,
    ctx: &mut HunkStructureContext<'_>,
) {
    let Some(ref name) = node.name else {
        return;
    };
    ctx.definitions
        .entry(name.clone())
        .or_default()
        .push(Definition {
            name: name.clone(),
            kind: node.kind,
            start_line,
            end_line,
            start_offset,
            end_offset,
        });
}

/// Project workspace or fragment `StructureNode`s into diff hunk coordinates iteratively.
pub fn remap_structure(mut ctx: HunkStructureContext<'_>) -> Vec<StructureNode> {
    enum Step<'a> {
        Visit {
            node: &'a StructureNode,
            depth: usize,
            parent_range: Option<(usize, usize)>,
        },
        FinishNode {
            node: &'a StructureNode,
            start_line: usize,
            end_line: usize,
            start_offset: usize,
            end_offset: usize,
            mark_idx: usize,
        },
    }

    let mut stack: Vec<Step<'_>> = Vec::new();
    for root in ctx.doc.structure.iter().rev() {
        stack.push(Step::Visit {
            node: root,
            depth: 2,
            parent_range: None,
        });
    }

    let mut built: Vec<StructureNode> = Vec::new();
    while let Some(step) = stack.pop() {
        match step {
            Step::Visit {
                node,
                depth,
                parent_range,
            } => {
                if matches!(node.kind, StructureKind::Node | StructureKind::Comment)
                    && !is_literal_shape(node)
                {
                    for child in node.children.iter().rev() {
                        stack.push(Step::Visit {
                            node: child,
                            depth,
                            parent_range,
                        });
                    }
                    continue;
                }

                let mut first_visible = None;
                let mut last_visible = None;
                for n in node.start_line..=node.end_line {
                    if ctx.line_to_diff.contains_key(&n) {
                        if first_visible.is_none() {
                            first_visible = Some(n);
                        }
                        last_visible = Some(n);
                    }
                }
                let (Some(first_vis), Some(last_vis)) = (first_visible, last_visible) else {
                    continue;
                };

                let start_diff_line = ctx.line_to_diff[&first_vis];
                let end_diff_line = ctx.line_to_diff[&last_vis];
                let start_offset = diff_offset_of(
                    first_vis,
                    node.start_offset.max(ctx.source_line_starts[first_vis]),
                    &ctx,
                );
                let end_offset = diff_offset_of(last_vis, node.end_offset, &ctx);

                if parent_range == Some((start_offset, end_offset)) {
                    register_definition(
                        node,
                        start_diff_line,
                        end_diff_line,
                        start_offset,
                        end_offset,
                        &mut ctx,
                    );
                    for child in node.children.iter().rev() {
                        stack.push(Step::Visit {
                            node: child,
                            depth,
                            parent_range,
                        });
                    }
                    continue;
                }

                let mark_idx = built.len();
                built.push(StructureNode {
                    kind: node.kind,
                    label: node.label.clone(),
                    name: node.name.clone(),
                    name_offset: remap_name_offset(node, &ctx),
                    start_line: start_diff_line,
                    end_line: end_diff_line,
                    start_col: ctx.diff_columns.column_of(start_diff_line, start_offset),
                    end_col: ctx.diff_columns.column_of(end_diff_line, end_offset),
                    start_offset,
                    end_offset,
                    depth,
                    children: Vec::new(),
                    meta: node.meta.clone(),
                    ast_kinds: node.ast_kinds.clone(),
                });

                stack.push(Step::FinishNode {
                    node,
                    start_line: start_diff_line,
                    end_line: end_diff_line,
                    start_offset,
                    end_offset,
                    mark_idx,
                });
                for child in node.children.iter().rev() {
                    stack.push(Step::Visit {
                        node: child,
                        depth: depth + 1,
                        parent_range: Some((start_offset, end_offset)),
                    });
                }
            }
            Step::FinishNode {
                node,
                start_line,
                end_line,
                start_offset,
                end_offset,
                mark_idx,
            } => {
                let children = built.split_off(mark_idx + 1);
                built[mark_idx].children = children;
                register_definition(
                    node,
                    start_line,
                    end_line,
                    start_offset,
                    end_offset,
                    &mut ctx,
                );
            }
        }
    }

    built
}
