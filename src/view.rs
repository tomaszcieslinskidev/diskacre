//! Builds the list and the map of one folder.
//!
//! The same code runs in two ways. The interface calls it directly for small
//! folders. For large ones a [`Job`] runs it on another thread, reads the scan
//! in short steps and sorts without any lock.

use std::cmp::Ordering;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering as Memory};
use std::time::{Duration, Instant};

use crate::app::{RowOrder, SortColumn, TileMeta, format_bytes};
use crate::filter::{Filter, FilterView, ViewBuilder};
use crate::layout::{
    LayoutKey, NESTED_MAX_CHILDREN, NestedConfig, NestedItemRef, NestedSnapshot, NestedTile,
    OtherGroup, TileId, compute_ranked_layout,
};
use crate::scan::{ScanData, SharedData, read_data};
use crate::tree::{Arena, NameRef, NodeId, Tree};

/// Entries read under one lock by a background job.
const STEP: usize = 8192;
/// Rows sorted by one thread. Below twice this count threads do not pay off.
const SORT_PART: usize = 32_768;
const SORT_THREADS: usize = 8;

/// Read access to a scan, held for the time of one call.
pub(crate) trait Access: Sync {
    /// Most entries to visit in one call.
    const STEP: usize;
    fn read<R>(&self, f: impl FnOnce(&ScanData) -> R) -> R;
    /// The result is no longer wanted.
    fn stopped(&self) -> bool;
}

/// Access of a caller that already holds the lock.
pub(crate) struct Direct<'a>(pub &'a ScanData);

impl Access for Direct<'_> {
    const STEP: usize = usize::MAX;
    fn read<R>(&self, f: impl FnOnce(&ScanData) -> R) -> R {
        f(self.0)
    }
    fn stopped(&self) -> bool {
        false
    }
}

/// Access of a job. A finished result must not change while it is read.
pub(crate) struct Background {
    data: Arc<SharedData>,
    cancel: Arc<AtomicBool>,
    revision: u64,
}

impl Access for Background {
    const STEP: usize = STEP;
    fn read<R>(&self, f: impl FnOnce(&ScanData) -> R) -> R {
        let data = read_data(&self.data);
        if data.phase.is_terminal() && data.revision != self.revision {
            self.cancel.store(true, Memory::Relaxed);
        }
        f(&data)
    }
    fn stopped(&self) -> bool {
        self.cancel.load(Memory::Relaxed)
    }
}

/// Visits the children of `dir`. Returns `None` when stopped.
fn each_child<A: Access>(
    access: &A,
    dir: NodeId,
    mut visit: impl FnMut(&Tree, NodeId),
) -> Option<()> {
    let mut next = access.read(|data| data.tree.children(dir).next());
    while next.is_some() {
        if access.stopped() {
            return None;
        }
        access.read(|data| {
            for _ in 0..A::STEP {
                let Some(id) = next else { break };
                visit(&data.tree, id);
                next = data.tree.next_sibling(id);
            }
        });
    }
    (!access.stopped()).then_some(())
}

/// Applies `filter` to the children of `folder`.
pub(crate) fn evaluate<A: Access>(
    access: &A,
    filter: &Filter,
    filter_revision: u64,
    folder: NodeId,
) -> Option<FilterView> {
    let mut builder = ViewBuilder::new(filter);
    let (generation, revision) = access.read(|data| (data.generation, data.revision));
    each_child(access, folder, |tree, id| builder.add(tree, id))?;
    Some(builder.finish(generation, revision, filter_revision))
}

/// Size used to weigh an entry on the map.
pub(crate) fn node_weight(tree: &Tree, id: NodeId, by_allocation: bool) -> Option<u64> {
    match (tree.is_dir(id), by_allocation) {
        (true, false) => tree.total(id).known_bytes,
        (false, false) => tree.file_bytes(id),
        (true, true) => tree.dir_stats(id).map(|s| s.allocated),
        (false, true) => tree.allocated(id),
    }
}

/// Allocated size, unless part of a folder did not report it.
pub(crate) fn allocated_of(tree: &Tree, id: NodeId) -> Option<u64> {
    match tree.dir_stats(id) {
        Some(stats) => (stats.unallocated == 0).then_some(stats.allocated),
        None => tree.allocated(id),
    }
}

pub(crate) fn modified_of(tree: &Tree, id: NodeId) -> u32 {
    match tree.dir_stats(id) {
        Some(stats) => stats.newest,
        None => tree.modified(id).unwrap_or(0),
    }
}

/// Size text for a tree node; shared by `node_size_text` and tile metadata.
pub(crate) fn node_size_text(tree: &Tree, id: NodeId) -> String {
    if tree.is_dir(id) {
        let total = tree.total(id);
        match (total.known_bytes, total.incomplete) {
            (None, _) => "Rozmiar przekracza zakres".to_string(),
            (Some(0), true) => "Rozmiar nieznany".to_string(),
            (Some(bytes), _) => format_bytes(u128::from(bytes)),
        }
    } else {
        match tree.file_bytes(id) {
            Some(bytes) => format_bytes(u128::from(bytes)),
            None => "Rozmiar nieznany".to_string(),
        }
    }
}

// --- list

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct RowKey {
    pub id: NodeId,
    /// Index in `FilterView::matched`, or `u32::MAX`.
    pub slot: u32,
}

/// Order of names by code points, with unpaired surrogates replaced.
fn compare_names(a: &[u16], b: &[u16]) -> Ordering {
    fn chars(s: &[u16]) -> impl Iterator<Item = char> + '_ {
        char::decode_utf16(s.iter().copied()).map(|r| r.unwrap_or(char::REPLACEMENT_CHARACTER))
    }
    for (&x, &y) in a.iter().zip(b) {
        if (0xd800..=0xdfff).contains(&x) || (0xd800..=0xdfff).contains(&y) {
            return chars(a).cmp(chars(b));
        }
        if x != y {
            return x.cmp(&y);
        }
    }
    a.len().cmp(&b.len())
}

/// Sort key of a row: a number, then a stretch of its name that is monotone in
/// name order. Equal stretches fall back to the whole name.
struct Key {
    metric: u64,
    name: [u64; 2],
    text: NameRef,
    row: RowKey,
}

/// Packs eight units from `skip` on. Surrogates and everything above collapse,
/// so that the full comparison resolves their order.
fn name_key(name: &[u16], skip: usize) -> [u64; 2] {
    let mut key = [0; 2];
    for (index, &unit) in name.iter().skip(skip).take(8).enumerate() {
        key[index / 4] |= u64::from(unit.min(0xd800)) << (48 - 16 * (index % 4));
        if unit >= 0xd800 {
            break;
        }
    }
    key
}

/// Length of the prefix shared by all names. Generated files often differ only
/// after a long common part.
fn shared_prefix<'a>(mut names: impl Iterator<Item = &'a [u16]>) -> usize {
    let Some(first) = names.next() else {
        return 0;
    };
    let mut len = first.len();
    for name in names {
        if len == 0 {
            break;
        }
        len = first[..len]
            .iter()
            .zip(name)
            .take_while(|(a, b)| a == b)
            .count();
    }
    len
}

/// Sorts large inputs in parts on several threads. The final pass is a merge,
/// because the standard stable sort recognises sorted runs.
fn sort_parts<T: Send>(items: &mut [T], compare: impl Fn(&T, &T) -> Ordering + Sync) {
    let parts = (items.len() / SORT_PART).min(SORT_THREADS);
    if parts < 2 {
        items.sort_unstable_by(compare);
        return;
    }
    let size = items.len().div_ceil(parts);
    std::thread::scope(|scope| {
        for part in items.chunks_mut(size) {
            let compare = &compare;
            scope.spawn(move || part.sort_unstable_by(compare));
        }
    });
    items.sort_by(compare);
}

/// Orders the entries of a view. Rows without a value for the column go last.
pub(crate) fn order_rows<A: Access>(
    access: &A,
    view: &FilterView,
    order: RowOrder,
) -> Option<Vec<RowKey>> {
    let arena = access.read(|data| data.tree.arena());
    let count = view.matched.len() + view.unresolved.len();
    let mut keys = Vec::with_capacity(count);
    let mut missing: Vec<(NameRef, RowKey)> = Vec::new();
    let mut start = 0;
    while start < count {
        if access.stopped() {
            return None;
        }
        let end = start.saturating_add(A::STEP).min(count);
        access.read(|data| {
            let tree = &data.tree;
            for index in start..end {
                let (row, bytes) = match view.matched.get(index) {
                    Some(entry) => {
                        let slot = index as u32;
                        (RowKey { id: entry.id, slot }, entry.bytes)
                    }
                    None => {
                        let id = view.unresolved[index - view.matched.len()];
                        (RowKey { id, slot: u32::MAX }, None)
                    }
                };
                let metric = match order.column {
                    SortColumn::Size => bytes,
                    SortColumn::Files => Some(tree.dir_stats(row.id).map_or(1, |s| s.files)),
                    SortColumn::Name => Some(0),
                    SortColumn::Allocated => allocated_of(tree, row.id),
                    SortColumn::Modified => {
                        Some(u64::from(modified_of(tree, row.id))).filter(|&time| time != 0)
                    }
                };
                let text = tree.name_ref(row.id);
                match metric {
                    Some(metric) => keys.push(Key {
                        metric: if order.ascending { metric } else { !metric },
                        name: [0; 2],
                        text,
                        row,
                    }),
                    None => missing.push((text, row)),
                }
            }
        });
        start = end;
    }
    let skip = shared_prefix(keys.iter().map(|key| arena.text(key.text)));
    for key in &mut keys {
        key.name = name_key(arena.text(key.text), skip);
    }
    if access.stopped() {
        return None;
    }
    let descending = order.column == SortColumn::Name && !order.ascending;
    let names = |a: NameRef, b: NameRef| compare_names(arena.text(a), arena.text(b));
    sort_parts(&mut keys, |a, b| {
        a.metric
            .cmp(&b.metric)
            .then_with(|| {
                let order = a.name.cmp(&b.name).then_with(|| names(a.text, b.text));
                if descending { order.reverse() } else { order }
            })
            .then_with(|| a.row.id.cmp(&b.row.id))
    });
    sort_parts(&mut missing, |a, b| {
        names(a.0, b.0).then_with(|| a.1.id.cmp(&b.1.id))
    });
    let mut rows = Vec::with_capacity(keys.len() + missing.len());
    rows.extend(keys.iter().map(|key| key.row));
    rows.extend(missing.iter().map(|entry| entry.1));
    Some(rows)
}

// --- map

/// Everything besides the scan that determines a map.
#[derive(Clone)]
pub(crate) struct MapRequest {
    pub key: LayoutKey,
    pub config: NestedConfig,
    pub by_allocation: bool,
    pub filter: Filter,
    pub selected: Option<NodeId>,
}

pub(crate) struct Map {
    pub key: LayoutKey,
    pub snapshot: NestedSnapshot,
    pub meta: HashMap<NodeId, TileMeta>,
    pub ms: f64,
}

/// Weight, name and id in layout order: largest first, then by name.
struct Ranked {
    bytes: u64,
    text: NameRef,
    id: NodeId,
    is_dir: bool,
}

fn rank(arena: &Arena) -> impl Fn(&Ranked, &Ranked) -> Ordering {
    |a, b| {
        b.bytes
            .cmp(&a.bytes)
            .then_with(|| arena.text(a.text).cmp(arena.text(b.text)))
            .then_with(|| a.id.cmp(&b.id))
    }
}

pub(crate) fn build_map<A: Access>(
    access: &A,
    view: &FilterView,
    request: &MapRequest,
) -> Option<Map> {
    let started = Instant::now();
    let MapRequest {
        key,
        config,
        by_allocation,
        ref filter,
        selected,
    } = *request;
    let arena = access.read(|data| data.tree.arena());
    let arena = &*arena;
    let ranked = |tree: &Tree, id: NodeId, bytes: u64| Ranked {
        bytes,
        text: tree.name_ref(id),
        id,
        is_dir: tree.is_dir(id),
    };
    let item = |entry: &Ranked| NestedItemRef {
        id: entry.id,
        bytes: u128::from(entry.bytes),
        name: arena.text(entry.text),
        is_dir: entry.is_dir,
    };

    let mut top = Vec::with_capacity(view.matched.len());
    let mut start = 0;
    while start < view.matched.len() {
        if access.stopped() {
            return None;
        }
        let end = start.saturating_add(A::STEP).min(view.matched.len());
        access.read(|data| {
            top.extend(view.matched[start..end].iter().filter_map(|entry| {
                let bytes = if by_allocation {
                    node_weight(&data.tree, entry.id, true)?
                } else {
                    entry.bytes?
                };
                (bytes > 0).then(|| ranked(&data.tree, entry.id, bytes))
            }));
        });
        start = end;
    }
    let total = if by_allocation {
        let sum: u128 = top.iter().map(|entry| u128::from(entry.bytes)).sum();
        u64::try_from(sum).ok().filter(|&n| n > 0)
    } else {
        view.share_denominator()
    };
    // Only the entries that get a tile of their own need an order.
    let limit = config.top_level_max.min(config.max_tiles).max(1);
    let mut rest = None;
    if top.len() > limit {
        if limit > 1 {
            top.select_nth_unstable_by(limit - 2, rank(arena));
        }
        let hidden = &top[limit - 1..];
        rest = Some(OtherGroup {
            members: Vec::new(),
            count: hidden.len(),
            known_bytes: hidden.iter().map(|entry| u128::from(entry.bytes)).sum(),
        });
        top.truncate(limit - 1);
    }
    let items: Vec<_> = top.iter().map(item).collect();

    let mut children_of = |dir: NodeId| {
        let mut children = Vec::new();
        let mut keep = |tree: &Tree, id: NodeId, bytes: Option<u64>| {
            if let Some(bytes) = bytes.filter(|&bytes| bytes > 0) {
                children.push(ranked(tree, id, bytes));
            }
        };
        if filter.is_empty() {
            each_child(access, dir, |tree, id| {
                keep(tree, id, node_weight(tree, id, by_allocation));
            });
        } else if let Some(found) = evaluate(access, filter, 0, dir) {
            access.read(|data| {
                for entry in &found.matched {
                    let bytes = if by_allocation {
                        node_weight(&data.tree, entry.id, true)
                    } else {
                        entry.bytes
                    };
                    keep(&data.tree, entry.id, bytes);
                }
            });
        }
        if children.len() > NESTED_MAX_CHILDREN {
            children.select_nth_unstable_by(NESTED_MAX_CHILDREN - 1, rank(arena));
            children.truncate(NESTED_MAX_CHILDREN);
        }
        children.iter().map(item).collect::<Vec<_>>()
    };
    // The preflight needs the positive child count, but only up to the point
    // where a folder cannot fit. Evaluating a filter for it is too expensive.
    let filtered = !filter.is_empty();
    let mut count_positive = |dir: NodeId| -> usize {
        if filtered {
            return usize::MAX;
        }
        access.read(|data| {
            let tree = &data.tree;
            tree.children(dir)
                .filter(|&id| node_weight(tree, id, by_allocation).is_some_and(|n| n > 0))
                .take(NESTED_MAX_CHILDREN + 1)
                .count()
        })
    };
    let snapshot = compute_ranked_layout(
        key,
        &items,
        rest,
        config,
        selected,
        &mut children_of,
        &mut count_positive,
    );
    if access.stopped() {
        return None;
    }
    let mut meta = HashMap::with_capacity(snapshot.tiles().len());
    for tiles in snapshot.tiles().chunks(256) {
        access.read(|data| describe_tiles(&data.tree, tiles, total, by_allocation, &mut meta));
    }
    (!access.stopped()).then(|| Map {
        key,
        snapshot,
        meta,
        ms: started.elapsed().as_secs_f64() * 1000.,
    })
}

/// Tile metadata keyed by node id for every node tile in a layout snapshot.
fn describe_tiles(
    tree: &Tree,
    tiles: &[NestedTile],
    total: Option<u64>,
    by_allocation: bool,
    meta: &mut HashMap<NodeId, TileMeta>,
) {
    for tile in tiles {
        let TileId::Node(id) = tile.id else { continue };
        // The layout always emits parents before their children.
        if tile.depth > 0
            && let Some(parent) = tree.parent(id).and_then(|p| meta.get_mut(&p))
        {
            parent.expanded = true;
        }
        meta.entry(id).or_insert_with(|| TileMeta {
            expanded: false,
            share_tenths: total
                .filter(|_| tile.depth == 0 && tile.rect.w >= 140.)
                .and_then(|den| {
                    let bytes = node_weight(tree, id, by_allocation)?;
                    let tenths = (u128::from(bytes) * 1000 + u128::from(den) / 2) / u128::from(den);
                    Some(tenths as u16)
                }),
            name: String::from_utf16_lossy(tree.name(id)),
            size_text: if by_allocation {
                node_weight(tree, id, true)
                    .map_or_else(String::new, |n| format_bytes(u128::from(n)))
            } else {
                node_size_text(tree, id)
            },
            is_dir: tree.is_dir(id),
            files: tree.dir_stats(id).map_or(1, |s| s.files),
        });
    }
}

// --- jobs

/// A build running on its own thread. Dropping it abandons the result.
pub(crate) struct Job<K, T> {
    pub key: K,
    result: crossbeam_channel::Receiver<Option<T>>,
    cancel: Arc<AtomicBool>,
}

/// Reports the end of a build and wakes the window, also after a panic.
struct Finish<T> {
    sender: crossbeam_channel::Sender<Option<T>>,
    sent: std::cell::Cell<bool>,
}

impl<T> Drop for Finish<T> {
    fn drop(&mut self) {
        if !self.sent.get() {
            let _ = self.sender.try_send(None);
        }
        crate::wake::notify();
    }
}

/// Progress of a [`Job`].
pub(crate) enum Progress<T> {
    Running,
    /// The scan changed or the thread failed, so there is no result.
    Lost,
    Ready(T),
}

impl<K, T: Send + 'static> Job<K, T> {
    pub(crate) fn start(
        key: K,
        data: Arc<SharedData>,
        revision: u64,
        run: impl FnOnce(&Background) -> Option<T> + Send + 'static,
    ) -> Self {
        let (sender, result) = crossbeam_channel::bounded(1);
        let cancel = Arc::new(AtomicBool::new(false));
        let access = Background {
            data,
            cancel: Arc::clone(&cancel),
            revision,
        };
        let finish = Finish {
            sender,
            sent: std::cell::Cell::new(false),
        };
        // Without a thread the closure is dropped, which reads as `Lost`.
        let _ = std::thread::Builder::new()
            .name("disk-view".into())
            .spawn(move || {
                crate::windows::hurry_this_thread();
                let built = run(&access);
                finish.sent.set(finish.sender.send(built).is_ok());
            });
        Self {
            key,
            result,
            cancel,
        }
    }

    pub(crate) fn poll(&self) -> Progress<T> {
        use crossbeam_channel::TryRecvError;
        match self.result.try_recv() {
            Ok(Some(value)) => Progress::Ready(value),
            Ok(None) | Err(TryRecvError::Disconnected) => Progress::Lost,
            Err(TryRecvError::Empty) => Progress::Running,
        }
    }

    /// Gives a quick build the chance to finish before the next frame. System
    /// timers are too coarse for a wait this short.
    pub(crate) fn wait(&self, budget: Duration) -> Progress<T> {
        let start = Instant::now();
        loop {
            match self.poll() {
                Progress::Running if start.elapsed() < budget => std::thread::yield_now(),
                progress => return progress,
            }
        }
    }
}

impl<K, T> Drop for Job<K, T> {
    fn drop(&mut self) {
        self.cancel.store(true, Memory::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::{NestedItem, compute_nested_layout};
    use crate::scan::ScanId;

    fn units(text: &str) -> Vec<u16> {
        text.encode_utf16().collect()
    }

    /// A folder with more entries than one step or one sorting part holds.
    fn wide(count: u64) -> (ScanData, NodeId) {
        let mut data = ScanData::new(ScanId::next());
        let root = data.tree.root();
        for n in 0..count {
            // Scrambled order, repeated sizes and a long shared prefix.
            let n = n.wrapping_mul(7_919) % count;
            let name = units(&format!("wspólny początek nazwy {n:07}.bin"));
            let size = (!n.is_multiple_of(5)).then_some(n % 97 * 10);
            data.tree.add_file(root, &name, size);
        }
        for n in 0..40u64 {
            let dir = data.tree.add_dir(root, &units(&format!("folder {n}")));
            for m in 0..60 {
                data.tree
                    .add_file(dir, &units(&format!("plik {m}")), Some(n * 1000 + m));
            }
            data.tree.seal_dir(dir);
        }
        data.tree.seal_dir(root);
        data.tree.finalize();
        data.revision = 3;
        (data, root)
    }

    fn finish<K, T: Send + 'static>(job: &Job<K, T>) -> Option<T> {
        match job.wait(Duration::from_secs(30)) {
            Progress::Ready(value) => Some(value),
            Progress::Lost => None,
            Progress::Running => panic!("the job hangs"),
        }
    }

    #[test]
    fn names_sort_by_code_points_after_a_shared_prefix() {
        let mut data = ScanData::new(ScanId::next());
        let root = data.tree.root();
        let prefix = units("przedrostek dłuższy niż osiem \u{1f600}");
        // The prefix ends with a lone high surrogate in some names.
        let cut = &prefix[..prefix.len() - 1];
        let mut names: Vec<Vec<u16>> = ["", "a", "ab", "b", "\u{e000}", "\u{1f601}", "zażółć"]
            .iter()
            .flat_map(|tail| {
                let tail = units(tail);
                [[&prefix[..], &tail].concat(), [cut, &tail].concat()]
            })
            .collect();
        names.push([cut, &[0xde01]].concat());
        for name in &names {
            data.tree.add_file(root, name, Some(1));
        }
        data.tree.seal_dir(root);
        data.tree.finalize();
        let access = Direct(&data);
        let view = evaluate(&access, &Filter::default(), 0, root).unwrap();
        for ascending in [true, false] {
            let order = RowOrder {
                column: SortColumn::Name,
                ascending,
            };
            let rows = order_rows(&access, &view, order).unwrap();
            let decoded: Vec<String> = rows
                .iter()
                .map(|row| String::from_utf16_lossy(data.tree.name(row.id)))
                .collect();
            let mut expected = decoded.clone();
            expected.sort();
            if !ascending {
                expected.reverse();
            }
            assert_eq!(decoded, expected);
        }
    }

    #[test]
    fn background_and_direct_builds_agree() {
        let (data, root) = wide(70_000);
        let revision = data.revision;
        let shared = Arc::new(SharedData::new(data));
        let filter = Filter {
            min_bytes: Some(20),
            ..Filter::default()
        };
        let request = MapRequest {
            key: LayoutKey::new(read_data(&shared).generation, 3, root, 0, 900., 700., 1.),
            config: NestedConfig::default(),
            by_allocation: false,
            filter: filter.clone(),
            selected: None,
        };
        for column in [SortColumn::Size, SortColumn::Name, SortColumn::Files] {
            let order = RowOrder {
                column,
                ascending: false,
            };
            let (filter, request) = (filter.clone(), request.clone());
            let build = move |access: &Background| {
                let view = evaluate(access, &filter, 0, root)?;
                let rows = order_rows(access, &view, order)?;
                let map = build_map(access, &view, &request)?;
                Some((view, rows, map))
            };
            let job = Job::start((), Arc::clone(&shared), revision, build);
            let (view, rows, map) = finish(&job).expect("nothing changed");

            let data = read_data(&shared);
            let direct = Direct(&data);
            let expected = evaluate(&direct, &request_filter(), 0, root).unwrap();
            assert_eq!(view.matched, expected.matched);
            assert_eq!(view.unresolved, expected.unresolved);
            assert_eq!(rows, order_rows(&direct, &expected, order).unwrap());
            // The parallel sort must agree with a plain one.
            let mut plain = rows.clone();
            plain.sort_by(|a, b| {
                let metric = |row: &RowKey| match column {
                    SortColumn::Size => view.matched.get(row.slot as usize).and_then(|m| m.bytes),
                    SortColumn::Files => Some(data.tree.dir_stats(row.id).map_or(1, |s| s.files)),
                    _ => Some(0),
                };
                let names = compare_names(data.tree.name(a.id), data.tree.name(b.id));
                metric(b)
                    .cmp(&metric(a))
                    .then(if column == SortColumn::Name {
                        names.reverse()
                    } else {
                        names
                    })
                    .then(a.id.cmp(&b.id))
            });
            assert_eq!(rows, plain);
            assert!(
                map.snapshot
                    .other()
                    .is_some_and(|other| other.len() > 50_000)
            );
            assert!(!map.meta.is_empty());
        }
    }

    fn request_filter() -> Filter {
        Filter {
            min_bytes: Some(20),
            ..Filter::default()
        }
    }

    #[test]
    fn ranked_top_level_matches_the_full_layout() {
        let (data, root) = wide(3_000);
        let tree = &data.tree;
        let access = Direct(&data);
        let view = evaluate(&access, &Filter::default(), 0, root).unwrap();
        let config = NestedConfig::default();
        let key = LayoutKey::new(data.generation, 3, root, 0, 1200., 800., 1.);
        let request = MapRequest {
            key,
            config,
            by_allocation: false,
            filter: Filter::default(),
            selected: None,
        };
        let map = build_map(&access, &view, &request).unwrap();

        let children = |dir: NodeId| -> Vec<NestedItem> {
            tree.children(dir)
                .filter_map(|id| {
                    let bytes = node_weight(tree, id, false).filter(|&bytes| bytes > 0)?;
                    Some(NestedItem {
                        id,
                        bytes: u128::from(bytes),
                        name: tree.name(id).to_vec(),
                        is_dir: tree.is_dir(id),
                    })
                })
                .collect()
        };
        let mut fetch = children;
        let expected = compute_nested_layout(key, &children(root), config, None, &mut fetch);
        assert_eq!(map.snapshot.tiles(), expected.tiles());
        let (ours, full) = (map.snapshot.other().unwrap(), expected.other().unwrap());
        assert_eq!(
            (ours.len(), ours.known_bytes),
            (full.len(), full.known_bytes)
        );
    }

    #[test]
    fn jobs_give_up_when_dropped_or_outdated() {
        let (data, root) = wide(20_000);
        let shared = Arc::new(SharedData::new(data));

        crate::scan::write_data(&shared).phase = crate::scan::ScanPhase::Complete;
        // A finished result with another revision is not the requested one.
        let job = Job::start((), Arc::clone(&shared), 2, move |access| {
            evaluate(access, &Filter::default(), 0, root)
        });
        assert!(finish(&job).is_none());

        let (sender, stopped) = crossbeam_channel::bounded(1);
        let job = Job::start((), shared, 3, move |access| {
            while !access.stopped() {
                std::thread::yield_now();
            }
            let _ = sender.send(evaluate(access, &Filter::default(), 0, root).is_none());
            Some(())
        });
        drop(job);
        assert_eq!(stopped.recv_timeout(Duration::from_secs(30)), Ok(true));
    }
}
