//! Session snapshots of branches or individual directories. No handles to an old scan.
use crate::{
    scan::{ScanPhase, SharedData},
    tree::NodeId,
};
use std::{
    collections::BTreeMap,
    fmt::Write,
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
};

const MAX_DIRS: usize = 8192;
const MAX_UNITS: usize = 1024 * 1024;
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub struct Totals {
    pub bytes: u128,
    pub files: u64,
    pub partial: bool,
}
pub struct Snapshot {
    pub deep: bool,
    pub path: PathBuf,
    pub total: Totals,
    pub limited: bool,
    /// Capture time in Unix seconds.
    pub when: u32,
    entries: BTreeMap<Vec<u16>, (Totals, Option<NodeId>)>,
}
pub struct Change {
    pub name: String,
    pub before: Option<Totals>,
    pub now: Option<Totals>,
    pub target: Option<NodeId>,
}
impl Change {
    pub fn delta(&self) -> i128 {
        self.now.unwrap_or_default().bytes as i128 - self.before.unwrap_or_default().bytes as i128
    }
    pub fn file_delta(&self) -> i64 {
        self.now.unwrap_or_default().files as i64 - self.before.unwrap_or_default().files as i64
    }
    pub fn status(&self) -> &'static str {
        match (self.before, self.now) {
            (None, _) => tr!("Only now"),
            (_, None) => tr!("Only before"),
            _ if self.delta() > 0 => tr!("Growth"),
            _ if self.delta() < 0 => tr!("Decrease"),
            _ if self.before != self.now => tr!("Change"),
            _ => tr!("No change"),
        }
    }
}

pub fn capture(
    data: &SharedData,
    base: &Path,
    root: NodeId,
    cancel: &AtomicBool,
) -> Option<Snapshot> {
    let lock = || data.read().unwrap_or_else(|e| e.into_inner());
    let (mut snap, mut next) = {
        let d = lock();
        let t = &d.tree;
        if !matches!(d.phase, ScanPhase::Complete | ScanPhase::Partial)
            || !t.contains(root)
            || !t.is_dir(root)
        {
            return None;
        }
        let s = t.dir_stats(root)?;
        let total = Totals {
            bytes: s.bytes,
            files: s.files,
            partial: t.total(root).incomplete || s.known_files != s.files,
        };
        let first = t.children(root).next();
        (
            Snapshot {
                deep: false,
                path: t.path(root, base),
                total,
                limited: false,
                when: d.saved.unwrap_or_else(crate::settings::unix_now),
                entries: BTreeMap::new(),
            },
            first,
        )
    };
    let mut loose = Totals::default();
    let mut budget = MAX_UNITS;
    while next.is_some() {
        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        let d = lock();
        let t = &d.tree;
        for _ in 0..2048 {
            let Some(id) = next else {
                break;
            };
            next = t.next_sibling(id);
            if !t.is_dir(id) {
                loose.files += 1;
                if let Some(size) = t.file_bytes(id) {
                    loose.bytes += u128::from(size);
                } else {
                    loose.partial = true;
                }
                continue;
            }
            let name = t.name(id);
            if snap.entries.len() >= MAX_DIRS || name.len() > budget || name.is_empty() {
                snap.limited = true;
                break;
            }
            budget -= name.len();
            let s = t.dir_stats(id)?;
            let totals = Totals {
                bytes: s.bytes,
                files: s.files,
                partial: t.total(id).incomplete || s.files != s.known_files,
            };
            if snap
                .entries
                .insert(name.to_vec(), (totals, Some(id)))
                .is_some()
            {
                snap.limited = true;
                break;
            }
        }
        if snap.limited {
            snap.entries.clear();
            return Some(snap);
        }
    }
    if loose.files != 0 {
        snap.entries.insert(Vec::new(), (loose, None));
    }
    Some(snap)
}

// One cursor per active directory. Store a path only when the directory
// closes, and charge each file to exactly one folder regardless of depth.
const DEEP_DIRS: usize = 65_536;
const DEEP_UNITS: usize = 4 * 1024 * 1024;
struct Cursor {
    id: NodeId,
    next: Option<NodeId>,
    restore: usize,
    direct: Totals,
}
pub fn capture_deep(
    data: &SharedData,
    base: &Path,
    root: NodeId,
    cancel: &AtomicBool,
) -> Option<Snapshot> {
    let lock = || data.read().unwrap_or_else(|e| e.into_inner());
    let (mut snap, first) = {
        let d = lock();
        let t = &d.tree;
        if !matches!(d.phase, ScanPhase::Complete | ScanPhase::Partial)
            || !t.contains(root)
            || !t.is_dir(root)
        {
            return None;
        }
        let s = t.dir_stats(root)?;
        (
            Snapshot {
                deep: true,
                path: t.path(root, base),
                total: Totals {
                    bytes: s.bytes,
                    files: s.files,
                    partial: t.total(root).incomplete || s.known_files != s.files,
                },
                limited: false,
                when: d.saved.unwrap_or_else(crate::settings::unix_now),
                entries: BTreeMap::new(),
            },
            t.children(root).next(),
        )
    };
    let mut stack = vec![Cursor {
        id: root,
        next: first,
        restore: 0,
        direct: Totals::default(),
    }];
    let mut path = Vec::new();
    let mut budget = DEEP_UNITS;
    let mut dirs = 0;
    'walk: loop {
        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        let d = lock();
        let t = &d.tree;
        for _ in 0..4096 {
            let Some(frame) = stack.last_mut() else {
                break 'walk;
            };
            if let Some(id) = frame.next {
                frame.next = t.next_sibling(id);
                if !t.is_dir(id) {
                    frame.direct.files += 1;
                    if let Some(n) = t.file_bytes(id) {
                        frame.direct.bytes += u128::from(n)
                    } else {
                        frame.direct.partial = true;
                    }
                    continue;
                }
                let restore = path.len();
                let name = t.name(id);
                if name.is_empty() || name.iter().any(|&u| matches!(u, 47 | 92)) {
                    snap.limited = true;
                    break 'walk;
                }
                if restore != 0 {
                    path.push(92);
                }
                path.extend_from_slice(name);
                dirs += 1;
                if dirs > DEEP_DIRS || path.len() > budget {
                    snap.limited = true;
                    break 'walk;
                }
                budget -= path.len();
                stack.push(Cursor {
                    id,
                    next: t.children(id).next(),
                    restore,
                    direct: Totals::default(),
                });
            } else {
                let mut done = stack.pop()?;
                done.direct.partial |= t.total(done.id).incomplete;
                if done.id != root || done.direct.files != 0 {
                    let target = (done.id != root).then_some(done.id);
                    if snap
                        .entries
                        .insert(path.clone(), (done.direct, target))
                        .is_some()
                    {
                        snap.limited = true;
                        break 'walk;
                    }
                }
                path.truncate(done.restore);
            }
        }
    }
    if snap.limited {
        snap.entries.clear();
    }
    Some(snap)
}

fn store_name(directory: &Path, path: &Path, deep: bool) -> PathBuf {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(path.to_string_lossy().to_lowercase().as_bytes());
    let name = digest[..12]
        .iter()
        .fold(String::new(), |s, b| s + &format!("{b:02x}"));
    directory
        .join("snapshots")
        .join(format!("{name}-{}.json", if deep { "deep" } else { "top" }))
}

/// Keeps a snapshot for comparisons after the program is restarted.
pub fn save(snapshot: &Snapshot, directory: &Path) -> std::io::Result<()> {
    use serde_json::{Value, json};
    let target = store_name(directory, &snapshot.path, snapshot.deep);
    let totals = |t: &Totals| json!([t.bytes.to_string(), t.files, t.partial]);
    let entries: Vec<_> = snapshot
        .entries
        .iter()
        .map(|(name, (sum, _))| {
            // Names with unpaired surrogates are kept as code units.
            let name = String::from_utf16(name).map_or_else(|_| json!(name), Value::from);
            json!([name, totals(sum)])
        })
        .collect();
    let value = json!({
        "version": 1,
        "path": snapshot.path.to_str(),
        "deep": snapshot.deep,
        "when": snapshot.when,
        "limited": snapshot.limited,
        "total": totals(&snapshot.total),
        "entries": entries,
    });
    std::fs::create_dir_all(directory.join("snapshots"))?;
    crate::settings::write_atomic(&target, &serde_json::to_vec(&value)?)
}

pub fn load(directory: &Path, path: &Path, deep: bool) -> Option<Snapshot> {
    use serde_json::Value;
    fn totals(v: &Value) -> Option<Totals> {
        Some(Totals {
            bytes: v[0].as_str()?.parse().ok()?,
            files: v[1].as_u64()?,
            partial: v[2].as_bool()?,
        })
    }
    let bytes = std::fs::read(store_name(directory, path, deep)).ok()?;
    let value: Value = serde_json::from_slice(&bytes).ok()?;
    if value["path"].as_str() != path.to_str() || value["deep"].as_bool() != Some(deep) {
        return None;
    }
    let mut entries = BTreeMap::new();
    for entry in value["entries"].as_array()? {
        let name = match &entry[0] {
            Value::String(name) => name.encode_utf16().collect(),
            Value::Array(units) => units
                .iter()
                .map(|u| u.as_u64().and_then(|u| u16::try_from(u).ok()))
                .collect::<Option<Vec<_>>>()?,
            _ => return None,
        };
        entries.insert(name, (totals(&entry[1])?, None));
    }
    Some(Snapshot {
        deep,
        path: path.to_path_buf(),
        total: totals(&value["total"])?,
        limited: value["limited"].as_bool()?,
        when: u32::try_from(value["when"].as_u64()?).ok()?,
        entries,
    })
}

pub fn forget(directory: &Path, path: &Path, deep: bool) {
    let _ = std::fs::remove_file(store_name(directory, path, deep));
}

pub fn compare(old: &Snapshot, new: &Snapshot) -> Option<Vec<Change>> {
    if old.deep != new.deep || old.path != new.path || old.limited || new.limited {
        return None;
    }
    let mut rows = Vec::new();
    // Both maps are ordered. Merge them once, without re-looking up keys.
    let mut a = old.entries.iter().peekable();
    let mut b = new.entries.iter().peekable();
    loop {
        use std::cmp::Ordering::*;
        let order = match (a.peek(), b.peek()) {
            (Some((x, _)), Some((y, _))) => x.cmp(y),
            (Some(_), None) => Less,
            (None, Some(_)) => Greater,
            (None, None) => break,
        };
        let (key, before, now) = match order {
            Less => {
                let (k, v) = a.next()?;
                (k, Some(v.0), None)
            }
            Greater => {
                let (k, v) = b.next()?;
                (k, None, Some(v))
            }
            Equal => {
                let (_, v) = a.next()?;
                let (k, w) = b.next()?;
                (k, Some(v.0), Some(w))
            }
        };
        if before == now.map(|v| v.0) {
            continue;
        }
        rows.push(Change {
            name: if key.is_empty() {
                tr!("[Files directly in the folder]").into()
            } else {
                String::from_utf16_lossy(key)
            },
            before,
            now: now.map(|v| v.0),
            target: now.and_then(|v| v.1),
        });
    }
    rows.sort_unstable_by(|a, b| {
        b.delta()
            .abs()
            .cmp(&a.delta().abs())
            .then_with(|| a.name.cmp(&b.name))
    });
    Some(rows)
}

pub fn csv<'a>(rows: impl IntoIterator<Item = &'a Change>, partial: bool) -> String {
    let mut out = String::from(tr!(
        "Name;Status;Bytes before;Bytes now;Change in bytes;Change in files;Incomplete"
    ));
    out.push_str("\r\n");
    for r in rows {
        let label = r.name.replace('"', "\"\"");
        let prefix = if label.trim_start().starts_with(['=', '+', '-', '@']) {
            "'"
        } else {
            ""
        };
        let _ = write!(
            out,
            "\"{prefix}{label}\";{};{};{};{};{};{}\r\n",
            r.status(),
            r.before.map_or(String::new(), |x| x.bytes.to_string()),
            r.now.map_or(String::new(), |x| x.bytes.to_string()),
            r.delta(),
            r.file_delta(),
            if partial || r.before.is_some_and(|s| s.partial) || r.now.is_some_and(|s| s.partial) {
                tr!("yes")
            } else {
                tr!("no")
            }
        );
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scan::ScanData;
    #[test]
    fn stored_snapshot_compares_like_the_original() {
        let dir = std::env::temp_dir().join(format!("disk-snapshot-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut data = ScanData::new(crate::scan::ScanId::next());
        let t = &mut data.tree;
        let root = t.root();
        for (i, name) in [vec![97u16], vec![0xD800, 98]].iter().enumerate() {
            let sub = t.add_dir(root, name);
            t.add_file(sub, &[99], Some(10 + i as u64));
            t.seal_dir(sub);
        }
        t.add_file(root, &[100], Some(1 << 40));
        t.seal_dir(root);
        t.finalize();
        data.phase = ScanPhase::Complete;
        let data = SharedData::new(data);
        let base = Path::new("F:\\Żółw");
        let stop = AtomicBool::new(false);
        for deep in [false, true] {
            let snapshot = if deep {
                capture_deep(&data, base, root, &stop)
            } else {
                capture(&data, base, root, &stop)
            }
            .unwrap();
            assert!(load(&dir, base, deep).is_none());
            save(&snapshot, &dir).unwrap();
            let stored = load(&dir, base, deep).unwrap();
            assert_eq!(stored.when, snapshot.when);
            assert!(stored.total == snapshot.total && stored.entries.len() == 3);
            assert!(compare(&stored, &snapshot).unwrap().is_empty());
        }
        forget(&dir, base, false);
        assert!(load(&dir, base, false).is_none() && load(&dir, base, true).is_some());
        std::fs::remove_dir_all(dir).unwrap();
    }
    use crate::scan::ScanId;
    fn data(n: u64, extra: &str) -> (SharedData, NodeId) {
        let mut d = ScanData::new(ScanId::next());
        let t = &mut d.tree;
        let root = t.root();
        t.add_file(root, &[120], Some(100 - n));
        let dir = t.add_dir(root, &[97]);
        t.add_file(dir, &[98], Some(n));
        t.seal_dir(dir);
        let empty = t.add_dir(root, &extra.encode_utf16().collect::<Vec<_>>());
        t.seal_dir(empty);
        t.seal_dir(root);
        t.finalize();
        d.phase = ScanPhase::Complete;
        (SharedData::new(d), root)
    }
    #[test]
    fn deep_snapshot_detects_offsetting_changes_without_counting_twice() {
        let make = |n: u64| {
            let mut d = ScanData::new(ScanId::next());
            let t = &mut d.tree;
            let root = t.root();
            let parent = t.add_dir(root, &[97]);
            t.add_file(parent, &[120], Some(3));
            for (name, size) in [(98, n), (99, 100 - n)] {
                let sub = t.add_dir(parent, &[name]);
                t.add_file(sub, &[121], Some(size));
                t.seal_dir(sub);
            }
            t.add_file(parent, &[122], Some(4));
            t.add_file(root, &[119], Some(1));
            t.seal_dir(parent);
            t.seal_dir(root);
            t.finalize();
            d.phase = ScanPhase::Complete;
            (SharedData::new(d), root, parent)
        };
        let (a, ra, pa) = make(10);
        let (b, rb, _) = make(70);
        let path = Path::new("F:/");
        let cancel = AtomicBool::new(false);
        let old = capture(&a, path, ra, &cancel).unwrap();
        let new = capture(&b, path, rb, &cancel).unwrap();
        assert!(compare(&old, &new).unwrap().is_empty());
        let first = capture_deep(&a, path, ra, &cancel).unwrap();
        let second = capture_deep(&b, path, rb, &cancel).unwrap();
        assert!(compare(&old, &second).is_none());
        assert_eq!(first.entries.values().map(|x| x.0.bytes).sum::<u128>(), 108);
        assert_eq!(first.entries[&vec![97]].0.files, 2);
        let changes = compare(&first, &second).unwrap();
        assert_eq!(changes.len(), 2);
        assert_eq!((changes[0].name.as_str(), changes[0].delta()), ("a\\b", 60));
        assert_eq!(
            (changes[1].name.as_str(), changes[1].delta()),
            ("a\\c", -60)
        );
        let sub = capture_deep(&a, path, pa, &cancel).unwrap();
        assert_eq!(sub.entries[&Vec::new()].0.bytes, 7);
        assert_eq!(sub.entries.len(), 3);
        cancel.store(true, Ordering::Relaxed);
        assert!(capture_deep(&a, path, ra, &cancel).is_none());
    }
    #[test]
    fn deep_snapshot_rejects_ambiguous_names_and_marks_unknown_bytes() {
        let (shared, root) = data(3, "other");
        let path = Path::new("F:/");
        let cancel = AtomicBool::new(false);
        {
            let mut d = shared.write().unwrap();
            d.tree.add_file(root, &[111], None);
            d.tree.finalize();
            d.phase = ScanPhase::Partial;
        }
        let partial = capture_deep(&shared, path, root, &cancel).unwrap();
        assert!(partial.total.partial && partial.entries[&Vec::new()].0.partial);
        {
            let mut d = shared.write().unwrap();
            let id = d.tree.add_dir(root, &[97, 92, 98]);
            d.tree.seal_dir(id);
            d.tree.finalize();
        }
        let limited = capture_deep(&shared, path, root, &cancel).unwrap();
        assert!(limited.limited && limited.entries.is_empty());
        assert!(compare(&partial, &limited).is_none());
    }
    #[test]
    fn compares_by_name_and_keeps_missing_empty_folders() {
        let cancel = AtomicBool::new(false);
        let (a, id) = data(10, "old");
        let (b, id2) = data(35, "=new");
        let old = capture(&a, Path::new("F:/"), id, &cancel).unwrap();
        let mut new = capture(&b, Path::new("F:/"), id2, &cancel).unwrap();
        assert_eq!((old.total.files, old.total.bytes), (2, 100));
        assert!(compare(&old, &old).unwrap().is_empty());
        let rows = compare(&old, &new).unwrap();
        assert_eq!(rows.len(), 4);
        assert_eq!(rows.iter().map(Change::delta).sum::<i128>(), 0);
        assert!(
            rows.iter()
                .any(|r| r.name == "a" && r.delta() == 25 && r.target.is_some())
        );
        assert!(
            rows.iter()
                .any(|r| r.name == "old" && r.now.is_none() && r.target.is_none())
        );
        assert!(csv(&rows, false).contains("\"'=new\""));
        new.path = PathBuf::from("D:/");
        assert!(compare(&old, &new).is_none());
        cancel.store(true, Ordering::Relaxed);
        assert!(capture(&a, Path::new("F:/"), id, &cancel).is_none());
    }
    #[test]
    fn gaps_are_visible_and_canceled_scans_are_rejected() {
        let (shared, root) = data(12, "dir");
        let cancel = AtomicBool::new(false);
        {
            let mut d = shared.write().unwrap();
            d.tree.add_file(root, &[122], None);
            d.tree.mark_gap(root);
            d.tree.finalize();
            d.phase = ScanPhase::Partial;
        }
        let snap = capture(&shared, Path::new("D:/"), root, &cancel).unwrap();
        assert!(snap.total.partial);
        assert!(snap.entries.get(&Vec::new()).unwrap().0.partial);
        shared.write().unwrap().phase = ScanPhase::Canceled;
        assert!(capture(&shared, Path::new("D:/"), root, &cancel).is_none());
    }
    #[test]
    #[ignore = "Release benchmark: 20 million in-memory files"]
    fn measure_twenty_million() {
        use crate::profile::current_memory;
        use std::time::Instant;
        let mut d = ScanData::new(ScanId::next());
        let t = &mut d.tree;
        let root = t.root();
        let names: Vec<Vec<u16>> = (0..500)
            .map(|i| {
                format!("{i:04}.{}", ["txt", "mp4", "zip", "jpg"][i % 4])
                    .encode_utf16()
                    .collect()
            })
            .collect();
        for top in 0..160 {
            let parent = t.add_dir(
                root,
                &format!("group{top}").encode_utf16().collect::<Vec<_>>(),
            );
            for sub in 0..250 {
                let folder = t.add_dir(
                    parent,
                    &format!("d{sub}").encode_utf16().collect::<Vec<_>>(),
                );
                t.add_mft_files(
                    folder,
                    names.iter().enumerate().map(|(i, name)| {
                        (name.as_slice(), (1 + i as u64) * 64, Default::default())
                    }),
                );
                t.seal_dir(folder);
            }
            t.seal_dir(parent);
        }
        t.seal_dir(root);
        t.finalize();
        d.phase = ScanPhase::Complete;
        let shared = SharedData::new(d);
        let path = Path::new("F:/synthetic");
        let cancel = AtomicBool::new(false);
        let before = current_memory();
        let start = Instant::now();
        let old = capture(&shared, path, root, &cancel).unwrap();
        let elapsed = start.elapsed();
        assert_eq!(old.total.files, 20_000_000);
        let first = current_memory();
        let start = Instant::now();
        let now = capture(&shared, path, root, &cancel).unwrap();
        assert!(compare(&old, &now).unwrap().is_empty());
        let delta = start.elapsed();
        let after = current_memory();
        let start = Instant::now();
        let report = crate::analysis::collect(&shared, path, root, &cancel, None).unwrap();
        let analysis = start.elapsed();
        assert_eq!(
            (report.files, report.bytes),
            (now.total.files, now.total.bytes)
        );
        assert_eq!(report.pages[6][0].count, 125_000);
        assert_eq!(report.pages[2].len(), 4);
        let last = current_memory();
        println!(
            "20M synthetic: snapshot={elapsed:?} recapture_diff={delta:?} report={analysis:?} WS_before={} WS_snap={} WS_diff={} WS_report={} peak={} private_before={} private_after={}",
            before.working_set_bytes,
            first.working_set_bytes,
            after.working_set_bytes,
            last.working_set_bytes,
            last.peak_working_set_bytes,
            before.private_bytes,
            last.private_bytes
        );
        let group = crate::analysis::Group::Search(crate::filter::Filter {
            extension: Some("mp4,mkv,mov,avi,webm,m4v,mts".into()),
            ..Default::default()
        });
        for _ in 0..5 {
            let start = Instant::now();
            let video =
                crate::analysis::collect(&shared, path, root, &cancel, Some(&group)).unwrap();
            let elapsed = start.elapsed();
            assert_eq!(video.files, 5_000_000);
            assert_eq!(video.locations, 40_000);
            assert_eq!(video.pages[1].len(), 250);
            assert_eq!(video.pages[6][0].count, 125);
            assert_eq!(video.pages[1][0].bytes, 2_000_000);
            let mem = current_memory();
            println!(
                "MP4 time_ms={:.2} ws={} peak={} bytes={}",
                elapsed.as_secs_f64() * 1000.,
                mem.working_set_bytes,
                mem.peak_working_set_bytes,
                video.bytes
            );
            std::hint::black_box(video);
        }
        let baseline = current_memory();
        let start = Instant::now();
        let deep = capture_deep(&shared, path, root, &cancel).unwrap();
        let capture_time = start.elapsed();
        assert_eq!(deep.entries.len(), 40160);
        assert_eq!(
            deep.entries.values().map(|v| v.0.files).sum::<u64>(),
            20_000_000
        );
        assert_eq!(
            deep.entries.values().map(|v| v.0.bytes).sum::<u128>(),
            deep.total.bytes
        );
        let one = current_memory();
        let start = Instant::now();
        let fresh = capture_deep(&shared, path, root, &cancel).unwrap();
        let next = start.elapsed();
        let start = Instant::now();
        assert!(compare(&deep, &fresh).unwrap().is_empty());
        let diff = start.elapsed();
        let two = current_memory();
        println!(
            "deep first={capture_time:?} second={next:?} compare={diff:?} WS={} one={} two={} peak={} private={} one={} two={}",
            baseline.working_set_bytes,
            one.working_set_bytes,
            two.working_set_bytes,
            two.peak_working_set_bytes,
            baseline.private_bytes,
            one.private_bytes,
            two.private_bytes
        );
        std::hint::black_box((deep, fresh, report, old, now, shared));
    }
    #[test]
    fn directory_budget_never_returns_a_truncated_ranking() {
        let (data, id) = data(10, "old");
        {
            let mut d = data.write().unwrap();
            for i in 0..MAX_DIRS {
                let c = d.tree.add_dir(id, &[42, i as u16]);
                d.tree.seal_dir(c);
            }
            d.tree.finalize();
        }
        let snap = capture(&data, Path::new("F:/"), id, &AtomicBool::new(false)).unwrap();
        assert!(snap.limited && snap.entries.is_empty());
        assert!(compare(&snap, &snap).is_none());
    }
}
