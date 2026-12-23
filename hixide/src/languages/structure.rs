use std::collections::HashMap;
use std::sync::Arc;

use crate::languages::classes::lines_from_classes_with_starts;
use crate::lines::{CodePointColumns, compute_line_starts, line_index_of};
use crate::model::{
    Definition, Document, NodeMeta, StructureKind, StructureNode, TokenClass, flatten_structure,
};

pub struct StructureSource {
    pub line_starts: Vec<usize>,
    pub columns: CodePointColumns,
    pub definitions: HashMap<String, Vec<Definition>>,
}

impl StructureSource {
    pub fn new(text: &str) -> Self {
        let line_starts = compute_line_starts(text);
        let columns = CodePointColumns::new(text, line_starts.clone());
        Self {
            line_starts,
            columns,
            definitions: HashMap::new(),
        }
    }

    fn end_line_of(&self, start_offset: usize, end_offset: usize) -> usize {
        line_index_of(&self.line_starts, end_offset.saturating_sub(1).max(start_offset))
    }

    pub fn place_entry(&mut self, entry: LocatedEntry, depth: usize) -> StructureNode {
        let start_line = line_index_of(&self.line_starts, entry.start_offset);
        let end_line = self.end_line_of(entry.start_offset, entry.end_offset);
        if let Some(ref name) = entry.name {
            self.definitions
                .entry(name.clone())
                .or_default()
                .push(Definition {
                    name: name.clone(),
                    kind: entry.kind,
                    start_line,
                    end_line,
                    start_offset: entry.start_offset,
                    end_offset: entry.end_offset,
                });
        }
        StructureNode {
            kind: entry.kind,
            label: entry.label,
            name: entry.name,
            name_offset: entry.name_offset,
            start_line,
            end_line,
            start_col: self.columns.column_of(start_line, entry.start_offset),
            end_col: self.columns.column_of(end_line, entry.end_offset),
            start_offset: entry.start_offset,
            end_offset: entry.end_offset,
            depth,
            children: Vec::new(),
            meta: entry.meta,
            ast_kinds: vec![entry.ast_kind],
        }
    }

    /// Move the end of `node`, and of the definition placed with it, to `end_offset`.
    pub fn extend_entry(&mut self, node: &mut StructureNode, end_offset: usize) {
        let end_line = self.end_line_of(node.start_offset, end_offset);
        if let Some(name) = &node.name
            && let Some(definitions) = self.definitions.get_mut(name)
        {
            for definition in definitions.iter_mut().filter(|definition| {
                (definition.start_offset, definition.end_offset)
                    == (node.start_offset, node.end_offset)
            }) {
                definition.end_line = end_line;
                definition.end_offset = end_offset;
            }
        }
        node.end_line = end_line;
        node.end_col = self.columns.column_of(end_line, end_offset);
        node.end_offset = end_offset;
    }
}

#[derive(Debug, Clone)]
pub struct LocatedEntry {
    pub kind: StructureKind,
    pub label: String,
    pub name: Option<String>,
    pub name_offset: Option<usize>,
    pub start_offset: usize,
    pub end_offset: usize,
    pub ast_kind: String,
    pub meta: Option<Arc<NodeMeta>>,
}

#[derive(Debug)]
pub struct TreeEntry {
    pub entry: LocatedEntry,
    pub children: Vec<TreeEntry>,
}

impl Drop for TreeEntry {
    fn drop(&mut self) {
        if self.children.is_empty() {
            return;
        }
        let mut stack: Vec<TreeEntry> = std::mem::take(&mut self.children);
        while let Some(mut item) = stack.pop() {
            if !item.children.is_empty() {
                stack.append(&mut item.children);
            }
        }
    }
}

/// Iterative tree builder that handles arbitrarily deep nesting without call-stack recursion.
pub fn structure_tree(source: &mut StructureSource, roots: &[TreeEntry]) -> Vec<StructureNode> {
    enum Step<'a> {
        Enter { item: &'a TreeEntry, depth: usize },
        Leave { child_count: usize },
    }

    let mut stack: Vec<Step<'_>> = Vec::new();
    for root in roots.iter().rev() {
        stack.push(Step::Enter {
            item: root,
            depth: 0,
        });
    }

    let mut built_stack: Vec<StructureNode> = Vec::new();
    while let Some(step) = stack.pop() {
        match step {
            Step::Enter { item, depth } => {
                let node = source.place_entry(item.entry.clone(), depth);
                built_stack.push(node);
                if !item.children.is_empty() {
                    stack.push(Step::Leave {
                        child_count: item.children.len(),
                    });
                    for child in item.children.iter().rev() {
                        stack.push(Step::Enter {
                            item: child,
                            depth: depth + 1,
                        });
                    }
                }
            }
            Step::Leave { child_count } => {
                let split_at = built_stack.len() - child_count;
                let children = built_stack.split_off(split_at);
                if let Some(parent) = built_stack.last_mut() {
                    parent.children = children;
                }
            }
        }
    }
    built_stack
}

pub fn scanned_document(
    text: &str,
    classes: &[Option<TokenClass>],
    entries: &[TreeEntry],
) -> Document {
    let mut source = StructureSource::new(text);
    let structure = structure_tree(&mut source, entries);
    let flat_structure = flatten_structure(&structure);
    let lines = lines_from_classes_with_starts(text, classes, &source.line_starts);
    Document {
        text: Arc::from(text),
        lines,
        structure,
        flat_structure,
        definitions: source.definitions,
    }
}
