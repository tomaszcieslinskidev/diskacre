//! Candidate groups by exact UTF-16 filename and logical length. Never opens files.
use super::*;
use std::hash::{BuildHasher, RandomState};
const SLOTS: usize = 65536;
const PARTS: usize = 256;

#[derive(Default)]
struct Top {
    heap: BinaryHeap<Reverse<(u128, NodeId, u64)>>,
    groups: u64,
    files: u64,
    bytes: u128,
}
impl Top {
    fn add(&mut self, id: NodeId, count: u64, size: u64) {
        if count < 2 {
            return;
        }
        let total = u128::from(size) * u128::from(count);
        self.groups += 1;
        self.files += count;
        self.bytes += total;
        let item = Reverse((total, id, count));
        if self.heap.len() < LIMIT {
            self.heap.push(item);
        } else if let Some(mut worst) = self.heap.peek_mut()
            && item < *worst
        {
            *worst = item;
        }
    }
}

fn hash(seed: &RandomState, t: &Tree, id: NodeId, n: u64) -> u64 {
    seed.hash_one((n, t.name(id)))
}
fn same(t: &Tree, a: NodeId, b: NodeId) -> bool {
    t.file_bytes(a) == t.file_bytes(b) && t.name(a) == t.name(b)
}

// Use a fixed hot table for frequently repeated names. Entries never move or
// get evicted, so a group always lands entirely in the table or in one shard.
struct Index {
    seed: RandomState,
    slots: Vec<Option<(NodeId, u32, u32)>>,
    shards: Vec<Vec<(u32, NodeId)>>,
}
impl Index {
    fn new() -> Self {
        Self {
            seed: RandomState::new(),
            slots: vec![None; SLOTS],
            shards: vec![Vec::new(); PARTS],
        }
    }
    fn insert(&mut self, t: &Tree, id: NodeId, size: u64) {
        let key = hash(&self.seed, t, id, size);
        let tag = key as u32;
        for offset in 0..4 {
            let slot = &mut self.slots[(key as usize).wrapping_add(offset) & (SLOTS - 1)];
            match slot {
                None => {
                    *slot = Some((id, 1, tag));
                    return;
                }
                Some((other, count, stored)) if *stored == tag && same(t, *other, id) => {
                    *count += 1;
                    return;
                }
                _ => {}
            }
        }
        // Keep the tag from the streaming pass to avoid a second random read
        // of every file name. Equality is still verified against the tree.
        let shard = &mut self.shards[(key >> 56) as usize];
        if shard.len() == shard.capacity() && shard.len() >= 32768 {
            shard.reserve_exact((shard.len() / 4).max(8192));
        }
        shard.push((tag, id));
    }
}

// Only equal hash runs require exact comparisons. Keep a run across lock
// boundaries, including when a single name occurs millions of times.
fn reduce(
    shared: &SharedData,
    keys: &[(u32, NodeId)],
    top: &mut Top,
    cancel: &AtomicBool,
) -> Option<()> {
    let mut run: Vec<(NodeId, u64, u64)> = Vec::new();
    let mut last = None;
    let mut pos = 0;
    for chunk in keys.chunks(CHUNK) {
        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        let d = shared.read().unwrap_or_else(|e| e.into_inner());
        let t = &d.tree;
        for &(key, id) in chunk {
            pos += 1;
            if last != Some(key) {
                for (id, count, size) in run.drain(..) {
                    top.add(id, count, size);
                }
                last = Some(key);
                if keys.get(pos).is_none_or(|x| x.0 != key) {
                    continue;
                }
            }
            if let Some(entry) = run.iter_mut().find(|e| same(t, e.0, id)) {
                entry.1 += 1;
            } else {
                run.push((id, 1, t.file_bytes(id)?));
            }
        }
    }
    for (id, count, size) in run {
        top.add(id, count, size);
    }
    Some(())
}

pub fn collect(shared: &SharedData, root: NodeId, min: u64, cancel: &AtomicBool) -> Option<Report> {
    let lock = || shared.read().unwrap_or_else(|e| e.into_inner());
    let partial = {
        let d = lock();
        if !d.phase.is_terminal() || !d.tree.contains(root) || !d.tree.is_dir(root) {
            return None;
        }
        d.tree.total(root).incomplete
    };
    let mut index = Index::new();
    let mut current = root;
    let mut unknown = 0;
    'walk: loop {
        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        let d = lock();
        let t = &d.tree;
        for _ in 0..CHUNK {
            let Some(id) = t.next_in(root, current) else {
                break 'walk;
            };
            current = id;
            if t.is_dir(id) {
                continue;
            }
            match t.file_bytes(id) {
                Some(n) if n >= min.max(1) => index.insert(t, id, n),
                None => unknown += 1,
                _ => {}
            }
        }
    }
    let mut top = Top::default();
    for slots in index.slots.chunks(CHUNK) {
        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        let d = lock();
        for &(id, count, _) in slots.iter().flatten() {
            if count > 1 {
                top.add(id, count.into(), d.tree.file_bytes(id)?);
            }
        }
    }
    for mut keys in index.shards {
        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        if keys.len() < 2 {
            continue;
        }
        keys.sort_unstable_by_key(|x| x.0);
        reduce(shared, &keys, &mut top, cancel)?;
    }
    let mut rows = Vec::new();
    let d = lock();
    for Reverse((bytes, id, count)) in top.heap.into_sorted_vec() {
        let mut row = Sum {
            bytes,
            count,
            missing: true,
            ..Sum::default()
        }
        .row(String::from_utf16_lossy(d.tree.name(id)));
        row.copy_id = Some(id);
        rows.push(row);
    }
    let mut pages = std::array::from_fn(|_| Vec::new());
    pages[0] = rows;
    Some(Report {
        locations: 0,
        pages,
        bytes: top.bytes,
        files: top.files,
        partial,
        unknown,
        empty: 0,
        links: 0,
        allocated: None,
        copy_groups: Some(top.groups),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scan::ScanData;
    use crate::scan::{ScanId, ScanPhase};
    #[test]
    #[ignore = "Release benchmark: 20 million synthetic file records per dataset"]
    fn measure_candidates() {
        use crate::profile::current_memory;
        use std::time::Instant;
        let names: Vec<Vec<u16>> = (0..500)
            .map(|i| format!("{i:04}.bin").encode_utf16().collect())
            .collect();
        for groups in [500_u64, 10_000_000] {
            let mut data = ScanData::new(ScanId::next());
            let t = &mut data.tree;
            let root = t.root();
            for i in 0..40_000u64 {
                let dir = t.add_dir(root, &format!("d{i}").encode_utf16().collect::<Vec<_>>());
                t.add_mft_files(
                    dir,
                    names.iter().enumerate().map(|(j, name)| {
                        (
                            name.as_slice(),
                            (1 << 20) + (i * 500 + j as u64) % groups,
                            Default::default(),
                        )
                    }),
                );
                t.seal_dir(dir);
            }
            t.seal_dir(root);
            t.finalize();
            data.phase = ScanPhase::Complete;
            let shared = SharedData::new(data);
            let before = current_memory();
            let start = Instant::now();
            let result = collect(&shared, root, 1 << 20, &AtomicBool::new(false)).unwrap();
            let elapsed = start.elapsed();
            let after = current_memory();
            assert_eq!(result.files, 20_000_000);
            assert_eq!(result.copy_groups, Some(groups));
            assert_eq!(result.pages[0].len(), LIMIT);
            assert_eq!(result.pages[0][0].count, 20_000_000 / groups);
            assert_eq!(
                result.pages[0][0].bytes,
                u128::from((1 << 20) + groups - 1) * u128::from(20_000_000 / groups)
            );
            println!(
                "copies 20M groups={groups} time={elapsed:?} ws_start={} ws_end={} peak={} old_peak={} private_after={}",
                before.working_set_bytes,
                after.working_set_bytes,
                after.peak_working_set_bytes,
                before.peak_working_set_bytes,
                after.private_bytes
            );
            std::hint::black_box((result, shared));
        }
    }

    #[test]
    fn exact_names_lengths_and_scope() {
        let mut d = ScanData::new(ScanId::next());
        let t = &mut d.tree;
        let root = t.root();
        let dir = t.add_dir(root, &[99]);
        let mut ids = Vec::new();
        for (i, (name, n)) in [
            ("a", 12),
            ("a", 12),
            ("A", 12),
            ("a", 13),
            ("b", 21),
            ("b", 21),
            ("c", 0),
            ("c", 0),
        ]
        .into_iter()
        .enumerate()
        {
            let sub = t.add_dir(dir, &[97 + i as u16]);
            ids.push(t.add_file(sub, &name.encode_utf16().collect::<Vec<_>>(), Some(n)));
            t.seal_dir(sub);
        }
        t.add_file(root, &[97], Some(12));
        t.seal_dir(dir);
        t.seal_dir(root);
        t.finalize();
        d.phase = ScanPhase::Complete;
        let data = SharedData::new(d);
        let cancel = AtomicBool::new(false);
        let r = collect(&data, dir, 1, &cancel).unwrap();
        assert_eq!((r.copy_groups, r.files, r.bytes), (Some(2), 4, 66));
        assert_eq!(r.pages[0][0].label, "b");
        let g = Group::from_row(0, &r.pages[0][0]).unwrap();
        let detail =
            super::super::collect(&data, Path::new("F:/"), dir, &cancel, Some(&g)).unwrap();
        assert_eq!((detail.files, detail.bytes), (2, 42));
        assert_eq!(collect(&data, dir, 20, &cancel).unwrap().files, 2);
        let mut top = Top::default();
        let collisions = ids.iter().map(|&id| (7, id)).collect::<Vec<_>>();
        reduce(&data, &collisions, &mut top, &cancel).unwrap();
        assert_eq!((top.groups, top.files, top.bytes), (3, 6, 66));
        let mut crossed = Top::default();
        let mut run = vec![(5, ids[0]); CHUNK + 7];
        run.extend([(6, ids[4]), (6, ids[5]), (7, ids[2])]);
        reduce(&data, &run, &mut crossed, &cancel).unwrap();
        assert_eq!((crossed.groups, crossed.files), (2, CHUNK as u64 + 9));
        cancel.store(true, Ordering::Relaxed);
        assert!(collect(&data, dir, 1, &cancel).is_none());
    }
}
