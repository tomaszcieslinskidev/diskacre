//! In-memory tree of a Windows disk scan.
//!
//! Names are stored as raw UTF-16 code units so that unpaired surrogates are
//! preserved. Aggregates are computed by [`Tree::finalize`].

use std::collections::HashMap;
use std::ffi::OsString;
use std::os::windows::ffi::OsStringExt;
use std::path::{Path, PathBuf};

/// Identifier of a node inside a [`Tree`].
#[derive(Copy, Clone, Eq, PartialEq, Hash, PartialOrd, Ord, Debug)]
pub struct NodeId(std::num::NonZeroU32);
impl NodeId {
    fn new(index: usize) -> Self {
        Self(
            u32::try_from(index)
                .ok()
                .and_then(|i| i.checked_add(1))
                .and_then(std::num::NonZeroU32::new)
                .expect("node limit checked by scan reducer"),
        )
    }
    fn index(self) -> usize {
        self.0.get() as usize - 1
    }
}

/// Byte totals for a node after [`Tree::finalize`].
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub struct Aggregate {
    /// Sum of known byte counts, or `None` when the sum overflowed `u64`.
    pub known_bytes: Option<u64>,
    /// Whether this node or anything below it has unknown, unsealed, or gapped data.
    pub incomplete: bool,
    /// Whether the logical sum exceeded `u64::MAX`.
    pub overflow: bool,
}

// Power of two keeps NodeId indexing cheap. Only the small block directory
// moves when growing past the first block (16 MiB on Windows x64).
const BLOCK_LEN: usize = 1 << 19;

struct NodeStore {
    blocks: Vec<Vec<Node>>,
    len: usize,
}

impl NodeStore {
    fn new(root: Node) -> Self {
        // Small scans only pay for the records they need. The first block
        // doubles from one slot until full, subsequent blocks never resize.
        Self {
            blocks: vec![vec![root]],
            len: 1,
        }
    }

    fn len(&self) -> usize {
        self.len
    }

    fn capacity(&self) -> usize {
        (self.blocks.len() - 1) * BLOCK_LEN + self.blocks.last().unwrap().capacity()
    }

    fn push(&mut self, node: Node) {
        if self.len.is_multiple_of(BLOCK_LEN) {
            self.blocks.push(Vec::with_capacity(BLOCK_LEN));
        }
        self.blocks.last_mut().unwrap().push(node);
        self.len += 1;
    }
}

impl std::ops::Index<usize> for NodeStore {
    type Output = Node;
    fn index(&self, index: usize) -> &Node {
        &self.blocks[index / BLOCK_LEN][index % BLOCK_LEN]
    }
}

impl std::ops::IndexMut<usize> for NodeStore {
    fn index_mut(&mut self, index: usize) -> &mut Node {
        &mut self.blocks[index / BLOCK_LEN][index % BLOCK_LEN]
    }
}

/// Block arena for UTF-16 names. A name never crosses a block boundary, so
/// `name_start` is a global unit index and every slice lives in one block.
/// `next` is the global start index where the next non-empty name would go.
struct NameArena<const BLOCK_BITS: u32> {
    blocks: Vec<Vec<u16>>,
    next: usize,
}

impl<const BLOCK_BITS: u32> NameArena<BLOCK_BITS> {
    const BLOCK_LEN: usize = 1 << BLOCK_BITS;
    const BLOCK_MASK: usize = Self::BLOCK_LEN - 1;

    fn new() -> Self {
        Self {
            blocks: Vec::new(),
            next: 0,
        }
    }

    /// Stores `name` and returns its global start unit index.
    ///
    /// When the current block lacks room, the remainder of the block is left
    /// unused and the name starts at offset 0 of a new block. Empty names do
    /// not allocate and are always returned as `&[]` by [`Self::get`].
    fn push(&mut self, name: &[u16]) -> u32 {
        assert!(
            name.len() <= Self::BLOCK_LEN,
            "name exceeds name arena block size"
        );
        let mut block_index = self.next >> BLOCK_BITS;
        let mut offset = self.next & Self::BLOCK_MASK;
        if offset + name.len() > Self::BLOCK_LEN {
            block_index = self.blocks.len();
            offset = 0;
        }
        let start = block_index
            .checked_mul(Self::BLOCK_LEN)
            .and_then(|base| base.checked_add(offset))
            .expect("name arena exceeds addressable range");
        let end = start
            .checked_add(name.len())
            .expect("name arena exceeds addressable range");
        assert!(
            end <= u32::MAX as usize,
            "name arena exceeds u32::MAX units"
        );
        if !name.is_empty() {
            while self.blocks.len() <= block_index {
                // Small scans only grow the first block gradually; later
                // blocks are preallocated for their full size.
                let block = if self.blocks.is_empty() {
                    Vec::new()
                } else {
                    Vec::with_capacity(Self::BLOCK_LEN)
                };
                self.blocks.push(block);
            }
            self.blocks[block_index].extend_from_slice(name);
            self.next = end;
        }
        start as u32
    }

    fn get(&self, start: u32, len: u16) -> &[u16] {
        let len = usize::from(len);
        if len == 0 {
            return &[];
        }
        let start = start as usize;
        let block = start >> BLOCK_BITS;
        let offset = start & Self::BLOCK_MASK;
        debug_assert!(offset + len <= Self::BLOCK_LEN);
        &self.blocks[block][offset..offset + len]
    }

    fn used_units(&self) -> usize {
        self.blocks.iter().map(Vec::len).sum()
    }

    fn capacity_units(&self) -> usize {
        self.blocks.iter().map(Vec::capacity).sum()
    }
}

const NAME_BLOCK_BITS: u32 = 22;

/// A tree of directories and files with stable numeric node IDs.
pub struct Tree {
    nodes: NodeStore,
    names: NameArena<NAME_BLOCK_BITS>,
    // Last child of each directory that has children. Directories are rare
    // compared with files, so this side table is small.
    child_tails: HashMap<NodeId, NodeId>,
    // One-entry cache of the parent whose children are currently appended.
    cached_parent: Option<NodeId>,
    cached_tail: Option<NodeId>,
    dirty: Vec<NodeId>,
}

struct Node {
    parent: Option<NodeId>,
    first_child: Option<NodeId>,
    next_sibling: Option<NodeId>,
    name_start: u32,
    name_len: u16,
    flags: u16,
    // File length or aggregated folder bytes. Unknown and overflow are independent.
    bytes: u64,
    attributes: u32,
}
const DIR: u16 = 1;
const UNKNOWN: u16 = 2;
const INCOMPLETE: u16 = 4;
const OVERFLOW: u16 = 8;
const SEALED: u16 = 16;
const GAP: u16 = 32;
const DIRTY: u16 = 64;

impl Node {
    fn has(&self, flag: u16) -> bool {
        self.flags & flag != 0
    }
    fn set(&mut self, flag: u16, value: bool) {
        if value {
            self.flags |= flag;
        } else {
            self.flags &= !flag;
        }
    }
}
const _: () = assert!(size_of::<Node>() == 32);

impl Tree {
    /// Creates a tree containing only an unsealed root directory with an empty name.
    pub fn new() -> Self {
        let root = Node {
            parent: None,
            first_child: None,
            next_sibling: None,
            name_start: 0,
            name_len: 0,
            flags: DIR | INCOMPLETE,
            bytes: 0,
            attributes: 0,
        };
        Self {
            nodes: NodeStore::new(root),
            names: NameArena::new(),
            child_tails: HashMap::new(),
            cached_parent: None,
            cached_tail: None,
            dirty: Vec::new(),
        }
    }

    /// Returns the identifier of the root directory.
    pub fn root(&self) -> NodeId {
        NodeId::new(0)
    }

    /// Returns the number of nodes in the tree, including the root.
    pub fn len(&self) -> usize {
        self.nodes.len()
    }

    pub(crate) fn buffer_bytes(&self) -> (usize, usize, usize, usize) {
        (
            self.nodes.len() * size_of::<Node>(),
            self.nodes.capacity() * size_of::<Node>(),
            self.names.used_units() * size_of::<u16>(),
            self.names.capacity_units() * size_of::<u16>(),
        )
    }

    /// Number of nodes waiting for [`Tree::finalize`].
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn dirty_len(&self) -> usize {
        self.dirty.len()
    }

    /// Returns the parent of `id`, or `None` for the root and unknown ids.
    pub fn parent(&self, id: NodeId) -> Option<NodeId> {
        if self.contains(id) {
            self.nodes[id.index()].parent
        } else {
            None
        }
    }

    /// Returns whether `id` refers to a node of this tree.
    pub fn contains(&self, id: NodeId) -> bool {
        id.index() < self.nodes.len()
    }

    pub(crate) fn full(&self) -> bool {
        self.len() >= u32::MAX as usize
    }

    /// Adds an unsealed directory under `parent` and returns its identifier.
    pub fn add_dir(&mut self, parent: NodeId, name: &[u16]) -> NodeId {
        self.add_node(parent, name, true, None)
    }

    /// Adds a file record under `parent` and returns its identifier.
    ///
    /// `None` means the size is unknown. Every call creates a separate record,
    /// including when it represents another hardlink to the same data.
    pub fn add_file(&mut self, parent: NodeId, name: &[u16], bytes: Option<u64>) -> NodeId {
        self.add_node(parent, name, false, bytes)
    }

    /// Marks a directory's enumeration as complete.
    ///
    /// This does not clear a gap previously recorded with [`Tree::mark_gap`].
    /// Calling it on a file has no effect.
    pub fn seal_dir(&mut self, id: NodeId) {
        let node = &mut self.nodes[id.index()];
        if node.has(DIR) {
            node.flags |= SEALED;
            self.invalidate(id);
        }
    }

    /// Records missing or unreadable data at `id`, independently of sealing.
    pub fn mark_gap(&mut self, id: NodeId) {
        let node = &mut self.nodes[id.index()];
        node.flags |= GAP | INCOMPLETE;
        if node.has(DIR) {
            self.invalidate(id);
        } else if let Some(parent) = node.parent {
            self.invalidate(parent);
        }
    }

    fn invalidate(&mut self, mut id: NodeId) {
        loop {
            let node = &mut self.nodes[id.index()];
            if node.has(DIRTY) {
                break;
            }
            node.flags |= DIRTY;
            self.dirty.push(id);
            let Some(parent) = node.parent else { break };
            id = parent;
        }
    }

    pub(crate) fn pending_bytes(&self) -> usize {
        self.dirty.capacity() * size_of::<NodeId>()
    }

    /// Parent IDs precede all descendants. Revisit only changed branches,
    /// processing each affected directory once, after its changed children.
    pub fn finalize(&mut self) {
        self.dirty.sort_unstable();
        while let Some(id) = self.dirty.pop() {
            let index = id.index();
            let node = &self.nodes[index];
            let mut known_bytes = Some(0u64);
            let mut incomplete = !node.has(SEALED) || node.has(GAP);
            let mut overflow = false;
            {
                let mut child = node.first_child;
                while let Some(child_id) = child {
                    let child_node = &self.nodes[child_id.index()];
                    let child_total = self.total(child_id);
                    incomplete |= child_total.incomplete;

                    if child_total.overflow || child_total.known_bytes.is_none() {
                        known_bytes = None;
                        overflow = true;
                    } else if !overflow {
                        let child_bytes = child_total.known_bytes.unwrap_or(0);
                        match known_bytes.and_then(|acc| acc.checked_add(child_bytes)) {
                            Some(sum) => known_bytes = Some(sum),
                            None => {
                                known_bytes = None;
                                overflow = true;
                            }
                        }
                    }

                    child = child_node.next_sibling;
                }
            }

            let node = &mut self.nodes[index];
            node.flags &= !DIRTY;
            node.bytes = known_bytes.unwrap_or(0);
            node.set(INCOMPLETE, incomplete);
            node.set(OVERFLOW, overflow);
        }
    }

    /// Returns the aggregate last computed by [`Tree::finalize`].
    pub fn total(&self, id: NodeId) -> Aggregate {
        let n = &self.nodes[id.index()];
        Aggregate {
            known_bytes: (!n.has(OVERFLOW)).then_some(n.bytes),
            incomplete: n.has(INCOMPLETE),
            overflow: n.has(OVERFLOW),
        }
    }

    pub(crate) fn set_attributes(&mut self, id: NodeId, attributes: u32) {
        self.nodes[id.index()].attributes = attributes;
    }

    #[cfg(feature = "gui")]
    pub(crate) fn attributes(&self, id: NodeId) -> u32 {
        self.nodes[id.index()].attributes
    }

    /// Returns the raw UTF-16 name of a node. The root name is empty.
    pub fn name(&self, id: NodeId) -> &[u16] {
        let node = &self.nodes[id.index()];
        self.names.get(node.name_start, node.name_len)
    }

    /// Returns whether `id` is a directory.
    pub fn is_dir(&self, id: NodeId) -> bool {
        self.nodes[id.index()].has(DIR)
    }

    /// Returns the recorded logical size of a file node.
    ///
    /// `None` means the size is unknown, and is also returned for directories.
    pub fn file_bytes(&self, id: NodeId) -> Option<u64> {
        let node = &self.nodes[id.index()];
        (!node.has(DIR) && !node.has(UNKNOWN)).then_some(node.bytes)
    }

    /// Iterates over the immediate children of `id` in insertion order.
    pub fn children(&self, id: NodeId) -> impl Iterator<Item = NodeId> + '_ {
        std::iter::successors(self.nodes[id.index()].first_child, |child| {
            self.nodes[child.index()].next_sibling
        })
    }

    /// Builds the path of `id` by appending its name and its ancestors' names
    /// to `root`. Names are converted from UTF-16 without loss.
    pub fn path(&self, id: NodeId, root: &Path) -> PathBuf {
        let mut segments = Vec::new();
        let mut current = id;
        while let Some(parent) = self.nodes[current.index()].parent {
            segments.push(self.name(current));
            current = parent;
        }

        let mut path = root.to_path_buf();
        for segment in segments.into_iter().rev() {
            path.push(OsString::from_wide(segment));
        }
        path
    }

    // Continue an iterative subtree walk across short read locks.
    #[cfg(feature = "gui")]
    pub(crate) fn next_in(&self, root: NodeId, mut id: NodeId) -> Option<NodeId> {
        if let Some(first) = self.nodes[id.index()].first_child {
            return Some(first);
        }
        while id != root {
            if let Some(next) = self.nodes[id.index()].next_sibling {
                return Some(next);
            }
            id = self.parent(id)?;
        }
        None
    }

    fn add_node(
        &mut self,
        parent: NodeId,
        name: &[u16],
        is_dir: bool,
        bytes: Option<u64>,
    ) -> NodeId {
        assert!(
            self.nodes[parent.index()].has(DIR),
            "parent must be a directory"
        );

        let id = NodeId::new(self.nodes.len());
        let name_len = u16::try_from(name.len()).expect("Windows component length");
        let name_start = self.names.push(name);
        self.nodes.push(Node {
            parent: Some(parent),
            first_child: None,
            next_sibling: None,
            name_start,
            name_len,
            flags: if is_dir {
                DIR | INCOMPLETE
            } else if bytes.is_none() {
                SEALED | UNKNOWN | INCOMPLETE
            } else {
                SEALED
            },
            bytes: bytes.unwrap_or(0),
            attributes: 0,
        });

        let previous_tail = if self.cached_parent == Some(parent) {
            self.cached_tail
        } else {
            if let (Some(prev_parent), Some(prev_tail)) = (self.cached_parent, self.cached_tail) {
                self.child_tails.insert(prev_parent, prev_tail);
            }
            let previous = self.child_tails.insert(parent, id);
            self.cached_parent = Some(parent);
            previous
        };
        self.cached_tail = Some(id);
        match previous_tail {
            Some(last) => self.nodes[last.index()].next_sibling = Some(id),
            None => self.nodes[parent.index()].first_child = Some(id),
        }
        self.invalidate(parent);
        id
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::windows::ffi::OsStrExt;

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().collect()
    }

    fn aggregate(known_bytes: Option<u64>, incomplete: bool, overflow: bool) -> Aggregate {
        Aggregate {
            known_bytes,
            incomplete,
            overflow,
        }
    }

    #[test]
    fn dirty_branches_are_deduplicated_and_gaps_propagate() {
        let mut t = Tree::new();
        let root = t.root();
        let a = t.add_dir(root, &[]);
        let b = t.add_dir(root, &[]);
        for id in [root, a, b] {
            t.seal_dir(id);
        }
        t.finalize();
        let file = t.add_file(a, &[], Some(2));
        t.add_file(a, &[], Some(3));
        assert_eq!(t.dirty, vec![a, root]);
        t.finalize();
        assert_eq!(t.total(root), aggregate(Some(5), false, false));
        t.mark_gap(file);
        t.finalize();
        assert_eq!(t.total(root), aggregate(Some(5), true, false));
        assert!(t.dirty.is_empty());
        assert_eq!(
            NodeId::new(u32::MAX as usize - 1).index(),
            u32::MAX as usize - 1
        );
    }

    #[test]
    fn block_boundaries_preserve_links_totals_and_capacity() {
        let mut tree = Tree::new();
        let root = tree.root();
        assert_eq!(tree.nodes.capacity(), 1);
        for _ in 1..BLOCK_LEN - 1 {
            tree.add_file(root, &[], Some(1));
        }
        let dir = tree.add_dir(root, &wide("sub"));
        assert_eq!(dir.index(), BLOCK_LEN - 1);
        assert_eq!(tree.nodes.capacity(), BLOCK_LEN);
        let first_address = std::ptr::from_ref(&tree.nodes[0]);
        for _ in 0..BLOCK_LEN {
            tree.add_file(dir, &[], Some(2));
        }
        tree.seal_dir(dir);
        tree.seal_dir(root);
        tree.finalize();
        assert_eq!(tree.total(dir).known_bytes, Some(2 * BLOCK_LEN as u64));
        let leaf = tree.add_file(root, &wide("end"), Some(7));
        tree.finalize();
        assert_eq!(leaf.index(), 2 * BLOCK_LEN);
        assert_eq!(tree.parent(leaf), Some(root));
        assert_eq!(tree.parent(NodeId::new(tree.len())), None);
        assert_eq!(tree.children(root).last(), Some(leaf));
        assert_eq!(tree.children(dir).count(), BLOCK_LEN);
        assert_eq!(tree.name(dir), wide("sub"));
        assert_eq!(tree.name(leaf), wide("end"));
        assert_eq!(
            tree.total(root),
            aggregate(Some((3 * BLOCK_LEN + 5) as u64), false, false)
        );
        assert_eq!(std::ptr::from_ref(&tree.nodes[0]), first_address);
        let (used, capacity, _, _) = tree.buffer_bytes();
        assert_eq!(used, tree.len() * size_of::<Node>());
        assert_eq!(capacity, 3 * BLOCK_LEN * size_of::<Node>());
        #[cfg(feature = "gui")]
        assert_eq!(
            tree.next_in(root, NodeId::new(2 * BLOCK_LEN - 1)),
            Some(leaf)
        );
    }

    #[test]
    fn generated_trees_match_a_parent_chain_reference() {
        let mut state = 0x78a2_8dc3_u32;
        let mut next = || {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (state >> 8) as usize
        };
        let base = Path::new(r"D:\scan");
        for nodes in [2, 17, 113, 1_003] {
            let mut tree = Tree::new();
            let mut ids = vec![tree.root()];
            let mut paths = vec![base.to_path_buf()];
            let mut directories = vec![0];
            let mut parents = vec![0];
            let mut expected = vec![(0u128, false); nodes];
            for index in 1..nodes {
                let parent = directories[next() % directories.len()];
                let name = format!("entry-{index}");
                let name_units = wide(&name);
                let id = if next().is_multiple_of(3) {
                    directories.push(index);
                    let id = tree.add_dir(ids[parent], &name_units);
                    tree.seal_dir(id);
                    id
                } else {
                    let bytes = match next() % 17 {
                        0 => None,
                        1 => Some(u64::MAX),
                        value => Some(value as u64),
                    };
                    let id = tree.add_file(ids[parent], &name_units, bytes);
                    expected[index] = (u128::from(bytes.unwrap_or(0)), bytes.is_none());
                    let mut ancestor = parent;
                    loop {
                        expected[ancestor].0 += expected[index].0;
                        expected[ancestor].1 |= expected[index].1;
                        if ancestor == 0 {
                            break;
                        }
                        ancestor = parents[ancestor];
                    }
                    id
                };
                ids.push(id);
                paths.push(paths[parent].join(name));
                parents.push(parent);
            }
            tree.seal_dir(tree.root());
            tree.finalize();
            for (index, id) in ids.into_iter().enumerate() {
                let (bytes, incomplete) = expected[index];
                let known = u64::try_from(bytes).ok();
                assert_eq!(
                    tree.total(id),
                    aggregate(known, incomplete, known.is_none())
                );
                assert_eq!(tree.path(id, base), paths[index]);
            }
        }
    }

    #[test]
    fn parent_links_and_contains() {
        let mut tree = Tree::new();
        let root = tree.root();
        let a = tree.add_dir(root, &wide("a"));
        let b = tree.add_dir(a, &wide("b"));
        let c = tree.add_file(b, &wide("c.txt"), Some(1));

        assert_eq!(tree.parent(root), None);
        assert_eq!(tree.parent(a), Some(root));
        assert_eq!(tree.parent(b), Some(a));
        assert_eq!(tree.parent(c), Some(b));

        for id in [root, a, b, c] {
            assert!(tree.contains(id));
        }
        assert!(!tree.contains(NodeId::new(999)));
        assert_eq!(tree.parent(NodeId::new(999)), None);
    }

    #[test]
    fn root_starts_as_unsealed_empty_directory() {
        let mut tree = Tree::new();
        let root = tree.root();

        assert_eq!(tree.len(), 1);
        assert_eq!(tree.root(), root);
        assert!(tree.name(root).is_empty());
        assert!(tree.is_dir(root));
        assert!(tree.children(root).next().is_none());

        tree.finalize();
        assert_eq!(tree.total(root), aggregate(Some(0), true, false));

        tree.seal_dir(root);
        tree.finalize();
        assert_eq!(tree.total(root), aggregate(Some(0), false, false));
    }

    #[test]
    fn zero_byte_and_unknown_files() {
        let mut tree = Tree::new();
        let root = tree.root();
        let zero = tree.add_file(root, &wide("zero"), Some(0));
        let unknown = tree.add_file(root, &wide("unknown"), None);
        tree.seal_dir(root);
        tree.finalize();

        assert_eq!(tree.total(zero), aggregate(Some(0), false, false));
        assert_eq!(tree.total(unknown), aggregate(Some(0), true, false));
        assert_eq!(tree.total(root), aggregate(Some(0), true, false));

        let mut unknown_only = Tree::new();
        let root = unknown_only.root();
        let unknown = unknown_only.add_file(root, &wide("unknown"), None);
        unknown_only.seal_dir(root);
        unknown_only.finalize();

        assert_eq!(unknown_only.total(unknown), aggregate(Some(0), true, false));
        assert_eq!(unknown_only.total(root), aggregate(Some(0), true, false));
    }

    #[test]
    fn overflow_sets_none_without_implicit_incomplete() {
        let mut tree = Tree::new();
        let root = tree.root();
        let dir = tree.add_dir(root, &wide("overflow"));
        let max = tree.add_file(dir, &wide("max"), Some(u64::MAX));
        let one = tree.add_file(dir, &wide("one"), Some(1));
        tree.seal_dir(dir);
        tree.seal_dir(root);
        tree.finalize();

        assert_eq!(tree.total(max), aggregate(Some(u64::MAX), false, false));
        assert_eq!(tree.total(one), aggregate(Some(1), false, false));
        assert_eq!(tree.total(dir), aggregate(None, false, true));
        assert_eq!(tree.total(root), aggregate(None, false, true));
    }

    #[test]
    fn overflow_propagates_and_is_independent_from_incomplete() {
        let mut tree = Tree::new();
        let root = tree.root();
        let exact = tree.add_dir(root, &wide("exact"));
        let mixed = tree.add_dir(root, &wide("mixed"));

        tree.add_file(exact, &wide("max"), Some(u64::MAX));
        tree.add_file(exact, &wide("zero"), Some(0));

        tree.add_file(mixed, &wide("max"), Some(u64::MAX));
        tree.add_file(mixed, &wide("one"), Some(1));
        tree.add_file(mixed, &wide("unknown"), None);

        tree.seal_dir(exact);
        tree.seal_dir(mixed);
        tree.seal_dir(root);
        tree.finalize();

        assert_eq!(tree.total(exact), aggregate(Some(u64::MAX), false, false));
        assert_eq!(tree.total(mixed), aggregate(None, true, true));
        assert_eq!(tree.total(root), aggregate(None, true, true));
    }

    #[test]
    fn gap_is_independent_of_sealing() {
        let mut tree = Tree::new();
        let root = tree.root();
        let gap_after_seal = tree.add_dir(root, &wide("gap_after_seal"));
        let gap_before_seal = tree.add_dir(root, &wide("gap_before_seal"));
        let clean = tree.add_dir(root, &wide("clean"));

        let after_file = tree.add_file(gap_after_seal, &wide("a"), Some(10));
        let before_file = tree.add_file(gap_before_seal, &wide("b"), Some(20));
        let clean_file = tree.add_file(clean, &wide("c"), Some(5));

        tree.seal_dir(root);
        tree.seal_dir(gap_after_seal);
        tree.seal_dir(clean);
        tree.finalize();

        assert_eq!(
            tree.total(gap_after_seal),
            aggregate(Some(10), false, false)
        );
        assert_eq!(
            tree.total(gap_before_seal),
            aggregate(Some(20), true, false)
        );
        assert_eq!(tree.total(clean), aggregate(Some(5), false, false));
        assert_eq!(tree.total(root), aggregate(Some(35), true, false));
        assert_eq!(tree.total(after_file), aggregate(Some(10), false, false));
        assert_eq!(tree.total(before_file), aggregate(Some(20), false, false));
        assert_eq!(tree.total(clean_file), aggregate(Some(5), false, false));

        // A gap marked after sealing stays after sealing the directory again.
        tree.mark_gap(gap_after_seal);
        tree.finalize();
        assert_eq!(tree.total(gap_after_seal), aggregate(Some(10), true, false));
        assert_eq!(tree.total(root), aggregate(Some(35), true, false));

        tree.seal_dir(gap_after_seal);
        tree.finalize();
        assert_eq!(tree.total(gap_after_seal), aggregate(Some(10), true, false));

        // A gap marked before sealing is not cleared by sealing.
        tree.mark_gap(gap_before_seal);
        tree.mark_gap(gap_before_seal);
        tree.seal_dir(gap_before_seal);
        tree.finalize();
        assert_eq!(
            tree.total(gap_before_seal),
            aggregate(Some(20), true, false)
        );
        assert_eq!(tree.total(root), aggregate(Some(35), true, false));
        assert_eq!(tree.total(clean), aggregate(Some(5), false, false));
    }

    #[test]
    fn records_and_links_are_kept_separately() {
        let mut tree = Tree::new();
        let root = tree.root();
        let dir = tree.add_dir(root, &wide("dir"));
        let link_a = tree.add_file(dir, &wide("link_a"), Some(4096));
        let link_b = tree.add_file(dir, &wide("link_b"), Some(4096));
        let sub = tree.add_dir(dir, &wide("sub"));
        let sub_file = tree.add_file(sub, &wide("f"), Some(7));

        assert_eq!(tree.len(), 6);
        assert_ne!(link_a, link_b);
        assert!(tree.is_dir(root));
        assert!(tree.is_dir(dir));
        assert!(tree.is_dir(sub));
        assert!(!tree.is_dir(link_a));
        assert!(!tree.is_dir(sub_file));
        assert_eq!(tree.name(dir), wide("dir").as_slice());
        assert_eq!(tree.name(link_a), wide("link_a").as_slice());
        assert_eq!(tree.children(root).collect::<Vec<_>>(), vec![dir]);
        assert_eq!(
            tree.children(dir).collect::<Vec<_>>(),
            vec![link_a, link_b, sub]
        );
        assert_eq!(
            tree.children(dir).collect::<Vec<_>>(),
            vec![link_a, link_b, sub]
        );
        assert_eq!(tree.children(sub).collect::<Vec<_>>(), vec![sub_file]);
        assert!(tree.children(link_a).next().is_none());

        tree.seal_dir(sub);
        tree.seal_dir(dir);
        tree.seal_dir(root);
        tree.finalize();

        assert_eq!(tree.total(link_a), aggregate(Some(4096), false, false));
        assert_eq!(tree.total(link_b), aggregate(Some(4096), false, false));
        assert_eq!(tree.total(dir), aggregate(Some(8199), false, false));
        assert_eq!(tree.total(root), aggregate(Some(8199), false, false));
    }

    #[test]
    fn deep_tree_finalizes_and_builds_path_iteratively() {
        const DEPTH: usize = 50_000;

        let mut tree = Tree::new();
        let root = tree.root();
        let component = wide("d");
        let mut parent = root;
        for _ in 0..DEPTH {
            let child = tree.add_dir(parent, &component);
            tree.seal_dir(parent);
            parent = child;
        }

        let leaf = tree.add_file(parent, &wide("leaf.bin"), Some(42));
        let other = tree.add_file(parent, &wide("other.bin"), Some(8));
        tree.seal_dir(parent);
        tree.finalize();

        assert_eq!(tree.len(), DEPTH + 3);
        assert_eq!(tree.total(root), aggregate(Some(50), false, false));
        assert_eq!(tree.total(parent), aggregate(Some(50), false, false));
        assert_eq!(tree.total(leaf), aggregate(Some(42), false, false));
        assert_eq!(tree.total(other), aggregate(Some(8), false, false));

        let mut expected = PathBuf::from(r"C:\base");
        for _ in 0..DEPTH {
            expected.push("d");
        }
        expected.push("leaf.bin");
        assert_eq!(tree.path(leaf, Path::new(r"C:\base")), expected);
    }

    #[test]
    fn path_is_rebuilt_from_parent_links() {
        let mut tree = Tree::new();
        let root = tree.root();
        let users = tree.add_dir(root, &wide("Users"));
        let user = tree.add_dir(users, &wide("Łódź"));
        let docs = tree.add_dir(user, &wide("Documents"));
        let file = tree.add_file(docs, &wide("raport.txt"), Some(12));
        let base = Path::new(r"C:\snapshots\disk0");

        assert_eq!(tree.path(root, base), base);
        assert_eq!(tree.path(users, base), base.join("Users"));
        assert_eq!(tree.path(user, base), base.join("Users").join("Łódź"));
        assert_eq!(
            tree.path(file, base),
            base.join("Users")
                .join("Łódź")
                .join("Documents")
                .join("raport.txt")
        );
    }

    #[test]
    fn surrogate_names_are_preserved_in_name_and_path() {
        // A valid surrogate pair, a lone high surrogate, and an ASCII letter.
        let dir_name = vec![0xD83D, 0xDE00, 0xD800, 0x0064];
        // A lone low surrogate surrounded by ASCII letters.
        let file_name = vec![0x0066, 0xDC00, 0x0069];

        let mut tree = Tree::new();
        let root = tree.root();
        let dir = tree.add_dir(root, &dir_name);
        let file = tree.add_file(dir, &file_name, Some(3));

        assert_eq!(tree.name(dir), dir_name.as_slice());
        assert_eq!(tree.name(file), file_name.as_slice());

        let base = Path::new(r"C:\base");
        let mut expected = base.to_path_buf();
        expected.push(OsString::from_wide(&dir_name));
        expected.push(OsString::from_wide(&file_name));

        let actual = tree.path(file, base);
        assert_eq!(actual, expected);

        let actual_units: Vec<u16> = actual.as_os_str().encode_wide().collect();
        let mut expected_units = wide(r"C:\base\");
        expected_units.extend_from_slice(&dir_name);
        expected_units.push(u16::from(b'\\'));
        expected_units.extend_from_slice(&file_name);
        assert_eq!(actual_units, expected_units);
    }

    #[test]
    fn finalize_is_idempotent_and_recomputes_after_changes() {
        let mut tree = Tree::new();
        let root = tree.root();
        let normal = tree.add_dir(root, &wide("normal"));
        let overflow = tree.add_dir(root, &wide("overflow"));
        let gap = tree.add_dir(root, &wide("gap"));
        let pending = tree.add_dir(root, &wide("pending"));
        let unknown_dir = tree.add_dir(root, &wide("unknown_dir"));

        let n1 = tree.add_file(normal, &wide("a"), Some(10));
        let n2 = tree.add_file(normal, &wide("b"), Some(20));
        let o1 = tree.add_file(overflow, &wide("max"), Some(u64::MAX));
        let o2 = tree.add_file(overflow, &wide("one"), Some(1));
        let g = tree.add_file(gap, &wide("g"), Some(5));
        let pending_file = tree.add_file(pending, &wide("p"), Some(9));
        let u = tree.add_file(unknown_dir, &wide("u"), None);

        tree.seal_dir(root);
        tree.seal_dir(normal);
        tree.seal_dir(overflow);
        tree.seal_dir(gap);
        tree.seal_dir(unknown_dir);
        tree.mark_gap(gap);
        tree.finalize();

        assert_eq!(tree.total(root), aggregate(None, true, true));
        assert_eq!(tree.total(normal), aggregate(Some(30), false, false));
        assert_eq!(tree.total(overflow), aggregate(None, false, true));
        assert_eq!(tree.total(gap), aggregate(Some(5), true, false));
        assert_eq!(tree.total(pending), aggregate(Some(9), true, false));
        assert_eq!(tree.total(unknown_dir), aggregate(Some(0), true, false));

        let ids = [
            root,
            normal,
            overflow,
            gap,
            pending,
            unknown_dir,
            n1,
            n2,
            o1,
            o2,
            g,
            pending_file,
            u,
        ];
        let expected: Vec<Aggregate> = ids.iter().map(|&id| tree.total(id)).collect();
        tree.finalize();
        tree.finalize();
        for (&id, &expected_total) in ids.iter().zip(&expected) {
            assert_eq!(tree.total(id), expected_total);
        }

        // Changes made after finalize are picked up by the next finalize call.
        tree.seal_dir(pending);
        let late = tree.add_file(normal, &wide("late"), Some(7));
        tree.finalize();
        tree.finalize();

        assert_eq!(tree.total(late), aggregate(Some(7), false, false));
        assert_eq!(tree.total(normal), aggregate(Some(37), false, false));
        assert_eq!(tree.total(pending), aggregate(Some(9), false, false));
        assert_eq!(tree.total(unknown_dir), aggregate(Some(0), true, false));
        assert_eq!(tree.total(root), aggregate(None, true, true));
    }

    #[test]
    fn node_record_is_compact() {
        assert_eq!(size_of::<Node>(), 32);
    }

    #[test]
    fn name_arena_handles_block_boundaries_and_empty_names() {
        // 8-unit blocks make boundary cases easy to hit exhaustively.
        let mut arena: NameArena<3> = NameArena::new();
        let names: Vec<Vec<u16>> = vec![
            vec![1, 2, 3],            // 3 units, ends at offset 3
            Vec::new(),               // empty at offset 3
            vec![4, 5, 6, 7, 8],      // 5 units, ends exactly at the block end
            Vec::new(),               // empty exactly at the block boundary
            vec![9],                  // starts in the next block
            vec![10, 11, 12],         // ends at offset 4
            vec![13, 14, 15, 16, 17], // does not fit, moves to a third block
            vec![18; 8],              // fills the third block exactly
            Vec::new(),               // empty after an exact fill
            vec![19],                 // starts in a fourth block
        ];
        let placed: Vec<(u32, &[u16])> = names
            .iter()
            .map(|name| (arena.push(name), name.as_slice()))
            .collect();

        for &(start, expected) in &placed {
            assert_eq!(arena.get(start, expected.len() as u16), expected);
        }
        // The exact tail of the first block is readable as well.
        assert_eq!(arena.get(0, 8), &[1, 2, 3, 4, 5, 6, 7, 8]);
        // Names never cross a block: the 5-unit name moved to block 2.
        assert_eq!(placed[6].0, 16);
        assert_eq!(placed[7].0, 24);
        assert_eq!(placed[9].0, 32);

        let total_units: usize = names.iter().map(Vec::len).sum();
        assert_eq!(arena.used_units(), total_units);
        assert!(arena.capacity_units() >= total_units);
    }

    #[test]
    fn tree_names_cross_real_block_boundaries() {
        let mut tree = Tree::new();
        let root = tree.root();
        let block_len = 1usize << NAME_BLOCK_BITS;

        // Fill the first block exactly with 4 096-unit names, then add names
        // and empty names across the next blocks.
        let fill = vec![0x0041u16; 4096];
        let mut expected: Vec<(NodeId, Vec<u16>)> = Vec::new();
        let mut total_units = 0usize;
        for index in 0..block_len / fill.len() {
            let mut name = fill.clone();
            name[0] = index as u16;
            let id = tree.add_file(root, &name, Some(1));
            total_units += name.len();
            expected.push((id, name));
        }
        let boundary_empty = tree.add_file(root, &[], Some(1));
        let empty = tree.add_file(root, &[], Some(1));
        assert!(tree.name(boundary_empty).is_empty());
        assert!(tree.name(empty).is_empty());

        let long: Vec<u16> = (0..255u16).map(|i| 0x0100 + i).collect();
        for round in 0..3 {
            let mut name = long.clone();
            name[254] = round as u16;
            let id = tree.add_file(root, &name, Some(1));
            total_units += name.len();
            expected.push((id, name));
            let id = tree.add_file(root, &[], Some(1));
            assert!(tree.name(id).is_empty());
        }

        for (id, name) in &expected {
            assert_eq!(tree.name(*id), name.as_slice());
        }
        let (_, _, used, capacity) = tree.buffer_bytes();
        assert_eq!(used, total_units * size_of::<u16>());
        assert!(capacity >= used);

        tree.seal_dir(root);
        tree.finalize();
        assert_eq!(tree.total(root).known_bytes, Some(tree.len() as u64 - 1));
    }

    #[test]
    fn path_crosses_name_blocks_with_many_segments() {
        let mut tree = Tree::new();
        let root = tree.root();
        let component: Vec<u16> = (0..255u16).map(|i| 0x0100 + (i % 26)).collect();
        // Enough segments to span more than one 4M-unit name block.
        let depth = (1usize << NAME_BLOCK_BITS) / component.len() + 17;
        let mut parent = root;
        for _ in 0..depth {
            parent = tree.add_dir(parent, &component);
        }
        let leaf = tree.add_file(parent, &wide("leaf.bin"), Some(1));

        let base = Path::new(r"C:\base");
        let mut expected = base.to_path_buf();
        for _ in 0..depth {
            expected.push(OsString::from_wide(&component));
        }
        expected.push("leaf.bin");
        assert_eq!(tree.path(leaf, base), expected);
        assert_eq!(tree.name(parent), component.as_slice());
        assert_eq!(tree.name(leaf), wide("leaf.bin").as_slice());
    }

    #[test]
    fn children_links_survive_parent_switches() {
        let mut tree = Tree::new();
        let root = tree.root();
        let dirs: Vec<NodeId> = (0..4)
            .map(|index| tree.add_dir(root, &wide(&format!("dir{index}"))))
            .collect();
        let mut expected: Vec<Vec<NodeId>> = vec![Vec::new(); dirs.len()];
        for round in 0..40 {
            for (slot, &dir) in dirs.iter().enumerate() {
                let repeats = 1 + (round + slot) % 3;
                for item in 0..repeats {
                    let name = wide(&format!("f{round}-{slot}-{item}"));
                    let id = tree.add_file(dir, &name, Some(1));
                    expected[slot].push(id);
                }
            }
        }
        // Return to every directory once more after a long absence.
        for (slot, &dir) in dirs.iter().enumerate() {
            let id = tree.add_file(dir, &wide(&format!("last{slot}")), Some(1));
            expected[slot].push(id);
        }

        assert_eq!(tree.children(root).collect::<Vec<_>>(), dirs);
        for (slot, &dir) in dirs.iter().enumerate() {
            assert_eq!(
                tree.children(dir).collect::<Vec<_>>(),
                expected[slot],
                "children of dir{slot}"
            );
        }
    }

    #[test]
    fn dirty_len_tracks_pending_nodes() {
        let mut tree = Tree::new();
        let root = tree.root();
        assert_eq!(tree.dirty_len(), 0);
        let dir = tree.add_dir(root, &wide("dir"));
        assert_eq!(tree.dirty_len(), 1);
        tree.finalize();
        assert_eq!(tree.dirty_len(), 0);
        tree.add_file(dir, &wide("f"), Some(1));
        assert_eq!(tree.dirty_len(), 2);
        tree.seal_dir(dir);
        assert_eq!(tree.dirty_len(), 2);
        tree.finalize();
        assert_eq!(tree.dirty_len(), 0);
    }

    #[test]
    fn totals_do_not_depend_on_insertion_order() {
        fn build(order: &[Option<u64>]) -> Aggregate {
            let mut tree = Tree::new();
            let root = tree.root();
            let dir = tree.add_dir(root, &wide("d"));
            for (index, bytes) in order.iter().enumerate() {
                tree.add_file(dir, &wide(&format!("f{index}")), *bytes);
            }
            tree.seal_dir(dir);
            tree.seal_dir(root);
            tree.finalize();
            tree.total(dir)
        }

        let a = build(&[Some(5), Some(10), Some(20)]);
        let b = build(&[Some(20), Some(5), Some(10)]);
        assert_eq!(a, aggregate(Some(35), false, false));
        assert_eq!(a, b);

        let a = build(&[Some(10), None, Some(20)]);
        let b = build(&[None, Some(20), Some(10)]);
        assert_eq!(a, aggregate(Some(30), true, false));
        assert_eq!(a, b);

        let a = build(&[Some(u64::MAX), Some(7), Some(0)]);
        let b = build(&[Some(7), Some(0), Some(u64::MAX)]);
        assert_eq!(a, aggregate(None, false, true));
        assert_eq!(a, b);
    }
}
