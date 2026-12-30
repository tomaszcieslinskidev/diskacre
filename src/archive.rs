//! Finished scans kept in a file, to be opened later without reading the disk.
//!
//! The file starts with a marker and a JSON header. Entries follow depth first,
//! each with the number of levels to leave before it, and a zero-terminated
//! count closes the file, so a cut one is noticed.
use crate::scan::{CoverageIssue, IssueKind, ScanPhase, SharedData, read_data, write_data};
use crate::tree::{FileMeta, NodeId, Space, Tree};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::fs::File;
use std::io::{self, BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

const MARKER: &[u8; 8] = b"ADSKAN1\n";
pub const EXTENSION: &str = "adskan";
/// Entries handled during one lock of the result.
const STEP: usize = 8192;
/// Folders deeper than this do not occur on Windows volumes.
const MAX_DEPTH: usize = 20_000;

const DIR: u8 = 1;
const GAP: u8 = 2;
const SIZED: u8 = 4;
const ALLOCATED: u8 = 8;
const WIDE: u8 = 16;
/// A folder that was never read to its end.
const OPEN: u8 = 32;
/// Stands where flags are expected and ends the entries.
const END: u8 = 0xFF;

const KINDS: [IssueKind; 7] = [
    IssueKind::Reparse,
    IssueKind::AccessDenied,
    IssueKind::NotFound,
    IssueKind::UnknownSize,
    IssueKind::NodeLimit,
    IssueKind::Mft,
    IssueKind::Io,
];

/// What is known about a stored scan before its entries are read.
#[derive(Clone, Debug, PartialEq)]
pub struct Header {
    /// Empty for a scan of all drives.
    pub root: PathBuf,
    pub when: u32,
    pub elapsed_ms: f64,
    pub mft: bool,
}

fn damaged() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, tr!("the file is damaged"))
}

fn put(out: &mut Vec<u8>, mut value: u64) {
    while value >= 0x80 {
        out.push(value as u8 | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

struct Input<R>(R);

impl<R: BufRead> Input<R> {
    #[inline]
    fn byte(&mut self) -> io::Result<u8> {
        let Some(&byte) = self.0.fill_buf()?.first() else {
            return Err(io::ErrorKind::UnexpectedEof.into());
        };
        self.0.consume(1);
        Ok(byte)
    }

    fn number(&mut self) -> io::Result<u64> {
        let mut value = 0u64;
        for shift in (0..64).step_by(7) {
            let byte = self.byte()?;
            let part = u64::from(byte & 0x7F);
            if shift == 63 && part > 1 {
                break;
            }
            value |= part << shift;
            if byte & 0x80 == 0 {
                return Ok(value);
            }
        }
        Err(damaged())
    }

    fn small(&mut self) -> io::Result<u32> {
        u32::try_from(self.number()?).map_err(|_| damaged())
    }

    /// Stored names hold no separators, so a crafted file cannot point the
    /// commands at a place outside the scanned folder.
    fn name(&mut self, wide: bool, drive: bool, name: &mut Vec<u16>) -> io::Result<()> {
        let len = self.number()?;
        if len == 0 || len > 255 {
            return Err(damaged());
        }
        name.clear();
        let len = len as usize;
        let ready = self.0.fill_buf()?;
        if !wide && ready.len() >= len {
            // The usual case: the whole name is in the buffer.
            name.extend(ready[..len].iter().map(|&byte| u16::from(byte)));
            self.0.consume(len);
        } else {
            for _ in 0..len {
                name.push(if wide {
                    let low = self.byte()?;
                    u16::from_le_bytes([low, self.byte()?])
                } else {
                    u16::from(self.byte()?)
                });
            }
        }
        let unit = |c: char| c as u16;
        let letter = |u: u16| u < 128 && (u as u8).is_ascii_alphabetic();
        let is_drive = matches!(name[..], [l, c, s]
            if letter(l) && c == unit(':') && s == unit('\\'));
        let dots = name.iter().all(|&u| u == unit('.')) && name.len() <= 2;
        let plain = !dots
            && !name
                .iter()
                .any(|&u| u == 0 || u == unit('\\') || u == unit('/') || u == unit(':'));
        if plain || drive && is_drive {
            Ok(())
        } else {
            Err(damaged())
        }
    }
}

/// Names from other systems may hold characters that Windows reads as parts of
/// a path. They stay readable, but no longer name anything on the disk.
fn safe(unit: u16) -> u16 {
    if ['\0', '\\', '/', ':'].iter().any(|&c| c as u16 == unit) {
        0xFFFD
    } else {
        unit
    }
}

fn encode(tree: &Tree, id: NodeId, up: usize, drive: bool, out: &mut Vec<u8>) {
    let dir = tree.is_dir(id);
    let bytes = tree.file_bytes(id).filter(|_| !dir);
    let allocated = tree.allocated(id).filter(|_| bytes.is_some());
    let name = tree.name(id);
    let clean = |unit: u16| if drive { unit } else { safe(unit) };
    let wide = name.iter().any(|&unit| clean(unit) > 0x7F);
    let flag = |on: bool, bit: u8| if on { bit } else { 0 };
    out.push(
        flag(dir, DIR)
            | flag(tree.has_gap(id), GAP)
            | flag(bytes.is_some(), SIZED)
            | flag(allocated.is_some(), ALLOCATED)
            | flag(wide, WIDE)
            | flag(dir && !tree.is_sealed(id), OPEN),
    );
    put(out, up as u64);
    put(out, name.len() as u64);
    for unit in name.iter().map(|&unit| clean(unit)) {
        if wide {
            out.extend(unit.to_le_bytes());
        } else {
            out.push(unit as u8);
        }
    }
    put(out, tree.attributes(id).into());
    if !dir {
        put(out, tree.modified(id).unwrap_or(0).into());
    }
    if let Some(bytes) = bytes {
        put(out, bytes);
    }
    if let Some(allocated) = allocated {
        put(out, allocated);
    }
}

/// Stores a finished scan. `done` counts written entries.
pub fn save(
    shared: &SharedData,
    root: &Path,
    when: u32,
    target: &Path,
    done: &AtomicU64,
    cancel: &AtomicBool,
) -> io::Result<()> {
    let busy = || io::Error::other(tr!("the result changed while it was being saved"));
    let (revision, header, base) = {
        let data = read_data(shared);
        if !data.phase.is_terminal() || data.phase == ScanPhase::RootFailed {
            return Err(io::Error::other(tr!("there is no finished scan")));
        }
        let header = json!({
            "root": root.to_str().ok_or_else(|| io::Error::other(tr!("the path contains invalid characters")))?,
            "when": data.saved.unwrap_or(when),
            "elapsed_ms": data.elapsed_ms.unwrap_or(0.),
            "mft": data.mft,
        });
        (data.revision, header.to_string(), data.tree.root())
    };
    let all_drives = root.as_os_str().is_empty();
    {
        let mut file = crate::export::Output::create(target)?;
        file.write_bytes(MARKER)?;
        file.write_bytes(&(header.len() as u32).to_le_bytes())?;
        file.write_bytes(header.as_bytes())?;
        let mut out = Vec::with_capacity(STEP * 48);
        // Issues point at entries by their position in the file.
        let mut wanted: HashMap<NodeId, u64> = {
            let data = read_data(shared);
            data.issues.iter().map(|issue| (issue.node, 0)).collect()
        };
        let (mut current, mut parent, mut count) = (base, base, 0u64);
        loop {
            if cancel.load(Ordering::Relaxed) {
                return Err(io::ErrorKind::Interrupted.into());
            }
            out.clear();
            let mut finished = false;
            {
                let data = read_data(shared);
                if data.revision != revision {
                    return Err(busy());
                }
                let tree = &data.tree;
                for _ in 0..STEP {
                    let Some(id) = tree.next_in(base, current) else {
                        finished = true;
                        break;
                    };
                    let owner = tree.parent(id).ok_or_else(damaged)?;
                    let mut up = 0;
                    while parent != owner {
                        parent = tree.parent(parent).ok_or_else(damaged)?;
                        up += 1;
                    }
                    let drive = all_drives && owner == base;
                    encode(tree, id, up, drive, &mut out);
                    count += 1;
                    if let Some(place) = wanted.get_mut(&id) {
                        *place = count;
                    }
                    if tree.is_dir(id) {
                        parent = id;
                    }
                    current = id;
                }
            }
            file.write_bytes(&out)?;
            done.store(count, Ordering::Relaxed);
            if finished {
                break;
            }
        }
        out.clear();
        out.push(END);
        put(&mut out, count);
        let data = read_data(shared);
        if data.revision != revision {
            return Err(busy());
        }
        let tree = &data.tree;
        out.push(u8::from(tree.has_gap(base)) | u8::from(!tree.is_sealed(base)) << 1);
        put(&mut out, data.issues.len() as u64);
        for issue in &data.issues {
            put(&mut out, wanted[&issue.node]);
            let kind = KINDS.iter().position(|&k| k == issue.kind).unwrap_or(6);
            out.push(kind as u8);
            put(
                &mut out,
                issue.os_code.map_or(0, |c| u64::from(c as u32) + 1),
            );
        }
        drop(data);
        file.write_bytes(&out)?;
        file.finish(target)
    }
}

fn open(path: &Path) -> io::Result<(Input<BufReader<File>>, Header)> {
    let mut input = Input(BufReader::with_capacity(1 << 20, File::open(path)?));
    let mut marker = [0; 8];
    input.0.read_exact(&mut marker).map_err(|_| damaged())?;
    if &marker != MARKER {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            tr!("this is not a scan file of this app"),
        ));
    }
    let mut len = [0; 4];
    input.0.read_exact(&mut len)?;
    let len = u32::from_le_bytes(len) as usize;
    if len > 1 << 20 {
        return Err(damaged());
    }
    let mut text = vec![0; len];
    input.0.read_exact(&mut text)?;
    let v: Value = serde_json::from_slice(&text).map_err(|_| damaged())?;
    let root = PathBuf::from(v["root"].as_str().ok_or_else(damaged)?);
    if !root.as_os_str().is_empty() && !root.is_absolute() {
        return Err(damaged());
    }
    let header = Header {
        root,
        when: v["when"]
            .as_u64()
            .map_or(0, |n| n.min(u32::MAX.into()) as u32),
        elapsed_ms: v["elapsed_ms"]
            .as_f64()
            .filter(|ms| ms.is_finite() && *ms >= 0.)
            .unwrap_or(0.),
        mft: v["mft"].as_bool().unwrap_or(false),
    };
    Ok((input, header))
}

/// Reads only the header.
pub fn header(path: &Path) -> io::Result<Header> {
    open(path).map(|(_, header)| header)
}

/// Fills an empty result with the stored entries.
pub(crate) fn load(path: &Path, shared: &SharedData, cancel: &AtomicBool) -> io::Result<Header> {
    let (mut input, header) = open(path)?;
    let all_drives = header.root.as_os_str().is_empty();
    let base = read_data(shared).tree.root();
    // Open folders on the way to the next entry, with whether they are complete.
    let mut stack = vec![(base, false)];
    let mut ids = Vec::new();
    let mut batch = Batch::default();
    let mut depth = 1;
    let mut ended = false;
    while !ended {
        if cancel.load(Ordering::Relaxed) {
            return Err(io::ErrorKind::Interrupted.into());
        }
        // The file is read first, so the window never waits for its disk.
        ended = batch.read(&mut input, all_drives, &mut depth)?;
        let mut data = write_data(shared);
        let tree = &mut data.tree;
        let mut names = &batch.names[..];
        for entry in &batch.entries {
            for (folder, complete) in stack.drain(stack.len() - entry.up..) {
                if complete {
                    tree.seal_dir(folder);
                }
            }
            let (name, rest) = names.split_at(entry.len);
            names = rest;
            let parent = stack.last().ok_or_else(damaged)?.0;
            let id = if entry.flags & DIR != 0 {
                let id = tree.add_dir(parent, name);
                tree.set_attributes(id, entry.meta.attributes);
                stack.push((id, entry.flags & OPEN == 0));
                id
            } else {
                tree.add_file_with(parent, name, entry.bytes, entry.meta)
            };
            if entry.flags & GAP != 0 {
                tree.mark_gap(id);
            }
            ids.push(id);
        }
        tree.finalize();
        data.recount();
    }
    if input.number()? != ids.len() as u64 {
        return Err(damaged());
    }
    let root = input.byte()?;
    {
        let mut data = write_data(shared);
        for (folder, complete) in stack.drain(1..) {
            if complete {
                data.tree.seal_dir(folder);
            }
        }
        if root & 2 == 0 {
            data.tree.seal_dir(base);
        }
        if root & 1 != 0 {
            data.tree.mark_gap(base);
        }
    }
    let mut found = Vec::new();
    let issues = input.number()?;
    for _ in 0..issues {
        let place = usize::try_from(input.number()?).map_err(|_| damaged())?;
        let kind = KINDS
            .get(usize::from(input.byte()?))
            .copied()
            .ok_or_else(damaged)?;
        let code = input.number()?;
        let node = match place {
            0 => base,
            n => *ids.get(n - 1).ok_or_else(damaged)?,
        };
        found.push(CoverageIssue {
            node,
            kind,
            os_code: code.checked_sub(1).map(|c| c as u32 as i32),
        });
    }
    write_data(shared).issues = found;
    Ok(header)
}

struct Entry {
    flags: u8,
    /// Folders to leave before this entry.
    up: usize,
    /// Units of its name in the batch.
    len: usize,
    bytes: Option<u64>,
    meta: FileMeta,
}

/// Entries read ahead of adding them to the tree.
#[derive(Default)]
struct Batch {
    entries: Vec<Entry>,
    names: Vec<u16>,
}

impl Batch {
    /// Reads the next entries and tells whether they were the last ones.
    fn read<R: BufRead>(
        &mut self,
        input: &mut Input<R>,
        all_drives: bool,
        depth: &mut usize,
    ) -> io::Result<bool> {
        self.entries.clear();
        self.names.clear();
        let mut name = Vec::new();
        for _ in 0..STEP {
            let flags = input.byte()?;
            if flags == END {
                return Ok(true);
            }
            let up = usize::try_from(input.number()?).map_err(|_| damaged())?;
            if up >= *depth || *depth > MAX_DEPTH {
                return Err(damaged());
            }
            *depth -= up;
            input.name(flags & WIDE != 0, all_drives && *depth == 1, &mut name)?;
            let attributes = input.small()?;
            let (mut bytes, mut modified, mut space) = (None, 0, None);
            if flags & DIR != 0 {
                *depth += 1;
            } else {
                modified = input.small()?;
                if flags & SIZED != 0 {
                    bytes = Some(input.number()?);
                }
                if flags & ALLOCATED != 0 {
                    space = Some(input.number()?);
                }
            }
            self.names.extend_from_slice(&name);
            self.entries.push(Entry {
                flags,
                up,
                len: name.len(),
                bytes,
                meta: FileMeta {
                    attributes,
                    modified,
                    space: Space::new(space),
                },
            });
        }
        Ok(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scan::{ScanData, ScanId};

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().collect()
    }

    fn sample() -> SharedData {
        let mut data = ScanData::new(ScanId::next());
        let tree = &mut data.tree;
        let root = tree.root();
        let meta = |modified, space| FileMeta {
            attributes: 0x20,
            modified,
            space: Space::new(space),
        };
        let a = tree.add_dir(root, &wide("a"));
        tree.set_attributes(a, 0x12);
        let deep = tree.add_dir(a, &wide("głęboko"));
        tree.add_file_with(deep, &wide("x.bin"), Some(5000), meta(100, Some(8192)));
        let lost = tree.add_file_with(deep, &wide("bez rozmiaru"), None, meta(0, None));
        tree.add_file_with(root, &wide("rzadki.img"), Some(1 << 40), meta(7, Some(0)));
        let closed = tree.add_dir(root, &wide("zamknięty"));
        // Never opened, which alone makes it incomplete.
        tree.add_dir(root, &wide("nieotwarty"));
        for id in [deep, a, closed, root] {
            tree.seal_dir(id);
        }
        tree.mark_gap(closed);
        tree.finalize();
        data.issues = vec![
            CoverageIssue {
                node: closed,
                kind: IssueKind::AccessDenied,
                os_code: Some(5),
            },
            CoverageIssue {
                node: lost,
                kind: IssueKind::UnknownSize,
                os_code: None,
            },
        ];
        data.phase = ScanPhase::Partial;
        data.elapsed_ms = Some(12.5);
        SharedData::new(data)
    }

    fn picture(data: &ScanData) -> Vec<String> {
        let tree = &data.tree;
        let mut id = tree.root();
        let mut lines = vec![format!("{:?} {:?}", tree.total(id), tree.dir_stats(id))];
        while let Some(next) = tree.next_in(tree.root(), id) {
            id = next;
            lines.push(format!(
                "{} {:?} {:?} {:?} {:#x} {:?}",
                tree.path(id, Path::new("X:\\r")).display(),
                tree.total(id),
                tree.modified(id),
                tree.allocated(id),
                tree.attributes(id),
                tree.dir_stats(id),
            ));
        }
        lines
    }

    fn target(label: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "disk-archive-{}-{label}.adskan",
            std::process::id()
        ))
    }

    fn write(label: &str) -> (SharedData, PathBuf) {
        let shared = sample();
        let path = target(label);
        let (done, stop) = (AtomicU64::new(0), AtomicBool::new(false));
        save(&shared, Path::new("X:\\r"), 77, &path, &done, &stop).unwrap();
        assert_eq!(done.into_inner(), 7);
        (shared, path)
    }

    fn read(path: &Path) -> io::Result<(Header, ScanData)> {
        let fresh = SharedData::new(ScanData::new(ScanId::next()));
        let header = load(path, &fresh, &AtomicBool::new(false))?;
        let mut data = fresh.into_inner().unwrap();
        data.tree.finalize();
        Ok((header, data))
    }

    #[test]
    fn a_stored_scan_comes_back_unchanged() {
        let (shared, path) = write("round");
        let (header, data) = read(&path).unwrap();
        assert_eq!(header, super::header(&path).unwrap());
        assert_eq!((header.when, header.elapsed_ms), (77, 12.5));
        assert_eq!(header.root, Path::new("X:\\r"));
        let before = read_data(&shared);
        assert_eq!(picture(&before), picture(&data));
        let names = |d: &ScanData| -> Vec<_> {
            d.issues
                .iter()
                .map(|i| (d.tree.name(i.node).to_vec(), i.kind, i.os_code))
                .collect()
        };
        assert_eq!(names(&before), names(&data));
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn cut_and_foreign_files_are_refused() {
        let (_, path) = write("cut");
        let bytes = std::fs::read(&path).unwrap();
        for len in 0..bytes.len() {
            std::fs::write(&path, &bytes[..len]).unwrap();
            assert!(read(&path).is_err(), "{len}");
        }
        std::fs::write(&path, b"PK\x03\x04 something else").unwrap();
        assert!(header(&path).is_err());
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn names_of_other_systems_are_stored_harmlessly() {
        let mut data = ScanData::new(ScanId::next());
        let root = data.tree.root();
        data.tree.add_file(root, &wide("12:30.txt"), Some(1));
        data.tree.add_file(root, &wide("..\\x"), Some(1));
        data.tree.seal_dir(root);
        data.tree.finalize();
        let shared = SharedData::new(data);
        let path = target("names");
        let (done, stop) = (AtomicU64::new(0), AtomicBool::new(false));
        let store = || save(&shared, Path::new("X:\\"), 1, &path, &done, &stop);
        assert!(store().is_err(), "a scan still running");
        write_data(&shared).phase = ScanPhase::RootFailed;
        assert!(store().is_err(), "a failed scan");
        write_data(&shared).phase = ScanPhase::Complete;
        store().unwrap();
        let (_, data) = read(&path).unwrap();
        let names: Vec<_> = data
            .tree
            .children(data.tree.root())
            .map(|id| String::from_utf16_lossy(data.tree.name(id)))
            .collect();
        assert_eq!(names, ["12\u{FFFD}30.txt", "..\u{FFFD}x"]);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn values_split_between_buffers_are_read_whole() {
        let mut bytes = Vec::new();
        put(&mut bytes, 300);
        put(&mut bytes, 9);
        bytes.extend(b"plik1.txt");
        put(&mut bytes, 2);
        bytes.extend("ż1".encode_utf16().flat_map(u16::to_le_bytes));
        for capacity in 1..=bytes.len() {
            let mut input = Input(BufReader::with_capacity(capacity, &bytes[..]));
            let mut name = Vec::new();
            assert_eq!(input.number().unwrap(), 300);
            input.name(false, false, &mut name).unwrap();
            assert_eq!(String::from_utf16_lossy(&name), "plik1.txt");
            input.name(true, false, &mut name).unwrap();
            assert_eq!(String::from_utf16_lossy(&name), "ż1");
            let end = input.byte().unwrap_err();
            assert_eq!(end.kind(), io::ErrorKind::UnexpectedEof);
        }
    }

    #[test]
    fn names_cannot_lead_outside_the_scanned_folder() {
        let check = |text: &str, drive| {
            let mut bytes = Vec::new();
            put(&mut bytes, text.len() as u64);
            bytes.extend(text.bytes());
            Input(&bytes[..])
                .name(false, drive, &mut Vec::new())
                .is_ok()
        };
        assert!(check("plik.txt", false) && check("...", false));
        for bad in ["..", ".", "a\\b", "a/b", "C:\\", "", "a:b"] {
            assert!(!check(bad, false), "{bad}");
        }
        assert!(check("C:\\", true) && !check("..\\", true));
    }
}
