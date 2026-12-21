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

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use crate::lines::{CodePointColumns, compute_line_starts};
    use crate::model::Document;

    fn node(
        kind: StructureKind,
        name: Option<&str>,
        name_offset: Option<usize>,
        lines: (usize, usize),
        offsets: (usize, usize),
        children: Vec<StructureNode>,
    ) -> StructureNode {
        StructureNode {
            kind,
            label: name.unwrap_or(kind.as_str()).to_owned(),
            name: name.map(str::to_owned),
            name_offset,
            start_line: lines.0,
            end_line: lines.1,
            start_col: 0,
            end_col: 0,
            start_offset: offsets.0,
            end_offset: offsets.1,
            depth: 0,
            children,
            meta: None,
            ast_kinds: Vec::new(),
        }
    }

    #[test]
    fn remaps_visible_nodes_across_diff_markers_and_bom_while_dropping_unmapped_nodes() {
        let source_text = "fn alpha() {\n    let x = 1;\n}\nfn hidden() {}\n";
        let source_starts = compute_line_starts(source_text);

        let same_span_alias = node(
            StructureKind::Function,
            Some("alpha_inner"),
            Some(3),
            (0, 2),
            (0, 29),
            vec![node(
                StructureKind::Variable,
                Some("x"),
                Some(source_starts[1] + 8),
                (1, 1),
                (source_starts[1] + 4, source_starts[1] + 14),
                Vec::new(),
            )],
        );
        let alpha = node(
            StructureKind::Function,
            Some("alpha"),
            Some(3),
            (0, 2),
            (0, 29),
            vec![same_span_alias],
        );
        let wrapper = node(StructureKind::Node, None, None, (0, 2), (0, 29), vec![alpha]);

        let mut literal_obj = node(
            StructureKind::Node,
            Some("cfg"),
            None,
            (1, 1),
            (source_starts[1] + 12, source_starts[1] + 13),
            Vec::new(),
        );
        literal_obj.ast_kinds = vec!["ObjectLiteralExpression".to_owned()];

        let hidden = node(
            StructureKind::Function,
            Some("hidden"),
            Some(source_starts[3] + 3),
            (3, 3),
            (source_starts[3], source_starts[3] + 14),
            Vec::new(),
        );
        let partial_header_offscreen = node(
            StructureKind::Function,
            Some("partial"),
            Some(source_starts[3] + 3),
            (2, 3),
            (source_starts[2], source_starts[3] + 14),
            Vec::new(),
        );

        let mut doc = Document::plain(source_text);
        doc.structure = vec![wrapper, literal_obj, hidden, partial_header_offscreen];

        let diff_text = "@@ -1,0 +1,3 @@\n+\u{FEFF}fn alpha() {\n+    let x = 1;\n+}\n";
        let diff_starts = compute_line_starts(diff_text);
        let diff_cols = CodePointColumns::new(diff_text, diff_starts.clone());
        let raw_lines: Vec<&str> = diff_text.split('\n').collect();

        let mut line_to_diff = HashMap::new();
        line_to_diff.insert(0, 1);
        line_to_diff.insert(1, 2);
        line_to_diff.insert(2, 3);

        let mut definitions = HashMap::new();
        let remapped = remap_structure(HunkStructureContext {
            doc: &doc,
            line_to_diff: &line_to_diff,
            source_omits_utf8_bom: true,
            source_line_starts: &source_starts,
            hunk_end: 3,
            diff_line_starts: &diff_starts,
            diff_columns: &diff_cols,
            raw_lines: &raw_lines,
            definitions: &mut definitions,
        });

        assert_eq!(remapped.len(), 3);
        let fn_node = &remapped[0];
        assert_eq!(fn_node.name.as_deref(), Some("alpha"));
        assert_eq!((fn_node.start_line, fn_node.end_line, fn_node.depth), (1, 3, 2));
        // Line 1 in diff starts with `+\u{FEFF}` (1 + 3 = 4 bytes, 2 chars), so `fn` starts at col 2 and `alpha` at offset + 7.
        assert_eq!(fn_node.start_col, 2);
        assert_eq!(fn_node.name_offset, Some(diff_starts[1] + 4 + 3));
        assert_eq!(fn_node.children.len(), 1);
        assert_eq!(fn_node.children[0].name.as_deref(), Some("x"));
        assert_eq!((fn_node.children[0].start_line, fn_node.children[0].depth), (2, 3));

        // Literal-shape `Node` stays in the remapped tree, and `hidden` is excluded.
        assert_eq!(remapped[1].name.as_deref(), Some("cfg"));
        assert_eq!(remapped[2].name.as_deref(), Some("partial"));
        assert_eq!(remapped[2].start_line, 3);
        assert_eq!(remapped[2].end_line, 3);
        assert_eq!(remapped[2].name_offset, None);

        assert!(definitions.contains_key("alpha"));
        assert!(definitions.contains_key("alpha_inner"));
        assert!(definitions.contains_key("x"));
        assert!(!definitions.contains_key("hidden"));
    }
}
