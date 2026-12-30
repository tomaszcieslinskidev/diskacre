//! In-memory tree of a Windows disk scan.
//!
//! Names are stored as raw UTF-16 code units so that unpaired surrogates are
//! preserved. Aggregates are computed by [`Tree::finalize`].

use crate::slab::{Slab, Zeroed};
use std::collections::HashMap;
use std::ffi::OsString;
use std::hash::{BuildHasherDefault, Hasher};
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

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
    /// Id of an already claimed record.
    pub(crate) fn at(index: usize) -> Self {
        Self::new(index)
    }
    pub(crate) fn index(self) -> usize {
        self.0.get() as usize - 1
    }
}

/// Hashes node ids with one multiplication. Ids are dense and not chosen by an
/// attacker, so the default hasher would only cost time.
#[derive(Default)]
pub(crate) struct IdHasher(u64);

impl Hasher for IdHasher {
    fn write(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.write_u32(u32::from(byte));
        }
    }
    fn write_u32(&mut self, id: u32) {
        let mixed = (self.0 ^ u64::from(id)).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        self.0 = mixed ^ (mixed >> 32);
    }
    fn finish(&self) -> u64 {
        self.0
    }
}

pub(crate) type IdMap<V> = HashMap<NodeId, V, BuildHasherDefault<IdHasher>>;

/// Map keyed by directories, split into parts that grow separately. Growing one
/// large table would hold up everyone who waits for the tree.
struct DirMap<V>(Box<[IdMap<V>]>);

impl<V> Default for DirMap<V> {
    fn default() -> Self {
        Self((0..Self::PARTS).map(|_| IdMap::default()).collect())
    }
}

impl<V> DirMap<V> {
    const PARTS: usize = 64;

    fn part(id: NodeId) -> usize {
        // Independent of the bits that `IdHasher` uses within a part.
        (id.0.get().wrapping_mul(0x9E37_79B1) >> 26) as usize
    }

    fn get(&self, id: NodeId) -> Option<&V> {
        self.0[Self::part(id)].get(&id)
    }

    fn get_mut(&mut self, id: NodeId) -> Option<&mut V> {
        self.0[Self::part(id)].get_mut(&id)
    }

    fn get_or_default(&mut self, id: NodeId) -> &mut V
    where
        V: Default,
    {
        self.0[Self::part(id)].entry(id).or_default()
    }

    fn insert(&mut self, id: NodeId, value: V) -> Option<V> {
        self.0[Self::part(id)].insert(id, value)
    }

    fn remove(&mut self, id: NodeId) -> Option<V> {
        self.0[Self::part(id)].remove(&id)
    }

    fn reserve(&mut self, entries: usize) {
        let share = entries / Self::PARTS;
        for part in &mut self.0 {
            // Parts fill up unevenly.
            part.reserve(share + share / 8 + 8);
        }
    }

    fn capacity(&self) -> usize {
        self.0.iter().map(IdMap::capacity).sum()
    }

    /// Takes all entries of `other`.
    fn absorb(&mut self, mut other: Self) {
        for (part, more) in self.0.iter_mut().zip(&mut other.0) {
            part.extend(more.drain());
        }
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

/// Subtree file statistics of a directory computed by [`Tree::finalize`].
///
/// Counts cover all descendants of the directory, excluding the directory
/// itself.
#[cfg_attr(not(feature = "gui"), allow(dead_code))]
#[derive(Copy, Clone, Eq, PartialEq, Debug, Default)]
pub struct DirStats {
    /// Number of file records below the directory.
    pub files: u64,
    /// Number of child directories below the directory.
    pub folders: u64,
    /// Known-size files with a recorded size of zero.
    pub empty_files: u64,
    /// Files with a known recorded size.
    pub known_files: u64,
    /// Sum of the recorded sizes of known-size files, counted per record.
    pub bytes: u128,
    /// Sum of allocated sizes, counted per record like `bytes`.
    pub allocated: u64,
    /// Files whose allocation was not reported by the scanner.
    pub unallocated: u64,
    /// Latest file modification time in Unix seconds, zero when unknown.
    pub newest: u32,
}

/// Optional per-file facts delivered by the directory or MFT record.
#[derive(Copy, Clone, Eq, PartialEq, Debug, Default)]
pub struct FileMeta {
    pub attributes: u32,
    /// Unix seconds, zero when unknown.
    pub modified: u32,
    pub space: Space,
}

/// Allocated size, or nothing, packed into eight bytes. Millions of these
/// travel between threads, so the event size matters.
#[derive(Copy, Clone, Eq, PartialEq, Debug, Default)]
pub struct Space(Option<std::num::NonZeroU64>);

impl Space {
    pub fn new(bytes: Option<u64>) -> Self {
        // One above the size leaves zero free to mean unknown.
        Self(bytes.and_then(|n| std::num::NonZeroU64::new(n.wrapping_add(1))))
    }
    pub fn get(self) -> Option<u64> {
        self.0.map(|n| n.get() - 1)
    }
}

/// Converts a FILETIME to Unix seconds. Zero is reserved for unknown times.
pub(crate) fn unix_seconds(filetime: i64) -> u32 {
    const EPOCH: i64 = 11_644_473_600;
    if filetime <= 0 {
        return 0;
    }
    (filetime / 10_000_000 - EPOCH).clamp(1, i64::from(u32::MAX)) as u32
}

// Allocation is almost always the size rounded up to the cluster. Four flag
// bits name that unit, so only sparse, compressed or preallocated files need
// an entry in the side table. A stored value always decodes exactly.
const ALLOC_SHIFT: u16 = 8;
const ALLOC_MASK: u16 = 0x0F00;
/// Nothing allocated although the size is not zero, as in empty sparse files.
const ALLOC_NONE: u16 = 14;
const ALLOC_SPECIAL: u16 = 15;

fn alloc_unit(code: u16) -> u64 {
    if code == 1 { 8 } else { 1 << (code + 7) }
}

fn alloc_code(bytes: u64, allocated: u64) -> u16 {
    // The three common cases need no search.
    if allocated == 0 {
        return ALLOC_NONE;
    }
    if bytes.checked_next_multiple_of(4096) == Some(allocated) {
        return 5;
    }
    // 4 KiB clusters first, then resident data, then the remaining sizes.
    [5, 1, 2, 3, 4, 6, 7, 8, 9, 10, 11, 12, 13]
        .into_iter()
        .find(|&code| bytes.checked_next_multiple_of(alloc_unit(code)) == Some(allocated))
        .unwrap_or(ALLOC_SPECIAL)
}

/// Internal accumulator counters. Node counts fit in `u32` because the tree
/// itself is limited to `u32::MAX` nodes.
#[derive(Copy, Clone, Eq, PartialEq, Debug, Default)]
struct Stats {
    bytes: u128,
    files: u32,
    folders: u32,
    empty_files: u32,
    known_files: u32,
    allocated: u64,
    unallocated: u32,
    newest: u32,
}

impl Stats {
    fn count_file(&mut self, bytes: Option<u64>, modified: u32, allocated: Option<u64>) {
        self.bytes += u128::from(bytes.unwrap_or(0));
        self.files += 1;
        self.empty_files += u32::from(bytes == Some(0));
        self.known_files += u32::from(bytes.is_some());
        self.allocated = self.allocated.saturating_add(allocated.unwrap_or(0));
        self.unallocated += u32::from(allocated.is_none());
        self.newest = self.newest.max(modified);
    }

    #[cfg_attr(not(feature = "gui"), allow(dead_code))]
    fn file(bytes: Option<u64>, modified: u32, allocated: Option<u64>) -> Self {
        let mut stats = Self::default();
        stats.count_file(bytes, modified, allocated);
        stats
    }

    fn add(&mut self, other: Self) {
        self.bytes += other.bytes;
        self.files += other.files;
        self.folders += other.folders;
        self.empty_files += other.empty_files;
        self.known_files += other.known_files;
        self.allocated = self.allocated.saturating_add(other.allocated);
        self.unallocated += other.unallocated;
        self.newest = self.newest.max(other.newest);
    }

    #[cfg_attr(not(feature = "gui"), allow(dead_code))]
    fn public(self) -> DirStats {
        DirStats {
            files: u64::from(self.files),
            folders: u64::from(self.folders),
            empty_files: u64::from(self.empty_files),
            known_files: u64::from(self.known_files),
            bytes: self.bytes,
            allocated: self.allocated,
            unallocated: u64::from(self.unallocated),
            newest: self.newest,
        }
    }
}

/// Incremental aggregate and statistics accumulator for one directory.
///
/// `bytes_sum`, `overflow_children` and `incomplete_children` always describe
/// the current totals of all children. `stats` is the subtree statistics
/// computed by the last [`Tree::finalize`], and `pending` is the statistics
/// delta not yet added to `stats` nor propagated to the parent.
#[derive(Copy, Clone, Debug, Default)]
struct DirAcc {
    bytes_sum: u128,
    overflow_children: u32,
    incomplete_children: u32,
    stats: Stats,
    pending: Stats,
}

impl DirAcc {
    fn add_child(&mut self, child: Aggregate) {
        if child.overflow || child.known_bytes.is_none() {
            self.overflow_children = self
                .overflow_children
                .checked_add(1)
                .expect("overflow child count");
        } else {
            self.bytes_sum = self
                .bytes_sum
                .checked_add(u128::from(child.known_bytes.unwrap_or(0)))
                .expect("child byte sum");
        }
        self.incomplete_children = self
            .incomplete_children
            .checked_add(u32::from(child.incomplete))
            .expect("incomplete child count");
    }

    fn remove_child(&mut self, child: Aggregate) {
        if child.overflow || child.known_bytes.is_none() {
            self.overflow_children = self
                .overflow_children
                .checked_sub(1)
                .expect("parent accumulator tracks overflow child");
        } else {
            self.bytes_sum = self
                .bytes_sum
                .checked_sub(u128::from(child.known_bytes.unwrap_or(0)))
                .expect("parent accumulator tracks child bytes");
        }
        self.incomplete_children = self
            .incomplete_children
            .checked_sub(u32::from(child.incomplete))
            .expect("parent accumulator tracks incomplete child");
    }

    fn aggregate(&self, sealed: bool, gap: bool) -> Aggregate {
        let overflow = self.overflow_children > 0 || self.bytes_sum > u64::MAX as u128;
        let bytes = if overflow { 0 } else { self.bytes_sum as u64 };
        Aggregate {
            known_bytes: (!overflow).then_some(bytes),
            incomplete: !sealed || gap || self.incomplete_children > 0,
            overflow,
        }
    }
}

const NODE_BITS: u32 = 17;
const NAME_BITS: u32 = 20;

/// Next free name unit. A name never crosses a block boundary, so every slice
/// lives in one block and `name_start` is a global unit index.
#[derive(Default)]
struct NameEnd {
    next: usize,
    used: usize,
}

impl NameEnd {
    /// Reserves consecutive units, skipping the rest of a block that is too
    /// short. Returns `None` when 32-bit offsets run out.
    fn claim(&mut self, units: usize, block: usize) -> Option<usize> {
        assert!(units <= block, "names exceed the arena block size");
        let offset = self.next % block;
        let start = if offset + units > block {
            self.next - offset + block
        } else {
            self.next
        };
        let end = start.checked_add(units)?;
        if end > u32::MAX as usize {
            return None;
        }
        if units > 0 {
            self.next = end;
            self.used += units;
        }
        Some(start)
    }
}

#[derive(Default)]
struct End {
    nodes: usize,
    names: NameEnd,
}

/// Records and names shared by a tree and the threads that scan for it.
///
/// A thread claims a range under a short lock and then writes it without any
/// lock. Nothing else touches those slots until the finished group is handed
/// to [`Tree::commit`]. From then on only the owning tree uses the records, and
/// names never change again.
pub(crate) struct Arena {
    nodes: Slab<Node, NODE_BITS>,
    names: Slab<u16, NAME_BITS>,
    end: Mutex<End>,
    len: AtomicUsize,
}

impl Arena {
    fn new() -> Self {
        Self {
            nodes: Slab::new(u32::MAX as usize),
            names: Slab::new(u32::MAX as usize),
            end: Mutex::default(),
            len: AtomicUsize::new(0),
        }
    }

    fn end(&self) -> std::sync::MutexGuard<'_, End> {
        self.end.lock().unwrap_or_else(|error| error.into_inner())
    }

    /// Text of a stored name. It needs no lock on the tree, because names never
    /// change once they are written.
    pub(crate) fn text(&self, name: NameRef) -> &[u16] {
        let len = usize::from(name.len);
        if len == 0 {
            return &[];
        }
        let start = name.start as usize;
        assert!(start % Slab::<u16, NAME_BITS>::BLOCK + len <= Slab::<u16, NAME_BITS>::BLOCK);
        // SAFETY: the range lies in one provided block. The record that led
        // here was committed after its name had been written.
        unsafe { std::slice::from_raw_parts(self.names.at(start), len) }
    }

    /// Stores text without a record and returns its position.
    fn store_name(&self, name: &[u16]) -> Option<u32> {
        let mut end = self.end();
        let start = end.names.claim(name.len(), Slab::<u16, NAME_BITS>::BLOCK)?;
        self.names.provide(start..start + name.len());
        // SAFETY: the claimed units form one exclusive range inside a single
        // provided block, and nothing refers to them yet.
        unsafe {
            std::ptr::copy_nonoverlapping(name.as_ptr(), self.names.at(start), name.len());
        }
        u32::try_from(start).ok()
    }

    /// Reserves consecutive records and name units for one group of siblings.
    /// Returns `None` when the 32-bit ids or name offsets run out.
    pub(crate) fn claim(&self, count: usize, units: usize) -> Option<Claim<'_>> {
        let mut end = self.end();
        let first = end.nodes;
        let last = first.checked_add(count)?;
        if last > u32::MAX as usize {
            return None;
        }
        let names = end.names.claim(units, Slab::<u16, NAME_BITS>::BLOCK)?;
        self.nodes.provide(first..last);
        self.names.provide(names..names + units);
        end.nodes = last;
        self.len.store(last, Ordering::Release);
        Some(Claim {
            arena: self,
            first,
            count,
            names,
            units,
        })
    }
}

/// Position of a stored name, valid for the arena of its tree.
#[derive(Clone, Copy, Debug)]
pub(crate) struct NameRef {
    start: u32,
    len: u16,
}

/// An entry to be stored in a claimed slot.
pub(crate) struct Found<'a> {
    pub name: &'a [u16],
    pub folder: bool,
    /// `None` for folders and files of unknown size.
    pub bytes: Option<u64>,
    pub meta: FileMeta,
}

/// Slots reserved by [`Arena::claim`]. Dropping it unused leaves blank records
/// that nothing can reach.
pub(crate) struct Claim<'a> {
    arena: &'a Arena,
    first: usize,
    count: usize,
    names: usize,
    units: usize,
}

impl Claim<'_> {
    /// Id that entry number `index` will receive.
    pub(crate) fn id(&self, index: usize) -> NodeId {
        NodeId::new(self.first + index)
    }

    /// Writes the entries as linked siblings. `special` collects allocations
    /// that do not follow from the size.
    pub(crate) fn fill<'n>(
        self,
        parent: NodeId,
        entries: impl Iterator<Item = Found<'n>>,
        special: &mut Vec<(NodeId, u64)>,
    ) -> Siblings {
        let mut stats = Stats::default();
        let mut incomplete = 0;
        let mut written = 0;
        let mut name_start = self.names;
        let name_end = self.names + self.units;
        for entry in entries {
            let len = entry.name.len();
            assert!(
                written < self.count && len <= name_end - name_start,
                "group larger than its claim"
            );
            if len > 0 {
                // SAFETY: the claimed units form one exclusive range inside a
                // single block and the check above keeps the copy within it.
                unsafe {
                    std::ptr::copy_nonoverlapping(
                        entry.name.as_ptr(),
                        self.arena.names.at(name_start),
                        len,
                    );
                }
            }
            let id = self.id(written);
            written += 1;
            let mut flags = DIR | INCOMPLETE;
            if entry.folder {
                stats.folders += 1;
                incomplete += 1;
            } else {
                let allocated = entry.meta.space.get().filter(|_| entry.bytes.is_some());
                stats.count_file(entry.bytes, entry.meta.modified, allocated);
                flags = SEALED;
                match (entry.bytes, allocated) {
                    (None, _) => {
                        flags |= UNKNOWN | INCOMPLETE;
                        incomplete += 1;
                    }
                    (Some(_), None) => {}
                    (Some(bytes), Some(allocated)) => {
                        let code = alloc_code(bytes, allocated);
                        if code == ALLOC_SPECIAL {
                            special.push((id, allocated));
                        }
                        flags |= code << ALLOC_SHIFT;
                    }
                }
            }
            let node = Node {
                parent: Some(parent),
                link: if entry.folder { 0 } else { entry.meta.modified },
                next_sibling: (written < self.count).then(|| self.id(written)),
                name_start: name_start as u32,
                name_len: u16::try_from(len).expect("Windows component length"),
                flags,
                bytes: entry.bytes.unwrap_or(0),
                attributes: entry.meta.attributes,
            };
            name_start += len;
            // SAFETY: the slot was provided with the claim, which is its only
            // user, and records need no drop.
            unsafe { self.arena.nodes.at(id.index()).write(node) };
        }
        assert_eq!(written, self.count, "group smaller than its claim");
        Siblings {
            parent,
            span: (written > 0).then(|| (self.id(0), self.id(written - 1))),
            previous: None,
            stats,
            incomplete,
            sealed: false,
            gap: false,
        }
    }
}

/// A finished group of siblings waiting to be linked by [`Tree::commit`].
#[derive(Clone, Copy, Debug)]
pub(crate) struct Siblings {
    parent: NodeId,
    span: Option<(NodeId, NodeId)>,
    /// Last child of the same directory committed earlier.
    pub previous: Option<NodeId>,
    stats: Stats,
    incomplete: u32,
    /// The directory was read to the end.
    pub sealed: bool,
    /// Part of the directory could not be read.
    pub gap: bool,
}

impl Siblings {
    /// A change of state of `parent` without new entries.
    pub(crate) fn none(parent: NodeId) -> Self {
        Self {
            parent,
            span: None,
            previous: None,
            stats: Stats::default(),
            incomplete: 0,
            sealed: false,
            gap: false,
        }
    }

    pub(crate) fn last(&self) -> Option<NodeId> {
        self.span.map(|(_, last)| last)
    }

    /// Files, folders and known bytes of the group.
    pub(crate) fn counts(&self) -> (u32, u32, u128) {
        (self.stats.files, self.stats.folders, self.stats.bytes)
    }
}

/// Records of one tree. Indexing needs the tree, so exclusive access to the
/// tree is exclusive access to its committed records.
struct Nodes(Arc<Arena>);

impl std::ops::Index<usize> for Nodes {
    type Output = Node;
    #[inline]
    fn index(&self, index: usize) -> &Node {
        // SAFETY: every provided slot holds a valid record, at least a blank
        // one. Ids reach a tree only through `commit`, after their writer is
        // done, and only `&mut self` changes them later.
        unsafe { &*self.0.nodes.at(index) }
    }
}

impl std::ops::IndexMut<usize> for Nodes {
    #[inline]
    fn index_mut(&mut self, index: usize) -> &mut Node {
        // SAFETY: as above, with exclusive access through `&mut self`.
        unsafe { &mut *self.0.nodes.at(index) }
    }
}

/// A tree of directories and files with stable numeric node IDs.
pub struct Tree {
    nodes: Nodes,
    root: NodeId,
    // Last child of directories filled one entry at a time. Scan workers track
    // the tail themselves, so a missing entry means walking the siblings.
    child_tails: DirMap<NodeId>,
    // One-entry cache of the parent whose children are currently appended.
    cached_parent: Option<NodeId>,
    cached_tail: Option<NodeId>,
    dirty: Vec<NodeId>,
    // Incremental accumulators keyed by directory node.
    dir_acc: DirMap<DirAcc>,
    // One-entry cache of the directory accumulator currently being updated.
    // While set, `dir_acc` may hold a stale copy for `acc_parent`.
    acc_parent: Option<NodeId>,
    acc_cached: DirAcc,
    // Allocations that do not follow from the logical size.
    // Ids only grow, so appending keeps the entries sorted for lookups.
    special_alloc: Vec<(NodeId, u64)>,
}

struct Node {
    parent: Option<NodeId>,
    // First child of a directory, modification time of a file.
    link: u32,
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
    fn first_child(&self) -> Option<NodeId> {
        if self.has(DIR) {
            std::num::NonZeroU32::new(self.link).map(NodeId)
        } else {
            None
        }
    }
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
// SAFETY: zeroed ids are `None`, everything else is a plain integer.
unsafe impl Zeroed for Node {}

/// Whether pushing a component after `buffer` needs a `\` separator.
/// Mirrors the `PathBuf::push` behaviour for already-simple components.
pub(crate) fn needs_separator(buffer: &[u16]) -> bool {
    let Some(&last) = buffer.last() else {
        return false;
    };
    if last == u16::from(b'\\') || last == u16::from(b'/') {
        return false;
    }
    // A bare drive prefix such as `C:` is relative to that drive, so the
    // next component follows it directly.
    if buffer.len() == 2
        && buffer[1] == u16::from(b':')
        && u8::try_from(buffer[0]).is_ok_and(|byte| byte.is_ascii_alphabetic())
    {
        return false;
    }
    true
}

impl Tree {
    /// Creates a tree containing only an unsealed root directory with an empty name.
    pub fn new() -> Self {
        Self::in_arena(Arc::new(Arena::new()))
    }

    fn in_arena(arena: Arc<Arena>) -> Self {
        let claim = arena.claim(1, 0).expect("node limit checked by the caller");
        let root = claim.id(0);
        let node = Node {
            parent: None,
            link: 0,
            next_sibling: None,
            name_start: 0,
            name_len: 0,
            flags: DIR | INCOMPLETE,
            bytes: 0,
            attributes: 0,
        };
        // SAFETY: the slot belongs to the claim above.
        unsafe { arena.nodes.at(root.index()).write(node) };
        Self {
            nodes: Nodes(arena),
            root,
            child_tails: DirMap::default(),
            cached_parent: None,
            cached_tail: None,
            dirty: Vec::new(),
            dir_acc: DirMap::default(),
            acc_parent: None,
            acc_cached: DirAcc::default(),
            special_alloc: Vec::new(),
        }
    }

    /// Starts a separate tree whose records live next to the records of this
    /// one, so that [`Tree::graft`] can adopt it without copying. Returns
    /// `None` when no ids are left.
    #[cfg_attr(not(feature = "gui"), allow(dead_code))]
    pub(crate) fn fork(&self) -> Option<Self> {
        (!self.full()).then(|| Self::in_arena(Arc::clone(&self.nodes.0)))
    }

    /// Storage for threads that scan into this tree.
    pub(crate) fn arena(&self) -> Arc<Arena> {
        Arc::clone(&self.nodes.0)
    }

    /// Prepares the per-directory tables for a scan of known size.
    pub(crate) fn reserve_dirs(&mut self, dirs: usize) {
        self.child_tails.reserve(dirs);
        self.dir_acc.reserve(dirs);
        self.dirty.reserve(dirs);
    }

    /// Returns the identifier of the root directory.
    pub fn root(&self) -> NodeId {
        self.root
    }

    /// Returns the number of records in the arena, including the root and
    /// records that a refresh or removal has unlinked.
    pub fn len(&self) -> usize {
        self.nodes.0.len.load(Ordering::Acquire)
    }

    pub(crate) fn buffer_bytes(&self) -> (usize, usize, usize, usize) {
        let arena = &self.nodes.0;
        let names = arena.end().names.used;
        (
            self.len() * size_of::<Node>(),
            arena.nodes.capacity() * size_of::<Node>(),
            names * size_of::<u16>(),
            arena.names.capacity() * size_of::<u16>(),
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
        id.index() < self.len()
    }

    pub(crate) fn full(&self) -> bool {
        self.len() >= u32::MAX as usize
    }

    /// Adds an unsealed directory under `parent` and returns its identifier.
    pub fn add_dir(&mut self, parent: NodeId, name: &[u16]) -> NodeId {
        self.add_node(parent, name, true, None, FileMeta::default())
    }

    /// Adds a file record under `parent` and returns its identifier.
    ///
    /// `None` means the size is unknown. Every call creates a separate record,
    /// including when it represents another hardlink to the same data.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn add_file(&mut self, parent: NodeId, name: &[u16], bytes: Option<u64>) -> NodeId {
        self.add_node(parent, name, false, bytes, FileMeta::default())
    }

    /// Adds a file record together with its attributes, time and allocation.
    pub(crate) fn add_file_with(
        &mut self,
        parent: NodeId,
        name: &[u16],
        bytes: Option<u64>,
        meta: FileMeta,
    ) -> NodeId {
        self.add_node(parent, name, false, bytes, meta)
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
        let (is_dir, parent, was_incomplete) = {
            let node = &mut self.nodes[id.index()];
            let was_incomplete = node.has(INCOMPLETE);
            node.flags |= GAP | INCOMPLETE;
            (node.has(DIR), node.parent, was_incomplete)
        };
        // The node's visible incomplete flag changes immediately, so keep the
        // parent accumulator in sync for both files and directories. `finalize`
        // relies on that accumulator matching the node's stored aggregate.
        if let Some(parent) = parent
            && !was_incomplete
        {
            let acc = self.acc_mut(parent);
            acc.incomplete_children = acc
                .incomplete_children
                .checked_add(1)
                .expect("incomplete child count");
        }
        if is_dir {
            self.invalidate(id);
        } else if let Some(parent) = parent {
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
            + self.special_alloc.capacity() * size_of::<(NodeId, u64)>()
            + self.dir_acc.capacity() * size_of::<(NodeId, DirAcc)>()
    }

    /// Returns the accumulator of `id`, loading and flushing the one-entry cache.
    fn acc_mut(&mut self, id: NodeId) -> &mut DirAcc {
        if self.acc_parent != Some(id) {
            self.flush_acc();
            self.acc_parent = Some(id);
            self.acc_cached = self.dir_acc.get(id).copied().unwrap_or_default();
        }
        &mut self.acc_cached
    }

    fn flush_acc(&mut self) {
        if let Some(id) = self.acc_parent.take() {
            self.dir_acc.insert(id, self.acc_cached);
        }
    }

    /// Parent IDs precede all descendants. Revisit only changed branches,
    /// processing each affected directory once, after its changed children.
    ///
    /// Each directory is recomputed from its incremental accumulator instead
    /// of iterating all children again.
    pub fn finalize(&mut self) {
        self.flush_acc();
        self.dirty.sort_unstable();
        while let Some(id) = self.dirty.pop() {
            let index = id.index();
            let (parent, sealed, gap, old_aggregate) = {
                let node = &self.nodes[index];
                (
                    node.parent,
                    node.has(SEALED),
                    node.has(GAP),
                    Aggregate {
                        known_bytes: (!node.has(OVERFLOW)).then_some(node.bytes),
                        incomplete: node.has(INCOMPLETE),
                        overflow: node.has(OVERFLOW),
                    },
                )
            };
            let (new_aggregate, pending) = match self.dir_acc.get_mut(id) {
                Some(acc) => {
                    let pending = acc.pending;
                    if pending != Stats::default() {
                        acc.stats.add(pending);
                        acc.pending = Stats::default();
                    }
                    (acc.aggregate(sealed, gap), pending)
                }
                // Leaf directories without children do not need an entry just
                // to be finalized.
                None => (DirAcc::default().aggregate(sealed, gap), Stats::default()),
            };

            if let Some(parent) = parent
                && (old_aggregate != new_aggregate || pending != Stats::default())
            {
                let parent_acc = self.dir_acc.get_or_default(parent);
                if old_aggregate != new_aggregate {
                    parent_acc.remove_child(old_aggregate);
                    parent_acc.add_child(new_aggregate);
                }
                if pending != Stats::default() {
                    parent_acc.pending.add(pending);
                }
            }

            let node = &mut self.nodes[index];
            node.flags &= !DIRTY;
            node.bytes = new_aggregate.known_bytes.unwrap_or(0);
            node.set(INCOMPLETE, new_aggregate.incomplete);
            node.set(OVERFLOW, new_aggregate.overflow);
        }
    }

    /// Returns the subtree statistics last computed by [`Tree::finalize`] for
    /// a directory, or `None` for files and unknown ids.
    #[cfg_attr(not(feature = "gui"), allow(dead_code))]
    pub fn dir_stats(&self, id: NodeId) -> Option<DirStats> {
        if !self.contains(id) || !self.is_dir(id) {
            return None;
        }
        let acc = if self.acc_parent == Some(id) {
            Some(self.acc_cached)
        } else {
            self.dir_acc.get(id).copied()
        };
        Some(acc.map_or_else(DirStats::default, |acc| acc.stats.public()))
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

    /// Whether data at `id` itself is known to be missing.
    #[cfg_attr(not(feature = "gui"), allow(dead_code))]
    pub(crate) fn has_gap(&self, id: NodeId) -> bool {
        self.nodes[id.index()].has(GAP)
    }

    /// Whether everything directly inside the folder was listed.
    #[cfg_attr(not(feature = "gui"), allow(dead_code))]
    pub(crate) fn is_sealed(&self, id: NodeId) -> bool {
        self.nodes[id.index()].has(SEALED)
    }

    /// Gives an entry another name. The old text stays in the arena.
    #[cfg_attr(not(feature = "gui"), allow(dead_code))]
    pub(crate) fn rename(&mut self, id: NodeId, name: &[u16]) -> bool {
        let Ok(len) = u16::try_from(name.len()) else {
            return false;
        };
        if !self.contains(id) || id == self.root() || name.is_empty() {
            return false;
        }
        let Some(start) = self.nodes.0.store_name(name) else {
            return false;
        };
        let node = &mut self.nodes[id.index()];
        node.name_start = start;
        node.name_len = len;
        true
    }

    pub(crate) fn set_attributes(&mut self, id: NodeId, attributes: u32) {
        self.nodes[id.index()].attributes = attributes;
    }

    /// Last modification of a file in Unix seconds, if the scanner knew it.
    #[cfg_attr(not(feature = "gui"), allow(dead_code))]
    pub(crate) fn modified(&self, id: NodeId) -> Option<u32> {
        let node = &self.nodes[id.index()];
        (!node.has(DIR) && node.link != 0).then_some(node.link)
    }

    /// Space allocated for a file on disk, if the scanner reported it.
    #[cfg_attr(not(feature = "gui"), allow(dead_code))]
    pub(crate) fn allocated(&self, id: NodeId) -> Option<u64> {
        let node = &self.nodes[id.index()];
        match (node.flags & ALLOC_MASK) >> ALLOC_SHIFT {
            0 => None,
            ALLOC_NONE => Some(0),
            ALLOC_SPECIAL => {
                let at = self.special_alloc.binary_search_by_key(&id, |e| e.0).ok()?;
                Some(self.special_alloc[at].1)
            }
            code => node.bytes.checked_next_multiple_of(alloc_unit(code)),
        }
    }

    #[cfg(feature = "gui")]
    pub(crate) fn attributes(&self, id: NodeId) -> u32 {
        self.nodes[id.index()].attributes
    }

    /// Returns the raw UTF-16 name of a node. The root name is empty.
    pub fn name(&self, id: NodeId) -> &[u16] {
        self.nodes.0.text(self.name_ref(id))
    }

    pub(crate) fn name_ref(&self, id: NodeId) -> NameRef {
        let node = &self.nodes[id.index()];
        NameRef {
            start: node.name_start,
            len: node.name_len,
        }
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

    pub(crate) fn next_sibling(&self, id: NodeId) -> Option<NodeId> {
        self.nodes[id.index()].next_sibling
    }

    /// Iterates over the immediate children of `id` in insertion order.
    pub fn children(&self, id: NodeId) -> impl Iterator<Item = NodeId> + '_ {
        std::iter::successors(self.nodes[id.index()].first_child(), |child| {
            self.nodes[child.index()].next_sibling
        })
    }

    /// Builds the path of `id` by appending its name and its ancestors' names
    /// to `root`. Names are converted from UTF-16 without loss.
    pub fn path(&self, id: NodeId, root: &Path) -> PathBuf {
        let mut segments = Vec::new();
        let mut total_units = 0usize;
        let mut simple_segments = true;
        let mut current = id;
        while let Some(parent) = self.nodes[current.index()].parent {
            let name = self.name(current);
            total_units += name.len();
            simple_segments &= !name.iter().any(|&unit| {
                unit == u16::from(b'\\') || unit == u16::from(b'/') || unit == u16::from(b':')
            });
            segments.push(name);
            current = parent;
        }
        if !simple_segments {
            // Unusual names (separators or drive prefixes) are rare and keep
            // the exact `PathBuf::push` semantics.
            let mut path = root.to_path_buf();
            for segment in segments.into_iter().rev() {
                path.push(OsString::from_wide(segment));
            }
            return path;
        }

        let root_units = root.as_os_str().encode_wide().count();
        let mut buffer = Vec::with_capacity(root_units + total_units + segments.len());
        buffer.extend(root.as_os_str().encode_wide());
        for segment in segments.into_iter().rev() {
            if needs_separator(&buffer) {
                buffer.push(u16::from(b'\\'));
            }
            buffer.extend_from_slice(segment);
        }
        PathBuf::from(OsString::from_wide(&buffer))
    }

    // Continue an iterative subtree walk across short read locks.
    #[cfg(feature = "gui")]
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn next_in(&self, root: NodeId, mut id: NodeId) -> Option<NodeId> {
        if let Some(first) = self.nodes[id.index()].first_child() {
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

    /// Appends a consecutive group of files in record order.
    pub(crate) fn add_mft_files<'a>(
        &mut self,
        parent: NodeId,
        files: impl ExactSizeIterator<Item = (&'a [u16], u64, FileMeta)> + Clone,
    ) {
        // Bounded chunks keep the names of a group inside one block.
        const CHUNK: usize = 1024;
        let mut rest = files;
        while rest.len() > 0 {
            let count = rest.len().min(CHUNK);
            let units = rest.clone().take(count).map(|(name, ..)| name.len()).sum();
            let claim = self.nodes.0.claim(count, units);
            let entries = rest.by_ref().take(count).map(|(name, bytes, meta)| Found {
                name,
                folder: false,
                bytes: Some(bytes),
                meta,
            });
            let mut group = claim.expect("node limit checked by the caller").fill(
                parent,
                entries,
                &mut self.special_alloc,
            );
            self.append(&mut group);
        }
    }

    /// Links a group written by a scan worker. The worker names the previous
    /// sibling, because it alone enumerates the directory.
    pub(crate) fn commit(&mut self, group: Siblings) {
        let parent = group.parent;
        if let Some((first, _)) = group.span {
            if self.cached_parent == Some(parent) {
                self.cached_parent = None;
            }
            self.child_tails.remove(parent);
            match group.previous {
                Some(last) => self.nodes[last.index()].next_sibling = Some(first),
                None => self.nodes[parent.index()].link = first.0.get(),
            }
            self.count_group(&group);
        }
        let node = &mut self.nodes[parent.index()];
        if group.sealed {
            node.flags |= SEALED;
        }
        self.invalidate(parent);
        if group.gap {
            self.mark_gap(parent);
        }
    }

    /// Adds allocations collected by a scan worker. Groups arrive almost in id
    /// order, so usually this only appends.
    pub(crate) fn commit_special(&mut self, mut found: Vec<(NodeId, u64)>) {
        found.sort_by_key(|entry| entry.0);
        let Some(first) = found.first() else {
            return;
        };
        let at = self
            .special_alloc
            .partition_point(|entry| entry.0 < first.0);
        let ordered = at == self.special_alloc.len();
        self.special_alloc.append(&mut found);
        if !ordered {
            self.special_alloc[at..].sort_by_key(|entry| entry.0);
        }
    }

    fn count_group(&mut self, group: &Siblings) {
        let acc = self.acc_mut(group.parent);
        acc.bytes_sum = acc
            .bytes_sum
            .checked_add(group.stats.bytes)
            .expect("child byte sum");
        acc.incomplete_children = acc
            .incomplete_children
            .checked_add(group.incomplete)
            .expect("incomplete child count");
        acc.pending.add(group.stats);
    }

    /// Links a group after the current last child of its directory.
    fn append(&mut self, group: &mut Siblings) {
        let Some((first, last)) = group.span else {
            return;
        };
        self.link_span(group.parent, first, last);
        self.count_group(group);
        self.invalidate(group.parent);
    }

    /// Whether `id` can still be reached from the root.
    #[cfg_attr(not(feature = "gui"), allow(dead_code))]
    pub(crate) fn attached(&self, mut id: NodeId) -> bool {
        if !self.contains(id) {
            return false;
        }
        while let Some(parent) = self.nodes[id.index()].parent {
            id = parent;
        }
        id == self.root()
    }

    /// Writes the pending one-entry caches back so links can be edited.
    fn settle(&mut self) {
        self.finalize();
        if let (Some(parent), Some(tail)) = (self.cached_parent.take(), self.cached_tail.take()) {
            self.child_tails.insert(parent, tail);
        }
    }

    /// Recomputes the given directories and all their ancestors from their
    /// immediate children, each of them once. Needed after removals, because
    /// the running totals only ever grow.
    fn rebuild_upwards(&mut self, changed: impl IntoIterator<Item = NodeId>) {
        let mut seen = std::collections::HashSet::new();
        for id in changed {
            let mut current = Some(id);
            // The ancestors of a known directory are known as well.
            while let Some(dir) = current.filter(|&dir| seen.insert(dir)) {
                current = self.nodes[dir.index()].parent;
            }
        }
        // A directory always precedes its contents, so going backwards sums
        // every child before its parent.
        let mut dirs: Vec<_> = seen.into_iter().collect();
        dirs.sort_unstable_by(|a, b| b.cmp(a));
        for dir in dirs {
            let mut acc = DirAcc::default();
            let mut child = self.nodes[dir.index()].first_child();
            while let Some(id) = child {
                acc.add_child(self.total(id));
                if self.is_dir(id) {
                    acc.stats.folders += 1;
                    if let Some(below) = self.dir_acc.get(id) {
                        acc.stats.add(below.stats);
                    }
                } else {
                    acc.stats.add(Stats::file(
                        self.file_bytes(id),
                        self.modified(id).unwrap_or(0),
                        self.allocated(id),
                    ));
                }
                child = self.nodes[id.index()].next_sibling;
            }
            let node = &mut self.nodes[dir.index()];
            let total = acc.aggregate(node.has(SEALED), node.has(GAP));
            node.bytes = total.known_bytes.unwrap_or(0);
            node.set(INCOMPLETE, total.incomplete);
            node.set(OVERFLOW, total.overflow);
            self.dir_acc.insert(dir, acc);
        }
    }

    /// Unlinks entries that no longer exist on disk. Their records stay in the
    /// arena, unreachable, until the next scan, so all other ids stay valid.
    #[cfg_attr(not(feature = "gui"), allow(dead_code))]
    pub(crate) fn detach(&mut self, ids: &[NodeId]) {
        self.settle();
        let mut groups: HashMap<NodeId, std::collections::HashSet<NodeId>> = HashMap::new();
        for &id in ids {
            if self.attached(id)
                && let Some(parent) = self.nodes[id.index()].parent
            {
                groups.entry(parent).or_default().insert(id);
            }
        }
        for (&parent, gone) in &groups {
            let mut previous: Option<NodeId> = None;
            let mut child = self.nodes[parent.index()].first_child();
            while let Some(id) = child {
                child = self.nodes[id.index()].next_sibling;
                if gone.contains(&id) {
                    match previous {
                        Some(last) => self.nodes[last.index()].next_sibling = child,
                        None => self.nodes[parent.index()].link = child.map_or(0, |c| c.0.get()),
                    }
                    let node = &mut self.nodes[id.index()];
                    node.parent = None;
                    node.next_sibling = None;
                } else {
                    previous = Some(id);
                }
            }
            match previous {
                Some(last) => self.child_tails.insert(parent, last),
                None => self.child_tails.remove(parent),
            };
        }
        self.rebuild_upwards(groups.into_keys());
    }

    /// Replaces everything below the directory `target` with the contents of
    /// `fresh`, a finished [`Tree::fork`] of this tree. Ids of `fresh` stay
    /// valid, except that its root becomes `target`.
    #[cfg_attr(not(feature = "gui"), allow(dead_code))]
    pub(crate) fn graft(&mut self, target: NodeId, mut fresh: Tree) -> bool {
        if !self.attached(target)
            || !self.is_dir(target)
            || !Arc::ptr_eq(&self.nodes.0, &fresh.nodes.0)
        {
            return false;
        }
        self.settle();
        fresh.settle();
        let mut child = self.nodes[target.index()].first_child();
        while let Some(id) = child {
            let node = &mut self.nodes[id.index()];
            child = node.next_sibling.take();
            node.parent = None;
        }
        self.child_tails.remove(target);
        let source = &fresh.nodes[fresh.root.index()];
        let (link, sealed, gap) = (source.link, source.has(SEALED), source.has(GAP));
        let mut child = source.first_child();
        while let Some(id) = child {
            let node = &mut fresh.nodes[id.index()];
            node.parent = Some(target);
            child = node.next_sibling;
        }
        let node = &mut self.nodes[target.index()];
        node.link = link;
        node.set(SEALED, sealed);
        node.set(GAP, gap);
        fresh.child_tails.remove(fresh.root);
        self.child_tails
            .absorb(std::mem::take(&mut fresh.child_tails));
        fresh.dir_acc.remove(fresh.root);
        self.dir_acc.absorb(std::mem::take(&mut fresh.dir_acc));
        self.commit_special(std::mem::take(&mut fresh.special_alloc));
        self.rebuild_upwards([target]);
        true
    }

    fn link_span(&mut self, parent: NodeId, id: NodeId, tail: NodeId) {
        let previous_tail = if self.cached_parent == Some(parent) {
            self.cached_tail
        } else {
            if let (Some(prev_parent), Some(prev_tail)) = (self.cached_parent, self.cached_tail) {
                self.child_tails.insert(prev_parent, prev_tail);
            }
            let previous = self.child_tails.insert(parent, id);
            self.cached_parent = Some(parent);
            previous.or_else(|| self.children(parent).last())
        };
        self.cached_tail = Some(tail);
        match previous_tail {
            Some(last) => self.nodes[last.index()].next_sibling = Some(id),
            None => self.nodes[parent.index()].link = id.0.get(),
        }
    }

    fn add_node(
        &mut self,
        parent: NodeId,
        name: &[u16],
        is_dir: bool,
        bytes: Option<u64>,
        meta: FileMeta,
    ) -> NodeId {
        assert!(
            self.nodes[parent.index()].has(DIR),
            "parent must be a directory"
        );

        let claim = self.nodes.0.claim(1, name.len());
        let claim = claim.expect("node limit checked by scan reducer");
        let id = claim.id(0);
        let entry = Found {
            name,
            folder: is_dir,
            bytes,
            meta,
        };
        let mut group = claim.fill(parent, std::iter::once(entry), &mut self.special_alloc);
        self.append(&mut group);
        id
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn meta(modified: u32, allocated: u64) -> FileMeta {
        FileMeta {
            attributes: 0x20,
            modified,
            space: Space::new(Some(allocated)),
        }
    }

    #[test]
    fn a_renamed_entry_keeps_everything_but_its_name() {
        let mut tree = Tree::new();
        let root = tree.root();
        let dir = tree.add_dir(root, &[97]);
        let file = tree.add_file_with(dir, &[98], Some(5000), meta(9, 8192));
        tree.seal_dir(dir);
        tree.seal_dir(root);
        tree.finalize();
        let long = vec![120u16; 255];
        assert!(tree.rename(dir, &long) && tree.rename(file, &[0x17C]));
        assert_eq!((tree.name(dir), tree.name(file)), (&long[..], &[0x17C][..]));
        assert_eq!(tree.total(root).known_bytes, Some(5000));
        assert_eq!(
            (tree.modified(file), tree.allocated(file)),
            (Some(9), Some(8192))
        );
        assert!(!tree.rename(root, &[97]) && !tree.rename(file, &[]));
    }

    #[test]
    fn allocation_and_time_survive_compact_encoding() {
        let mut tree = Tree::new();
        let root = tree.root();
        let cases = [
            (0, 0),
            (1, 4096),
            (4096, 4096),
            (4097, 8192),
            (100, 104),
            (700, 1024),
            (70_000, 131_072),
            // Sparse, preallocated and compressed files use the side table.
            (10_000_000, 65_536),
            (10, 1 << 30),
            (5000, 0),
            (u64::MAX, 4096),
        ];
        let ids: Vec<_> = cases
            .iter()
            .map(|&(bytes, alloc)| {
                tree.add_file_with(root, &wide("f"), Some(bytes), meta(77, alloc))
            })
            .collect();
        for (&id, &(_, alloc)) in ids.iter().zip(&cases) {
            assert_eq!(tree.allocated(id), Some(alloc));
            assert_eq!(tree.modified(id), Some(77));
        }
        let plain = tree.add_file(root, &wide("g"), Some(5));
        assert_eq!((tree.allocated(plain), tree.modified(plain)), (None, None));
        tree.finalize();
        let stats = tree.dir_stats(root).unwrap();
        assert_eq!(stats.allocated, cases.iter().map(|c| c.1).sum::<u64>());
        assert_eq!((stats.unallocated, stats.newest), (1, 77));
    }

    #[test]
    fn filetime_conversion_handles_epoch_and_bounds() {
        assert_eq!(unix_seconds(0), 0);
        assert_eq!(unix_seconds(-5), 0);
        assert_eq!(unix_seconds(1), 1);
        assert_eq!(unix_seconds(116_444_736_000_000_000 + 10_000_000 * 90), 90);
        assert_eq!(unix_seconds(i64::MAX), u32::MAX);
    }

    /// Every directory total must equal a tree built from scratch.
    fn assert_consistent(tree: &Tree) {
        fn visit(tree: &Tree, id: NodeId) -> (u64, u64, u64, u64, u32) {
            let mut sum = (0, 0, 0, 0, 0);
            for child in tree.children(id) {
                assert_eq!(tree.parent(child), Some(id));
                let part = if tree.is_dir(child) {
                    let s = visit(tree, child);
                    (s.0, s.1, s.2 + 1, s.3, s.4)
                } else {
                    (
                        tree.file_bytes(child).unwrap_or(0),
                        1,
                        0,
                        tree.allocated(child).unwrap_or(0),
                        tree.modified(child).unwrap_or(0),
                    )
                };
                sum = (
                    sum.0 + part.0,
                    sum.1 + part.1,
                    sum.2 + part.2,
                    sum.3 + part.3,
                    sum.4.max(part.4),
                );
            }
            let stats = tree.dir_stats(id).unwrap();
            assert_eq!(tree.total(id).known_bytes, Some(sum.0));
            assert_eq!(
                (stats.files, stats.folders, stats.allocated, stats.newest),
                (sum.1, sum.2, sum.3, sum.4)
            );
            sum
        }
        visit(tree, tree.root());
    }

    fn sample() -> (Tree, NodeId, NodeId, Vec<NodeId>) {
        let mut tree = Tree::new();
        let root = tree.root();
        let a = tree.add_dir(root, &wide("a"));
        let b = tree.add_dir(a, &wide("b"));
        let mut files = Vec::new();
        for (i, parent) in [root, a, b, b, b].into_iter().enumerate() {
            files.push(tree.add_file_with(
                parent,
                &wide(&format!("f{i}")),
                Some(100 << i),
                meta(10 + i as u32, 4096),
            ));
        }
        for dir in [b, a, root] {
            tree.seal_dir(dir);
        }
        tree.finalize();
        (tree, a, b, files)
    }

    #[test]
    fn detach_removes_first_middle_and_last_entries() {
        let (mut tree, a, b, files) = sample();
        tree.detach(&[files[2], files[4]]);
        assert_consistent(&tree);
        assert_eq!(tree.children(b).collect::<Vec<_>>(), [files[3]]);
        assert!(!tree.attached(files[4]) && tree.attached(files[3]));
        // Appending after a removal must follow the new tail.
        let added = tree.add_file(b, &wide("new"), Some(7));
        tree.finalize();
        assert_eq!(tree.children(b).collect::<Vec<_>>(), [files[3], added]);
        assert_consistent(&tree);
        tree.detach(&[a, b, files[3], tree.root()]);
        assert_consistent(&tree);
        assert!(!tree.attached(files[3]) && tree.attached(tree.root()));
        assert_eq!(tree.children(tree.root()).collect::<Vec<_>>(), [files[0]]);
        assert!(!tree.total(tree.root()).incomplete);
    }

    #[test]
    fn detaching_from_many_folders_at_once_equals_one_by_one() {
        // Three levels with shared ancestors, so the totals must be summed
        // from the bottom whatever order the ids come in.
        let build = || {
            let mut tree = Tree::new();
            let (mut dirs, mut files) = (vec![tree.root()], Vec::new());
            for index in 0..40u64 {
                let parent = dirs[index as usize / 3];
                let dir = tree.add_dir(parent, &wide(&format!("d{index}")));
                for file in 0..3 {
                    let bytes = (index % 7 != file).then_some(index * 10 + file);
                    files.push(tree.add_file(dir, &wide(&format!("f{file}")), bytes));
                }
                dirs.push(dir);
            }
            for &dir in &dirs {
                tree.seal_dir(dir);
            }
            tree.finalize();
            (tree, dirs, files)
        };
        let (mut together, dirs, files) = build();
        let (mut single, ..) = build();
        // Every other file, and a folder together with something inside it.
        let mut ids: Vec<_> = files.iter().copied().step_by(2).collect();
        ids.extend([dirs[5], dirs[16]]);
        together.detach(&ids);
        for &id in ids.iter().rev() {
            single.detach(&[id]);
        }
        assert_consistent(&together);
        for &id in dirs.iter().chain(&files) {
            assert_eq!(together.attached(id), single.attached(id));
            if together.attached(id) {
                assert_eq!(together.total(id), single.total(id));
                assert_eq!(together.dir_stats(id), single.dir_stats(id));
            }
        }
    }

    #[test]
    fn graft_replaces_a_branch_and_keeps_other_ids() {
        let (mut tree, a, b, files) = sample();
        let mut fresh = tree.fork().unwrap();
        let inner = fresh.add_dir(fresh.root(), &wide("c"));
        let deep = fresh.add_file_with(inner, &wide("x"), Some(9), meta(500, 16));
        let gap = fresh.add_dir(fresh.root(), &wide("locked"));
        fresh.mark_gap(gap);
        fresh.seal_dir(inner);
        fresh.seal_dir(fresh.root());
        fresh.finalize();
        let moved = deep;
        assert!(tree.graft(a, fresh));
        assert_consistent(&tree);
        assert!(!tree.attached(b) && !tree.attached(files[2]));
        assert!(tree.attached(files[0]));
        assert_eq!(
            tree.path(moved, Path::new("D:\\")),
            Path::new("D:\\a\\c\\x")
        );
        assert_eq!(
            (tree.modified(moved), tree.allocated(moved)),
            (Some(500), Some(16))
        );
        // The gap propagates, and a clean replacement clears it again.
        assert!(tree.total(tree.root()).incomplete);
        let mut clean = tree.fork().unwrap();
        clean.seal_dir(clean.root());
        assert!(tree.graft(a, clean));
        assert_consistent(&tree);
        assert!(!tree.total(tree.root()).incomplete);
        // Entries added to an adopted folder follow its last child.
        let mut fresh = tree.fork().unwrap();
        let first = fresh.add_file(fresh.root(), &wide("1"), Some(1));
        fresh.seal_dir(fresh.root());
        assert!(tree.graft(a, fresh));
        let second = tree.add_file(a, &wide("2"), Some(2));
        tree.finalize();
        assert_eq!(tree.children(a).collect::<Vec<_>>(), [first, second]);
        assert_consistent(&tree);
        // Detached targets and trees from another arena are refused.
        let fork = tree.fork().unwrap();
        assert!(!tree.graft(b, fork));
        assert!(!tree.graft(a, Tree::new()));
    }

    #[test]
    fn committed_groups_match_single_insertions() {
        let mut tree = Tree::new();
        let root = tree.root();
        let entry = |name: &'static [u16], folder: bool, bytes, allocated| Found {
            name,
            folder,
            bytes,
            meta: meta(7, allocated),
        };
        let arena = tree.arena();
        let mut special = Vec::new();
        // The later group is written first, as another thread would do.
        let first = arena.claim(3, 4).unwrap();
        let sub = first.id(1);
        let second = arena.claim(1, 1).unwrap();
        let below = arena.claim(2, 3).unwrap();
        let entries = [
            entry(&[1, 1], false, Some(10), 4096),
            entry(&[2], true, None, 0),
            entry(&[3], false, None, 0),
        ];
        let a = first.fill(root, entries.into_iter(), &mut special);
        let entries = [
            entry(&[5, 5], false, Some(1), 77),
            entry(&[6], false, Some(0), 0),
        ];
        let mut c = below.fill(sub, entries.into_iter(), &mut special);
        let mut b = second.fill(
            root,
            [entry(&[4], false, Some(5000), 100)].into_iter(),
            &mut special,
        );
        assert_eq!(a.counts(), (2, 1, 10));
        b.previous = a.last();
        b.sealed = true;
        c.sealed = true;
        let ids: Vec<_> = special.iter().map(|entry| entry.0).collect();
        assert!(!ids.is_sorted());
        for group in [a, b, c] {
            tree.commit(group);
        }
        tree.commit_special(special);
        tree.finalize();
        let names: Vec<_> = tree.children(root).map(|id| tree.name(id)[0]).collect();
        assert_eq!(names, [1, 2, 3, 4]);
        let allocated: Vec<_> = tree.children(root).map(|id| tree.allocated(id)).collect();
        assert_eq!(allocated, [Some(4096), None, None, Some(100)]);
        assert_eq!(tree.children(sub).count(), 2);
        let total = tree.total(root);
        assert_eq!((total.known_bytes, total.incomplete), (Some(5011), true));
        assert_eq!(tree.total(sub), aggregate(Some(1), false, false));
        let stats = tree.dir_stats(root).unwrap();
        assert_eq!((stats.files, stats.folders, stats.unallocated), (5, 1, 1));
        assert_eq!(stats.allocated, 4096 + 100 + 77);
        // Single insertions continue after a committed group.
        let last = tree.add_file(root, &[9], Some(1));
        assert_eq!(tree.children(root).last(), Some(last));
        // An empty group only changes the state of its folder.
        let mut end = Siblings::none(sub);
        end.gap = true;
        tree.commit(end);
        tree.finalize();
        assert!(tree.total(sub).incomplete);
    }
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
        const BLOCK_LEN: usize = 1 << NODE_BITS;
        let mut tree = Tree::new();
        let root = tree.root();
        for _ in 1..BLOCK_LEN - 1 {
            tree.add_file(root, &[], Some(1));
        }
        let dir = tree.add_dir(root, &wide("sub"));
        assert_eq!(dir.index(), BLOCK_LEN - 1);
        let nodes = |tree: &Tree| tree.nodes.0.nodes.capacity();
        assert_eq!(nodes(&tree), BLOCK_LEN);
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
        let slab: Slab<u16, 3> = Slab::new(64);
        let mut end = NameEnd::default();
        let names: Vec<Vec<u16>> = vec![
            vec![1, 2, 3],            // 3 units, ends at offset 3
            Vec::new(),               // empty at offset 3
            vec![4, 5, 6, 7, 8],      // 5 units, ends exactly at the block end
            Vec::new(),               // empty exactly at the block boundary
            vec![9],                  // starts in the next block
            vec![10, 11, 12],         // ends at offset 4
            vec![13, 14, 15, 16, 17], // does not fit, moves to a third block
            vec![18; 8],              // fills the fourth block exactly
            Vec::new(),               // empty after an exact fill
            vec![19],                 // starts in a fifth block
        ];
        let placed: Vec<(usize, &[u16])> = names
            .iter()
            .map(|name| {
                let start = end.claim(name.len(), 8).unwrap();
                slab.provide(start..start + name.len());
                for (index, &unit) in name.iter().enumerate() {
                    // SAFETY: provided above and used by this test alone.
                    unsafe { *slab.at(start + index) = unit };
                }
                (start, name.as_slice())
            })
            .collect();
        let get = |start: usize, len: usize| -> &[u16] {
            if len == 0 {
                return &[];
            }
            // SAFETY: written above, inside one block.
            unsafe { std::slice::from_raw_parts(slab.at(start), len) }
        };

        for &(start, expected) in &placed {
            assert_eq!(get(start, expected.len()), expected);
        }
        // The exact tail of the first block is readable as well.
        assert_eq!(get(0, 8), &[1, 2, 3, 4, 5, 6, 7, 8]);
        // Names never cross a block: the 5-unit name moved to block 2.
        assert_eq!(placed[6].0, 16);
        assert_eq!(placed[7].0, 24);
        assert_eq!(placed[9].0, 32);

        let total_units: usize = names.iter().map(Vec::len).sum();
        assert_eq!(end.used, total_units);
        assert_eq!(slab.capacity(), 40);
        end.next = u32::MAX as usize - 3;
        assert_eq!(end.claim(5, 8), None);
    }

    #[test]
    fn tree_names_cross_real_block_boundaries() {
        let mut tree = Tree::new();
        let root = tree.root();
        let block_len = 1usize << NAME_BITS;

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
        let depth = (1usize << NAME_BITS) / component.len() + 17;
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
    fn grouped_files_keep_sibling_order_and_exact_totals() {
        let mut tree = Tree::new();
        let root = tree.root();
        let other = tree.add_dir(root, &[100]);
        tree.add_file(root, &[97], Some(1));
        tree.add_mft_files(
            root,
            [
                (&[98][..], 0, FileMeta::default()),
                (&[99][..], u64::MAX, FileMeta::default()),
            ]
            .into_iter(),
        );
        tree.add_mft_files(other, [(&[101][..], 3, FileMeta::default())].into_iter());
        tree.add_file(root, &[102], Some(4));
        tree.seal_dir(other);
        tree.seal_dir(root);
        tree.finalize();
        assert_eq!(
            tree.children(root)
                .map(|id| tree.name(id)[0])
                .collect::<Vec<_>>(),
            [100, 97, 98, 99, 102]
        );
        assert!(tree.total(root).overflow);
        let stats = tree.dir_stats(root).unwrap();
        assert_eq!(stats.bytes, u128::from(u64::MAX) + 8);
        assert_eq!(
            (stats.files, stats.empty_files, stats.known_files),
            (5, 1, 5)
        );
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

    fn reference_path(tree: &Tree, id: NodeId, root: &Path) -> PathBuf {
        let mut segments = Vec::new();
        let mut current = id;
        while let Some(parent) = tree.parent(current) {
            segments.push(tree.name(current));
            current = parent;
        }
        let mut path = root.to_path_buf();
        for segment in segments.into_iter().rev() {
            path.push(OsString::from_wide(segment));
        }
        path
    }

    fn reference_stats(tree: &Tree, id: NodeId) -> DirStats {
        let mut stats = DirStats::default();
        let mut stack: Vec<NodeId> = tree.children(id).collect();
        while let Some(node) = stack.pop() {
            if tree.is_dir(node) {
                stats.folders += 1;
                stack.extend(tree.children(node));
            } else {
                stats.files += 1;
                match tree.allocated(node) {
                    Some(n) => stats.allocated += n,
                    None => stats.unallocated += 1,
                }
                stats.newest = stats.newest.max(tree.modified(node).unwrap_or(0));
                if let Some(bytes) = tree.file_bytes(node) {
                    stats.known_files += 1;
                    stats.bytes += u128::from(bytes);
                    stats.empty_files += u64::from(bytes == 0);
                }
            }
        }
        stats
    }

    #[test]
    fn incremental_totals_and_stats_match_reference_operations() {
        #[derive(Clone)]
        struct RefNode {
            is_dir: bool,
            sealed: bool,
            gap: bool,
            file_bytes: Option<u64>,
            children: Vec<usize>,
        }

        fn reference_totals(nodes: &[RefNode]) -> Vec<Aggregate> {
            let mut totals = vec![aggregate(Some(0), false, false); nodes.len()];
            for (index, node) in nodes.iter().enumerate().rev() {
                if !node.is_dir {
                    totals[index] = aggregate(
                        Some(node.file_bytes.unwrap_or(0)),
                        node.file_bytes.is_none() || node.gap,
                        false,
                    );
                    continue;
                }
                let mut known_bytes = Some(0u64);
                let mut incomplete = !node.sealed || node.gap;
                let mut overflow = false;
                for &child in &node.children {
                    let child_total = totals[child];
                    incomplete |= child_total.incomplete;
                    if child_total.overflow || child_total.known_bytes.is_none() {
                        known_bytes = None;
                        overflow = true;
                    } else if !overflow {
                        let bytes = child_total.known_bytes.unwrap_or(0);
                        match known_bytes.and_then(|acc| acc.checked_add(bytes)) {
                            Some(sum) => known_bytes = Some(sum),
                            None => {
                                known_bytes = None;
                                overflow = true;
                            }
                        }
                    }
                }
                totals[index] = aggregate(
                    if overflow { None } else { known_bytes },
                    incomplete,
                    overflow,
                );
            }
            totals
        }

        let mut state = 0x9e37_79b9u32;
        let mut next = || {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (state >> 8) as usize
        };
        let byte_variants = [
            Some(0u64),
            Some(1),
            Some(7),
            Some(u64::MAX),
            Some(u64::MAX - 1),
            None,
        ];
        for case in 0..6 {
            let mut tree = Tree::new();
            let root = tree.root();
            let mut ids = vec![root];
            let mut dirs = vec![0usize];
            let mut nodes = vec![RefNode {
                is_dir: true,
                sealed: false,
                gap: false,
                file_bytes: None,
                children: Vec::new(),
            }];
            for step in 0..260 {
                let target = ids[next() % ids.len()];
                match next() % 10 {
                    0..=4 => {
                        let parent = dirs[next() % dirs.len()];
                        let bytes = byte_variants[next() % byte_variants.len()];
                        let name = wide(&format!("f{case}-{step}"));
                        let id = tree.add_file(ids[parent], &name, bytes);
                        let index = ids.len();
                        ids.push(id);
                        nodes.push(RefNode {
                            is_dir: false,
                            sealed: true,
                            gap: false,
                            file_bytes: bytes,
                            children: Vec::new(),
                        });
                        nodes[parent].children.push(index);
                    }
                    5..=6 => {
                        let parent = dirs[next() % dirs.len()];
                        let name = wide(&format!("d{case}-{step}"));
                        let id = tree.add_dir(ids[parent], &name);
                        let index = ids.len();
                        ids.push(id);
                        dirs.push(index);
                        nodes.push(RefNode {
                            is_dir: true,
                            sealed: false,
                            gap: false,
                            file_bytes: None,
                            children: Vec::new(),
                        });
                        nodes[parent].children.push(index);
                    }
                    7 => {
                        let dir = dirs[next() % dirs.len()];
                        tree.seal_dir(ids[dir]);
                        nodes[dir].sealed = true;
                    }
                    8 => {
                        tree.mark_gap(target);
                        nodes[target.index()].gap = true;
                    }
                    _ => {
                        tree.finalize();
                        let expected = reference_totals(&nodes);
                        for (index, &id) in ids.iter().enumerate() {
                            assert_eq!(
                                tree.total(id),
                                expected[index],
                                "case {case} step {step} node {index}"
                            );
                        }
                    }
                }
                if step % 13 == 0 {
                    tree.finalize();
                    let expected = reference_totals(&nodes);
                    for (index, &id) in ids.iter().enumerate() {
                        assert_eq!(
                            tree.total(id),
                            expected[index],
                            "case {case} step {step} node {index}"
                        );
                        if nodes[index].is_dir {
                            assert_eq!(
                                tree.dir_stats(id),
                                Some(reference_stats(&tree, id)),
                                "case {case} step {step} dir {index}"
                            );
                        } else {
                            assert_eq!(tree.dir_stats(id), None);
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn incremental_finalize_handles_overflow_and_late_changes() {
        let mut tree = Tree::new();
        let root = tree.root();
        let dir = tree.add_dir(root, &wide("d"));
        let first = tree.add_file(dir, &wide("max"), Some(u64::MAX));
        tree.seal_dir(dir);
        tree.seal_dir(root);
        tree.finalize();
        assert_eq!(tree.total(dir), aggregate(Some(u64::MAX), false, false));
        assert_eq!(tree.total(root), aggregate(Some(u64::MAX), false, false));

        tree.add_file(dir, &wide("one"), Some(1));
        tree.finalize();
        assert_eq!(tree.total(dir), aggregate(None, false, true));
        assert_eq!(tree.total(root), aggregate(None, false, true));
        assert_eq!(
            tree.dir_stats(dir),
            Some(DirStats {
                files: 2,
                folders: 0,
                empty_files: 0,
                known_files: 2,
                bytes: u128::from(u64::MAX) + 1,
                unallocated: 2,
                ..Default::default()
            })
        );

        tree.mark_gap(first);
        tree.finalize();
        assert_eq!(tree.total(dir), aggregate(None, true, true));
        assert_eq!(tree.total(root), aggregate(None, true, true));
        assert_eq!(tree.dir_stats(first), None);
    }

    #[test]
    fn mark_gap_after_complete_finalize_propagates_and_keeps_invariants() {
        let mut tree = Tree::new();
        let root = tree.root();
        let a = tree.add_dir(root, &wide("a"));
        let b = tree.add_dir(a, &wide("b"));
        let leaf = tree.add_file(b, &wide("f"), Some(10));
        tree.seal_dir(b);
        tree.seal_dir(a);
        tree.seal_dir(root);
        tree.finalize();
        assert_eq!(tree.total(root), aggregate(Some(10), false, false));
        assert_eq!(tree.total(a), aggregate(Some(10), false, false));
        assert_eq!(tree.total(b), aggregate(Some(10), false, false));

        // A gap on a directory that was already complete and finalized must
        // propagate to every ancestor.
        tree.mark_gap(b);
        tree.finalize();
        assert_eq!(tree.total(b), aggregate(Some(10), true, false));
        assert_eq!(tree.total(a), aggregate(Some(10), true, false));
        assert_eq!(tree.total(root), aggregate(Some(10), true, false));

        // Adding bytes after that gap must not underflow parent accumulators.
        tree.add_file(b, &wide("late"), Some(1));
        tree.finalize();
        assert_eq!(tree.total(b), aggregate(Some(11), true, false));
        assert_eq!(tree.total(a), aggregate(Some(11), true, false));
        assert_eq!(tree.total(root), aggregate(Some(11), true, false));

        // Gap on a directory with children, on a file, and repeated sealing
        // and finalizing all keep the same totals as the reference.
        let c = tree.add_dir(b, &wide("c"));
        let c_file = tree.add_file(c, &wide("cf"), Some(2));
        tree.seal_dir(c);
        tree.finalize();
        assert_eq!(tree.total(c), aggregate(Some(2), false, false));
        assert_eq!(tree.total(b), aggregate(Some(13), true, false));
        assert_eq!(tree.total(root), aggregate(Some(13), true, false));

        tree.mark_gap(c);
        tree.mark_gap(leaf);
        tree.mark_gap(a);
        tree.finalize();
        assert_eq!(tree.total(c), aggregate(Some(2), true, false));
        assert_eq!(tree.total(c_file), aggregate(Some(2), false, false));
        assert_eq!(tree.total(leaf), aggregate(Some(10), true, false));
        assert_eq!(tree.total(b), aggregate(Some(13), true, false));
        assert_eq!(tree.total(a), aggregate(Some(13), true, false));
        assert_eq!(tree.total(root), aggregate(Some(13), true, false));

        tree.mark_gap(c);
        tree.seal_dir(b);
        tree.seal_dir(c);
        tree.seal_dir(root);
        tree.finalize();
        tree.finalize();
        assert_eq!(tree.total(c), aggregate(Some(2), true, false));
        assert_eq!(tree.total(b), aggregate(Some(13), true, false));
        assert_eq!(tree.total(root), aggregate(Some(13), true, false));
        for id in [root, a, b, c, leaf, c_file] {
            assert_eq!(
                tree.dir_stats(id).map(|stats| stats.files),
                if tree.is_dir(id) {
                    Some(
                        ids_below(&tree, id)
                            .into_iter()
                            .filter(|&node| !tree.is_dir(node))
                            .count() as u64,
                    )
                } else {
                    None
                }
            );
        }

        // Overflow combined with a gap on a complete directory.
        let mut overflow = Tree::new();
        let root = overflow.root();
        let dir = overflow.add_dir(root, &wide("d"));
        overflow.add_file(dir, &wide("max"), Some(u64::MAX));
        overflow.seal_dir(dir);
        overflow.seal_dir(root);
        overflow.finalize();
        assert_eq!(
            overflow.total(root),
            aggregate(Some(u64::MAX), false, false)
        );
        overflow.mark_gap(dir);
        overflow.finalize();
        assert_eq!(overflow.total(root), aggregate(Some(u64::MAX), true, false));
        overflow.add_file(dir, &wide("one"), Some(1));
        overflow.finalize();
        assert_eq!(overflow.total(dir), aggregate(None, true, true));
        assert_eq!(overflow.total(root), aggregate(None, true, true));
    }

    fn ids_below(tree: &Tree, id: NodeId) -> Vec<NodeId> {
        let mut found = Vec::new();
        let mut stack: Vec<NodeId> = tree.children(id).collect();
        while let Some(node) = stack.pop() {
            found.push(node);
            stack.extend(tree.children(node));
        }
        found
    }

    #[test]
    fn dir_stats_match_subtree_walk() {
        let mut tree = Tree::new();
        let root = tree.root();
        let a = tree.add_dir(root, &wide("a"));
        let b = tree.add_dir(a, &wide("b"));
        let c = tree.add_dir(b, &wide("c"));
        tree.add_file(a, &wide("zero"), Some(0));
        tree.add_file(a, &wide("five"), Some(5));
        tree.add_file(a, &wide("unknown"), None);
        tree.add_file(b, &wide("zero2"), Some(0));
        for id in [root, a, b, c] {
            tree.seal_dir(id);
        }
        tree.finalize();

        assert_eq!(
            tree.dir_stats(root),
            Some(DirStats {
                files: 4,
                folders: 3,
                empty_files: 2,
                known_files: 3,
                bytes: 5,
                unallocated: 4,
                ..Default::default()
            })
        );
        assert_eq!(
            tree.dir_stats(a),
            Some(DirStats {
                files: 4,
                folders: 2,
                empty_files: 2,
                known_files: 3,
                bytes: 5,
                unallocated: 4,
                ..Default::default()
            })
        );
        assert_eq!(
            tree.dir_stats(b),
            Some(DirStats {
                files: 1,
                folders: 1,
                empty_files: 1,
                known_files: 1,
                bytes: 0,
                unallocated: 1,
                ..Default::default()
            })
        );
        assert_eq!(tree.dir_stats(c), Some(DirStats::default()));
        for id in [root, a, b, c] {
            assert_eq!(tree.dir_stats(id), Some(reference_stats(&tree, id)));
        }
        let file = tree
            .children(a)
            .find(|id| tree.name(*id) == wide("five").as_slice())
            .unwrap();
        assert_eq!(tree.dir_stats(file), None);
        assert_eq!(tree.dir_stats(file), None);
        assert_eq!(tree.dir_stats(NodeId::new(999)), None);

        // Stats stay at the last finalized value until the next finalize and
        // pick up late additions afterwards.
        tree.add_file(b, &wide("late"), Some(3));
        tree.seal_dir(c);
        tree.mark_gap(c);
        assert_eq!(tree.dir_stats(root).unwrap().files, 4);
        tree.finalize();
        assert_eq!(tree.dir_stats(root).unwrap().files, 5);
        assert_eq!(tree.dir_stats(root).unwrap().bytes, 8);
        assert_eq!(tree.dir_stats(root).unwrap().folders, 3);
        for id in [root, a, b, c] {
            assert_eq!(tree.dir_stats(id), Some(reference_stats(&tree, id)));
        }
    }

    #[test]
    fn path_matches_reference_for_generated_names_and_roots() {
        let mut tree = Tree::new();
        let root = tree.root();
        let names: Vec<Vec<u16>> = vec![
            wide("plain"),
            wide("Łódź"),
            vec![0xD83D, 0xDE00, 0xD800, 0x0064],
            Vec::new(),
            vec![0x0066, 0xDC00, 0x0069],
        ];
        let dir_a = tree.add_dir(root, &names[0]);
        let dir_b = tree.add_dir(dir_a, &names[1]);
        let file_c = tree.add_file(dir_b, &names[2], Some(1));
        let file_d = tree.add_file(dir_a, &names[3], Some(2));
        let dir_e = tree.add_dir(root, &names[4]);
        let file_f = tree.add_file(dir_e, &names[0], Some(3));
        let ids = [root, dir_a, dir_b, file_c, file_d, dir_e, file_f];
        let roots = [
            Path::new(""),
            Path::new(r"C:\"),
            Path::new(r"C:\scan"),
            Path::new(r"C:"),
            Path::new(r"relative\dir"),
            Path::new(r"\base"),
            Path::new(r"\\server\share"),
            Path::new(r"C:/scan"),
        ];
        for &root_path in &roots {
            for &id in &ids {
                assert_eq!(
                    tree.path(id, root_path),
                    reference_path(&tree, id, root_path),
                    "root {root_path:?} id {id:?}"
                );
            }
        }
    }

    #[test]
    fn path_keeps_legacy_semantics_for_unusual_components() {
        let mut tree = Tree::new();
        let root = tree.root();
        let unusual: Vec<Vec<u16>> =
            vec![wide(r"a\b"), wide("/slash"), wide(r"\abs"), wide("X:rel")];
        let mut ids = vec![root];
        let mut parent = root;
        for name in &unusual {
            parent = tree.add_dir(parent, name);
            ids.push(parent);
        }
        let leaf = tree.add_file(parent, &wide("leaf"), Some(1));
        ids.push(leaf);
        for root_path in [
            Path::new(""),
            Path::new(r"C:\scan"),
            Path::new(r"C:\"),
            Path::new(r"relative\dir"),
        ] {
            for &id in &ids {
                assert_eq!(
                    tree.path(id, root_path),
                    reference_path(&tree, id, root_path),
                    "root {root_path:?} id {id:?}"
                );
            }
        }
    }
}
