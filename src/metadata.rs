//! Metadata sampled on demand. No file data or directory enumeration here.
use crate::{
    app::format_bytes,
    scan::{ScanId, SharedData},
    tree::NodeId,
    windows::metadata_handle,
};
use std::{
    collections::HashMap,
    os::windows::io::AsRawHandle,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};
use windows_sys::{
    Wdk::Storage::FileSystem::{FILE_EA_INFORMATION, FileEaInformation, NtQueryInformationFile},
    Win32::{
        Foundation::{FILETIME, SYSTEMTIME},
        Storage::FileSystem::*,
        System::{
            IO::IO_STATUS_BLOCK,
            Time::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTime},
        },
    },
};

pub struct Info {
    pub summary: String,
    pub lines: Vec<String>,
}

/// Maximum number of inspected nodes kept in [`Cache`].
const CACHE_CAPACITY: usize = 1000;

struct CacheNode {
    info: Info,
    /// More recently used neighbour; `None` for the head.
    prev: Option<NodeId>,
    /// Less recently used neighbour; `None` for the tail.
    next: Option<NodeId>,
}

#[derive(Default)]
pub struct Cache {
    pub generation: Option<ScanId>,
    entries: HashMap<NodeId, CacheNode>,
    /// Most recently used entry.
    head: Option<NodeId>,
    /// Least recently used entry, evicted first.
    tail: Option<NodeId>,
}
impl Cache {
    pub fn memory(&self) -> (usize, usize) {
        let strings = self
            .entries
            .values()
            .map(|node| {
                let i = &node.info;
                i.summary.capacity()
                    + i.lines.capacity() * size_of::<String>()
                    + i.lines.iter().map(String::capacity).sum::<usize>()
            })
            .sum::<usize>();
        let entries = self.entries.capacity() * size_of::<(NodeId, CacheNode)>();
        (self.entries.len(), entries + strings)
    }
    pub fn get(&self, id: NodeId) -> Option<&Info> {
        self.peek(id)
    }
    /// Reads a cached entry without refreshing its LRU position.
    pub(crate) fn peek(&self, id: NodeId) -> Option<&Info> {
        self.entries.get(&id).map(|node| &node.info)
    }
    pub fn insert(&mut self, id: NodeId, value: Info) {
        if let Some(node) = self.entries.get_mut(&id) {
            node.info = value;
            if self.head != Some(id) {
                self.unlink(id);
                self.push_front(id);
            }
            return;
        }
        self.entries.insert(
            id,
            CacheNode {
                info: value,
                prev: None,
                next: None,
            },
        );
        self.push_front(id);
        while self.entries.len() > CACHE_CAPACITY {
            let Some(lru) = self.tail else { break };
            self.unlink(lru);
            self.entries.remove(&lru);
        }
    }
    pub fn touch(&mut self, id: NodeId) -> bool {
        if !self.entries.contains_key(&id) {
            return false;
        }
        if self.head != Some(id) {
            self.unlink(id);
            self.push_front(id);
        }
        true
    }
    /// Removes `id` from the recency list without dropping its map entry.
    fn unlink(&mut self, id: NodeId) {
        let Some(node) = self.entries.get(&id) else {
            return;
        };
        let prev = node.prev;
        let next = node.next;
        if let Some(prev) = prev {
            if let Some(node) = self.entries.get_mut(&prev) {
                node.next = next;
            }
        } else {
            self.head = next;
        }
        if let Some(next) = next {
            if let Some(node) = self.entries.get_mut(&next) {
                node.prev = prev;
            }
        } else {
            self.tail = prev;
        }
        if let Some(node) = self.entries.get_mut(&id) {
            node.prev = None;
            node.next = None;
        }
    }
    /// Inserts an already mapped, unlinked entry at the head.
    fn push_front(&mut self, id: NodeId) {
        let old_head = self.head;
        if let Some(node) = self.entries.get_mut(&id) {
            node.prev = None;
            node.next = old_head;
        }
        if let Some(head) = old_head {
            if let Some(node) = self.entries.get_mut(&head) {
                node.prev = Some(id);
            }
        } else {
            self.tail = Some(id);
        }
        self.head = Some(id);
    }
}

pub struct Pending {
    pub id: NodeId,
    pub cancel: Arc<AtomicBool>,
    pub _task: gpui::Task<()>,
}
impl Drop for Pending {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

/// Local date and time of a Unix timestamp, to the minute.
pub fn stamp(unix: u32) -> String {
    let mut text = date((i64::from(unix) + 11_644_473_600) * 10_000_000);
    if unix == 0 {
        return "—".into();
    }
    if text.len() == 19 {
        text.truncate(16);
    }
    text
}

fn date(t: i64) -> String {
    if t <= 0 {
        return "—".into();
    }
    let ft = FILETIME {
        dwLowDateTime: t as u32,
        dwHighDateTime: (t >> 32) as u32,
    };
    let mut utc = SYSTEMTIME::default();
    let mut local = SYSTEMTIME::default();
    // Both outputs have the required layout. Null selects the machine's time zone.
    if unsafe {
        FileTimeToSystemTime(&ft, &mut utc) == 0
            || SystemTimeToTzSpecificLocalTime(std::ptr::null(), &utc, &mut local) == 0
    } {
        return "—".into();
    }
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        local.wYear, local.wMonth, local.wDay, local.wHour, local.wMinute, local.wSecond
    )
}

fn attributes(bits: u32) -> String {
    let labels = [
        (FILE_ATTRIBUTE_READONLY, "tylko do odczytu"),
        (FILE_ATTRIBUTE_HIDDEN, "ukryty"),
        (FILE_ATTRIBUTE_SYSTEM, "systemowy"),
        (FILE_ATTRIBUTE_DIRECTORY, "folder"),
        (FILE_ATTRIBUTE_ARCHIVE, "archiwalny"),
        (FILE_ATTRIBUTE_NORMAL, "zwykły"),
        (FILE_ATTRIBUTE_TEMPORARY, "tymczasowy"),
        (FILE_ATTRIBUTE_SPARSE_FILE, "rzadki"),
        (FILE_ATTRIBUTE_REPARSE_POINT, "reparse"),
        (FILE_ATTRIBUTE_COMPRESSED, "skompresowany"),
        (FILE_ATTRIBUTE_OFFLINE, "offline"),
        (FILE_ATTRIBUTE_NOT_CONTENT_INDEXED, "bez indeksowania"),
        (FILE_ATTRIBUTE_ENCRYPTED, "szyfrowany"),
        (FILE_ATTRIBUTE_INTEGRITY_STREAM, "integralność"),
        (FILE_ATTRIBUTE_NO_SCRUB_DATA, "bez oczyszczania"),
        (FILE_ATTRIBUTE_PINNED, "przypięty"),
        (FILE_ATTRIBUTE_UNPINNED, "odpięty"),
        (FILE_ATTRIBUTE_RECALL_ON_OPEN, "pobieranie przy otwarciu"),
        (
            FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS,
            "pobieranie przy odczycie",
        ),
    ];
    let list = labels
        .iter()
        .filter_map(|(flag, s)| (bits & flag != 0).then_some(*s))
        .collect::<Vec<_>>()
        .join(", ");
    format!("Atrybuty {bits:#010X} · {list}")
}

fn query(path: &Path, dir: bool, info: &mut Info) -> std::io::Result<()> {
    let handle = metadata_handle(path)?;
    let h = handle.as_raw_handle();
    // Keep the output type paired with each information class. Unsupported fields
    // are omitted independently, e.g. on volumes without extended IDs.
    macro_rules! read_info {
        ($class:ident,$ty:ty) => {{
            let mut value = <$ty>::default();
            // SAFETY: the live handle and matching fixed-size output outlive the call.
            (unsafe {
                GetFileInformationByHandleEx(
                    h,
                    $class,
                    (&raw mut value).cast(),
                    size_of::<$ty>() as u32,
                )
            } != 0)
                .then_some(value)
        }};
    }
    let need_attrs = info.lines.is_empty();
    if let Some(b) = read_info!(FileBasicInfo, FILE_BASIC_INFO) {
        let modified = date(b.LastWriteTime);
        info.summary = format!("Zapis {modified}");
        info.lines.extend([
            format!("Utworzono {}", date(b.CreationTime)),
            format!("Zapis {modified}"),
            format!("Dostęp {}", date(b.LastAccessTime)),
            format!("Zmiana {}", date(b.ChangeTime)),
        ]);
        if need_attrs {
            info.lines.push(attributes(b.FileAttributes));
        }
    }
    if let Some(s) = read_info!(FileStandardInfo, FILE_STANDARD_INFO)
        && !dir
        && !s.Directory
    {
        if let Ok(bytes) = u64::try_from(s.AllocationSize) {
            let size = format!("Przydzielono {}", format_bytes(u128::from(bytes)));
            info.summary = format!("{size} · {}", info.summary);
            info.lines.push(size);
            info.lines.push(format!(
                "Przydział − rozmiar {:+} B",
                i128::from(bytes) - i128::from(s.EndOfFile)
            ));
        }
        info.lines
            .push(format!("Dowiązania twarde {}", s.NumberOfLinks));
    }
    if let Some(t) = read_info!(FileAttributeTagInfo, FILE_ATTRIBUTE_TAG_INFO)
        && t.ReparseTag != 0
    {
        info.lines
            .push(format!("Tag reparse {:#010X}", t.ReparseTag));
    }
    if let Some(i) = read_info!(FileIdInfo, FILE_ID_INFO) {
        info.lines
            .push(format!("Wolumin {:016X}", i.VolumeSerialNumber));
        let id = u128::from_le_bytes(i.FileId.Identifier);
        info.lines
            .push(format!("ID {:016X} {:016X}", id >> 64, id as u64));
    }
    let mut ea = FILE_EA_INFORMATION::default();
    let mut io = IO_STATUS_BLOCK::default();
    // SAFETY: synchronous handle and matching fixed-size FileEaInformation output.
    if unsafe {
        NtQueryInformationFile(
            h,
            &mut io,
            (&raw mut ea).cast(),
            size_of_val(&ea) as u32,
            FileEaInformation,
        )
    } == 0
    {
        info.lines
            .push(format!("Rozszerzone atrybuty {} B", ea.EaSize));
    }
    Ok(())
}

pub fn inspect(data: &SharedData, root: &Path, id: NodeId, cancel: &AtomicBool) -> Option<Info> {
    let (path, dir, bits, partial, stats) = {
        let d = data.read().ok()?;
        let t = &d.tree;
        if !t.contains(id) {
            return None;
        }
        (
            t.path(id, root),
            t.is_dir(id),
            t.attributes(id),
            t.total(id).incomplete,
            t.dir_stats(id),
        )
    };
    let mut info = Info {
        summary: String::new(),
        lines: Vec::new(),
    };
    if bits != 0 {
        info.lines.push(attributes(bits));
    }
    if cancel.load(Ordering::Relaxed) {
        return None;
    }
    if !path.as_os_str().is_empty() && query(&path, dir, &mut info).is_err() {
        info.summary = "Metadane niedostępne".into();
        info.lines.push(info.summary.clone());
    }
    if dir {
        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        let stats = stats.unwrap_or_default();
        let suffix = if partial { " · niepełne" } else { "" };
        info.summary = format!("Pliki {} · foldery {}{suffix}", stats.files, stats.folders);
        info.lines.insert(0, info.summary.clone());
        info.lines
            .insert(1, format!("Puste pliki {}", stats.empty_files));
        if stats.files > 0 {
            if stats.unallocated == 0 {
                let size = format_bytes(u128::from(stats.allocated));
                info.lines.insert(2, format!("Na dysku {size}"));
            }
            info.lines
                .insert(2, format!("Najnowsza zmiana pliku {}", stamp(stats.newest)));
        }
        if let Some(avg) = stats.bytes.checked_div(u128::from(stats.known_files)) {
            info.lines
                .insert(2, format!("Średni plik {}", format_bytes(avg)));
        }
    }
    Some(info)
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::scan::ScanData;

    fn info(summary: &str) -> Info {
        Info {
            summary: summary.into(),
            lines: Vec::new(),
        }
    }

    fn node_ids(count: usize) -> (crate::tree::Tree, Vec<NodeId>) {
        let mut t = crate::tree::Tree::new();
        let root = t.root();
        let ids = (0..count)
            .map(|i| t.add_file(root, &[u16::from(b'f'), i as u16], Some(0)))
            .collect();
        (t, ids)
    }

    #[test]
    fn metadata_cache_retains_recent_items_and_evicts_old_ones() {
        let (_t, ids) = node_ids(CACHE_CAPACITY + 1);
        let mut c = Cache::default();
        for &id in &ids[..CACHE_CAPACITY] {
            c.insert(id, info(""));
        }
        assert!(c.touch(ids[0]));
        c.insert(ids[CACHE_CAPACITY], info(""));
        assert!(c.get(ids[0]).is_some());
        assert!(c.get(ids[1]).is_none());
        assert_eq!(c.memory().0, CACHE_CAPACITY);
    }

    #[test]
    fn peek_and_get_read_without_refreshing_lru_order() {
        let (_t, ids) = node_ids(CACHE_CAPACITY + 1);
        let mut c = Cache::default();
        for &id in &ids[..CACHE_CAPACITY] {
            c.insert(id, info(""));
        }
        assert!(c.peek(ids[0]).is_some());
        assert!(c.get(ids[0]).is_some());
        assert!(c.peek(ids[CACHE_CAPACITY]).is_none());
        c.insert(ids[CACHE_CAPACITY], info(""));
        assert!(c.peek(ids[0]).is_none());
        assert!(c.peek(ids[1]).is_some());
        assert!(c.peek(ids[CACHE_CAPACITY]).is_some());
    }

    #[test]
    fn touch_moves_hit_to_front_and_ignores_missing() {
        let (_t, ids) = node_ids(CACHE_CAPACITY + 1);
        let mut c = Cache::default();
        for &id in &ids[..CACHE_CAPACITY] {
            c.insert(id, info(""));
        }
        assert!(!c.touch(ids[CACHE_CAPACITY]));
        assert!(c.touch(ids[0]));
        assert!(c.touch(ids[0]));
        c.insert(ids[CACHE_CAPACITY], info(""));
        assert!(c.get(ids[0]).is_some());
        assert!(c.get(ids[1]).is_none());
        assert_eq!(c.memory().0, CACHE_CAPACITY);
    }

    #[test]
    fn insert_existing_updates_value_and_refreshes_position() {
        let (_t, ids) = node_ids(CACHE_CAPACITY + 1);
        let mut c = Cache::default();
        for &id in &ids[..CACHE_CAPACITY] {
            c.insert(id, info(""));
        }
        c.insert(ids[0], info("updated"));
        assert_eq!(c.memory().0, CACHE_CAPACITY);
        c.insert(ids[CACHE_CAPACITY], info("new"));
        assert_eq!(c.get(ids[0]).unwrap().summary, "updated");
        assert!(c.get(ids[1]).is_none());
        assert_eq!(c.get(ids[CACHE_CAPACITY]).unwrap().summary, "new");
        assert_eq!(c.memory().0, CACHE_CAPACITY);
    }

    #[test]
    fn memory_counts_entries_and_reports_their_storage() {
        let (_t, ids) = node_ids(1);
        let mut c = Cache::default();
        assert_eq!(c.memory(), (0, 0));
        c.insert(ids[0], info("abc"));
        let (count, bytes) = c.memory();
        assert_eq!(count, 1);
        assert!(bytes > 0);
    }

    #[test]
    fn inspect_walks_directories_across_lock_batches() {
        let mut data = ScanData::new(ScanId::next());
        let root_id = data.tree.root();
        let dir = data.tree.add_dir(root_id, &[u16::from(b'd')]);
        let count = 16_384 + 37;
        for index in 0..count {
            let bytes = (index as u32).to_le_bytes();
            let name = [u16::from(b'f'), u16::from(bytes[0]), u16::from(bytes[1])];
            data.tree.add_file(dir, &name, Some(10));
        }
        data.tree.seal_dir(dir);
        data.tree.finalize();
        let data = SharedData::new(data);
        let root = std::env::temp_dir().join(format!(
            "analizator-dysku-missing-root-{}",
            std::process::id()
        ));
        let cancel = AtomicBool::new(false);
        let info = inspect(&data, &root, dir, &cancel).unwrap();
        assert_eq!(info.summary, format!("Pliki {count} · foldery 0"));
        assert_eq!(info.lines[0], info.summary);
        assert_eq!(info.lines[1], "Puste pliki 0");
        assert!(info.lines[2].starts_with("Średni plik "));
        cancel.store(true, Ordering::Relaxed);
        assert!(inspect(&data, &root, dir, &cancel).is_none());
    }

    #[test]
    fn inspect_directory_uses_tree_statistics() {
        let mut data = ScanData::new(ScanId::next());
        let root_id = data.tree.root();
        let dir = data.tree.add_dir(root_id, &[u16::from(b'd')]);
        let sub = data.tree.add_dir(dir, &[u16::from(b's')]);
        data.tree.add_file(dir, &[u16::from(b'z')], Some(0));
        data.tree
            .add_file(dir, &[u16::from(b'f'), u16::from(b'5')], Some(5));
        data.tree.add_file(dir, &[u16::from(b'u')], None);
        data.tree.add_file(sub, &[u16::from(b't')], Some(10));
        for id in [root_id, dir, sub] {
            data.tree.seal_dir(id);
        }
        data.tree.finalize();
        let data = SharedData::new(data);
        let root = std::env::temp_dir().join(format!(
            "analizator-dysku-missing-root-{}-nested",
            std::process::id()
        ));
        let cancel = AtomicBool::new(false);

        let info = inspect(&data, &root, dir, &cancel).unwrap();
        assert_eq!(info.summary, "Pliki 4 · foldery 1 · niepełne");
        assert_eq!(info.lines[0], info.summary);
        assert_eq!(info.lines[1], "Puste pliki 1");
        assert_eq!(
            info.lines[2],
            format!("Średni plik {}", crate::app::format_bytes(5))
        );

        let info = inspect(&data, &root, sub, &cancel).unwrap();
        assert_eq!(info.summary, "Pliki 1 · foldery 0");
        assert_eq!(info.lines[1], "Puste pliki 0");
        assert_eq!(
            info.lines[2],
            format!("Średni plik {}", crate::app::format_bytes(10))
        );
    }
}
