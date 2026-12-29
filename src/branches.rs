//! Expandable folder tree. Only open branches are flattened, and row texts
//! are produced by the view for the visible range alone.
use crate::tree::{NodeId, Tree};
use std::{
    collections::{HashMap, HashSet},
    rc::Rc,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Branch {
    pub id: NodeId,
    pub depth: u16,
    pub open: bool,
    pub leaf: bool,
}

type Key = (u64, u64);

#[derive(Default)]
pub struct Branches {
    open: HashSet<NodeId>,
    changes: u64,
    /// Sorted subfolders of open branches for one data revision.
    folders: HashMap<NodeId, Rc<Vec<NodeId>>>,
    revision: Option<Key>,
    rows: Option<(u64, Rc<Vec<Branch>>)>,
}

impl Branches {
    pub fn clear(&mut self) {
        *self = Self {
            changes: self.changes + 1,
            ..Self::default()
        };
    }

    pub fn is_open(&self, id: NodeId) -> bool {
        self.open.contains(&id)
    }

    pub fn set_open(&mut self, id: NodeId, open: bool) -> bool {
        let changed = if open {
            self.open.insert(id)
        } else {
            self.open.remove(&id)
        };
        self.changes += u64::from(changed);
        changed
    }

    pub fn collapse_all(&mut self) {
        self.open.clear();
        self.changes += 1;
    }

    /// Opens every ancestor, so `id` itself becomes a visible row.
    pub fn reveal(&mut self, tree: &Tree, id: NodeId) {
        let mut current = tree.parent(id);
        while let Some(parent) = current {
            self.set_open(parent, true);
            current = tree.parent(parent);
        }
    }

    /// Visible rows, rebuilt only when the data or an open branch changes.
    /// `revision` is the scan generation with its data revision.
    pub fn rows(&mut self, tree: &Tree, revision: Key) -> Rc<Vec<Branch>> {
        if self.revision != Some(revision) {
            self.revision = Some(revision);
            self.folders.clear();
            self.rows = None;
        }
        if let Some((changes, rows)) = &self.rows
            && *changes == self.changes
        {
            return Rc::clone(rows);
        }
        let mut rows = Vec::new();
        let mut stack = vec![(tree.root(), 0u16)];
        while let Some((id, depth)) = stack.pop() {
            let leaf = tree.dir_stats(id).is_none_or(|s| s.folders == 0);
            let open = !leaf && self.open.contains(&id);
            rows.push(Branch {
                id,
                depth,
                open,
                leaf,
            });
            if open {
                let folders = self
                    .folders
                    .entry(id)
                    .or_insert_with(|| Rc::new(subfolders(tree, id)));
                stack.extend(
                    folders
                        .iter()
                        .rev()
                        .map(|&id| (id, depth.saturating_add(1))),
                );
            }
        }
        let rows = Rc::new(rows);
        self.rows = Some((self.changes, Rc::clone(&rows)));
        rows
    }
}

fn subfolders(tree: &Tree, id: NodeId) -> Vec<NodeId> {
    let mut found: Vec<_> = tree
        .children(id)
        .filter(|&child| tree.is_dir(child))
        .map(|child| (tree.total(child).known_bytes.unwrap_or(u64::MAX), child))
        .collect();
    found.sort_unstable_by(|a, b| {
        b.0.cmp(&a.0)
            .then_with(|| tree.name(a.1).cmp(tree.name(b.1)))
            .then(a.1.cmp(&b.1))
    });
    found.into_iter().map(|(_, id)| id).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rows_follow_open_branches_and_revisions() {
        let mut tree = Tree::new();
        let root = tree.root();
        let small = tree.add_dir(root, &[97]);
        let large = tree.add_dir(root, &[98]);
        let inner = tree.add_dir(large, &[99]);
        tree.add_file(small, &[1], Some(5));
        tree.add_file(inner, &[1], Some(50));
        tree.finalize();
        let mut b = Branches::default();
        let ids = |rows: &Rc<Vec<Branch>>| rows.iter().map(|r| r.id).collect::<Vec<_>>();
        assert_eq!(ids(&b.rows(&tree, (1, 1))), [root]);
        b.reveal(&tree, inner);
        let rows = b.rows(&tree, (1, 1));
        assert_eq!(ids(&rows), [root, large, inner, small]);
        assert_eq!(
            rows.iter().map(|r| r.depth).collect::<Vec<_>>(),
            [0, 1, 2, 1]
        );
        assert_eq!(
            (rows[1].open, rows[2].leaf, rows[3].open),
            (true, true, false)
        );
        // The same key returns the cached rows.
        assert!(Rc::ptr_eq(&rows, &b.rows(&tree, (1, 1))));
        assert!(b.set_open(large, false) && !b.set_open(large, false));
        assert_eq!(ids(&b.rows(&tree, (1, 1))), [root, large, small]);
        tree.add_file(small, &[2], Some(500));
        tree.finalize();
        assert_eq!(ids(&b.rows(&tree, (1, 2))), [root, small, large]);
        b.collapse_all();
        assert_eq!(b.rows(&tree, (1, 2)).len(), 1);
        assert!(!b.is_open(root));
    }
}
