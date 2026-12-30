//! On-demand reports. Only materialize paths for retained rows.
pub mod copies;
pub mod kinds;
use crate::lang::get;
use crate::{
    scan::SharedData,
    tree::{NodeId, Tree},
};
use kinds::{FILE_KINDS, TileKind};
use std::{
    cmp::Reverse,
    collections::{BinaryHeap, HashMap},
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
};

const LIMIT: usize = 250;
pub const PAGES: usize = 12;
const DAY: u32 = 86_400;
const AGES: [(u32, &str); 8] = [
    (7, "Last 7 days"),
    (30, "8 – 30 days"),
    (90, "31 – 90 days"),
    (365, "3 – 12 months"),
    (2 * 365, "1 – 2 years"),
    (5 * 365, "2 – 5 years"),
    (u32::MAX, "Over 5 years"),
    (0, "Date unknown"),
];
/// Groups worth a look before removal. A file belongs to the first match.
const CLEANUP: [&str; 7] = [
    "Temporary files and unfinished downloads",
    "Memory dumps",
    "Logs",
    "Backups and old versions",
    "Installers and disk images older than half a year",
    "≥ 100 MiB, unchanged for 2 years",
    "Empty files",
];

fn age(modified: u32, now: u32) -> usize {
    if modified == 0 {
        return AGES.len() - 1;
    }
    let days = now.saturating_sub(modified) / DAY;
    AGES.iter()
        .position(|&(limit, _)| days < limit)
        .unwrap_or(6)
}

/// Extension part of the cleanup rules, one-based so zero means no match.
fn cleanup_rule(key: &[u16]) -> u8 {
    let mut ascii = [0u8; 10];
    if key.is_empty() || key.len() > ascii.len() || key.iter().any(|&u| u > 127) {
        return 0;
    }
    for (slot, &unit) in ascii.iter_mut().zip(key) {
        *slot = unit as u8;
    }
    match &ascii[..key.len()] {
        b"TMP" | b"TEMP" | b"PART" | b"PARTIAL" | b"CRDOWNLOAD" => 1,
        b"DMP" | b"MDMP" | b"HDMP" => 2,
        b"LOG" | b"ETL" | b"EVTX" | b"TRACE" => 3,
        b"BAK" | b"BKP" | b"BACKUP" | b"OLD" | b"ORIG" => 4,
        b"MSI" | b"MSP" | b"MSIX" | b"APPX" | b"CAB" | b"ISO" | b"IMG" => 5,
        _ => 0,
    }
}

fn cleanup(rule: u8, bytes: u64, modified: u32, now: u32) -> Option<usize> {
    let older = |days: u32| modified != 0 && now.saturating_sub(modified) / DAY >= days;
    match rule {
        1..=4 => Some(usize::from(rule) - 1),
        5 if older(182) => Some(4),
        _ if bytes >= 100 << 20 && older(730) => Some(5),
        _ if bytes == 0 => Some(6),
        _ => None,
    }
}
const TYPES: usize = 4096;
const CHUNK: usize = 4096;
const BANDS: [&str; 8] = [
    "0 B",
    "1 B – <1 KiB",
    "1 KiB – <1 MiB",
    "1 – <10 MiB",
    "10 – <100 MiB",
    "100 MiB – <1 GiB",
    "1 – <10 GiB",
    "≥ 10 GiB",
];
const ATTRS: [(u32, &str); 15] = [
    (1, "Read-only"),
    (2, "Hidden"),
    (4, "System"),
    (0x20, "Archive"),
    (0x200, "Sparse"),
    (0x800, "Compressed"),
    (0x1000, "Offline"),
    (0x4000, "Encrypted"),
    (0x80, "Normal"),
    (0x100, "Temporary#attribute"),
    (0x400, "Reparse points"),
    (0x2000, "Content not indexed"),
    (0x8000, "Integrity stream"),
    (0x80000, "Pinned locally"),
    (0x100000, "Unpinned"),
];

#[derive(Default, Copy, Clone)]
struct Sum {
    count: u64,
    bytes: u128,
    allocated: u128,
    /// Some file had no reported allocation, so the sum is not shown.
    missing: bool,
}
impl Sum {
    fn add(&mut self, bytes: u64, allocated: Option<u64>) {
        self.count += 1;
        self.allocated += u128::from(allocated.unwrap_or(0));
        self.missing |= allocated.is_none();
        self.bytes += u128::from(bytes);
    }
    fn row(self, label: String) -> Row {
        Row {
            label,
            bytes: self.bytes,
            count: self.count,
            target: None,
            copy_id: None,
            partial: false,
            allocated: (!self.missing).then_some(self.allocated),
            note: None,
        }
    }
}

pub struct Row {
    pub label: String,
    pub bytes: u128,
    pub count: u64,
    copy_id: Option<NodeId>,
    pub target: Option<(NodeId, NodeId)>,
    pub partial: bool,
    pub allocated: Option<u128>,
    /// Extra text shown after the name, such as a link target.
    pub note: Option<String>,
}
/// Select from the retained ranking regardless of the visible column order.
pub fn largest(rows: &[Row], limit: usize) -> impl Iterator<Item = NodeId> {
    let mut keys: Vec<_> = rows
        .iter()
        .filter_map(|row| Some((Reverse(row.bytes), row.target?.0)))
        .collect();
    keys.sort_unstable();
    keys.into_iter().take(limit).map(|(_, id)| id)
}
pub struct Report {
    pub locations: u64,
    pub copy_groups: Option<u64>,
    pub pages: [Vec<Row>; PAGES],
    pub bytes: u128,
    pub allocated: Option<u128>,
    /// Links and other reparse points found in the branch.
    pub links: u64,
    pub files: u64,
    pub unknown: u64,
    pub empty: u64,
    pub partial: bool,
}
type Ranking = BinaryHeap<Reverse<(u64, NodeId)>>;
fn retain(heap: &mut Ranking, bytes: u64, id: NodeId) {
    if heap.len() < LIMIT {
        heap.push(Reverse((bytes, id)));
    } else if let Some(mut worst) = heap.peek_mut()
        && bytes > worst.0.0
    {
        *worst = Reverse((bytes, id));
    }
}
fn band(n: u64) -> usize {
    [1, 1024, 1 << 20, 10 << 20, 100 << 20, 1 << 30, 10 << 30].partition_point(|&v| n >= v)
}
// The traversal is depth first. Keep only the active branch and the two
// bounded rankings. A file contributes to exactly one physical directory entry.
type PlaceHeap = BinaryHeap<Reverse<(u128, u128, NodeId)>>;
#[derive(Default)]
struct Places {
    active: Vec<(NodeId, Sum)>,
    by_size: PlaceHeap,
    by_count: PlaceHeap,
    total: u64,
}
impl Places {
    fn finish_one(&mut self) {
        let Some((id, sum)) = self.active.pop() else {
            return;
        };
        if sum.count == 0 {
            return;
        }
        self.total += 1;
        let count = u128::from(sum.count);
        for (heap, key) in [
            (&mut self.by_size, (sum.bytes, count, id)),
            (&mut self.by_count, (count, sum.bytes, id)),
        ] {
            if heap.len() < LIMIT {
                heap.push(Reverse(key));
            } else if let Some(mut worst) = heap.peek_mut()
                && key > worst.0
            {
                *worst = Reverse(key);
            }
        }
    }
    fn at(&mut self, owner: NodeId) -> &mut Sum {
        while self.active.last().is_some_and(|(id, _)| *id != owner) {
            self.finish_one();
        }
        // The root has no enter event.
        if self.active.is_empty() {
            self.active.push((owner, Sum::default()));
        }
        &mut self.active.last_mut().unwrap().1
    }
    fn rows(
        heap: PlaceHeap,
        by_count: bool,
        shared: &SharedData,
        base: &Path,
        cancel: &AtomicBool,
    ) -> Option<Vec<Row>> {
        let keys = heap.into_sorted_vec();
        let mut rows = Vec::with_capacity(keys.len());
        for chunk in keys.chunks(16) {
            if cancel.load(Ordering::Relaxed) {
                return None;
            }
            let data = shared.read().unwrap_or_else(|e| e.into_inner());
            let t = &data.tree;
            for &Reverse((a, b, id)) in chunk {
                let (bytes, count) = if by_count { (b, a) } else { (a, b) };
                let mut row = Sum {
                    bytes,
                    count: count as u64,
                    missing: true,
                    ..Sum::default()
                }
                .row(t.path(id, base).display().to_string());
                row.target = Some((id, t.parent(id).unwrap_or(id)));
                row.partial = t.total(id).incomplete;
                rows.push(row);
            }
        }
        Some(rows)
    }
}

#[derive(Default)]
struct Index {
    places: Places,
    files: Ranking,
    dirs: Ranking,
    dense: Ranking,
    empty: Vec<NodeId>,
    empty_total: u64,
    types: HashMap<Vec<u16>, usize>,
    totals: Vec<Sum>,
    categories: [Sum; FILE_KINDS.len()],
    // Exact packed ASCII keys. A collision only evicts a cache entry.
    recent: [Option<(u64, Option<usize>, usize)>; 32],
    extra: Sum,
    key: Vec<u16>,
    bands: [Sum; 8],
    now: u32,
    ages: [Sum; AGES.len()],
    cleanup: [Sum; CLEANUP.len()],
    /// Cleanup rule of every extension slot.
    rules: Vec<u8>,
    links: Vec<NodeId>,
    links_total: u64,
    attrs: [Sum; ATTRS.len()],
    total: Sum,
    unknown: u64,
}
#[derive(Clone)]
pub enum Group {
    Category(TileKind),
    Copies(NodeId),
    Search(crate::filter::Filter),
    Extension(Vec<u16>),
    Size(usize),
    Attribute(u32),
    Age(usize),
    Cleanup(usize),
}
impl Group {
    pub fn from_row(page: usize, row: &Row) -> Option<Self> {
        if row.count == 0 {
            return None;
        }
        if let Some(id) = row.copy_id {
            return Some(Self::Copies(id));
        }
        match page {
            8 => Some(Self::Category(
                FILE_KINDS
                    .iter()
                    .find(|(_, name)| get(name) == row.label)?
                    .0,
            )),
            2 if row.label == tr!("No extension") => Some(Self::Extension(Vec::new())),
            2 => Some(Self::Extension(
                row.label.strip_prefix('.')?.encode_utf16().collect(),
            )),
            3 => Some(Self::Size(BANDS.iter().position(|s| get(s) == row.label)?)),
            9 => Some(Self::Age(AGES.iter().position(|a| get(a.1) == row.label)?)),
            10 => Some(Self::Cleanup(
                CLEANUP.iter().position(|s| get(s) == row.label)?,
            )),
            4 => Some(Self::Attribute(
                ATTRS.iter().find(|(_, s)| get(s) == row.label)?.0,
            )),
            _ => None,
        }
    }
}
impl Index {
    fn visit(
        &mut self,
        t: &Tree,
        id: NodeId,
        group: Option<&Group>,
        matcher: &mut Option<crate::filter::FileMatcher<'_>>,
    ) {
        if let Some(group) = group {
            if t.is_dir(id) {
                self.places.at(t.parent(id).unwrap());
                self.places.active.push((id, Sum::default()));
                return;
            }
            let Some(n) = t.file_bytes(id) else {
                return;
            };
            let matches = match group {
                Group::Search(_) => matcher
                    .as_mut()
                    .is_some_and(|m| m.accepts(t.name(id), n, t.modified(id).unwrap_or(0))),
                Group::Copies(other) => {
                    t.file_bytes(*other) == Some(n) && t.name(*other) == t.name(id)
                }
                Group::Category(kind) => FILE_KINDS[self.classify_file(t.name(id)).1].0 == *kind,
                Group::Size(i) => band(n) == *i,
                Group::Age(i) => age(t.modified(id).unwrap_or(0), self.now) == *i,
                Group::Cleanup(i) => {
                    let (slot, _) = self.classify_file(t.name(id));
                    let rule = self.rule(slot, t.name(id));
                    cleanup(rule, n, t.modified(id).unwrap_or(0), self.now) == Some(*i)
                }
                Group::Attribute(mask) => t.attributes(id) & mask != 0,
                Group::Extension(key) => self.matches_extension(t.name(id), key),
            };
            if matches {
                let allocated = t.allocated(id);
                self.places.at(t.parent(id).unwrap()).add(n, allocated);
                self.total.add(n, allocated);
                retain(&mut self.files, n, id);
            }
            return;
        }
        if t.attributes(id) & 0x400 != 0 {
            self.links_total += 1;
            if self.links.len() < LIMIT {
                self.links.push(id);
            }
        }
        if t.is_dir(id) {
            let sum = t.total(id);
            if let Some(n) = sum.known_bytes
                && n > 0
            {
                retain(&mut self.dirs, n, id);
            }
            if let Some(stats) = t.dir_stats(id)
                && stats.files > 0
            {
                retain(&mut self.dense, stats.files, id);
            }
            if !sum.incomplete && t.children(id).next().is_none() {
                self.empty_total += 1;
                if self.empty.len() < LIMIT {
                    self.empty.push(id);
                }
            }
            return;
        }
        let Some(n) = t.file_bytes(id) else {
            self.unknown += 1;
            return;
        };
        let allocated = t.allocated(id);
        let modified = t.modified(id).unwrap_or(0);
        self.total.add(n, allocated);
        self.bands[band(n)].add(n, allocated);
        self.ages[age(modified, self.now)].add(n, allocated);
        retain(&mut self.files, n, id);
        let attributes = t.attributes(id);
        if attributes == 0x20 {
            self.attrs[3].add(n, allocated);
        } else if attributes != 0 {
            for (sum, (mask, _)) in self.attrs.iter_mut().zip(ATTRS) {
                if attributes & mask != 0 {
                    sum.add(n, allocated);
                }
            }
        }
        let (slot, category) = self.classify_file(t.name(id));
        self.categories[category].add(n, allocated);
        if let Some(group) = cleanup(self.rule(slot, t.name(id)), n, modified, self.now) {
            self.cleanup[group].add(n, allocated);
        }
        if let Some(slot) = slot {
            self.totals[slot].add(n, allocated)
        } else {
            self.extra.add(n, allocated)
        }
    }
    fn rule(&mut self, slot: Option<usize>, name: &[u16]) -> u8 {
        match slot {
            Some(slot) => self.rules[slot],
            None => {
                self.extension(name);
                cleanup_rule(&self.key)
            }
        }
    }
    fn matches_extension(&mut self, name: &[u16], key: &[u16]) -> bool {
        // Avoid allocating or building the normalized extension for common ASCII suffixes.
        // Fall back to the full Unicode mapping even if uppercasing changes length.
        let Some(dot) = name.iter().rposition(|&u| u == 46).filter(|&i| i > 0) else {
            return key.is_empty();
        };
        let ext = &name[dot + 1..];
        if ext.iter().all(|&u| u < 128) {
            return ext.len() == key.len()
                && ext
                    .iter()
                    .zip(key)
                    .all(|(&u, &k)| u16::from((u as u8).to_ascii_uppercase()) == k);
        }
        self.extension(name);
        self.key == key
    }
    fn extension(&mut self, name: &[u16]) {
        self.key.clear();
        if let Some(dot) = name.iter().rposition(|&c| c == 46)
            && dot > 0
        {
            let ext = &name[dot + 1..];
            if ext.iter().all(|&u| u < 128) {
                self.key.extend(
                    ext.iter()
                        .map(|&u| u16::from((u as u8).to_ascii_uppercase())),
                );
            } else {
                self.key
                    .extend(String::from_utf16_lossy(ext).to_uppercase().encode_utf16());
            }
        }
    }
    fn classify_file(&mut self, name: &[u16]) -> (Option<usize>, usize) {
        let ext = match name.iter().rposition(|&u| u == 46) {
            Some(dot) if dot > 0 => &name[dot + 1..],
            _ => &[][..],
        };
        // Include length in the high byte to distinguish leading zeroes.
        let packed = if ext.len() <= 7 && ext.iter().all(|&u| u < 128) {
            let mut k = 0u64;
            for &u in ext {
                k = (k << 8) | u64::from((u as u8).to_ascii_uppercase());
            }
            k |= (ext.len() as u64) << 56;
            let index = (k.wrapping_mul(0x9e3779b97f4a7c15) >> 59) as usize;
            if let Some((old, slot, category)) = self.recent[index]
                && old == k
            {
                return (slot, category);
            }
            Some((index, k))
        } else {
            None
        };
        self.extension(name);
        let slot = if let Some(&slot) = self.types.get(self.key.as_slice()) {
            Some(slot)
        } else if self.types.len() < TYPES {
            let slot = self.totals.len();
            self.types.insert(self.key.clone(), slot);
            self.totals.push(Sum::default());
            self.rules.push(cleanup_rule(&self.key));
            Some(slot)
        } else {
            None
        };
        let kind = if ext.len() <= 16 && ext.iter().all(|&u| u < 128) {
            let mut short = [0u8; 16];
            for (dst, &u) in short.iter_mut().zip(ext) {
                *dst = u as u8;
            }
            kinds::classify(
                std::str::from_utf8(&short[..ext.len()])
                    .expect("ASCII extension")
                    .trim(),
            )
        } else {
            kinds::classify(String::from_utf16_lossy(ext).trim())
        };
        let category = FILE_KINDS
            .iter()
            .position(|&(k, _)| k == kind)
            .expect("file category");
        if let Some((index, k)) = packed {
            self.recent[index] = Some((k, slot, category));
        }
        (slot, category)
    }
}

fn ranked(heap: Ranking) -> Vec<NodeId> {
    heap.into_sorted_vec()
        .into_iter()
        .map(|Reverse((_, id))| id)
        .collect()
}

pub fn collect(
    shared: &SharedData,
    base: &Path,
    root: NodeId,
    cancel: &AtomicBool,
    group: Option<&Group>,
) -> Option<Report> {
    let lock = || shared.read().unwrap_or_else(|e| e.into_inner());
    let partial = {
        let data = lock();
        if !data.phase.is_terminal() || !data.tree.contains(root) || !data.tree.is_dir(root) {
            return None;
        }
        data.tree.total(root).incomplete
    };
    use std::os::windows::ffi::OsStrExt;
    let mut longest = Ranking::new();
    let mut parent = root;
    let mut prefix = if group.is_none() {
        let units: Vec<_> = lock()
            .tree
            .path(root, base)
            .as_os_str()
            .encode_wide()
            .collect();
        units.len() + usize::from(crate::tree::needs_separator(&units))
    } else {
        0
    };
    let mut idx = Index {
        now: crate::settings::unix_now(),
        ..Index::default()
    };
    let mut matcher = match group {
        Some(Group::Search(filter)) => Some(crate::filter::FileMatcher::new(filter)),
        _ => None,
    };
    let mut current = root;
    'walk: loop {
        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        let data = lock();
        for _ in 0..CHUNK {
            let Some(id) = data.tree.next_in(root, current) else {
                break 'walk;
            };
            if group.is_none() {
                // next_in is depth first. Pop each directory at most once,
                // even when a subtree spans several lock acquisitions.
                let t = &data.tree;
                let owner = t.parent(id)?;
                while parent != owner {
                    prefix -= t.name(parent).len() + 1;
                    parent = t.parent(parent)?;
                }
                let length = prefix + t.name(id).len();
                if t.is_dir(id) {
                    prefix = length + 1;
                    parent = id;
                } else if (longest.len() < LIMIT
                    || longest.peek().is_some_and(|k| k.0.0 < length as u64))
                    && t.file_bytes(id).is_some()
                {
                    retain(&mut longest, length as u64, id);
                }
            }
            idx.visit(&data.tree, id, group, &mut matcher);
            current = id;
        }
    }
    let paths = |ids: Vec<NodeId>| -> Option<Vec<Row>> {
        let mut rows = Vec::with_capacity(ids.len());
        for chunk in ids.chunks(16) {
            if cancel.load(Ordering::Relaxed) {
                return None;
            }
            let data = lock();
            let t = &data.tree;
            for &id in chunk {
                let bytes = if t.is_dir(id) {
                    t.dir_stats(id)?.bytes
                } else {
                    u128::from(t.file_bytes(id)?)
                };
                rows.push(Row {
                    label: t.path(id, base).display().to_string(),
                    bytes,
                    count: t.dir_stats(id).map_or(1, |s| s.files),
                    target: Some((id, t.parent(id)?)),
                    copy_id: None,
                    partial: t.total(id).incomplete,
                    allocated: match t.dir_stats(id) {
                        Some(s) => (s.unallocated == 0).then_some(s.allocated),
                        None => t.allocated(id),
                    }
                    .map(u128::from),
                    note: None,
                });
            }
        }
        Some(rows)
    };
    let mut types: Vec<_> = idx
        .types
        .into_iter()
        .map(|(key, slot)| {
            idx.totals[slot].row(if key.is_empty() {
                tr!("No extension").into()
            } else {
                format!(".{}", String::from_utf16_lossy(&key))
            })
        })
        .collect();
    if idx.extra.count > 0 {
        types.push(idx.extra.row(tr!("Other extensions").into()));
    }
    types.sort_unstable_by(|a, b| b.bytes.cmp(&a.bytes).then_with(|| a.label.cmp(&b.label)));
    let bands = idx
        .bands
        .into_iter()
        .zip(BANDS)
        .map(|(s, label)| s.row(get(label).into()))
        .collect();
    let attr = idx
        .attrs
        .into_iter()
        .zip(ATTRS)
        .map(|(s, (_, label))| s.row(get(label).into()))
        .collect();
    let categories = idx
        .categories
        .into_iter()
        .zip(FILE_KINDS)
        .map(|(sum, (_, label))| sum.row(get(label).into()))
        .collect();
    let ages = idx
        .ages
        .into_iter()
        .zip(AGES)
        .map(|(sum, (_, label))| sum.row(get(label).into()))
        .collect();
    let review = idx
        .cleanup
        .into_iter()
        .zip(CLEANUP)
        .map(|(sum, label)| sum.row(get(label).into()))
        .collect();
    let mut links = paths(idx.links)?;
    for row in &mut links {
        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        row.note = Some(crate::windows::describe_link(Path::new(&row.label)));
    }
    let mut lengths = paths(ranked(longest))?;
    for row in &mut lengths {
        row.count = row.label.encode_utf16().count() as u64;
    }
    while !idx.places.active.is_empty() {
        idx.places.finish_one();
    }
    let (folders, dense) = if group.is_some() {
        (
            Places::rows(idx.places.by_size, false, shared, base, cancel)?,
            Places::rows(idx.places.by_count, true, shared, base, cancel)?,
        )
    } else {
        (paths(ranked(idx.dirs))?, paths(ranked(idx.dense))?)
    };
    Some(Report {
        locations: idx.places.total,
        copy_groups: None,
        pages: [
            paths(ranked(idx.files))?,
            folders,
            types,
            bands,
            attr,
            paths(idx.empty)?,
            dense,
            lengths,
            categories,
            ages,
            review,
            links,
        ],
        links: idx.links_total,
        allocated: (!idx.total.missing).then_some(idx.total.allocated),
        files: idx.total.count,
        bytes: idx.total.bytes,
        empty: idx.empty_total,
        unknown: idx.unknown,
        partial,
    })
}

pub fn csv<'a>(lengths: bool, rows: impl IntoIterator<Item = &'a Row>) -> String {
    use std::fmt::Write;
    let mut text = String::from(if lengths {
        tr!("Path;Bytes;UTF-16 length;Incomplete;On disk;Notes")
    } else {
        tr!("Name;Bytes;Files;Incomplete;On disk;Notes")
    });
    text.push_str("\r\n");
    for row in rows {
        crate::export::csv_field(&mut text, &row.label);
        let _ = write!(
            text,
            ";{};{};{};{};",
            row.bytes,
            row.count,
            if row.partial { tr!("yes") } else { tr!("no") },
            row.allocated.map_or(String::new(), |n| n.to_string()),
        );
        if let Some(note) = &row.note {
            crate::export::csv_field(&mut text, note);
        }
        text.push_str("\r\n");
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scan::ScanData;
    #[test]
    fn age_and_cleanup_groups_match_their_drill_down() {
        let now = crate::settings::unix_now();
        let mut d = ScanData::new(ScanId::next());
        let t = &mut d.tree;
        let root = t.root();
        let files = [
            ("a.tmp", 5, 1),
            ("b.TMP", 0, 400),
            ("c.log", 7, 40),
            ("new.iso", 10, 10),
            ("old.iso", 20, 200),
            ("movie.mkv", 200 << 20, 800),
            ("fresh.mkv", 200 << 20, 5),
            ("zero", 0, 3000),
        ];
        for (name, bytes, days) in files {
            t.add_file_with(
                root,
                &name.encode_utf16().collect::<Vec<_>>(),
                Some(bytes),
                crate::tree::FileMeta {
                    attributes: 0x20,
                    modified: now - days * DAY,
                    space: crate::tree::Space::new(Some(4096)),
                },
            );
        }
        t.add_file(root, &[97], Some(1));
        t.seal_dir(root);
        t.finalize();
        d.phase = ScanPhase::Complete;
        let data = SharedData::new(d);
        let run = |group: Option<&Group>| {
            collect(
                &data,
                Path::new("F:\\"),
                root,
                &AtomicBool::new(false),
                group,
            )
            .unwrap()
        };
        let all = run(None);
        let counts = |page: usize| all.pages[page].iter().map(|r| r.count).collect::<Vec<_>>();
        assert_eq!(counts(9), [2, 1, 1, 1, 1, 1, 1, 1]);
        assert_eq!(counts(10), [2, 0, 1, 0, 1, 1, 1]);
        for page in [9, 10] {
            for row in all.pages[page].iter().filter(|r| r.count > 0) {
                let found = run(Group::from_row(page, row).as_ref());
                assert_eq!((found.files, found.bytes), (row.count, row.bytes));
                assert_eq!(found.allocated, row.allocated);
            }
        }
        // One file without a reported allocation hides the misleading sum.
        assert_eq!(all.allocated, None);
        assert_eq!(all.pages[10][0].allocated, Some(8192));
        assert_eq!((all.links, all.pages[11].len()), (0, 0));
    }
    use crate::scan::{ScanId, ScanPhase};
    #[test]
    fn longest_paths_leave_nested_folders_and_count_utf16() {
        let mut d = ScanData::new(ScanId::next());
        let t = &mut d.tree;
        let root = t.root();
        let dir = t.add_dir(root, &[97; 120]);
        let nested = t.add_dir(dir, &[98; 130]);
        let file = t.add_file(
            nested,
            &"😀.txt".encode_utf16().collect::<Vec<_>>(),
            Some(3),
        );
        t.seal_dir(nested);
        t.seal_dir(dir);
        t.add_file(root, &[99], Some(500));
        t.seal_dir(root);
        t.finalize();
        d.phase = ScanPhase::Complete;
        let data = SharedData::new(d);
        let all = collect(
            &data,
            Path::new("F:\\"),
            root,
            &AtomicBool::new(false),
            None,
        )
        .unwrap();
        let rows = &all.pages[7];
        assert_eq!(rows[0].target, Some((file, nested)));
        assert_eq!((rows[0].count, rows[1].count), (261, 4));
        assert!(csv(true, rows).contains(";3;261;"));
    }
    #[test]
    fn reports_respect_scope_and_limits() {
        let mut data = ScanData::new(ScanId::next());
        let t = &mut data.tree;
        let root = t.root();
        t.add_file(root, &[120], Some(99999));
        let folder = t.add_dir(root, &[97]);
        let empty = t.add_dir(folder, &[98]);
        t.seal_dir(empty);
        for i in 0..300 {
            let name = if i % 2 == 0 { "a.txt" } else { "b.TXT" };
            let id = t.add_file(folder, &name.encode_utf16().collect::<Vec<_>>(), Some(i));
            t.set_attributes(id, 3);
        }
        t.add_file(folder, &[99], None);
        t.seal_dir(folder);
        t.finalize();
        data.phase = ScanPhase::Partial;
        let data = SharedData::new(data);
        let result = collect(
            &data,
            Path::new("F:\\"),
            folder,
            &AtomicBool::new(false),
            None,
        )
        .unwrap();
        assert_eq!((result.files, result.unknown, result.empty), (300, 1, 1));
        let all = collect(&data, Path::new("F:/"), root, &AtomicBool::new(false), None).unwrap();
        assert_eq!(all.pages[6][0].count, 301);
        assert_eq!(all.pages[6][0].target, Some((folder, root)));
        let query = Group::Search(crate::filter::Filter {
            extension: Some("jpg;txt".into()),
            min_bytes: Some(298),
            max_bytes: None,
            name: None,
            age: 0,
        });
        let found = collect(
            &data,
            Path::new("F:/"),
            root,
            &AtomicBool::new(false),
            Some(&query),
        )
        .unwrap();
        assert_eq!((found.files, found.bytes), (2, 597));
        assert_eq!(found.pages[0][0].target.unwrap().1, folder);
        assert_eq!(result.pages[0].len(), LIMIT);
        assert_eq!(result.pages[0][0].bytes, 299);
        assert_eq!(result.pages[0][LIMIT - 1].bytes, 50);
        assert_eq!(result.pages[2].len(), 1);
        assert_eq!(result.pages[2][0].bytes, 44850);
        assert_eq!(result.pages[3][0].count, 1);
        assert_eq!(result.pages[4][1].count, 300);
        for (page, index) in [(2, 0), (3, 0), (3, 1), (4, 1)] {
            let row = &result.pages[page][index];
            let group = Group::from_row(page, row).unwrap();
            let sub = collect(
                &data,
                Path::new("F:/"),
                folder,
                &AtomicBool::new(false),
                Some(&group),
            )
            .unwrap();
            assert_eq!((sub.files, sub.bytes), (row.count, row.bytes));
            assert_eq!(sub.pages[0].len(), (row.count as usize).min(LIMIT));
        }
        assert_eq!(result.pages[5][0].target, Some((empty, folder)));
        assert!(
            collect(
                &data,
                Path::new("F:\\"),
                folder,
                &AtomicBool::new(true),
                None
            )
            .is_none()
        );
    }
    #[test]
    fn locations_count_only_direct_matches_across_siblings() {
        let mut d = ScanData::new(ScanId::next());
        let t = &mut d.tree;
        let root = t.root();
        let file = |t: &mut Tree, id, name: &str, n| {
            t.add_file(id, &name.encode_utf16().collect::<Vec<_>>(), Some(n));
        };
        file(t, root, "direct.MP4", 7);
        let a = t.add_dir(root, &[97]);
        file(t, a, "one.mp4", 1);
        let b = t.add_dir(a, &[98]);
        file(t, b, "huge.Mp4", 100);
        file(t, b, "ignore.mp3", 500);
        t.seal_dir(b);
        file(t, a, "two.mp4", 0);
        t.seal_dir(a);
        let c = t.add_dir(root, &[99]);
        file(t, c, "empty.mp4", 0);
        file(t, c, ".mp4", 900);
        t.seal_dir(c);
        t.seal_dir(root);
        t.finalize();
        d.phase = ScanPhase::Complete;
        let data = SharedData::new(d);
        let g = Group::Extension("MP4".encode_utf16().collect());
        let query = |id| {
            collect(
                &data,
                Path::new("F:\\"),
                id,
                &AtomicBool::new(false),
                Some(&g),
            )
            .unwrap()
        };
        let r = query(root);
        assert_eq!((r.locations, r.files, r.bytes), (4, 5, 108));
        assert_eq!(r.pages[1][0].target, Some((b, a)));
        assert_eq!(r.pages[6][0].target, Some((a, root)));
        assert_eq!((r.pages[6][0].bytes, r.pages[6][0].count), (1, 2));
        for page in [1, 6] {
            assert_eq!(r.pages[page].iter().map(|r| r.bytes).sum::<u128>(), 108);
            assert_eq!(r.pages[page].iter().map(|r| r.count).sum::<u64>(), 5);
        }
        let sub = query(a);
        assert_eq!((sub.locations, sub.files, sub.bytes), (2, 3, 101));
    }
    #[test]
    fn fast_extension_preserves_unicode_expansion_and_dotfiles() {
        let mut idx = Index::default();
        for (name, key, expected) in [
            ("a.ß", "SS", true),
            ("a.txT", "TXT", true),
            (".txt", "TXT", false),
            ("name.", "", true),
            ("a.docx", "DOC", false),
            ("a.tar.gz", "GZ", true),
        ] {
            assert_eq!(
                idx.matches_extension(
                    &name.encode_utf16().collect::<Vec<_>>(),
                    &key.encode_utf16().collect::<Vec<_>>()
                ),
                expected
            );
        }
    }
    #[test]
    fn extensions_are_bounded_and_unicode_aware() {
        let mut idx = Index::default();
        for (name, expected) in [
            (".config", ""),
            ("x.", ""),
            ("a.tar.gz", "GZ"),
            ("x.żółć", "ŻÓŁĆ"),
        ] {
            idx.extension(&name.encode_utf16().collect::<Vec<_>>());
            assert_eq!(String::from_utf16_lossy(&idx.key), expected);
        }
        for i in 0..TYPES + 3 {
            let name = format!("f.ext{i}").encode_utf16().collect::<Vec<_>>();
            if idx.classify_file(&name).0.is_none() {
                idx.extra.add(4, None);
            }
        }
        assert_eq!(
            (idx.types.len(), idx.extra.count, idx.extra.bytes),
            (TYPES, 3, 12)
        );
    }
    #[test]
    fn categories_match_subtree_and_selection_after_sort() {
        let mut d = ScanData::new(ScanId::next());
        let t = &mut d.tree;
        let root = t.root();
        let dir = t.add_dir(root, &[97]);
        for (name, n) in [
            ("a.ts", 7),
            ("B.mp4", 9),
            ("m.MP4", 11),
            (".mp4", 1),
            ("file.ż", 3),
            ("audio.Mp3", 5),
            ("f.jpg ", 8),
        ] {
            t.add_file(dir, &name.encode_utf16().collect::<Vec<_>>(), Some(n));
        }
        t.seal_dir(dir);
        t.seal_dir(root);
        t.finalize();
        d.phase = ScanPhase::Complete;
        let data = SharedData::new(d);
        let cancel = AtomicBool::new(false);
        let run = |group: Option<&Group>| {
            collect(&data, Path::new("F:\\"), root, &cancel, group).unwrap()
        };
        let mut all = run(None);
        assert_eq!(all.pages[8].iter().map(|r| r.bytes).sum::<u128>(), 44);
        assert_eq!(all.pages[8].iter().map(|r| r.count).sum::<u64>(), 7);
        assert_eq!(all.pages[8][0].bytes, 27);
        for row in &all.pages[8] {
            if let Some(group) = Group::from_row(8, row) {
                let found = run(Some(&group));
                assert_eq!((found.bytes, found.files), (row.bytes, row.count));
            } else {
                assert_eq!(row.count, 0);
            }
        }
        let expected = largest(&all.pages[0], 2).collect::<Vec<_>>();
        all.pages[0].reverse();
        assert_eq!(expected, largest(&all.pages[0], 2).collect::<Vec<_>>());
        assert_eq!(expected.len(), 2);
    }
    #[test]
    fn band_edges_and_csv() {
        assert_eq!(
            [0, 1, 1023, 1024, 1 << 20, 10 << 30].map(band),
            [0, 1, 1, 2, 3, 7]
        );
        assert!(
            csv(false, &[Sum::default().row("=a;\"b".into())]).contains("\"'=a;\"\"b\";0;0;nie")
        );
    }
}
