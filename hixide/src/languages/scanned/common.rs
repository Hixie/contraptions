use crate::languages::structure::{LocatedEntry, TreeEntry};

#[derive(Debug, Clone)]
pub struct ArenaEntry {
    pub entry: LocatedEntry,
    pub children: Vec<usize>,
}

/// Convert an index-based entry arena and root list into `Vec<TreeEntry>` iteratively.
pub fn build_tree_entries(arena: &[ArenaEntry], roots: &[usize]) -> Vec<TreeEntry> {
    enum Step<'a> {
        Enter(usize),
        Leave(&'a [usize]),
    }

    let mut stack: Vec<Step<'_>> = Vec::with_capacity(roots.len() * 2);
    for &root in roots.iter().rev() {
        stack.push(Step::Enter(root));
    }

    let mut built: Vec<TreeEntry> = Vec::with_capacity(roots.len());
    while let Some(step) = stack.pop() {
        match step {
            Step::Enter(id) => {
                let node = &arena[id];
                built.push(TreeEntry {
                    entry: node.entry.clone(),
                    children: Vec::new(),
                });
                if !node.children.is_empty() {
                    stack.push(Step::Leave(&node.children));
                    for &child in node.children.iter().rev() {
                        stack.push(Step::Enter(child));
                    }
                }
            }
            Step::Leave(child_ids) => {
                let split_at = built.len() - child_ids.len();
                let children = built.split_off(split_at);
                if let Some(parent) = built.last_mut() {
                    parent.children = children;
                }
            }
        }
    }
    built
}

/// Byte index of the next UTF-8 `char` boundary after `offset`, clamped to `text.len()`.
#[inline]
pub fn next_char_boundary(text: &str, offset: usize) -> usize {
    if offset >= text.len() {
        return text.len();
    }
    let bytes = text.as_bytes();
    let mut next = offset + 1;
    while next < bytes.len() && (bytes[next] & 0xc0) == 0x80 {
        next += 1;
    }
    next
}

/// Byte index of the previous UTF-8 `char` boundary before `offset`, or `0`.
#[inline]
pub fn prev_char_boundary(text: &str, offset: usize) -> usize {
    if offset == 0 {
        return 0;
    }
    let bytes = text.as_bytes();
    let mut prev = offset.min(bytes.len()) - 1;
    while prev > 0 && (bytes[prev] & 0xc0) == 0x80 {
        prev -= 1;
    }
    prev
}
