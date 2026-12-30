//! Duplicate detection by content.
//!
//! Work narrows in stages: equal sizes from the tree, then the identity and
//! both ends of each file, then a full SHA-256 of what still matches. Names
//! never matter, hard links of one file are recognised and never counted as
//! reclaimable, and cloud placeholders are skipped so nothing is downloaded.
use crate::{
    scan::{ScanData, SharedData},
    tree::NodeId,
};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    fs::File,
    io::{self, Read, Seek, SeekFrom},
    os::windows::{ffi::OsStrExt, fs::OpenOptionsExt, io::AsRawHandle},
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering},
};
use windows_sys::Win32::Storage::FileSystem::*;

const CHUNK: usize = 4096;
const BITS: u32 = 26;
const EDGE: u64 = 16 * 1024;
const BUFFER: usize = 1 << 20;
const MAX_FILES: usize = 2_000_000;
/// Opening a file mostly waits for the disk and the virus scanner, so many
/// threads help. Reading whole files keeps the disk busy with a few.
const PROBERS: usize = 16;
const READERS: usize = 4;
/// Reparse points, offline files and placeholders recalled on access.
const SKIP: u32 = FILE_ATTRIBUTE_REPARSE_POINT
    | FILE_ATTRIBUTE_OFFLINE
    | FILE_ATTRIBUTE_RECALL_ON_OPEN
    | FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS;

#[derive(Default)]
pub struct Progress {
    stage: AtomicU8,
    done: AtomicU64,
    total: AtomicU64,
}

impl Progress {
    fn begin(&self, stage: u8, total: u64) {
        self.done.store(0, Ordering::Relaxed);
        self.total.store(total, Ordering::Relaxed);
        self.stage.store(stage, Ordering::Relaxed);
    }
    fn add(&self, n: u64) {
        self.done.fetch_add(n, Ordering::Relaxed);
    }
    /// Stage number, finished work and total work. Stage 1 counts files,
    /// stage 2 counts bytes.
    pub fn read(&self) -> (u8, u64, u64) {
        (
            self.stage.load(Ordering::Relaxed),
            self.done.load(Ordering::Relaxed),
            self.total.load(Ordering::Relaxed),
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Member {
    pub id: NodeId,
    /// Members with an equal number are hard links to one file.
    pub file: u32,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Group {
    pub size: u64,
    pub members: Vec<Member>,
    /// Number of separate files among the members.
    pub files: u32,
}

impl Group {
    pub fn wasted(&self) -> u128 {
        u128::from(self.size) * u128::from(self.files.saturating_sub(1))
    }
    /// All members except one entry of the file that should stay. The kept
    /// file is the oldest one, so later copies are proposed for removal.
    /// Links of the kept file are never offered, as they free no space.
    pub fn redundant(&self, modified: impl Fn(NodeId) -> u32) -> Vec<NodeId> {
        let Some(keep) = self
            .members
            .iter()
            .min_by_key(|m| (modified(m.id), m.file, m.id))
        else {
            return Vec::new();
        };
        self.members
            .iter()
            .filter(|m| m.file != keep.file)
            .map(|m| m.id)
            .collect()
    }
}

#[derive(Default)]
pub struct Outcome {
    pub groups: Vec<Group>,
    pub wasted: u128,
    /// Files compared after grouping by size.
    pub candidates: u64,
    pub hashed_bytes: u64,
    /// Locked, changed, cloud-only or unreadable files.
    pub skipped: u64,
    /// The candidate limit was reached and the smallest files were left out.
    pub truncated: bool,
    pub partial: bool,
}

type Identity = (u64, [u8; 16]);
type Hash = [u8; 32];

struct Probe {
    identity: Identity,
    edges: Hash,
}

/// `\\?\` form, so paths longer than 260 characters can be opened.
pub fn verbatim(path: &Path) -> PathBuf {
    let units: Vec<_> = path.as_os_str().encode_wide().take(3).collect();
    if units.len() == 3 && units[1] == 58 && units[2] == 92 {
        let mut long = std::ffi::OsString::from(r"\\?\");
        long.push(path);
        return PathBuf::from(long);
    }
    path.to_path_buf()
}

fn open(path: &Path, size: u64) -> io::Result<(File, Identity)> {
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(FILE_FLAG_SEQUENTIAL_SCAN | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(verbatim(path))?;
    let info = file.metadata()?;
    use std::os::windows::fs::MetadataExt;
    if info.len() != size || info.file_attributes() & SKIP != 0 || !info.is_file() {
        return Err(io::Error::other("file changed after the scan"));
    }
    let mut id = FILE_ID_INFO::default();
    // SAFETY: live handle and a matching fixed-size output structure.
    let ok = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileIdInfo,
            (&raw mut id).cast(),
            size_of::<FILE_ID_INFO>() as u32,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((file, (id.VolumeSerialNumber, id.FileId.Identifier)))
}

fn probe(path: &Path, size: u64, buffer: &mut Vec<u8>) -> io::Result<Probe> {
    let (mut file, identity) = open(path, size)?;
    let mut hash = Sha256::new();
    buffer.resize(2 * EDGE as usize, 0);
    if size <= 2 * EDGE {
        let part = &mut buffer[..size as usize];
        file.read_exact(part)?;
        hash.update(part);
    } else {
        let part = &mut buffer[..EDGE as usize];
        file.read_exact(part)?;
        hash.update(&*part);
        file.seek(SeekFrom::Start(size - EDGE))?;
        file.read_exact(part)?;
        hash.update(part);
    }
    Ok(Probe {
        identity,
        edges: hash.finalize().into(),
    })
}

fn full_hash(
    path: &Path,
    size: u64,
    buffer: &mut Vec<u8>,
    progress: &Progress,
    cancel: &AtomicBool,
) -> io::Result<Hash> {
    let (mut file, _) = open(path, size)?;
    buffer.resize(BUFFER, 0);
    let mut hash = Sha256::new();
    let mut left = size;
    while left > 0 {
        if cancel.load(Ordering::Relaxed) {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let n = left.min(BUFFER as u64) as usize;
        file.read_exact(&mut buffer[..n])?;
        hash.update(&buffer[..n]);
        left -= n as u64;
        progress.add(n as u64);
    }
    Ok(hash.finalize().into())
}

/// Runs `job` for every index on up to `most` threads and keeps the input
/// order. A fifth of the processors stays free for the rest of the system.
fn parallel<T: Send>(
    count: usize,
    most: usize,
    cancel: &AtomicBool,
    job: impl Fn(usize, &mut Vec<u8>) -> Option<T> + Sync,
) -> Option<Vec<Option<T>>> {
    let next = AtomicUsize::new(0);
    let workers = std::thread::available_parallelism()
        .map_or(1, |n| n.get() * 4 / 5)
        .clamp(1, most)
        .min(count.max(1));
    let parts: Vec<Vec<(usize, Option<T>)>> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..workers)
            .map(|_| {
                scope.spawn(|| {
                    let mut buffer = Vec::new();
                    let mut out = Vec::new();
                    while !cancel.load(Ordering::Relaxed) {
                        let i = next.fetch_add(1, Ordering::Relaxed);
                        if i >= count {
                            break;
                        }
                        out.push((i, job(i, &mut buffer)));
                    }
                    out
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|h| h.join().unwrap_or_default())
            .collect()
    });
    if cancel.load(Ordering::Relaxed) {
        return None;
    }
    let mut results: Vec<Option<T>> = (0..count).map(|_| None).collect();
    for (i, value) in parts.into_iter().flatten() {
        results[i] = value;
    }
    Some(results)
}

fn slot(size: u64) -> (usize, u64) {
    let h = size.wrapping_mul(0x9e37_79b9_7f4a_7c15) >> (64 - BITS);
    ((h >> 6) as usize, 1 << (h & 63))
}

/// Candidates by size, the number of skipped files and the limit flag.
type Candidates = (Vec<(u64, NodeId)>, u64, bool);

/// Files that share their size with at least one other file, largest first.
fn candidates(
    shared: &SharedData,
    root: NodeId,
    min: u64,
    cancel: &AtomicBool,
) -> Option<Candidates> {
    let mut once = vec![0u64; 1 << (BITS - 6)];
    let mut twice = vec![0u64; 1 << (BITS - 6)];
    let mut files: Vec<(u64, NodeId)> = Vec::new();
    let mut cloud = 0;
    let mut truncated = false;
    for pass in 0..2 {
        let mut current = root;
        'walk: loop {
            if cancel.load(Ordering::Relaxed) {
                return None;
            }
            let data = lock(shared);
            let tree = &data.tree;
            for _ in 0..CHUNK {
                let Some(id) = tree.next_in(root, current) else {
                    break 'walk;
                };
                current = id;
                let Some(size) = tree.file_bytes(id).filter(|&n| n >= min.max(1)) else {
                    continue;
                };
                if tree.attributes(id) & SKIP != 0 {
                    cloud += u64::from(pass == 0);
                    continue;
                }
                let (word, bit) = slot(size);
                if pass == 0 {
                    twice[word] |= once[word] & bit;
                    once[word] |= bit;
                } else if twice[word] & bit != 0 {
                    files.push((size, id));
                }
            }
            if files.len() > 2 * MAX_FILES {
                files.select_nth_unstable_by(MAX_FILES, |a, b| b.cmp(a));
                files.truncate(MAX_FILES);
                truncated = true;
            }
        }
    }
    files.sort_unstable_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    if files.len() > MAX_FILES {
        files.truncate(MAX_FILES);
        truncated = true;
    }
    // The bitmap may collide, so confirm with the sorted sizes.
    let mut kept = Vec::with_capacity(files.len());
    for run in files.chunk_by(|a, b| a.0 == b.0).filter(|r| r.len() > 1) {
        kept.extend_from_slice(run);
    }
    Some((kept, cloud, truncated))
}

fn lock(shared: &SharedData) -> std::sync::RwLockReadGuard<'_, ScanData> {
    shared.read().unwrap_or_else(|e| e.into_inner())
}

pub fn find(
    shared: &SharedData,
    base: &Path,
    root: NodeId,
    min: u64,
    progress: &Progress,
    cancel: &AtomicBool,
) -> Option<Outcome> {
    let partial = {
        let data = lock(shared);
        if !data.phase.is_terminal() || !data.tree.attached(root) || !data.tree.is_dir(root) {
            return None;
        }
        data.tree.total(root).incomplete
    };
    let (files, cloud, truncated) = candidates(shared, root, min, cancel)?;
    let mut outcome = Outcome {
        candidates: files.len() as u64,
        skipped: cloud,
        truncated,
        partial,
        ..Outcome::default()
    };
    let path = |i: usize| lock(shared).tree.path(files[i].1, base);

    progress.begin(1, files.len() as u64);
    let probes = parallel(files.len(), PROBERS, cancel, |i, buffer| {
        let result = probe(&path(i), files[i].0, buffer).ok();
        progress.add(1);
        result
    })?;
    outcome.skipped += probes.iter().filter(|p| p.is_none()).count() as u64;

    // Group equal ends. Keep sizes in the key, as the files differ otherwise.
    let mut alike: HashMap<(u64, Hash), Vec<usize>> = HashMap::new();
    for (i, probe) in probes.iter().enumerate() {
        if let Some(probe) = probe {
            alike.entry((files[i].0, probe.edges)).or_default().push(i);
        }
    }
    alike.retain(|_, v| v.len() > 1);

    // One representative per physical file needs its contents read.
    let mut reading: Vec<usize> = Vec::new();
    for ((size, _), indices) in &alike {
        if *size <= 2 * EDGE {
            continue;
        }
        let mut seen: Vec<Identity> = Vec::new();
        let first = reading.len();
        for &i in indices {
            let identity = probes[i].as_ref()?.identity;
            if !seen.contains(&identity) {
                seen.push(identity);
                reading.push(i);
            }
        }
        if seen.len() < 2 {
            reading.truncate(first);
        }
    }
    reading.sort_unstable();
    outcome.hashed_bytes = reading.iter().map(|&i| files[i].0).sum();
    progress.begin(2, outcome.hashed_bytes);
    let hashes = parallel(reading.len(), READERS, cancel, |n, buffer| {
        let i = reading[n];
        full_hash(&path(i), files[i].0, buffer, progress, cancel).ok()
    })?;
    let mut contents: HashMap<Identity, Option<Hash>> = HashMap::new();
    for (&i, hash) in reading.iter().zip(&hashes) {
        outcome.skipped += u64::from(hash.is_none());
        contents.insert(probes[i].as_ref()?.identity, *hash);
    }

    let mut equal: HashMap<(u64, Hash), Vec<usize>> = HashMap::new();
    for ((size, edges), indices) in alike {
        for i in indices {
            let hash = match contents.get(&probes[i].as_ref()?.identity) {
                Some(Some(hash)) => *hash,
                Some(None) => continue,
                // Read completely already, or links of a single file.
                None => edges,
            };
            equal.entry((size, hash)).or_default().push(i);
        }
    }
    for ((size, _), mut indices) in equal {
        if indices.len() < 2 {
            continue;
        }
        indices.sort_unstable();
        let mut known: HashMap<Identity, u32> = HashMap::new();
        let mut members = Vec::with_capacity(indices.len());
        for i in indices {
            let next = known.len() as u32;
            let file = *known.entry(probes[i].as_ref()?.identity).or_insert(next);
            members.push(Member {
                id: files[i].1,
                file,
            });
        }
        outcome.groups.push(Group {
            size,
            members,
            files: known.len() as u32,
        });
    }
    outcome.groups.sort_unstable_by(|a, b| {
        b.wasted()
            .cmp(&a.wasted())
            .then(b.size.cmp(&a.size))
            .then(a.members[0].id.cmp(&b.members[0].id))
    });
    outcome.wasted = outcome.groups.iter().map(Group::wasted).sum();
    Some(outcome)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scan::ScanSession;

    struct Dir(PathBuf);
    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn run(dir: &Path, min: u64) -> (Outcome, Vec<Vec<String>>) {
        let session = ScanSession::start(dir.to_path_buf(), 2);
        session.wait();
        let data = session.data();
        let root = data.read().unwrap().tree.root();
        let progress = Progress::default();
        let result = find(&data, dir, root, min, &progress, &AtomicBool::new(false)).unwrap();
        let (_, done, total) = progress.read();
        assert_eq!(done, total);
        let tree = &data.read().unwrap().tree;
        let names = result
            .groups
            .iter()
            .map(|g| {
                let mut names: Vec<_> = g
                    .members
                    .iter()
                    .map(|m| String::from_utf16_lossy(tree.name(m.id)))
                    .collect();
                names.sort();
                names
            })
            .collect();
        (result, names)
    }

    #[test]
    fn contents_decide_and_links_free_nothing() {
        let dir = Dir(std::env::temp_dir().join(format!("disk-dedup-{}", std::process::id())));
        let _ = std::fs::remove_dir_all(&dir.0);
        let sub = dir.0.join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        let mut big = vec![7u8; 100_000];
        std::fs::write(dir.0.join("one.bin"), &big).unwrap();
        std::fs::write(sub.join("renamed.dat"), &big).unwrap();
        std::fs::hard_link(dir.0.join("one.bin"), sub.join("link.bin")).unwrap();
        // Same size and both ends, but a different byte in the middle.
        big[50_000] = 8;
        std::fs::write(dir.0.join("almost.bin"), &big).unwrap();
        for (name, text) in [("a", "same"), ("b", "same"), ("c", "diff"), ("d", "")] {
            std::fs::write(dir.0.join(name), text).unwrap();
        }
        std::fs::write(dir.0.join("empty"), "").unwrap();
        std::fs::write(dir.0.join("solo"), "linked twice").unwrap();
        std::fs::hard_link(dir.0.join("solo"), dir.0.join("solo2")).unwrap();

        let (result, names) = run(&dir.0, 1);
        assert_eq!(
            names,
            [
                vec!["link.bin", "one.bin", "renamed.dat"],
                vec!["a", "b"],
                vec!["solo", "solo2"],
            ]
        );
        assert_eq!(result.wasted, 100_004);
        assert_eq!(result.groups[0].files, 2);
        assert_eq!((result.groups[2].files, result.groups[2].wasted()), (1, 0));
        assert!(result.groups[2].redundant(|_| 0).is_empty());
        assert_eq!(result.skipped, 0);
        assert!(!result.truncated && !result.partial);
        // Keeping the linked file leaves only its real copy to remove.
        let group = &result.groups[0];
        let copy = group
            .members
            .iter()
            .find(|m| group.members.iter().filter(|o| o.file == m.file).count() == 1);
        let copy = copy.unwrap().id;
        assert_eq!(group.redundant(|id| u32::from(id == copy)), [copy]);
        assert_eq!(group.redundant(|id| u32::from(id != copy)).len(), 2);

        let (result, _) = run(&dir.0, 1000);
        assert_eq!(result.groups.len(), 1);
    }

    #[test]
    fn cancellation_and_changed_files_are_handled() {
        let dir = Dir(std::env::temp_dir().join(format!("disk-dedup-c-{}", std::process::id())));
        let _ = std::fs::remove_dir_all(&dir.0);
        std::fs::create_dir_all(&dir.0).unwrap();
        for name in ["a", "b"] {
            std::fs::write(dir.0.join(name), "text").unwrap();
        }
        let session = ScanSession::start(dir.0.clone(), 1);
        session.wait();
        let data = session.data();
        let root = data.read().unwrap().tree.root();
        let progress = Progress::default();
        let stop = AtomicBool::new(true);
        assert!(find(&data, &dir.0, root, 1, &progress, &stop).is_none());
        std::fs::write(dir.0.join("b"), "longer text").unwrap();
        let result = find(&data, &dir.0, root, 1, &progress, &AtomicBool::new(false)).unwrap();
        assert!(result.groups.is_empty());
        assert_eq!(result.skipped, 1);
    }
}
