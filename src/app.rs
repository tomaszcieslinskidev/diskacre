//! Headless application state for the disk analysis view.
//!
//! The module owns the scan session, navigation, filters, map layout requests,
//! focus and keyboard handling. It does not depend on GPUI, so it can be tested
//! without a window.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::filter::{
    Coverage, Details, DetailsSubject, Filter, FilterDraft, FilterView, issue_details, node_details,
};
use crate::layout::{LayoutKey, NestedConfig, NestedLayoutStore, NestedSnapshot, TileId};
use crate::scan::{
    ScanData, ScanId, ScanPhase, ScanSession, SharedData, TerminalStatus, read_data, write_data,
};
use crate::tree::{NodeId, Tree};
use crate::view::{
    self, Direct, Job, Map, MapRequest, Progress, RowKey, allocated_of, modified_of, node_weight,
};

pub const MAX_MAP_LEVELS: u8 = 8;
const DEFAULT_MAP_LEVELS: u8 = 2;
/// Minimum time between view rebuilds while a scan is still running.
const VIEW_REFRESH_INTERVAL: Duration = Duration::from_millis(150);
/// Folders with at most this many entries below them are built at once. That
/// takes less time than handing them to another thread.
const SMALL_FOLDER: u64 = 4096;
/// Longest wait of the interface for a view built in the background.
const VIEW_BUDGET: Duration = Duration::from_millis(4);
/// Number of recently computed layouts kept for instant navigation.
const LAYOUT_CACHE_LIMIT: usize = 6;
/// Largest number of rows marked at once.
const MARK_LIMIT: usize = 100_000;
/// Marks a scan of all drives in the saved history. It is never shown.
pub const ALL_DRIVES: &str = "Wszystkie dyski";

/// Path from the history as the user reads it.
pub fn place_name(path: &str) -> &str {
    if path == ALL_DRIVES {
        tr!("All drives")
    } else {
        path
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ViewMode {
    List,
    Map,
    Split,
}

impl ViewMode {
    pub fn shows_map(self) -> bool {
        self != Self::List
    }
    pub fn shows_list(self) -> bool {
        self != Self::Map
    }
}

/// Tab order: Source, FilterName, FilterExtension, FilterMinimum, Results, Details, Issues.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Focus {
    Source,
    FilterName,
    FilterExtension,
    FilterMinimum,
    Results,
    Details,
    Issues,
}

impl Focus {
    pub const ALL: [Focus; 7] = [
        Focus::Source,
        Focus::FilterName,
        Focus::FilterExtension,
        Focus::FilterMinimum,
        Focus::Results,
        Focus::Details,
        Focus::Issues,
    ];

    pub fn next(self) -> Focus {
        let index = Focus::ALL
            .iter()
            .position(|focus| *focus == self)
            .unwrap_or(0);
        Focus::ALL[(index + 1) % Focus::ALL.len()]
    }

    pub fn previous(self) -> Focus {
        let index = Focus::ALL
            .iter()
            .position(|focus| *focus == self)
            .unwrap_or(0);
        Focus::ALL[(index + Focus::ALL.len() - 1) % Focus::ALL.len()]
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Selection {
    Node(NodeId),
    Issue(usize),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Location {
    pub folder: NodeId,
    pub selected: Option<Selection>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum FilterField {
    Name,
    Extension,
    Minimum,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Row {
    pub files: u64,
    pub share: Option<u16>,
    pub allocated: Option<u64>,
    /// Unix seconds, the newest file for folders. Zero when unknown.
    pub modified: u32,
    pub id: NodeId,
    pub name: String,
    pub is_dir: bool,
    pub bytes: Option<u64>,
    pub size_text: String,
    pub is_unresolved: bool,
    pub in_map: bool,
    pub extension: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Crumb {
    pub id: NodeId,
    pub label: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StatusView {
    pub phase_label: String,
    pub show_result_detail: bool,
    pub detail: String,
    pub files: u64,
    pub directories: u64,
    pub bytes_text: String,
    pub can_cancel: bool,
    pub can_start: bool,
    pub has_result: bool,
    pub issues: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IssueRow {
    pub index: usize,
    pub path: String,
    pub reason: String,
}

/// Display metadata for a map tile, derived once per layout snapshot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TileMeta {
    /// Tenths of a percent of known matched bytes, for level zero only.
    pub share_tenths: Option<u16>,
    pub expanded: bool,
    pub name: String,
    pub size_text: String,
    pub is_dir: bool,
    pub files: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SortColumn {
    #[default]
    Size,
    Name,
    Files,
    Allocated,
    Modified,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RowOrder {
    pub column: SortColumn,
    pub ascending: bool,
}

struct VisibleRows {
    start: usize,
    rows: Rc<Vec<Row>>,
}
impl ViewCache {
    /// Row position of `id` in the current view. Rows take eight bytes each, so
    /// even a long list is scanned faster than an index could be built.
    fn index_of(&self, id: NodeId) -> Option<usize> {
        if let Some((known, index)) = self.lookup.get()
            && known == id
        {
            return index;
        }
        let index = self.rows.iter().position(|row| row.id == id);
        self.lookup.set(Some((id, index)));
        index
    }
}

/// Cached issue rows for one generation, root and scan mode. Issues only grow
/// within a generation, so a refresh appends the new entries only.
struct IssueRowsCache {
    generation: ScanId,
    root: Option<PathBuf>,
    all_drives: bool,
    count: usize,
    rows: Rc<Vec<IssueRow>>,
}
/// Cached view data computed once per (generation, data revision, folder,
/// filter revision) key so repeated UI queries do not relock and recompute.
struct ViewCache {
    generation: ScanId,
    data_revision: u64,
    folder: Option<NodeId>,
    filter_revision: u64,
    order: RowOrder,
    has_data: bool,
    /// Older rows, or none, shown while the right ones are being built.
    provisional: bool,
    rows: Rc<Vec<RowKey>>,
    visible: RefCell<Option<VisibleRows>>,
    /// Result of the last search for a row.
    lookup: Cell<Option<(NodeId, Option<usize>)>>,
    view: Arc<FilterView>,
    coverage: Rc<Coverage>,
    breadcrumb: Rc<Vec<Crumb>>,
    path_text: String,
    status: Rc<StatusView>,
}

/// What a list built in the background depends on.
#[derive(Clone, Copy, PartialEq, Eq)]
struct ListKey {
    generation: ScanId,
    folder: NodeId,
    filter_revision: u64,
    order: RowOrder,
    /// Data revision, except while a scan runs. Then any revision will do.
    revision: Option<u64>,
}

struct BuiltList {
    view: Arc<FilterView>,
    rows: Vec<RowKey>,
}

/// Cached details panel projection and explorer availability for one key.
struct DetailsCache {
    generation: ScanId,
    data_revision: u64,
    folder: Option<NodeId>,
    filter_revision: u64,
    selection: Option<Selection>,
    details: Option<Details>,
    can_explore: bool,
}

impl DetailsCache {
    fn matches(
        &self,
        generation: Option<ScanId>,
        data_revision: u64,
        folder: Option<NodeId>,
        filter_revision: u64,
        selection: Option<Selection>,
    ) -> bool {
        generation.is_none_or(|generation| self.generation == generation)
            && self.data_revision == data_revision
            && self.folder == folder
            && self.filter_revision == filter_revision
            && self.selection == selection
    }
}

/// "123 B", "1.5 KiB", "2.0 GiB" with the decimal mark of the language.
pub fn format_bytes(bytes: u128) -> String {
    for (unit, scale) in [
        ("TiB", 1_u128 << 40),
        ("GiB", 1_u128 << 30),
        ("MiB", 1_u128 << 20),
        ("KiB", 1_u128 << 10),
    ] {
        if bytes >= scale {
            return crate::lang::decimal(format!("{:.1} {unit}", bytes as f64 / scale as f64));
        }
    }
    format!("{bytes} B")
}

/// Number with the thousands separator of the language: 18204 -> "18,204".
pub fn format_count(value: u64) -> String {
    let separator = crate::lang::thousands();
    let digits = value.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3 * separator.len_utf8());
    let first = digits.len() % 3;
    if first > 0 {
        out.push_str(&digits[..first]);
    }
    let mut rest = &digits[first..];
    while !rest.is_empty() {
        if !out.is_empty() {
            out.push(separator);
        }
        out.push_str(&rest[..3]);
        rest = &rest[3..];
    }
    out
}

/// `Command::new("explorer.exe").arg(path)` — no shell, the path is one argument.
pub fn explorer_command(path: &Path) -> Command {
    let mut command = Command::new("explorer.exe");
    command.arg(path);
    command
}

/// Upper-case raw file extension from the text after the last dot, if any.
pub fn normalized_extension(name: &str) -> Option<String> {
    let index = name.rfind('.')?;
    if index == 0 {
        return None;
    }
    let extension = name[index + 1..].trim();
    if extension.is_empty() {
        return None;
    }
    if extension.is_ascii() {
        Some(extension.to_ascii_uppercase())
    } else {
        Some(extension.to_uppercase())
    }
}

/// Upper-case file extension label from the text after the last dot, if any.
#[cfg_attr(not(test), allow(dead_code))]
pub fn file_extension_label(name: &str) -> Option<String> {
    let upper = normalized_extension(name)?;
    if upper.chars().count() > 8 {
        let head: String = upper.chars().take(7).collect();
        Some(format!("{head}…"))
    } else {
        Some(upper)
    }
}

/// Scan duration in a compact form: "0 ms", "1.23 s", "2 min 05 s", "1 h 00 min".
pub fn format_elapsed_ms(ms: f64) -> String {
    if !ms.is_finite() || ms < 0.0 {
        return "0 ms".to_string();
    }
    let rounded = ms.round() as u64;
    if rounded < 1000 {
        return format!("{rounded} ms");
    }
    if ms < 59_995.0 {
        return crate::lang::decimal(format!("{:.2} s", ms / 1000.0));
    }
    let total = (ms / 1000.0).round() as u64;
    if total < 3600 {
        format!("{} min {:02} s", total / 60, total % 60)
    } else {
        format!("{} h {:02} min", total / 3600, (total % 3600) / 60)
    }
}

#[derive(Clone, Debug, Default)]
enum SourceMode {
    #[default]
    Path,
    Roots(Vec<PathBuf>),
}

/// A recently computed layout kept for instant folder navigation.
struct CachedLayout {
    key: LayoutKey,
    snapshot: NestedSnapshot,
    meta: HashMap<NodeId, TileMeta>,
}

pub struct AppModel {
    #[cfg(feature = "gui")]
    pub(crate) ram: Option<crate::ram::Logger>,
    #[cfg(feature = "gui")]
    pub(crate) ram_path: Option<PathBuf>,
    #[cfg(feature = "gui")]
    pub(crate) ram_label: String,
    workers: usize,
    source_input: String,
    source_mode: SourceMode,
    root: Option<PathBuf>,
    session: Option<ScanSession>,
    data: Option<Arc<SharedData>>,
    generation: Option<ScanId>,
    idle_generation: ScanId,
    folder: Option<NodeId>,
    selection: Option<Selection>,
    selection_index: Option<usize>,
    marked: std::collections::BTreeSet<NodeId>,
    marked_bytes: u128,
    mark_anchor: Option<NodeId>,
    refresh: Option<(NodeId, crate::scan::BranchRefresh)>,
    structure: u64,
    by_allocation: bool,
    layout_ms: Option<f64>,
    view_mode: ViewMode,
    history_back: Vec<Location>,
    history_forward: Vec<Location>,
    filter_draft: FilterDraft,
    filter: Filter,
    filter_error: Option<String>,
    filter_revision: u64,
    details_open: bool,
    issues_open: bool,
    focus: Focus,
    message: Option<String>,
    layout_config: NestedConfig,
    layout: NestedLayoutStore,
    layout_meta: HashMap<NodeId, TileMeta>,
    layout_cache: Vec<CachedLayout>,
    last_seen_revision: u64,
    pinned_revision: Cell<u64>,
    last_view_refresh: Option<Instant>,
    view_filter_revision: u64,
    last_viewport: Option<(f32, f32, f32)>,
    row_order: RowOrder,
    view_cache: RefCell<Option<Rc<ViewCache>>>,
    /// Large views are built on other threads. Off in tests and tools.
    background: bool,
    /// Longest wait for a background build within one frame.
    view_budget: Duration,
    list_job: RefCell<Option<Job<ListKey, BuiltList>>>,
    map_job: Option<Job<(LayoutKey, u64), Map>>,
    /// Folder whose filter changed while its list was being built. A selection
    /// that the new list hides must not survive then.
    filtered_folder: Option<NodeId>,
    /// Counts changes of map options that are not part of [`LayoutKey`].
    map_options: u64,
    /// Value of `map_options` for the visible map.
    layout_options: u64,
    /// Changes with every map shown.
    map_version: u64,
    details_cache: RefCell<Option<DetailsCache>>,
    issue_rows_cache: RefCell<Option<IssueRowsCache>>,
}

impl AppModel {
    pub fn new(workers: usize) -> Self {
        Self {
            #[cfg(feature = "gui")]
            ram: None,
            #[cfg(feature = "gui")]
            ram_path: None,
            #[cfg(feature = "gui")]
            ram_label: "RAM".into(),
            workers,
            source_input: String::new(),
            source_mode: SourceMode::default(),
            root: None,
            session: None,
            data: None,
            generation: None,
            idle_generation: ScanId::next(),
            folder: None,
            selection: None,
            selection_index: None,
            marked: Default::default(),
            marked_bytes: 0,
            mark_anchor: None,
            refresh: None,
            structure: 0,
            by_allocation: false,
            layout_ms: None,
            view_mode: ViewMode::List,
            history_back: Vec::new(),
            history_forward: Vec::new(),
            filter_draft: FilterDraft::default(),
            filter: Filter::default(),
            filter_error: None,
            filter_revision: 0,
            details_open: true,
            issues_open: false,
            focus: Focus::Source,
            message: None,
            layout_config: NestedConfig {
                max_depth: DEFAULT_MAP_LEVELS - 1,
                top_level_max: 720,
                min_subdivide_width: 108.,
                min_subdivide_height: 70.,
                ..NestedConfig::default()
            },
            layout: NestedLayoutStore::new(),
            layout_meta: HashMap::new(),
            layout_cache: Vec::new(),
            last_seen_revision: 0,
            pinned_revision: Cell::new(0),
            last_view_refresh: None,
            view_filter_revision: 0,
            last_viewport: None,
            row_order: RowOrder::default(),
            view_cache: RefCell::new(None),
            background: false,
            view_budget: VIEW_BUDGET,
            list_job: RefCell::new(None),
            map_job: None,
            filtered_folder: None,
            map_options: 0,
            layout_options: 0,
            map_version: 0,
            details_cache: RefCell::new(None),
            issue_rows_cache: RefCell::new(None),
        }
    }

    pub fn with_source(source: impl Into<String>, workers: usize) -> Self {
        let mut model = Self::new(workers);
        model.source_input = source.into();
        model
    }

    // --- T09: source and scan

    pub fn source_input(&self) -> &str {
        &self.source_input
    }

    pub fn set_source_input(&mut self, text: &str) {
        self.source_input.clear();
        self.source_input.push_str(text);
    }

    pub fn start_scan(&mut self) -> bool {
        self.start_path(false)
    }

    pub(crate) fn start_mft(&mut self) -> bool {
        if crate::scan::volume_root(Path::new(self.source_input.trim())).is_none() {
            self.message = Some(tr!("Choose a whole NTFS drive to scan its MFT.").into());
            return false;
        }
        if !crate::mft::is_elevated() {
            self.message=Some(tr!("An MFT scan needs the app to run as administrator. The regular scan works without it.").into());
            return false;
        }
        self.start_path(true)
    }

    fn start_path(&mut self, mft: bool) -> bool {
        let trimmed = self.source_input.trim();
        if trimmed.is_empty() {
            self.message = Some(tr!("Enter the path of a folder or drive to scan.").into());
            return false;
        }
        if self.is_scanning() {
            return false;
        }
        let root = std::path::absolute(trimmed).unwrap_or_else(|_| PathBuf::from(trimmed));
        self.discard_result();
        let session = ScanSession::start_one(root.clone(), self.workers, mft);
        self.adopt(session, root, SourceMode::Path);
        true
    }

    /// Makes a new session current and forgets everything about the old one.
    fn adopt(&mut self, session: ScanSession, root: PathBuf, mode: SourceMode) {
        let data = session.data();
        let generation = session.generation();
        let root_id = read_data(&data).tree.root();
        self.root = Some(root);
        self.session = Some(session);
        #[cfg(feature = "gui")]
        if let Some(log) = &self.ram {
            log.attach(&mut write_data(&data));
        }
        self.data = Some(data);
        self.generation = Some(generation);
        self.folder = Some(root_id);
        self.selection = None;
        self.selection_index = None;
        self.clear_marks();
        self.history_back.clear();
        self.history_forward.clear();
        self.message = None;
        self.last_seen_revision = 0;
        self.pinned_revision.set(0);
        self.last_view_refresh = None;
        self.view_filter_revision = self.filter_revision;
        self.layout.clear();
        self.layout_meta.clear();
        self.layout_cache.clear();
        self.issues_open = false;
        self.focus = Focus::Results;
        self.source_mode = mode;
        *self.issue_rows_cache.borrow_mut() = None;
    }

    /// Frees the previous result on another thread. Returning a gigabyte of
    /// memory to the system would stall the window.
    fn discard_result(&mut self) {
        self.cancel_refresh();
        self.refresh = None;
        self.list_job.get_mut().take();
        self.map_job = None;
        let old = (self.session.take(), self.data.take());
        if old.1.is_some() {
            let _ = std::thread::Builder::new()
                .name("disk-free".into())
                .spawn(move || drop(old));
        }
    }

    pub fn start_all_drives(&mut self) -> bool {
        let roots: Vec<PathBuf> = crate::windows::local_drives()
            .into_iter()
            .map(PathBuf::from)
            .collect();
        self.start_roots(roots)
    }

    pub fn start_roots(&mut self, roots: Vec<PathBuf>) -> bool {
        if roots.is_empty() {
            self.message = Some(tr!("There are no local drives to scan.").into());
            return false;
        }
        if self.is_scanning() {
            return false;
        }
        self.discard_result();
        let session = ScanSession::start_roots(roots.clone(), self.workers);
        self.adopt(session, PathBuf::new(), SourceMode::Roots(roots));
        true
    }

    /// Opens a scan stored earlier. The header is read here, the entries in
    /// the background.
    #[cfg(feature = "gui")]
    pub(crate) fn open_saved(&mut self, path: PathBuf) -> std::io::Result<()> {
        if self.is_scanning() {
            return Ok(());
        }
        let header = crate::archive::header(&path)?;
        let mode = if header.root.as_os_str().is_empty() {
            let roots = crate::windows::local_drives();
            SourceMode::Roots(roots.into_iter().map(PathBuf::from).collect())
        } else {
            self.source_input = header.root.display().to_string();
            SourceMode::Path
        };
        self.discard_result();
        self.adopt(ScanSession::open_saved(path), header.root, mode);
        Ok(())
    }

    /// When the shown result was scanned, if it comes from a file.
    #[cfg(feature = "gui")]
    pub(crate) fn saved_time(&self) -> Option<u32> {
        read_data(self.data.as_ref()?).saved
    }

    #[cfg(feature = "gui")]
    pub(crate) fn parent_of(&self, id: NodeId) -> Option<NodeId> {
        read_data(self.data.as_ref()?).tree.parent(id)
    }

    /// Whether the path of an entry names exactly that entry. Volumes written
    /// by other systems may hold names that Windows reads as a path.
    #[cfg(feature = "gui")]
    pub(crate) fn addressable(&self, id: NodeId) -> bool {
        let Some(data) = &self.data else {
            return false;
        };
        let tree = &read_data(data).tree;
        let odd = |id| {
            let special = ['\\', '/', ':'].map(|c| c as u16);
            tree.name(id).iter().any(|unit| special.contains(unit))
        };
        std::iter::successors(Some(id), |&id| tree.parent(id)).all(|id| {
            // Below the common root of all drives the names are the drives.
            let drive = self.is_all_drives() && tree.parent(id) == Some(tree.root());
            drive || !odd(id)
        })
    }

    /// Follows a rename made on the disk.
    #[cfg(feature = "gui")]
    pub(crate) fn renamed(&mut self, id: NodeId, name: &str) {
        let units: Vec<u16> = name.encode_utf16().collect();
        let Some(arc) = self.data.clone() else {
            return;
        };
        let parent = read_data(&arc).tree.parent(id);
        if write_data(&arc).rename_entry(id, &units)
            && let Some(parent) = parent
        {
            self.structure_changed(parent);
        }
    }

    pub fn is_all_drives(&self) -> bool {
        matches!(self.source_mode, SourceMode::Roots(_))
    }

    pub fn rescan(&mut self) -> bool {
        if self.is_scanning() {
            return false;
        }
        match self.source_mode.clone() {
            SourceMode::Path
                if self.data.as_ref().is_some_and(|d| read_data(d).mft)
                    && self.root.as_deref() == Some(Path::new(self.source_input.trim())) =>
            {
                self.start_mft()
            }
            SourceMode::Path => self.start_scan(),
            SourceMode::Roots(roots) => self.start_roots(roots),
        }
    }

    pub fn cancel_scan(&mut self) {
        if !self.can_cancel() {
            return;
        }
        if let Some(session) = &self.session {
            session.cancel();
        }
        self.poll();
    }

    #[allow(dead_code)] // Part of the AppModel API used by tests and tools.
    pub fn wait_for_scan(&mut self) {
        if self.session.is_none() {
            return;
        }
        loop {
            self.poll();
            if !self.is_scanning() {
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        self.poll();
        while self.building() {
            std::thread::sleep(Duration::from_millis(1));
            self.poll();
        }
    }

    /// Lets large views be built on other threads. The owner has to call
    /// [`AppModel::poll`] while [`AppModel::building`] is true.
    pub fn build_in_background(&mut self) {
        self.background = true;
    }

    /// Whether the visible rows are only a stand-in.
    pub fn loading_list(&self) -> bool {
        self.view_cache().provisional
    }

    /// Whether a part of the view is still being built.
    pub fn building(&self) -> bool {
        self.list_job.borrow().is_some() || self.map_job.is_some()
    }

    /// Whether the list and the map on screen are those of the finished scan.
    #[cfg(feature = "gui")]
    pub(crate) fn settled(&self) -> bool {
        !self.building()
            && self.data.as_ref().is_some_and(|arc| {
                let data = read_data(arc);
                data.phase.is_terminal() && self.pinned_revision.get() == data.revision
            })
    }

    pub fn poll(&mut self) -> bool {
        let refreshed = self.poll_refresh();
        let built = self.poll_jobs();
        self.poll_scan() || refreshed || built
    }

    fn poll_scan(&mut self) -> bool {
        let Some(arc) = self.data.clone() else {
            return false;
        };
        let first = self.last_view_refresh.is_none() && {
            let data = read_data(&arc);
            data.phase == ScanPhase::Scanning
                && !data.mft
                && data.known_bytes > 0
                && data.tree.total(data.tree.root()).known_bytes == Some(0)
        };
        if first {
            write_data(&arc).tree.finalize();
        }
        let (revision, phase, generation, ready) = {
            let data = read_data(&arc);
            let root = data.tree.root();
            (
                data.revision,
                data.phase,
                data.generation,
                data.tree.total(root).known_bytes != Some(0),
            )
        };
        let revision_changed = revision != self.last_seen_revision;
        if !revision_changed && self.pinned_revision.get() == revision {
            return false;
        }
        self.last_seen_revision = revision;
        let refresh_now = phase != ScanPhase::Scanning
            || self.generation != Some(generation)
            || self.folder.is_none()
            || self.view_filter_revision != self.filter_revision
            || self
                .last_view_refresh
                .is_none_or(|refresh| refresh.elapsed() >= VIEW_REFRESH_INTERVAL);
        if !refresh_now {
            // A batch arrived but the view stays pinned to the last refresh.
            return revision_changed;
        }
        if self.background
            && self.generation == Some(generation)
            && self.view_filter_revision == self.filter_revision
            && let Some(folder) = self.folder
            && self.shows(generation, folder)
        {
            // Keep showing the previous state until the new one is complete.
            if self.list_job.borrow().is_none() {
                self.start_list(&arc, folder, None);
                self.last_view_refresh = Some(Instant::now());
            }
            return revision_changed;
        }
        self.pinned_revision.set(revision);
        self.last_view_refresh = (ready || phase != ScanPhase::Scanning).then(Instant::now);
        self.view_filter_revision = self.filter_revision;
        self.layout_meta.clear();
        self.reconcile(true);
        true
    }

    #[allow(dead_code)] // Part of the AppModel API used by tests and tools.
    pub fn scan_generation(&self) -> Option<ScanId> {
        self.generation
    }

    pub fn is_scanning(&self) -> bool {
        if self.session.is_none() {
            return false;
        }
        match &self.data {
            Some(arc) => !read_data(arc).phase.is_terminal(),
            None => false,
        }
    }

    pub fn can_cancel(&self) -> bool {
        if self.session.is_none() {
            return false;
        }
        match &self.data {
            Some(arc) => read_data(arc).phase == ScanPhase::Scanning,
            None => false,
        }
    }

    /// Elapsed scan time as display text, computed on demand for the UI.
    pub fn elapsed_text(&self) -> Option<String> {
        let arc = self.data.as_ref()?;
        let data = read_data(arc);
        if data.phase.is_terminal() {
            data.elapsed_ms.map(format_elapsed_ms)
        } else {
            Some(format_elapsed_ms(data.elapsed_ms_now()))
        }
    }

    #[cfg(feature = "gui")]
    pub(crate) fn gui_metrics(
        &self,
        first: Option<Instant>,
        ready: Option<Instant>,
    ) -> Option<serde_json::Value> {
        let data = read_data(self.data.as_ref()?);
        let m = crate::profile::current_memory();
        Some(
            serde_json::json!({"backend":if data.mft {"MFT"}else{"Win32"},"elapsed_ms":data.elapsed_ms?,
            "first_paint_ms":first.map(|t|t.saturating_duration_since(data.started).as_secs_f64()*1000.0),
            "ready_ms":ready.map(|t|t.saturating_duration_since(data.started).as_secs_f64()*1000.0),
            "blocked_ms":data.blocked_ms,
            "mft_open_ms":data.mft_stages.map(|s|s.open),"mft_first_ms":data.mft_stages.map(|s|s.first),
            "mft_wait_ms":data.mft_stages.map(|s|s.wait),"mft_build_ms":data.mft_stages.map(|s|s.build),
            "files":data.files,"dirs":data.directories,"bytes":data.known_bytes,"phase":format!("{:?}",data.phase),
            "peak_ws":m.peak_working_set_bytes,"end_ws":m.working_set_bytes,"private":m.private_bytes}),
        )
    }

    #[cfg(feature = "gui")]
    pub(crate) fn mft_progress(&self) -> Option<u8> {
        let data = read_data(self.data.as_ref()?);
        (data.mft && data.phase == ScanPhase::Scanning).then_some(data.mft_progress)
    }

    pub fn status_view(&self) -> Rc<StatusView> {
        Rc::clone(&self.view_cache().status)
    }

    pub fn issue_rows(&self) -> Rc<Vec<IssueRow>> {
        match &self.data {
            Some(arc) => self.issue_rows_from(&read_data(arc)),
            None => Rc::default(),
        }
    }

    pub fn issue_count(&self) -> usize {
        self.view_cache().status.issues
    }

    #[allow(dead_code)] // Part of the AppModel API used by tests and tools.
    pub fn scan_root(&self) -> Option<&Path> {
        self.root.as_deref()
    }

    // --- T10: navigation

    pub fn view_mode(&self) -> ViewMode {
        self.view_mode
    }

    pub fn set_view_mode(&mut self, mode: ViewMode) {
        self.view_mode = mode;
    }

    #[allow(dead_code)] // Part of the AppModel API used by tests and tools.
    pub fn toggle_view(&mut self) {
        self.view_mode = match self.view_mode {
            ViewMode::List => ViewMode::Map,
            ViewMode::Map | ViewMode::Split => ViewMode::List,
        };
    }

    pub fn folder(&self) -> Option<NodeId> {
        if !self.has_data() {
            return None;
        }
        self.folder
    }

    pub fn selection(&self) -> Option<Selection> {
        self.selection
    }

    pub fn row_order(&self) -> RowOrder {
        self.row_order
    }
    pub fn sort_rows(&mut self, column: SortColumn) {
        let ascending = if self.row_order.column == column {
            !self.row_order.ascending
        } else {
            column == SortColumn::Name
        };
        self.row_order = RowOrder { column, ascending };
        // Reuse the filter result. Only the ordering and position-dependent
        // caches change when the user clicks a column.
        self.reconcile(true);
    }
    pub fn select_visible_row(&mut self, index: usize, id: NodeId) -> bool {
        self.clear_marks();
        self.pin_current_revision();
        let cache = self.view_cache();
        if cache.rows.get(index).is_some_and(|row| row.id == id) {
            self.focus = Focus::Results;
            self.select_row_index(&cache.rows, index);
            return true;
        }
        self.select_node(id)
    }
    pub fn select_node(&mut self, id: NodeId) -> bool {
        self.clear_marks();
        self.pin_current_revision();
        let cache = self.view_cache();
        if let Some(index) = cache.rows.iter().position(|row| row.id == id) {
            self.selection = Some(Selection::Node(id));
            self.selection_index = Some(index);
            self.focus = Focus::Results;
            self.sync_layout_selection();
            return true;
        }
        let nested = {
            let Some(arc) = &self.data else {
                return false;
            };
            let data = read_data(arc);
            data.phase != ScanPhase::RootFailed
                && self
                    .folder
                    .is_some_and(|folder| is_strict_descendant(&data.tree, folder, id))
        };
        if !nested {
            return false;
        }
        self.selection = Some(Selection::Node(id));
        self.selection_index = None;
        self.focus = Focus::Results;
        self.sync_layout_selection();
        true
    }

    pub fn select_issue(&mut self, index: usize) -> bool {
        self.pin_current_revision();
        let valid = match &self.data {
            Some(arc) => {
                let data = read_data(arc);
                data.phase != ScanPhase::RootFailed && index < data.issues.len()
            }
            None => false,
        };
        if !valid {
            return false;
        }
        // The details show the skipped place, so commands must not reach marks.
        self.clear_marks();
        self.selection = Some(Selection::Issue(index));
        self.selection_index = None;
        self.focus = Focus::Issues;
        self.sync_layout_selection();
        true
    }

    #[allow(dead_code)] // Part of the AppModel API used by tests and tools.
    pub fn clear_selection(&mut self) {
        self.selection = None;
        self.selection_index = None;
        self.sync_layout_selection();
    }

    pub fn open_folder(&mut self, id: NodeId) -> bool {
        let Some(arc) = self.data.clone() else {
            return false;
        };
        let is_dir = {
            let data = read_data(&arc);
            if data.phase == ScanPhase::RootFailed {
                return false;
            }
            node_is_dir(&data.tree, id)
        };
        if !is_dir {
            return false;
        }
        self.enter_folder(id);
        true
    }

    pub fn enter_selected(&mut self) -> bool {
        match self.selection {
            Some(Selection::Node(id)) => self.open_folder(id),
            _ => false,
        }
    }

    /// Activates the selected node: opens folders in the view and files with
    /// the supplied launcher.
    pub fn activate_selected_with(
        &mut self,
        launch: impl FnOnce(&Path) -> std::io::Result<()>,
    ) -> bool {
        let Some(Selection::Node(id)) = self.selection else {
            return false;
        };
        let is_dir = {
            let Some(arc) = self.data.as_ref() else {
                return false;
            };
            let data = read_data(arc);
            if data.phase == ScanPhase::RootFailed {
                return false;
            }
            node_is_dir(&data.tree, id)
        };
        if is_dir {
            self.open_folder(id)
        } else {
            self.open_file_with(id, launch)
        }
    }

    /// Activates the selected node using the system default application for files.
    pub fn activate_selected(&mut self) -> bool {
        self.activate_selected_with(crate::windows::open_with_default_app)
    }

    /// Enter in the results focus opens the selected folder or launches the selected file.
    pub fn enter_or_open(&mut self) -> bool {
        if self.focus == Focus::Results {
            self.activate_selected()
        } else {
            self.enter()
        }
    }

    pub fn go_up(&mut self) -> bool {
        let parent = {
            let Some(arc) = &self.data else {
                return false;
            };
            let Some(folder) = self.folder else {
                return false;
            };
            let data = read_data(arc);
            if data.phase == ScanPhase::RootFailed {
                return false;
            }
            let Some(parent) = data.tree.parent(folder) else {
                return false;
            };
            parent
        };
        self.enter_folder(parent);
        true
    }

    pub fn breadcrumb(&self) -> Rc<Vec<Crumb>> {
        Rc::clone(&self.view_cache().breadcrumb)
    }

    pub fn path_text(&self) -> String {
        self.view_cache().path_text.clone()
    }

    pub fn can_go_back(&self) -> bool {
        !self.history_back.is_empty()
    }

    pub fn can_go_forward(&self) -> bool {
        !self.history_forward.is_empty()
    }

    pub fn history_back(&mut self) -> bool {
        self.move_history(true)
    }

    pub fn history_forward(&mut self) -> bool {
        self.move_history(false)
    }

    pub fn explorer_target(&self) -> Option<PathBuf> {
        let arc = self.data.as_ref()?;
        let root = self.root.as_ref()?;
        let data = read_data(arc);
        if data.phase == ScanPhase::RootFailed {
            return None;
        }
        let id = match self.selection {
            Some(Selection::Node(id)) => id,
            Some(Selection::Issue(index)) => data.issues.get(index)?.node,
            None => self.folder.unwrap_or_else(|| data.tree.root()),
        };
        if self.is_all_drives() && id == data.tree.root() {
            return None;
        }
        Some(data.tree.path(id, root))
    }

    pub fn show_in_explorer(&mut self) -> bool {
        // A selected entry is highlighted in its folder. Without a selection
        // the current folder itself is opened.
        #[cfg(feature = "gui")]
        if self.selection.is_some() {
            return self.show_in_explorer_with(|path| match path.parent() {
                Some(_) => crate::windows::select_in_explorer(path),
                None => explorer_command(path).spawn().map(|_| ()),
            });
        }
        self.show_in_explorer_with(|path| explorer_command(path).spawn().map(|_| ()))
    }

    pub fn show_in_explorer_with(
        &mut self,
        launch: impl FnOnce(&Path) -> std::io::Result<()>,
    ) -> bool {
        let Some(target) = self.explorer_target() else {
            self.message = Some(tr!("There is no path to show in File Explorer.").into());
            return false;
        };
        match launch(&target) {
            Ok(()) => {
                self.message = None;
                true
            }
            Err(error) => {
                self.message = Some(tr!("Could not open File Explorer: {0}", error));
                false
            }
        }
    }

    pub fn open_file(&mut self, id: NodeId) -> bool {
        self.open_file_with(id, crate::windows::open_with_default_app)
    }

    pub fn open_file_with(
        &mut self,
        id: NodeId,
        launch: impl FnOnce(&Path) -> std::io::Result<()>,
    ) -> bool {
        let target = (|| {
            let arc = self.data.as_ref()?;
            let root = self.root.as_ref()?;
            let data = read_data(arc);
            if data.phase == ScanPhase::RootFailed
                || !data.tree.contains(id)
                || data.tree.is_dir(id)
            {
                return None;
            }
            Some(data.tree.path(id, root))
        })();
        let Some(path) = target else {
            self.message = Some(tr!("Choose a file to open.").into());
            return false;
        };
        match launch(&path) {
            Ok(()) => {
                self.message = None;
                true
            }
            Err(error) => {
                self.message = Some(tr!("Could not open the file: {0}", error));
                false
            }
        }
    }

    pub fn message(&self) -> Option<&str> {
        self.message.as_deref()
    }

    #[cfg(feature = "gui")]
    pub(crate) fn toggle_ram(&mut self) {
        if let Some(log) = self.ram.take() {
            if let Some(data) = &self.data {
                write_data(data).ram = None;
            }
            self.ram_label = "RAM".into();
            if let Err(e) = log.finish() {
                self.message = Some(tr!("Writing the memory log: {0}", e));
            }
            return;
        }
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let path =
            std::env::temp_dir().join(format!("DiskAcre-RAM-{}-{stamp}.csv", std::process::id()));
        match crate::ram::Logger::start(&path) {
            Ok(log) => {
                if let Some(data) = &self.data {
                    log.attach(&mut write_data(data));
                }
                self.ram_path = Some(path);
                self.ram_label = "● RAM".into();
                self.ram = Some(log);
            }
            Err(e) => self.message = Some(tr!("Creating the memory log: {0}", e)),
        }
    }

    #[cfg(feature = "gui")]
    pub(crate) fn show_ram_file(&mut self) {
        if let Some(path) = &self.ram_path
            && let Err(e) = Command::new("explorer.exe")
                .arg("/select,")
                .arg(path)
                .spawn()
        {
            self.message = Some(tr!("Memory log — {0} ({1})", path.display(), e));
        }
    }

    #[cfg(feature = "gui")]
    pub(crate) fn log_view(&mut self, mut v: crate::ram::View) {
        let Some(log) = &self.ram else { return };
        if log.failed() {
            self.toggle_ram();
            return;
        }
        let scan = self
            .data
            .as_ref()
            .map(|d| read_data(d).memory())
            .unwrap_or_default();
        if let Some(c) = self.view_cache.borrow().as_ref() {
            v.rows = c.rows.len();
            v.rows_bytes = c.rows.capacity() * size_of::<RowKey>();
            if let Some(w) = c.visible.borrow().as_ref() {
                v.rows_bytes += w.rows.capacity() * size_of::<Row>()
                    + w.rows
                        .iter()
                        .map(|r| {
                            r.name.capacity()
                                + r.size_text.capacity()
                                + r.extension.as_ref().map_or(0, String::capacity)
                        })
                        .sum::<usize>();
            }
            v.filters = c.view.matched.capacity() * size_of::<crate::filter::FilterMatch>()
                + c.view.unresolved.capacity() * size_of::<NodeId>();
        }
        v.map += self.layout_meta.capacity() * size_of::<(NodeId, TileMeta)>()
            + self.layout.current().map_or(0, |s| size_of_val(s.tiles()))
            + self
                .layout_cache
                .iter()
                .map(|entry| {
                    size_of_val(entry.snapshot.tiles())
                        + entry.meta.capacity() * size_of::<(NodeId, TileMeta)>()
                })
                .sum::<usize>();
        let event = if self.view_mode.shows_map() {
            "map"
        } else {
            "list"
        };
        let m = log.view(event, scan, v);
        self.ram_label = format!("● RAM {}", format_bytes(m.working_set_bytes.into()));
    }

    pub fn clear_message(&mut self) {
        self.message = None;
    }

    // --- T13/T14: filters, sums, details, coverage

    pub fn row_count(&self) -> usize {
        self.view_cache().rows.len()
    }
    #[cfg(test)]
    fn rows(&self) -> Rc<Vec<Row>> {
        self.visible_rows(0..usize::MAX)
    }
    pub fn visible_rows(&self, range: std::ops::Range<usize>) -> Rc<Vec<Row>> {
        let cache = self.view_cache();
        let start = range.start.min(cache.rows.len());
        let end = range.end.min(cache.rows.len()).max(start);
        if let Some(w) = cache.visible.borrow().as_ref()
            && w.start == start
            && w.rows.len() == end - start
        {
            return Rc::clone(&w.rows);
        }
        let mut rows = Vec::with_capacity(end - start);
        if let Some(arc) = &self.data {
            let data = read_data(arc);
            for key in &cache.rows[start..end] {
                let id = key.id;
                let entry = cache.view.matched.get(key.slot as usize);
                let bytes = entry.and_then(|m| m.bytes);
                let name = String::from_utf16_lossy(data.tree.name(id));
                let is_dir = data.tree.is_dir(id);
                let extension = if is_dir {
                    None
                } else {
                    normalized_extension(&name)
                };
                let stats = data.tree.dir_stats(id);
                rows.push(Row {
                    files: stats.map_or(1, |s| s.files),
                    allocated: allocated_of(&data.tree, id),
                    modified: modified_of(&data.tree, id),
                    share: bytes
                        .zip(cache.view.matched_known_bytes)
                        .filter(|&(_, total)| total > 0)
                        .map(|(n, total)| {
                            ((n as u128 * 1000 + total as u128 / 2) / total as u128) as u16
                        }),
                    id,
                    name,
                    is_dir,
                    bytes,
                    size_text: bytes.map_or_else(
                        || tr!("Size unknown").into(),
                        |n| format_bytes(u128::from(n)),
                    ),
                    is_unresolved: entry.is_none(),
                    in_map: bytes.is_some_and(|n| n > 0),
                    extension,
                });
            }
        }
        let rows = Rc::new(rows);
        if rows.len() <= 256 {
            *cache.visible.borrow_mut() = Some(VisibleRows {
                start,
                rows: Rc::clone(&rows),
            });
        }
        rows
    }
    /// Row index of the selected node in the current rows, if it is listed.
    pub fn selection_row_index(&self) -> Option<usize> {
        let Some(Selection::Node(id)) = self.selection else {
            return None;
        };
        let cache = self.view_cache();
        self.current_row_index(&cache, id)
    }

    pub fn filter_draft(&self) -> FilterDraft {
        self.filter_draft.clone()
    }

    pub fn filter(&self) -> &Filter {
        &self.filter
    }

    pub fn filter_error(&self) -> Option<&str> {
        self.filter_error.as_deref()
    }

    pub fn set_filter_field(&mut self, field: FilterField, value: &str) {
        self.clear_marks();
        match field {
            FilterField::Name => self.filter_draft.name = value.to_string(),
            FilterField::Extension => self.filter_draft.extension = value.to_string(),
            FilterField::Minimum => self.filter_draft.min_bytes = value.to_string(),
        }
        let mut filter_changed = false;
        match Filter::from_draft(&self.filter_draft) {
            Ok(new_filter) => {
                if new_filter != self.filter {
                    self.filter = new_filter;
                    self.filter_revision += 1;
                    filter_changed = true;
                    self.forget_tiles();
                }
                self.filter_error = None;
            }
            Err(message) => {
                self.filter_error = Some(message);
            }
        }
        self.pin_current_revision();
        self.reconcile(!filter_changed);
    }

    /// Limits the filter to files changed in the last `days`, or longer ago
    /// than that for a negative number. Zero accepts every date.
    pub fn set_filter_age(&mut self, days: i32) {
        self.filter_draft.age = days;
        let name = self.filter_draft.name.clone();
        self.set_filter_field(FilterField::Name, &name);
    }

    pub fn clear_filter(&mut self) {
        self.clear_marks();
        self.filter_draft = FilterDraft::default();
        let was_active = !self.filter.is_empty();
        self.filter = Filter::default();
        self.filter_error = None;
        if was_active {
            self.filter_revision += 1;
            self.forget_tiles();
        }
        self.pin_current_revision();
        self.reconcile(!was_active);
    }

    pub fn filter_view(&self) -> Arc<FilterView> {
        Arc::clone(&self.view_cache().view)
    }

    pub fn coverage(&self) -> Rc<Coverage> {
        Rc::clone(&self.view_cache().coverage)
    }

    pub fn details(&self) -> Option<Details> {
        self.details_and_explore().0
    }

    /// Whether `explorer_target` would produce a path, without building it.
    pub fn can_explore(&self) -> bool {
        self.details_and_explore().1
    }

    fn details_and_explore(&self) -> (Option<Details>, bool) {
        let Some(arc) = self.data.as_ref() else {
            return (None, false);
        };
        let Some(root) = self.root.as_ref() else {
            return (None, false);
        };
        let pinned_revision = self.pinned_revision.get();
        if let Some(cache) = self.details_cache.borrow().as_ref()
            && cache.matches(
                self.generation,
                pinned_revision,
                self.folder,
                self.filter_revision,
                self.selection,
            )
        {
            return (cache.details.clone(), cache.can_explore);
        }
        let (generation, phase) = {
            let data = read_data(arc);
            (data.generation, data.phase)
        };
        let cache = if phase == ScanPhase::RootFailed {
            DetailsCache {
                generation,
                data_revision: pinned_revision,
                folder: self.folder,
                filter_revision: self.filter_revision,
                selection: self.selection,
                details: None,
                can_explore: false,
            }
        } else {
            let view = self.view_cache().view.clone();
            let data_revision = self.pinned_revision.get();
            let denominator = view.share_denominator();
            let data = read_data(arc);
            let folder = self.folder.unwrap_or_else(|| data.tree.root());
            let mut details = match self.selection {
                Some(Selection::Node(id)) => Some(node_details(&data.tree, root, id, denominator)),
                Some(Selection::Issue(index)) => data
                    .issues
                    .get(index)
                    .map(|issue| issue_details(&data.tree, root, index, issue)),
                None => Some(node_details(&data.tree, root, folder, denominator)),
            };
            if let Some(details) = details.as_mut()
                && self.is_all_drives()
                && matches!(details.subject, DetailsSubject::Node(id) if id == data.tree.root())
            {
                details.name = tr!("All drives").to_string();
                details.path = PathBuf::from(tr!("All drives"));
            }
            let can_explore = self.can_explore_for(&data);
            DetailsCache {
                generation,
                data_revision,
                folder: self.folder,
                filter_revision: self.filter_revision,
                selection: self.selection,
                details,
                can_explore,
            }
        };
        let result = (cache.details.clone(), cache.can_explore);
        *self.details_cache.borrow_mut() = Some(cache);
        result
    }

    /// Mirrors `explorer_target().is_some()` without building the path.
    fn can_explore_for(&self, data: &ScanData) -> bool {
        if data.phase == ScanPhase::RootFailed {
            return false;
        }
        let tree = &data.tree;
        let root_id = tree.root();
        match self.selection {
            Some(Selection::Node(id)) => {
                tree.contains(id) && !(self.is_all_drives() && id == root_id)
            }
            Some(Selection::Issue(index)) => data
                .issues
                .get(index)
                .is_some_and(|issue| !(self.is_all_drives() && issue.node == root_id)),
            None => {
                let folder = self.folder.unwrap_or(root_id);
                tree.contains(folder) && !(self.is_all_drives() && folder == root_id)
            }
        }
    }

    pub fn filter_summary(&self) -> String {
        if !self.has_data() {
            return tr!("No data").to_string();
        }
        let cache = self.view_cache();
        let view = &cache.view;
        let sum_text = |value: Option<u64>| match value {
            Some(bytes) => format_bytes(u128::from(bytes)),
            None => tr!("Size out of range").to_string(),
        };
        if self.filter.is_empty() {
            tr!("Size of files: {0}", sum_text(view.base_known_bytes))
        } else if view.matched.is_empty() && view.unresolved.is_empty() {
            tr!("Nothing in the scanned data matches.").to_string()
        } else {
            tr!(
                "{0} matches out of {1} read in this folder",
                sum_text(view.matched_known_bytes),
                sum_text(view.base_known_bytes)
            )
        }
    }

    pub fn filter_active(&self) -> bool {
        !self.filter.is_empty()
    }

    // --- T11/T12: map

    pub fn map_header_height(&self, rect: crate::layout::Rect) -> f32 {
        let (padding, header) = crate::layout::chrome_for(rect, &self.layout_config);
        padding + header
    }

    // The first visible level has depth zero in the layout engine.
    pub fn map_levels(&self) -> u8 {
        self.layout_config.max_depth + 1
    }

    pub fn set_map_levels(&mut self, levels: u8) {
        self.set_layout_config(NestedConfig {
            max_depth: levels.clamp(1, MAX_MAP_LEVELS) - 1,
            ..self.layout_config
        });
    }

    fn set_layout_config(&mut self, config: NestedConfig) {
        if self.layout_config == config {
            return;
        }
        self.layout_config = config;
        self.outdate_map();
    }

    /// Drops tile texts of an outdated map, unless it stays visible.
    fn forget_tiles(&mut self) {
        if !self.background {
            self.layout_meta.clear();
        }
    }

    /// Forgets maps drawn with other options. With background builds the old map
    /// stays visible until the new one is ready.
    fn outdate_map(&mut self) {
        self.map_options += 1;
        self.map_job = None;
        self.layout_cache.clear();
        if !self.background {
            self.layout.clear();
            self.layout_meta.clear();
        }
    }

    /// Whether the visible map answers `key` with the current options.
    fn layout_fits(&self, key: &LayoutKey) -> bool {
        self.layout.is_current(key) && self.layout_options == self.map_options
    }

    pub fn ensure_layout(&mut self, width: f32, height: f32, scale: f32) -> Option<LayoutKey> {
        let arc = self.data.clone()?;
        let folder = self.folder?;
        let generation = self.generation?;
        self.last_viewport = Some((width, height, scale));
        let initial_key = LayoutKey::new(
            generation,
            self.pinned_revision.get(),
            folder,
            self.filter_revision,
            width,
            height,
            scale,
        );
        // Fast path: a snapshot matching the model fields answers the render
        // request without locking the scan data. Built layouts never exist for
        // RootFailed scans, so a hit here also rules out RootFailed.
        if self.layout_fits(&initial_key) {
            return Some(initial_key);
        }
        if self.restore_cached_layout(initial_key) {
            return Some(initial_key);
        }
        let cache = self.view_cache();
        // Building the list may have moved the view to a newer revision.
        let key = LayoutKey::new(
            generation,
            self.pinned_revision.get(),
            folder,
            self.filter_revision,
            width,
            height,
            scale,
        );
        if key != initial_key {
            if self.layout_fits(&key) {
                return Some(key);
            }
            if self.restore_cached_layout(key) {
                return Some(key);
            }
        }
        let (failed, large, revision) = {
            let data = read_data(&arc);
            let failed = data.phase == ScanPhase::RootFailed;
            (failed, is_large(&data.tree, folder), data.revision)
        };
        if failed {
            return None;
        }
        let request = MapRequest {
            key,
            config: self.layout_config,
            by_allocation: self.by_allocation,
            filter: self.filter.clone(),
            selected: self.selected_node(),
        };
        if self.background && (cache.provisional || large) {
            let old = self
                .layout
                .current()
                .map(NestedSnapshot::key)
                .filter(|old| old.generation == generation && old.folder == folder);
            if cache.provisional {
                return old;
            }
            let wanted = (key, self.map_options);
            // Newer data for the map on screen can come one frame later.
            let refresh = self.layout_options == self.map_options
                && old.is_some_and(|old| {
                    let data_revision = key.data_revision;
                    LayoutKey {
                        data_revision,
                        ..old
                    } == key
                });
            let budget = if refresh {
                Duration::ZERO
            } else {
                self.view_budget
            };
            if self.map_job.as_ref().is_none_or(|job| job.key != wanted) {
                let view = Arc::clone(&cache.view);
                self.map_job = Some(Job::start(
                    wanted,
                    Arc::clone(&arc),
                    revision,
                    move |access| view::build_map(access, &view, &request),
                ));
                let progress = self.map_job.as_ref().expect("just started").wait(budget);
                if let Progress::Ready(map) = progress {
                    self.map_job = None;
                    self.show_map(map);
                    return Some(key);
                }
            }
            return old;
        }
        let map = view::build_map(&Direct(&read_data(&arc)), &cache.view, &request)?;
        self.show_map(map);
        Some(key)
    }

    /// Identifies the visible map for caches derived from it.
    pub fn map_version(&self) -> u64 {
        self.map_version
    }

    fn selected_node(&self) -> Option<NodeId> {
        match self.selection {
            Some(Selection::Node(id)) => Some(id),
            _ => None,
        }
    }

    fn show_map(&mut self, map: Map) {
        let Map {
            key,
            snapshot,
            meta,
            ms,
        } = map;
        if self.layout.publish(&key, snapshot) {
            // The selection may have moved while the map was being built.
            self.layout.set_selected(&key, self.selected_node());
            self.layout_options = self.map_options;
            self.map_version += 1;
            self.layout_meta = meta;
            self.layout_ms = Some(ms);
            self.cache_current_layout(key);
        }
    }

    /// Makes a previously computed layout for `key` current again, applying the
    /// model selection. Returns false when the recent-layout cache has no copy.
    fn restore_cached_layout(&mut self, key: LayoutKey) -> bool {
        let Some(index) = self.layout_cache.iter().position(|entry| entry.key == key) else {
            return false;
        };
        let entry = self.layout_cache.remove(index);
        let selected = match self.selection {
            Some(Selection::Node(id)) => Some(id),
            _ => None,
        };
        let snapshot = entry.snapshot.with_selected(selected);
        if !self.layout.publish(&key, snapshot) {
            return false;
        }
        self.layout_meta = entry.meta.clone();
        self.layout_options = self.map_options;
        self.map_version += 1;
        self.layout_cache.push(entry);
        true
    }

    /// Stores the current layout in the recent-layout cache. Entries for other
    /// revisions, filters or viewports are dropped and the oldest are evicted.
    fn cache_current_layout(&mut self, key: LayoutKey) {
        let Some(snapshot) = self.layout.current() else {
            return;
        };
        let cached = CachedLayout {
            key,
            snapshot: snapshot.clone(),
            meta: self.layout_meta.clone(),
        };
        self.layout_cache.retain(|entry| {
            entry.key != key
                && entry.key.generation == key.generation
                && entry.key.data_revision == key.data_revision
                && entry.key.filter_revision == key.filter_revision
                && entry.key.width_bits == key.width_bits
                && entry.key.height_bits == key.height_bits
                && entry.key.scale_bits == key.scale_bits
        });
        self.layout_cache.push(cached);
        while self.layout_cache.len() > LAYOUT_CACHE_LIMIT {
            self.layout_cache.remove(0);
        }
    }

    pub fn layout(&self) -> Option<&NestedSnapshot> {
        self.layout.current()
    }

    /// Layout key for the current viewport and scan state, if a layout can exist.
    /// Derived from model fields only, so hover hit-testing does not lock scan data.
    fn current_layout_key(&self) -> Option<LayoutKey> {
        let (width, height, scale) = self.last_viewport?;
        let _ = self.data.as_ref()?;
        let generation = self.generation?;
        let folder = self.folder?;
        let key = LayoutKey::new(
            generation,
            self.pinned_revision.get(),
            folder,
            self.filter_revision,
            width,
            height,
            scale,
        );
        // Only a current snapshot can be hit-tested or have its selection
        // updated; RootFailed scans never publish a layout.
        self.layout_fits(&key).then_some(key)
    }

    /// Hit-test the current layout without changing the selection.
    pub fn hit_test_tile(&self, x: f32, y: f32) -> Option<TileId> {
        let key = self.current_layout_key()?;
        self.layout.hit_test(&key, x, y)
    }

    /// Metadata for a tile from the last accepted layout, if still present.
    pub fn tile_meta(&self, id: NodeId) -> Option<&TileMeta> {
        self.layout_meta.get(&id)
    }

    pub fn click_tile(&mut self, x: f32, y: f32) -> Option<TileId> {
        let hit = self.hit_test_tile(x, y)?;
        match hit {
            TileId::Node(id) => {
                if self.select_node(id) {
                    Some(TileId::Node(id))
                } else {
                    None
                }
            }
            TileId::Other => {
                if self.view_mode == ViewMode::Map {
                    self.set_view_mode(ViewMode::List);
                }
                self.clear_marks();
                self.focus = Focus::Results;
                self.selection = None;
                self.selection_index = None;
                self.sync_layout_selection();
                Some(TileId::Other)
            }
        }
    }

    #[cfg(feature = "gui")]
    pub(crate) fn metadata_source(&self) -> Option<(Arc<SharedData>, PathBuf)> {
        Some((self.data.clone()?, self.root.clone()?))
    }

    pub fn node_name(&self, id: NodeId) -> Option<String> {
        let arc = self.data.as_ref()?;
        let data = read_data(arc);
        if data.phase == ScanPhase::RootFailed {
            return None;
        }
        if self.is_all_drives() && id == data.tree.root() {
            return Some(tr!("All drives").to_string());
        }
        Some(String::from_utf16_lossy(data.tree.name(id)))
    }

    pub fn node_is_dir(&self, id: NodeId) -> Option<bool> {
        let arc = self.data.as_ref()?;
        let data = read_data(arc);
        if data.phase == ScanPhase::RootFailed {
            return None;
        }
        if !data.tree.contains(id) {
            return None;
        }
        Some(data.tree.is_dir(id))
    }

    pub fn node_size_text(&self, id: NodeId) -> String {
        let Some(arc) = &self.data else {
            return String::new();
        };
        let data = read_data(arc);
        if data.phase == ScanPhase::RootFailed {
            return String::new();
        }
        view::node_size_text(&data.tree, id)
    }

    // --- T15: panels, focus, keyboard

    pub fn details_open(&self) -> bool {
        self.details_open
    }

    pub fn toggle_details(&mut self) {
        self.details_open = !self.details_open;
    }

    pub fn issues_open(&self) -> bool {
        self.issues_open
    }

    pub fn toggle_issues(&mut self) {
        self.issues_open = !self.issues_open;
    }

    pub fn focus(&self) -> Focus {
        self.focus
    }

    pub fn set_focus(&mut self, focus: Focus) {
        self.focus = focus;
    }

    pub fn focus_next(&mut self) {
        self.focus = self.focus.next();
    }

    pub fn focus_prev(&mut self) {
        self.focus = self.focus.previous();
    }

    pub fn type_char(&mut self, ch: char) -> bool {
        if ch.is_control() {
            return false;
        }
        match self.focus {
            Focus::Source => {
                self.source_input.push(ch);
                true
            }
            Focus::FilterName => self.append_filter(FilterField::Name, ch),
            Focus::FilterExtension => self.append_filter(FilterField::Extension, ch),
            Focus::FilterMinimum => self.append_filter(FilterField::Minimum, ch),
            _ => false,
        }
    }

    pub fn backspace(&mut self) -> bool {
        match self.focus {
            Focus::Source => {
                self.source_input.pop();
                true
            }
            Focus::FilterName => self.backspace_filter(FilterField::Name),
            Focus::FilterExtension => self.backspace_filter(FilterField::Extension),
            Focus::FilterMinimum => self.backspace_filter(FilterField::Minimum),
            _ => false,
        }
    }

    pub fn enter(&mut self) -> bool {
        match self.focus {
            Focus::Source => self.start_scan(),
            Focus::FilterName => {
                let value = self.filter_draft.name.clone();
                self.set_filter_field(FilterField::Name, &value);
                true
            }
            Focus::FilterExtension => {
                let value = self.filter_draft.extension.clone();
                self.set_filter_field(FilterField::Extension, &value);
                true
            }
            Focus::FilterMinimum => {
                let value = self.filter_draft.min_bytes.clone();
                self.set_filter_field(FilterField::Minimum, &value);
                true
            }
            Focus::Results => self.enter_selected(),
            Focus::Details | Focus::Issues => false,
        }
    }

    pub fn escape(&mut self) -> bool {
        match self.focus {
            Focus::Details if self.details_open => {
                self.details_open = false;
                self.focus = Focus::Results;
                true
            }
            Focus::Issues if self.issues_open => {
                self.issues_open = false;
                self.focus = Focus::Results;
                true
            }
            Focus::FilterName | Focus::FilterExtension | Focus::FilterMinimum | Focus::Source => {
                self.focus = Focus::Results;
                true
            }
            _ => false,
        }
    }

    #[allow(dead_code)] // Part of the AppModel API used by tests and tools.
    pub fn select_next(&mut self) -> bool {
        self.pin_current_revision();
        self.focus = Focus::Results;
        let cache = self.view_cache();
        let rows = &cache.rows;
        if rows.is_empty() {
            return false;
        }
        let current = match self.selection {
            Some(Selection::Node(id)) => self.current_row_index(&cache, id),
            _ => None,
        };
        let index = match current {
            Some(index) => (index + 1).min(rows.len() - 1),
            None => 0,
        };
        self.select_row_index(rows, index)
    }

    #[allow(dead_code)] // Part of the AppModel API used by tests and tools.
    pub fn select_prev(&mut self) -> bool {
        self.pin_current_revision();
        self.focus = Focus::Results;
        let cache = self.view_cache();
        let rows = &cache.rows;
        if rows.is_empty() {
            return false;
        }
        let current = match self.selection {
            Some(Selection::Node(id)) => self.current_row_index(&cache, id),
            _ => None,
        };
        let index = match current {
            Some(index) => index.saturating_sub(1),
            None => rows.len() - 1,
        };
        self.select_row_index(rows, index)
    }

    pub fn alt_left(&mut self) -> bool {
        self.history_back()
    }

    pub fn alt_right(&mut self) -> bool {
        self.history_forward()
    }

    pub fn alt_up(&mut self) -> bool {
        self.go_up()
    }

    // --- multiple selection

    /// Marked entries, or the single selected one.
    pub fn chosen(&self) -> Vec<NodeId> {
        if !self.marked.is_empty() {
            return self.marked.iter().copied().collect();
        }
        match self.selection {
            Some(Selection::Node(id)) => vec![id],
            _ => Vec::new(),
        }
    }

    /// Entry behind the selected skipped place.
    #[cfg(feature = "gui")]
    pub(crate) fn issue_node(&self) -> Option<NodeId> {
        let Some(Selection::Issue(index)) = self.selection else {
            return None;
        };
        let data = read_data(self.data.as_ref()?);
        data.issues.get(index).map(|issue| issue.node)
    }

    pub fn is_marked(&self, id: NodeId) -> bool {
        self.marked.contains(&id)
    }

    /// Number and known size of the marked entries.
    pub fn marked_summary(&self) -> (usize, u128) {
        (self.marked.len(), self.marked_bytes)
    }

    pub fn clear_marks(&mut self) -> bool {
        let changed = !self.marked.is_empty();
        self.marked.clear();
        self.marked_bytes = 0;
        self.mark_anchor = None;
        changed
    }

    fn sum_marks(&mut self) {
        let Some(arc) = &self.data else {
            self.marked.clear();
            return;
        };
        let data = read_data(arc);
        self.marked.retain(|&id| data.tree.attached(id));
        self.marked_bytes = self
            .marked
            .iter()
            .filter_map(|&id| node_weight(&data.tree, id, false))
            .map(u128::from)
            .sum();
    }

    /// Ctrl + click. The first use also keeps the plain selection.
    pub fn toggle_mark(&mut self, index: usize, id: NodeId) {
        self.pin_current_revision();
        if self.marked.is_empty()
            && let Some(Selection::Node(selected)) = self.selection
        {
            self.marked.insert(selected);
        }
        if !self.marked.remove(&id) {
            self.marked.insert(id);
        }
        self.selection = Some(Selection::Node(id));
        self.selection_index = Some(index);
        self.mark_anchor = Some(id);
        self.focus = Focus::Results;
        self.sum_marks();
        self.sync_layout_selection();
    }

    /// Shift + click. Marks every row between the anchor and `index`.
    pub fn mark_range(&mut self, index: usize) -> bool {
        self.pin_current_revision();
        let cache = self.view_cache();
        if index >= cache.rows.len() {
            return false;
        }
        let anchor = self.mark_anchor.or(match self.selection {
            Some(Selection::Node(id)) => Some(id),
            _ => None,
        });
        let start = anchor.and_then(|id| cache.index_of(id)).unwrap_or(index);
        let (low, high) = (start.min(index), start.max(index));
        let high = high.min(low + MARK_LIMIT - 1);
        self.marked = cache.rows[low..=high].iter().map(|row| row.id).collect();
        self.mark_anchor = Some(cache.rows[start].id);
        self.selection = Some(Selection::Node(cache.rows[index].id));
        self.selection_index = Some(index);
        self.focus = Focus::Results;
        self.sum_marks();
        self.sync_layout_selection();
        true
    }

    pub fn mark_all(&mut self) -> bool {
        self.pin_current_revision();
        let cache = self.view_cache();
        self.marked = cache.rows.iter().take(MARK_LIMIT).map(|r| r.id).collect();
        self.sum_marks();
        !self.marked.is_empty()
    }

    /// Moves the selection by `delta` rows, extending the marks on request.
    pub fn move_selection(&mut self, delta: isize, extend: bool) -> bool {
        self.pin_current_revision();
        self.focus = Focus::Results;
        let cache = self.view_cache();
        let Some(last) = cache.rows.len().checked_sub(1) else {
            return false;
        };
        let current = match self.selection {
            Some(Selection::Node(id)) => self.current_row_index(&cache, id),
            _ => None,
        };
        let index = match current {
            _ if delta == isize::MIN => 0,
            _ if delta == isize::MAX => last,
            Some(index) => index.saturating_add_signed(delta).min(last),
            None if delta > 0 => 0,
            None => last,
        };
        if extend {
            return self.mark_range(index);
        }
        let cleared = self.clear_marks();
        self.select_row_index(&cache.rows, index) || cleared
    }

    // --- changes to a finished result

    pub fn refresh_branch(&mut self, id: NodeId) -> bool {
        if self.is_scanning() || self.refresh.is_some() {
            return false;
        }
        let (Some(arc), Some(root)) = (self.data.clone(), self.root.clone()) else {
            return false;
        };
        let path = {
            let data = read_data(&arc);
            if data.phase == ScanPhase::RootFailed || !node_is_dir(&data.tree, id) {
                return false;
            }
            if id == data.tree.root() {
                drop(data);
                return self.rescan();
            }
            data.tree.path(id, &root)
        };
        self.message = None;
        let job = crate::scan::BranchRefresh::start(arc, id, path, self.workers);
        self.refresh = Some((id, job));
        true
    }

    /// Files read so far by a running refresh.
    pub fn refreshing(&self) -> Option<u64> {
        self.refresh.as_ref().map(|(_, job)| job.files())
    }

    pub fn cancel_refresh(&mut self) {
        if let Some((_, job)) = &self.refresh {
            job.cancel();
        }
    }

    /// Increases whenever entries were removed or replaced after the scan.
    pub fn structure(&self) -> u64 {
        self.structure
    }

    fn poll_refresh(&mut self) -> bool {
        let Some((id, job)) = &self.refresh else {
            return false;
        };
        let Some(result) = job.take() else {
            return false;
        };
        let id = *id;
        self.refresh = None;
        match result {
            Ok(()) => self.structure_changed(id),
            Err(message) => self.message = Some(message),
        }
        true
    }

    /// Drops entries that left the disk. Returns how many were known.
    pub fn forget(&mut self, gone: &[NodeId]) -> usize {
        let Some(arc) = self.data.clone() else {
            return 0;
        };
        let (gone, parent) = {
            let data = read_data(&arc);
            let tree = &data.tree;
            let mut gone = gone.to_vec();
            gone.retain(|&id| tree.attached(id) && id != tree.root());
            let parent = gone.first().and_then(|&id| tree.parent(id));
            (gone, parent)
        };
        let Some(parent) = parent else {
            return 0;
        };
        write_data(&arc).remove_entries(&gone);
        self.structure_changed(parent);
        gone.len()
    }

    /// Moves every stored position off entries that left the tree.
    fn structure_changed(&mut self, near: NodeId) {
        let Some(arc) = self.data.clone() else {
            return;
        };
        {
            let data = read_data(&arc);
            let tree = &data.tree;
            if self.folder.is_some_and(|id| !tree.attached(id)) {
                self.folder = Some(if node_is_dir(tree, near) {
                    near
                } else {
                    tree.root()
                });
                self.selection = None;
                self.selection_index = None;
            }
            for history in [&mut self.history_back, &mut self.history_forward] {
                history.retain(|place| tree.attached(place.folder));
                for place in history.iter_mut() {
                    if matches!(place.selected, Some(Selection::Node(id)) if !tree.attached(id)) {
                        place.selected = None;
                    }
                }
            }
        }
        if matches!(self.selection, Some(Selection::Issue(_))) {
            self.selection = None;
        }
        self.structure += 1;
        self.sum_marks();
        self.forget_tiles();
        self.layout_cache.clear();
        *self.issue_rows_cache.borrow_mut() = None;
        *self.details_cache.borrow_mut() = None;
        self.pin_current_revision();
        self.reconcile(true);
    }

    /// Entry of the current result stored under `path`.
    pub fn find_path(&self, path: &Path) -> Option<NodeId> {
        let data = read_data(self.data.as_ref()?);
        if data.phase == ScanPhase::RootFailed {
            return None;
        }
        let tree = &data.tree;
        let same = |a: &std::ffi::OsStr, b: &std::ffi::OsStr| {
            a.eq_ignore_ascii_case(b)
                || a.to_string_lossy().to_lowercase() == b.to_string_lossy().to_lowercase()
        };
        let mut wanted = path.components();
        let mut id = tree.root();
        if self.is_all_drives() {
            let drive = path.ancestors().last()?;
            id = tree.children(id).find(|&child| {
                same(
                    std::ffi::OsStr::new(&String::from_utf16_lossy(tree.name(child))),
                    drive.as_os_str(),
                )
            })?;
            // The prefix and the root separator were matched above.
            wanted.by_ref().take(2).for_each(drop);
        } else {
            for part in self.root.as_ref()?.components() {
                if !same(part.as_os_str(), wanted.next()?.as_os_str()) {
                    return None;
                }
            }
        }
        for part in wanted {
            let part = part.as_os_str();
            id = tree.children(id).find(|&child| {
                same(
                    std::ffi::OsStr::new(&String::from_utf16_lossy(tree.name(child))),
                    part,
                )
            })?;
        }
        Some(id)
    }

    /// Absolute path of an entry, unless it only groups several drives.
    pub fn path_of(&self, id: NodeId) -> Option<PathBuf> {
        let data = read_data(self.data.as_ref()?);
        if !data.tree.attached(id) || (self.is_all_drives() && id == data.tree.root()) {
            return None;
        }
        Some(data.tree.path(id, self.root.as_ref()?))
    }

    /// Selects an entry found elsewhere, such as in a report or in the tree.
    pub fn go_to(&mut self, id: NodeId) -> bool {
        let parent = {
            let Some(arc) = &self.data else {
                return false;
            };
            let data = read_data(arc);
            if !data.tree.attached(id) {
                return false;
            }
            data.tree.parent(id)
        };
        let Some(parent) = parent else {
            return self.open_folder(id);
        };
        if self.filter_active() {
            self.clear_filter();
        }
        if self.folder != Some(parent) {
            self.enter_folder(parent);
        }
        self.select_node(id)
    }

    /// Key of the displayed data: scan generation and pinned revision.
    #[cfg(feature = "gui")]
    pub(crate) fn view_revision(&self) -> (u64, u64) {
        (
            self.generation.map_or(0, ScanId::value),
            self.pinned_revision.get(),
        )
    }

    /// Entry of the open folder that contains the selection.
    pub fn selected_branch(&self) -> Option<NodeId> {
        let Some(Selection::Node(mut id)) = self.selection else {
            return None;
        };
        let folder = self.folder?;
        let data = read_data(self.data.as_ref()?);
        while let Some(parent) = data.tree.parent(id) {
            if parent == folder {
                return Some(id);
            }
            id = parent;
        }
        None
    }

    /// Modification time of an entry, or zero.
    pub fn modified(&self, id: NodeId) -> u32 {
        self.data
            .as_ref()
            .map_or(0, |data| modified_of(&read_data(data).tree, id))
    }

    pub fn by_allocation(&self) -> bool {
        self.by_allocation
    }

    /// Switches the map between logical and allocated sizes.
    pub fn set_by_allocation(&mut self, on: bool) {
        if self.by_allocation != on {
            self.by_allocation = on;
            self.outdate_map();
        }
    }

    pub fn set_row_order(&mut self, order: RowOrder) {
        self.row_order = order;
        self.view_cache.get_mut().take();
        self.reconcile(true);
    }

    pub fn set_filter_draft(&mut self, draft: &FilterDraft) {
        self.clear_filter();
        for (field, value) in [
            (FilterField::Name, &draft.name),
            (FilterField::Extension, &draft.extension),
            (FilterField::Minimum, &draft.min_bytes),
        ] {
            if !value.is_empty() {
                self.set_filter_field(field, value);
            }
        }
        if draft.age != 0 {
            self.set_filter_age(draft.age);
        }
    }

    pub fn set_message(&mut self, text: impl Into<String>) {
        self.message = Some(text.into());
    }

    /// Drops every text built in the previous language.
    #[cfg(feature = "gui")]
    pub(crate) fn forget_texts(&mut self) {
        self.view_cache.get_mut().take();
        self.details_cache.get_mut().take();
        self.outdate_map();
        self.message = None;
        self.filter_error = Filter::from_draft(&self.filter_draft).err();
    }

    #[cfg(feature = "gui")]
    pub(crate) fn finished_record(&self) -> Option<crate::settings::ScanRecord> {
        let data = read_data(self.data.as_ref()?);
        if !matches!(data.phase, ScanPhase::Complete | ScanPhase::Partial) || data.saved.is_some() {
            return None;
        }
        Some(crate::settings::ScanRecord {
            path: if self.is_all_drives() {
                ALL_DRIVES.into()
            } else {
                self.root.as_ref()?.display().to_string()
            },
            when: crate::settings::unix_now(),
            files: data.files,
            directories: data.directories,
            bytes: u64::try_from(data.known_bytes).ok()?,
            elapsed_ms: data.elapsed_ms?,
            mft: data.mft,
            partial: data.phase == ScanPhase::Partial,
        })
    }

    /// Lines for the diagnostics panel, computed when it is drawn.
    #[cfg(feature = "gui")]
    pub(crate) fn diagnostics(&self) -> Vec<(&'static str, String)> {
        let memory = crate::profile::current_memory();
        let size = |n: usize| format_bytes(n as u128);
        let mut lines = vec![
            (
                tr!("Process memory"),
                format_bytes(memory.working_set_bytes.into()),
            ),
            (
                tr!("Peak memory"),
                format_bytes(memory.peak_working_set_bytes.into()),
            ),
            (
                tr!("Private memory"),
                format_bytes(memory.private_bytes.into()),
            ),
            (tr!("Scanner threads"), self.workers.to_string()),
        ];
        let Some(arc) = &self.data else {
            return lines;
        };
        let data = read_data(arc);
        let (nodes, nodes_cap, names, names_cap) = data.tree.buffer_bytes();
        let entries = data.files + data.directories;
        lines.extend([
            (tr!("Engine"), if data.mft { "MFT" } else { "Win32" }.to_owned()),
            (
                tr!("Scan time"),
                data.elapsed_ms.map_or("—".into(), format_elapsed_ms),
            ),
            (
                tr!("Speed"),
                data.elapsed_ms
                    .filter(|&ms| ms > 0.)
                    .map_or("—".into(), |ms| {
                        tr!("{0} entries/s", format_count((entries as f64 * 1000. / ms) as u64))
                    }),
            ),
            (tr!("Adding to the tree"), format_elapsed_ms(data.apply_ms)),
            (
                tr!("Summing up"),
                tr!("{0} in {1} passes", format_elapsed_ms(data.finalize_ms), data.finalize_count),
            ),
            (tr!("Data batches"), format_count(data.batches)),
            (
                tr!("Scanner waited for the window"),
                format_elapsed_ms(data.blocked_ms),
            ),
            (
                tr!("MFT stages"),
                data.mft_stages.map_or("—".into(), |s| {
                    tr!("preparing the volume {0} · first data {1} · waiting for the drive {2} · building the tree {3}", format_elapsed_ms(s.open), format_elapsed_ms(s.first), format_elapsed_ms(s.wait), format_elapsed_ms(s.build))
                }),
            ),
            (
                tr!("Tree records"),
                tr!("{0} of {1}", size(nodes), size(nodes_cap)),
            ),
            (tr!("Names"), tr!("{0} of {1}", size(names), size(names_cap))),
            (
                tr!("Records unused after changes"),
                format_count((data.tree.len() as u64).saturating_sub(entries)),
            ),
            (tr!("Folder totals"), size(data.tree.pending_bytes())),
            (
                tr!("Map tiles"),
                self.layout
                    .current()
                    .map_or("—".into(), |s| s.tiles().len().to_string()),
            ),
            (
                tr!("Last map layout"),
                self.layout_ms
                    .map_or("—".into(), |ms| crate::lang::decimal(format!("{ms:.2} ms"))),
            ),
        ]);
        lines
    }

    // --- internals

    fn has_data(&self) -> bool {
        let Some(arc) = &self.data else {
            return false;
        };
        read_data(arc).phase != ScanPhase::RootFailed
    }

    /// Pins the view to the current data revision so user actions rebuild the
    /// view immediately instead of waiting for the next poll refresh.
    fn pin_current_revision(&mut self) {
        let (revision, scanning) = match &self.data {
            Some(arc) => {
                let data = read_data(arc);
                (data.revision, !data.phase.is_terminal())
            }
            None => (0, false),
        };
        // The list on screen refreshes itself while a scan runs. Rebuilding it
        // for every click would only hold up the click.
        if self.background
            && scanning
            && let Some((generation, folder)) = self.generation.zip(self.folder)
            && self.shows(generation, folder)
        {
            return;
        }
        self.pinned_revision.set(revision);
        self.last_view_refresh = Some(Instant::now());
        self.view_filter_revision = self.filter_revision;
    }

    /// Row position of `id` using the validated selection cache first.
    fn current_row_index(&self, cache: &ViewCache, id: NodeId) -> Option<usize> {
        self.selection_index
            .filter(|&index| cache.rows.get(index).map(|row| row.id) == Some(id))
            .or_else(|| cache.index_of(id))
    }

    /// Returns the cached view for the current (generation, pinned revision,
    /// folder, filter revision) key, rebuilding it lazily when the key changes.
    /// The cache hit path does not lock the scan data.
    fn view_cache(&self) -> Rc<ViewCache> {
        let Some(arc) = &self.data else {
            let generation = self.generation.unwrap_or(self.idle_generation);
            if let Some(cache) = self.view_cache.borrow().as_ref()
                && !cache.has_data
                && cache.generation == generation
                && cache.data_revision == 0
                && cache.folder.is_none()
                && cache.filter_revision == self.filter_revision
                && cache.order == self.row_order
            {
                return Rc::clone(cache);
            }
            let view = self
                .filter
                .evaluate(generation, 0, self.filter_revision, &[]);
            let coverage = Coverage::from_view(&view, ScanPhase::RootFailed, None, &[]);
            let cache = Rc::new(ViewCache {
                generation,
                data_revision: 0,
                folder: None,
                filter_revision: self.filter_revision,
                order: self.row_order,
                has_data: false,
                provisional: false,
                rows: Rc::default(),
                visible: Default::default(),
                lookup: Cell::default(),
                view: Arc::new(view),
                coverage: Rc::new(coverage),
                breadcrumb: Rc::new(Vec::new()),
                path_text: String::new(),
                status: Rc::new(status_from(None)),
            });
            *self.view_cache.borrow_mut() = Some(Rc::clone(&cache));
            return cache;
        };
        let key_revision = self.pinned_revision.get();
        let key_folder = self.folder;
        if let Some(cache) = self.view_cache.borrow().as_ref()
            && cache.has_data
            && self
                .generation
                .is_none_or(|generation| generation == cache.generation)
            && cache.data_revision == key_revision
            && cache.folder == key_folder
            && cache.filter_revision == self.filter_revision
            && cache.order == self.row_order
        {
            return Rc::clone(cache);
        }
        if let Some(cache) = self.view_in_background(arc) {
            return cache;
        }
        let data = read_data(arc);
        let folder = self.folder.unwrap_or_else(|| data.tree.root());
        let access = Direct(&data);
        let view = self.reusable_view(&data, folder).unwrap_or_else(|| {
            let view = view::evaluate(&access, &self.filter, self.filter_revision, folder);
            Arc::new(view.expect("a direct build cannot be stopped"))
        });
        let rows = if data.phase == ScanPhase::RootFailed {
            Vec::new()
        } else {
            view::order_rows(&access, &view, self.row_order)
                .expect("a direct build cannot be stopped")
        };
        self.pinned_revision.set(data.revision);
        self.store_view(&data, view, Rc::new(rows), false)
    }

    /// Filter result of the visible list, if only the order has changed.
    fn reusable_view(&self, data: &ScanData, folder: NodeId) -> Option<Arc<FilterView>> {
        let cache = self.view_cache.borrow();
        let cache = cache.as_ref()?;
        let fits = cache.has_data
            && !cache.provisional
            && cache.generation == data.generation
            && cache.view.data_revision == data.revision
            && cache.folder == Some(folder)
            && cache.filter_revision == self.filter_revision;
        fits.then(|| Arc::clone(&cache.view))
    }

    /// Whether the cached list belongs to this folder and filter.
    fn shows(&self, generation: ScanId, folder: NodeId) -> bool {
        self.view_cache.borrow().as_ref().is_some_and(|cache| {
            cache.has_data
                && cache.generation == generation
                && cache.folder == Some(folder)
                && cache.filter_revision == self.filter_revision
                && cache.order == self.row_order
        })
    }

    fn start_list(&self, arc: &Arc<SharedData>, folder: NodeId, reuse: Option<Arc<FilterView>>) {
        let (generation, revision, terminal) = {
            let data = read_data(arc);
            (data.generation, data.revision, data.phase.is_terminal())
        };
        let key = ListKey {
            generation,
            folder,
            filter_revision: self.filter_revision,
            order: self.row_order,
            revision: terminal.then_some(revision),
        };
        let mut slot = self.list_job.borrow_mut();
        if slot.as_ref().is_none_or(|job| job.key != key) {
            let filter = self.filter.clone();
            *slot = Some(Job::start(key, Arc::clone(arc), revision, move |access| {
                let view = match reuse {
                    Some(view) => view,
                    None => Arc::new(view::evaluate(
                        access,
                        &filter,
                        key.filter_revision,
                        folder,
                    )?),
                };
                let rows = view::order_rows(access, &view, key.order)?;
                Some(BuiltList { view, rows })
            }));
        }
    }

    /// Builds the list of a large folder on another thread. Returns the list, or
    /// a stand-in when it takes too long for one frame. `None` asks the caller to
    /// build it at once.
    fn view_in_background(&self, arc: &Arc<SharedData>) -> Option<Rc<ViewCache>> {
        if !self.background {
            return None;
        }
        let (folder, reuse) = {
            let data = read_data(arc);
            let folder = self.folder.unwrap_or_else(|| data.tree.root());
            if data.phase == ScanPhase::RootFailed || !is_large(&data.tree, folder) {
                return None;
            }
            (folder, self.reusable_view(&data, folder))
        };
        self.start_list(arc, folder, reuse);
        let progress = self.list_job.borrow().as_ref()?.wait(self.view_budget);
        match progress {
            Progress::Ready(built) => {
                self.list_job.borrow_mut().take();
                Some(self.install_list(arc, built))
            }
            Progress::Lost => {
                self.list_job.borrow_mut().take();
                None
            }
            Progress::Running => {
                let data = read_data(arc);
                let previous = self.view_cache.borrow().clone().filter(|cache| {
                    cache.generation == data.generation && cache.folder == Some(folder)
                });
                let (view, rows) = match previous {
                    Some(cache) => (Arc::clone(&cache.view), Rc::clone(&cache.rows)),
                    None => {
                        let revision = self.pinned_revision.get();
                        let empty = self.filter.evaluate(
                            data.generation,
                            revision,
                            self.filter_revision,
                            &[],
                        );
                        (Arc::new(empty), Rc::default())
                    }
                };
                Some(self.store_view(&data, view, rows, true))
            }
        }
    }

    fn install_list(&self, arc: &SharedData, built: BuiltList) -> Rc<ViewCache> {
        self.pinned_revision.set(built.view.data_revision);
        *self.details_cache.borrow_mut() = None;
        self.store_view(&read_data(arc), built.view, Rc::new(built.rows), false)
    }

    fn store_view(
        &self,
        data: &ScanData,
        view: Arc<FilterView>,
        rows: Rc<Vec<RowKey>>,
        provisional: bool,
    ) -> Rc<ViewCache> {
        let coverage = Coverage::from_view(&view, data.phase, data.reason.clone(), &data.issues);
        let (breadcrumb, path_text) = if data.phase == ScanPhase::RootFailed {
            (Vec::new(), String::new())
        } else {
            (self.breadcrumb_from(data), self.path_text_from(data))
        };
        let cache = Rc::new(ViewCache {
            generation: data.generation,
            data_revision: self.pinned_revision.get(),
            folder: self.folder,
            filter_revision: self.filter_revision,
            order: self.row_order,
            has_data: true,
            provisional,
            rows,
            visible: Default::default(),
            lookup: Cell::default(),
            view,
            coverage: Rc::new(coverage),
            breadcrumb: Rc::new(breadcrumb),
            path_text,
            status: Rc::new(status_from(Some(data))),
        });
        *self.view_cache.borrow_mut() = Some(Rc::clone(&cache));
        cache
    }

    /// Takes over finished background builds. Returns whether the view changed.
    fn poll_jobs(&mut self) -> bool {
        let Some(arc) = self.data.clone() else {
            return false;
        };
        let mut changed = false;
        let list = self.list_job.get_mut();
        let progress = list.as_ref().map_or(Progress::Running, Job::poll);
        if !matches!(progress, Progress::Running) {
            let key = list.take().expect("polled above").key;
            let wanted = Some(key.generation) == self.generation
                && Some(key.folder) == self.folder
                && key.filter_revision == self.filter_revision
                && key.order == self.row_order;
            let waiting = |cache: &Rc<ViewCache>| cache.provisional;
            match progress {
                Progress::Ready(built) if wanted => {
                    self.install_list(&arc, built);
                    self.reconcile(true);
                }
                // The next request for the list starts over.
                _ if self.view_cache.get_mut().as_ref().is_some_and(waiting) => {
                    self.view_cache.get_mut().take();
                }
                _ => {}
            }
            changed = true;
        }
        let map = self.map_job.as_ref().map(Job::poll);
        if let Some(Progress::Ready(_) | Progress::Lost) = &map {
            let options = self.map_job.take().expect("polled above").key.1;
            if let Some(Progress::Ready(map)) = map
                && options == self.map_options
                && Some(map.key.folder) == self.folder
            {
                self.show_map(map);
            }
            changed = true;
        }
        changed
    }

    fn breadcrumb_from(&self, data: &ScanData) -> Vec<Crumb> {
        let Some(root) = &self.root else {
            return Vec::new();
        };
        let Some(folder) = self.folder else {
            return Vec::new();
        };
        let Some(chain) = path_to(&data.tree, folder) else {
            return Vec::new();
        };
        let root_id = data.tree.root();
        let all_drives = self.is_all_drives();
        chain
            .into_iter()
            .map(|id| {
                let label = if id == root_id {
                    if all_drives {
                        tr!("All drives").to_string()
                    } else {
                        root.display().to_string()
                    }
                } else {
                    String::from_utf16_lossy(data.tree.name(id))
                };
                Crumb { id, label }
            })
            .collect()
    }

    fn path_text_from(&self, data: &ScanData) -> String {
        let Some(root) = &self.root else {
            return String::new();
        };
        let Some(folder) = self.folder else {
            return String::new();
        };
        if self.is_all_drives() && folder == data.tree.root() {
            return tr!("All drives").to_string();
        }
        data.tree.path(folder, root).display().to_string()
    }

    fn issue_rows_from(&self, data: &ScanData) -> Rc<Vec<IssueRow>> {
        let Some(root) = &self.root else {
            return Rc::new(Vec::new());
        };
        let total = data.issues.len();
        let all_drives = self.is_all_drives();
        let previous = {
            let cache = self.issue_rows_cache.borrow();
            match cache.as_ref() {
                Some(cached)
                    if cached.generation == data.generation
                        && cached.root.as_deref() == Some(root.as_path())
                        && cached.all_drives == all_drives
                        && cached.count <= total =>
                {
                    if cached.count == total {
                        return Rc::clone(&cached.rows);
                    }
                    Some(Rc::clone(&cached.rows))
                }
                _ => None,
            }
        };
        let start = previous.as_ref().map_or(0, |rows| rows.len());
        let mut rows = Vec::with_capacity(total);
        if let Some(previous) = &previous {
            rows.extend(previous.iter().cloned());
        }
        for (index, issue) in data.issues.iter().enumerate().skip(start) {
            let path = data.tree.path(issue.node, root).display().to_string();
            let reason = match issue.os_code {
                Some(code) => tr!("{0} (code {1})", issue.kind.label(), code),
                None if data.mft => data
                    .reason
                    .clone()
                    .unwrap_or_else(|| issue.kind.label().to_string()),
                None => issue.kind.label().to_string(),
            };
            rows.push(IssueRow {
                index,
                path,
                reason,
            });
        }
        let rows = Rc::new(rows);
        *self.issue_rows_cache.borrow_mut() = Some(IssueRowsCache {
            generation: data.generation,
            root: Some(root.clone()),
            all_drives,
            count: total,
            rows: Rc::clone(&rows),
        });
        rows
    }

    fn reconcile(&mut self, allow_nested: bool) {
        let Some(arc) = self.data.clone() else {
            self.selection = None;
            self.selection_index = None;
            return;
        };
        let (generation, root) = {
            let data = read_data(&arc);
            (data.generation, data.tree.root())
        };
        if self.generation != Some(generation) || self.folder.is_none() {
            self.folder = Some(root);
            self.selection = None;
            self.selection_index = None;
            self.layout_meta.clear();
        }
        let cache = self.view_cache();
        if cache.provisional {
            // Judge the selection once the right rows are there.
            if !allow_nested {
                self.filtered_folder = self.folder;
            }
            return;
        }
        let filtered = self.filtered_folder.take();
        let allow_nested = allow_nested && (filtered.is_none() || filtered != self.folder);
        let rows = &cache.rows;

        let issue_count = cache.coverage.issues.len();
        let nested_valid = {
            let data = read_data(&arc);
            if data.phase == ScanPhase::RootFailed {
                false
            } else {
                let folder = self.folder.unwrap_or_else(|| data.tree.root());
                let selected_id = match self.selection {
                    Some(Selection::Node(id)) => Some(id),
                    _ => None,
                };
                allow_nested
                    && selected_id.is_some_and(|id| is_strict_descendant(&data.tree, folder, id))
            }
        };
        match self.selection {
            Some(Selection::Node(id)) => {
                let row_index = self
                    .selection_index
                    .filter(|&index| rows.get(index).map(|row| row.id) == Some(id))
                    .or_else(|| rows.iter().position(|row| row.id == id));
                if let Some(index) = row_index {
                    self.selection_index = Some(index);
                } else if nested_valid {
                    self.selection_index = None;
                } else if rows.is_empty() {
                    self.selection = None;
                    self.selection_index = None;
                } else {
                    let index = self.selection_index.unwrap_or(0).min(rows.len() - 1);
                    self.selection = Some(Selection::Node(rows[index].id));
                    self.selection_index = Some(index);
                }
            }
            Some(Selection::Issue(index)) => {
                if index >= issue_count {
                    self.selection = None;
                    self.selection_index = None;
                }
            }
            None => {
                self.selection_index = None;
            }
        }
        self.sync_layout_selection();
    }

    fn enter_folder(&mut self, id: NodeId) {
        self.clear_marks();
        self.pin_current_revision();
        if let Some(folder) = self.folder {
            self.history_back.push(Location {
                folder,
                selected: self.selection,
            });
        }
        self.history_forward.clear();
        if self.folder != Some(id) {
            self.layout_meta.clear();
        }
        self.folder = Some(id);
        self.selection = None;
        self.selection_index = None;
        self.focus = Focus::Results;
        self.sync_layout_selection();
    }

    fn move_history(&mut self, back: bool) -> bool {
        let Some(arc) = self.data.clone() else {
            return false;
        };
        loop {
            let location = if back {
                self.history_back.pop()
            } else {
                self.history_forward.pop()
            };
            let Some(location) = location else {
                return false;
            };
            let exists = {
                let data = read_data(&arc);
                data.phase != ScanPhase::RootFailed && node_is_dir(&data.tree, location.folder)
            };
            if !exists {
                continue;
            }
            let current = self.folder.map(|folder| Location {
                folder,
                selected: self.selection,
            });
            if let Some(current) = current {
                if back {
                    self.history_forward.push(current);
                } else {
                    self.history_back.push(current);
                }
            }
            self.clear_marks();
            if self.folder != Some(location.folder) {
                self.layout_meta.clear();
            }
            self.folder = Some(location.folder);
            self.selection = location.selected;
            self.selection_index = None;
            self.focus = Focus::Results;
            self.pin_current_revision();
            self.reconcile(true);
            return true;
        }
    }

    fn select_row_index(&mut self, rows: &[RowKey], index: usize) -> bool {
        let id = rows[index].id;
        if self.selection == Some(Selection::Node(id)) {
            self.selection_index = Some(index);
            return false;
        }
        self.selection = Some(Selection::Node(id));
        self.selection_index = Some(index);
        self.sync_layout_selection();
        true
    }

    fn append_filter(&mut self, field: FilterField, ch: char) -> bool {
        let mut value = match field {
            FilterField::Name => self.filter_draft.name.clone(),
            FilterField::Extension => self.filter_draft.extension.clone(),
            FilterField::Minimum => self.filter_draft.min_bytes.clone(),
        };
        value.push(ch);
        self.set_filter_field(field, &value);
        true
    }

    fn backspace_filter(&mut self, field: FilterField) -> bool {
        let mut value = match field {
            FilterField::Name => self.filter_draft.name.clone(),
            FilterField::Extension => self.filter_draft.extension.clone(),
            FilterField::Minimum => self.filter_draft.min_bytes.clone(),
        };
        if value.pop().is_some() {
            self.set_filter_field(field, &value);
        }
        true
    }

    fn sync_layout_selection(&mut self) {
        let Some(key) = self.current_layout_key() else {
            return;
        };
        let selected = match self.selection {
            Some(Selection::Node(id)) => Some(id),
            _ => None,
        };
        self.layout.set_selected(&key, selected);
    }
}

/// Status bar view for the current scan data (or the idle prompt when absent).
fn status_from(data: Option<&ScanData>) -> StatusView {
    let mut view = StatusView {
        phase_label: tr!("Choose a drive or folder to check.").into(),
        show_result_detail: false,
        detail: String::new(),
        files: 0,
        directories: 0,
        bytes_text: "0 B".into(),
        can_cancel: false,
        can_start: true,
        has_result: false,
        issues: 0,
    };
    let Some(data) = data else {
        return view;
    };
    let saved = data.saved.map(|when| {
        #[cfg(feature = "gui")]
        return tr!("Saved scan from {0}.", crate::metadata::stamp(when));
        #[cfg(not(feature = "gui"))]
        return tr!("Saved scan {0}.", when);
    });
    view.files = data.files;
    view.directories = data.directories;
    view.bytes_text = format_bytes(data.known_bytes);
    view.issues = data.issues.len();
    view.show_result_detail = data.fallback.is_some() || (data.mft && data.reason.is_some());
    match data.phase {
        ScanPhase::Scanning => {
            view.phase_label = tr!("Scanning…").into();
            let entries = data.files + data.directories;
            view.detail = if data.mft_opening && !data.mft {
                // Before the first raw read Windows empties its cache of the
                // volume. After a regular scan of a large disk this takes a while.
                tr!("Windows is preparing the volume for reading the MFT.").into()
            } else if entries == 0 {
                tr!("Looking for files in the chosen folder.").into()
            } else {
                tr!(
                    "{0} entries read. The result may still change.",
                    format_count(entries)
                )
            };
            view.can_cancel = true;
            view.can_start = false;
            view.has_result = false;
        }
        ScanPhase::Cancelling => {
            view.phase_label = tr!("Canceling…").into();
            view.detail = tr!("Stopping the scan…").into();
            view.can_cancel = false;
            view.can_start = false;
            view.has_result = false;
        }
        ScanPhase::Complete => {
            view.phase_label = TerminalStatus::Complete.label().into();
            view.detail = tr!("Scan finished.").into();
            view.can_cancel = false;
            view.can_start = true;
            view.has_result = true;
        }
        ScanPhase::Partial => {
            view.phase_label = TerminalStatus::Partial.label().into();
            let count = data.issues.len();
            view.detail = trn!(
                count as u64,
                "Part of the data was read. {0} area skipped.|Part of the data was read. {0} areas skipped.",
                count
            );
            view.can_cancel = false;
            view.can_start = true;
            view.has_result = true;
        }
        ScanPhase::Canceled => {
            view.phase_label = TerminalStatus::Canceled.label().into();
            view.detail = tr!("The data below was collected before the scan stopped.").into();
            view.can_cancel = false;
            view.can_start = true;
            view.has_result = true;
        }
        ScanPhase::RootFailed => {
            view.phase_label = TerminalStatus::RootFailed.label().into();
            let reason = data.reason.as_deref().unwrap_or(tr!("Unknown error."));
            view.detail = tr!("Could not start the scan. {0}", reason);
            view.can_cancel = false;
            view.can_start = true;
            view.has_result = false;
        }
    }
    if data.mft {
        view.phase_label.push_str(" · MFT");
        if let Some(reason) = &data.reason {
            view.detail.clone_from(reason);
        }
    }
    if let Some(reason) = &data.fallback {
        view.detail = tr!("Win32 scan. {0}", reason);
    }
    if let Some(text) = saved.filter(|_| view.has_result) {
        view.detail = text;
        view.show_result_detail = true;
    }
    view
}

/// Whether a view of `folder` may touch more entries than one frame allows.
fn is_large(tree: &Tree, folder: NodeId) -> bool {
    tree.dir_stats(folder)
        .is_some_and(|stats| stats.files + stats.folders > SMALL_FOLDER)
}

#[cfg(test)]
fn rows_from(data: &ScanData, view: &FilterView) -> Vec<RowKey> {
    ordered_rows(data, view, RowOrder::default())
}
#[cfg(test)]
fn ordered_rows(data: &ScanData, view: &FilterView, order: RowOrder) -> Vec<RowKey> {
    view::order_rows(&Direct(data), view, order).unwrap()
}

/// Returns the node chain from the root to `target`, inclusive.
fn path_to(tree: &Tree, target: NodeId) -> Option<Vec<NodeId>> {
    if !tree.attached(target) {
        return None;
    }
    let mut chain = vec![target];
    let mut current = target;
    while let Some(parent) = tree.parent(current) {
        chain.push(parent);
        current = parent;
    }
    if current != tree.root() {
        return None;
    }
    chain.reverse();
    Some(chain)
}

fn node_is_dir(tree: &Tree, target: NodeId) -> bool {
    tree.attached(target) && tree.is_dir(target)
}

/// True iff `id` is a strict descendant of `folder` in `tree`.
fn is_strict_descendant(tree: &Tree, folder: NodeId, id: NodeId) -> bool {
    if !tree.contains(id) || !tree.contains(folder) {
        return false;
    }
    let mut current = tree.parent(id);
    while let Some(parent) = current {
        if parent == folder {
            return true;
        }
        current = tree.parent(parent);
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::filter::{DetailsSubject, SizeState};
    use crate::layout::NestedItem;
    use std::ffi::OsStr;
    use std::fs;
    use std::io;
    use std::os::windows::ffi::OsStrExt;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(label: &str) -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(1);
            let serial = NEXT.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "disk-app-test-{}-{}-{}",
                std::process::id(),
                label,
                serial
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn absolute(path: &Path) -> PathBuf {
        std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf())
    }

    fn write_file(path: &Path, size: usize) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, vec![0_u8; size]).unwrap();
    }

    fn model_for(temp: &TempDir) -> AppModel {
        AppModel::with_source(temp.path().display().to_string(), 2)
    }

    fn scan_model(temp: &TempDir) -> AppModel {
        let mut app = model_for(temp);
        assert!(app.start_scan());
        app.wait_for_scan();
        app
    }

    #[test]
    #[ignore = "Release benchmark: optional DISK_VIEW_ROOT, plus a flat synthetic folder"]
    fn measure_view_buffers() {
        use crate::profile::current_memory;

        fn median(mut samples: Vec<Duration>) -> Duration {
            samples.sort();
            samples[samples.len() / 2]
        }

        // Drops the cached view and rewinds the revision marker so the next
        // `poll` rebuilds `view_cache` (filter evaluation + row sort).
        fn reset_view_cache(app: &mut AppModel) {
            app.view_cache.borrow_mut().take();
            let revision = app
                .data
                .as_ref()
                .map(|arc| read_data(arc).revision)
                .unwrap_or(0);
            app.last_seen_revision = revision.wrapping_sub(1);
            app.last_view_refresh = None;
        }

        fn measure(mut app: AppModel, label: &str) {
            const REPEATS: usize = 5;
            for (state, filter_value) in [("all", None), ("min100", Some("100"))] {
                app.clear_filter();
                app.selection = None;
                app.selection_index = None;
                if let Some(value) = filter_value {
                    app.set_filter_field(FilterField::Minimum, value);
                }
                let mem_base = current_memory();
                let base_ws = mem_base.working_set_bytes;

                let mut poll_build = Vec::with_capacity(REPEATS);
                let mut visible_first = Vec::with_capacity(REPEATS);
                let mut visible_cached = Vec::with_capacity(REPEATS);
                let mut index_cold = Vec::with_capacity(REPEATS);
                let mut index_warm = Vec::with_capacity(REPEATS);
                let mut select_node = Vec::with_capacity(REPEATS);
                let mut rows_seen = 0usize;
                let mut selected_row = None;
                // Deltas vs. config base after: poll, first rows, cached rows,
                // cold lookup, select_node (recorded on the last repeat).
                let mut mem_deltas = [0u64; 5];
                for _ in 0..REPEATS {
                    app.selection = None;
                    app.selection_index = None;
                    reset_view_cache(&mut app);

                    // (a) poll -> rebuild view_cache (filter evaluation + sort).
                    let start = Instant::now();
                    app.poll();
                    poll_build.push(start.elapsed());
                    let after_build = current_memory().working_set_bytes;

                    // (b) first visible_rows on the clean cache.
                    let start = Instant::now();
                    let page = app.visible_rows(0..50);
                    visible_first.push(start.elapsed());
                    let after_first = current_memory().working_set_bytes;
                    rows_seen = page.len();

                    // (c) same range again: cached Rc.
                    let start = Instant::now();
                    let same = app.visible_rows(0..50);
                    visible_cached.push(start.elapsed());
                    let after_cached = current_memory().working_set_bytes;
                    assert!(Rc::ptr_eq(&page, &same));

                    // (d) selection lookup (cold lazy row index) and select_node.
                    // Pick a row halfway down the sorted list so select_node's
                    // linear position scan is not resolved by the first rows.
                    let target = {
                        let cache = app.view_cache();
                        cache.rows.get(cache.rows.len() / 2).map(|key| key.id)
                    };
                    let start = Instant::now();
                    app.selection = target.map(Selection::Node);
                    app.selection_index = None;
                    let cold = app.selection_row_index();
                    index_cold.push(start.elapsed());
                    let after_cold = current_memory().working_set_bytes;

                    let start = Instant::now();
                    let warm = app.selection_row_index();
                    index_warm.push(start.elapsed());
                    assert_eq!(cold, warm);
                    selected_row = warm;

                    let start = Instant::now();
                    if let Some(id) = target {
                        std::hint::black_box(app.select_node(id));
                    }
                    select_node.push(start.elapsed());
                    let after_select = current_memory().working_set_bytes;

                    mem_deltas = [
                        after_build.saturating_sub(base_ws),
                        after_first.saturating_sub(base_ws),
                        after_cached.saturating_sub(base_ws),
                        after_cold.saturating_sub(base_ws),
                        after_select.saturating_sub(base_ws),
                    ];
                }

                // (e) layout build for the map view. MapBase rendering data is
                // measured separately in `ui::tests::measure_dense_map`.
                app.set_view_mode(ViewMode::Map);
                let mut layout = Vec::with_capacity(REPEATS);
                for i in 0..REPEATS {
                    let width = 1920.0 + i as f32 + 0.5;
                    let start = Instant::now();
                    let key = app.ensure_layout(width, 1080., 1.);
                    std::hint::black_box(key);
                    layout.push(start.elapsed());
                }
                let end_mem = current_memory();

                eprintln!(
                    "VIEW {label}/{state}: rows={rows_seen} selected_row={selected_row:?} poll_build_median={:?} visible_first_median={:?} visible_cached_median={:?} selection_index_cold_median={:?} selection_index_warm_median={:?} select_node_median={:?} ensure_layout_median={:?}",
                    median(poll_build),
                    median(visible_first),
                    median(visible_cached),
                    median(index_cold),
                    median(index_warm),
                    median(select_node),
                    median(layout),
                );
                eprintln!(
                    "VIEW_MEM {label}/{state}: base_ws={base_ws} ws_delta(build={} first={} cached={} index_cold={} select={} layout={}) peak_ws={} private={} peak_private={}",
                    mem_deltas[0],
                    mem_deltas[1],
                    mem_deltas[2],
                    mem_deltas[3],
                    mem_deltas[4],
                    end_mem.working_set_bytes.saturating_sub(base_ws),
                    end_mem.peak_working_set_bytes,
                    end_mem.private_bytes,
                    end_mem.peak_private_bytes,
                );
            }
            app.clear_filter();
        }

        if let Ok(path) = std::env::var("DISK_VIEW_ROOT") {
            let mut app = AppModel::with_source(path, 4);
            assert!(app.start_scan());
            app.session.as_ref().unwrap().wait();
            measure(app, "disk");
        }
        let mut app = AppModel::new(4);
        let gen_id = ScanId::next();
        let mut d = ScanData::new(gen_id);
        let root = d.tree.root();
        for i in 0..200_000u64 {
            let name = format!("file-{i:06}.dat")
                .encode_utf16()
                .collect::<Vec<_>>();
            d.tree.add_file(root, &name, Some(i % 1000));
        }
        d.tree.seal_dir(root);
        d.tree.finalize();
        d.files = 200_000;
        d.revision = 1;
        d.phase = ScanPhase::Complete;
        app.data = Some(Arc::new(std::sync::RwLock::new(d)));
        app.folder = Some(root);
        app.root = Some(PathBuf::from("C:\\fixture"));
        app.generation = Some(gen_id);
        measure(app, "flat");
    }

    #[test]
    fn visible_window_tracks_sorted_slots_and_filter_changes() {
        let mut app = AppModel::new(4);
        let gen_id = ScanId::next();
        let mut d = ScanData::new(gen_id);
        let root = d.tree.root();
        for n in 0..300u64 {
            let name = format!("file-{n:03}").encode_utf16().collect::<Vec<_>>();
            d.tree.add_file(root, &name, Some(n));
        }
        d.tree.add_file(root, &[0xd800], None);
        d.tree.seal_dir(root);
        d.tree.finalize();
        d.revision = 1;
        d.phase = ScanPhase::Complete;
        app.data = Some(Arc::new(std::sync::RwLock::new(d)));
        app.folder = Some(root);
        app.generation = Some(gen_id);
        assert_eq!(app.row_count(), 301);
        let page = app.visible_rows(250..300);
        assert_eq!(page[0].bytes, Some(49));
        assert_eq!(page[49].name, "file-000");
        assert!(Rc::ptr_eq(&page, &app.visible_rows(250..300)));
        assert!(app.view_cache().lookup.get().is_none());
        assert_eq!(app.view_cache().index_of(page[0].id), Some(250));
        app.set_filter_field(FilterField::Minimum, "49");
        let tail = app.visible_rows(250..300);
        assert_eq!(tail.len(), 2);
        assert!(tail[1].is_unresolved);
        assert_eq!(tail[1].name, "�");
        assert!(app.visible_rows(300..310).is_empty());
    }
    fn forget_missing(app: &mut AppModel, ids: &[NodeId]) -> usize {
        let mut gone = ids.to_vec();
        gone.retain(|&id| crate::windows::is_gone(&app.path_of(id).unwrap()));
        app.forget(&gone)
    }

    fn row_id(app: &AppModel, name: &str) -> NodeId {
        app.rows()
            .iter()
            .find(|row| row.name == name)
            .map(|row| row.id)
            .unwrap_or_else(|| panic!("missing row {name}"))
    }

    fn find_child(app: &AppModel, parent: NodeId, name: &str) -> NodeId {
        let arc = app.data.as_ref().expect("scan data");
        let data = read_data(arc);
        data.tree
            .children(parent)
            .find(|&id| String::from_utf16_lossy(data.tree.name(id)) == name)
            .unwrap_or_else(|| panic!("missing child {name}"))
    }

    #[test]
    fn marks_ranges_and_keyboard_extension() {
        let temp = TempDir::new("marks");
        for (i, name) in ["a", "b", "c", "d"].iter().enumerate() {
            write_file(&temp.path().join(name), 40 - i * 10);
        }
        let mut app = scan_model(&temp);
        let ids: Vec<_> = app.rows().iter().map(|r| r.id).collect();
        app.select_visible_row(0, ids[0]);
        assert_eq!(app.chosen(), [ids[0]]);
        app.toggle_mark(2, ids[2]);
        assert_eq!(app.marked_summary(), (2, 60));
        app.toggle_mark(2, ids[2]);
        assert_eq!(app.marked_summary(), (1, 40));
        app.select_visible_row(1, ids[1]);
        assert_eq!(app.marked_summary().0, 0);
        assert!(app.mark_range(3));
        assert_eq!(app.marked_summary(), (3, 60));
        // The range is measured from the same anchor every time.
        assert!(app.mark_range(0));
        assert_eq!(app.marked_summary(), (2, 70));
        app.move_selection(1, false);
        assert_eq!(app.marked_summary().0, 0);
        app.move_selection(1, true);
        app.move_selection(1, true);
        assert_eq!(app.marked_summary().0, 3);
        assert!(app.mark_all() && app.marked_summary().0 == 4);
        app.move_selection(isize::MIN, false);
        assert_eq!(app.selection(), Some(Selection::Node(ids[0])));
        app.set_filter_field(FilterField::Name, "a");
        assert_eq!(app.marked_summary().0, 0);
    }

    #[test]
    fn refresh_and_removal_keep_the_view_valid() {
        let temp = TempDir::new("structure");
        let sub = temp.path().join("sub");
        std::fs::create_dir_all(sub.join("deep")).unwrap();
        write_file(&sub.join("deep").join("x"), 100);
        write_file(&temp.path().join("top"), 10);
        let mut app = scan_model(&temp);
        let sub_id = row_id(&app, "sub");
        app.open_folder(sub_id);
        let deep = row_id(&app, "deep");
        app.open_folder(deep);
        assert_eq!(
            app.find_path(&sub.join("DEEP").join("x")).map(|_| ()),
            Some(())
        );
        assert_eq!(app.find_path(&temp.path().join("nope")), None);
        assert_eq!(app.path_of(deep), Some(sub.join("deep")));

        std::fs::rename(sub.join("deep"), sub.join("other")).unwrap();
        assert!(app.refresh_branch(sub_id));
        assert!(!app.refresh_branch(sub_id));
        while app.refreshing().is_some() {
            app.poll();
            std::thread::sleep(Duration::from_millis(2));
        }
        // The open folder vanished, so the refreshed one takes its place.
        assert_eq!((app.folder(), app.structure()), (Some(sub_id), 1));
        assert_eq!(app.rows()[0].name, "other");
        while app.history_back() {
            assert_ne!(app.folder(), Some(deep));
        }

        app.open_folder(sub_id);
        let other = row_id(&app, "other");
        // Nothing disappears from the result while it still exists on disk.
        assert_eq!(forget_missing(&mut app, &[other]), 0);
        std::fs::remove_dir_all(&sub).unwrap();
        let x = find_child(&app, other, "x");
        app.go_to(x);
        assert_eq!(forget_missing(&mut app, &[sub_id, x]), 2);
        assert_eq!(app.status_view().files, 1);
        assert_eq!(app.rows().len(), 1);
        assert!(!app.go_to(x));
    }

    #[test]
    fn map_weights_and_new_columns_use_allocation() {
        let temp = TempDir::new("allocation");
        write_file(&temp.path().join("big"), 9000);
        write_file(&temp.path().join("other"), 5000);
        let mut app = scan_model(&temp);
        let rows = app.rows();
        assert!(
            rows.iter()
                .all(|r| r.allocated.is_some_and(|n| n >= r.bytes.unwrap()))
        );
        assert!(rows.iter().all(|r| r.modified > 1_600_000_000));
        for column in [SortColumn::Allocated, SortColumn::Modified] {
            app.sort_rows(column);
            assert_eq!(app.rows().len(), 2);
        }
        app.ensure_layout(600., 400., 1.).unwrap();
        let id = row_id(&app, "big");
        let logical = app.tile_meta(id).unwrap().size_text.clone();
        app.set_by_allocation(true);
        app.ensure_layout(600., 400., 1.).unwrap();
        let allocated = app.tile_meta(id).unwrap().size_text.clone();
        assert_ne!(logical, allocated);
        assert_eq!(allocated, format_bytes(rows[0].allocated.unwrap().into()));
    }

    #[test]
    fn full_scan_through_model() {
        let temp = TempDir::new("full");
        write_file(&temp.path().join("a.bin"), 100);
        write_file(&temp.path().join("b.bin"), 40);
        write_file(&temp.path().join("sub").join("c.bin"), 7);

        let mut app = model_for(&temp);
        assert_eq!(app.view_mode(), ViewMode::List);
        assert!(app.details_open());
        assert!(!app.issues_open());
        assert_eq!(app.focus(), Focus::Source);
        assert!(app.rows().is_empty());
        assert!(app.details().is_none());
        assert!(app.explorer_target().is_none());
        assert!(app.breadcrumb().is_empty());
        assert_eq!(app.path_text(), "");
        assert_eq!(app.filter_summary(), "Brak danych");
        assert!(app.coverage().issue_count() == 0);

        assert!(app.start_scan());
        app.wait_for_scan();

        let status = app.status_view();
        assert_eq!(status.phase_label, "Zakończono");
        assert_eq!(status.detail, "Skan zakończony.");
        assert!(status.has_result);
        assert!(status.can_start);
        assert!(!status.can_cancel);
        assert_eq!(status.bytes_text, "147 B");
        assert_eq!(status.files, 3);
        assert_eq!(status.directories, 2);
        assert_eq!(status.issues, 0);
        assert!(!app.can_cancel());
        assert!(!app.is_scanning());
        assert_eq!(app.scan_root(), Some(absolute(temp.path()).as_path()));
        let generation = app.scan_generation();
        assert!(generation.is_some());
        assert_eq!(app.focus(), Focus::Results);

        let rows = app.rows();
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].name, "a.bin");
        assert_eq!(rows[0].bytes, Some(100));
        assert_eq!(rows[0].size_text, "100 B");
        assert!(!rows[0].is_dir);
        assert!(rows[0].in_map);
        assert!(!rows[0].is_unresolved);
        assert_eq!(rows[1].name, "b.bin");
        assert_eq!(rows[1].bytes, Some(40));
        assert_eq!(rows[1].size_text, "40 B");
        assert_eq!(rows[2].name, "sub");
        assert_eq!(rows[2].bytes, Some(7));
        assert_eq!(rows[2].size_text, "7 B");
        assert!(rows[2].is_dir);
        assert!(rows[2].in_map);
        assert!(app.filter_view().unresolved.is_empty());

        let root_id = app.breadcrumb()[0].id;
        assert_eq!(app.folder(), Some(root_id));
        let crumbs = app.breadcrumb();
        assert_eq!(crumbs.len(), 1);
        assert_eq!(crumbs[0].label, absolute(temp.path()).display().to_string());
        assert_eq!(app.path_text(), absolute(temp.path()).display().to_string());

        let details = app.details().expect("folder details");
        assert_eq!(details.subject, DetailsSubject::Node(root_id));
        assert_eq!(details.size, SizeState::Known(147));
        assert!(details.is_dir);

        let coverage = app.coverage();
        assert_eq!(coverage.status, ScanPhase::Complete);
        assert!(coverage.full);
        assert_eq!(coverage.issue_count(), 0);
        assert_eq!(coverage.known_entries, 3);
        assert_eq!(coverage.unknown_entries, 0);

        assert_eq!(app.node_name(root_id), Some(String::new()));
        assert_eq!(app.node_name(rows[0].id).as_deref(), Some("a.bin"));
        assert_eq!(app.node_size_text(root_id), "147 B");
        assert_eq!(app.node_size_text(rows[2].id), "7 B");
        assert_eq!(app.issue_rows().len(), 0);
        assert_eq!(app.issue_count(), 0);
        assert_eq!(app.filter_summary(), "Rozmiar plików: 147 B");
        assert_eq!(app.source_input(), temp.path().display().to_string());

        let before = app.status_view();
        app.cancel_scan();
        assert_eq!(app.status_view(), before);
        assert_eq!(app.scan_generation(), generation);
    }

    #[test]
    fn navigation_and_history() {
        let temp = TempDir::new("nav");
        write_file(&temp.path().join("a.txt"), 10);
        write_file(&temp.path().join("b.txt"), 20);
        write_file(&temp.path().join("sub").join("c.txt"), 30);

        let mut app = scan_model(&temp);
        let root_id = app.folder().unwrap();
        let sub_id = row_id(&app, "sub");
        let a_id = row_id(&app, "a.txt");

        assert!(app.select_node(sub_id));
        assert_eq!(app.selection(), Some(Selection::Node(sub_id)));
        assert_eq!(app.focus(), Focus::Results);
        assert!(app.enter_selected());
        assert_eq!(app.folder(), Some(sub_id));
        assert_eq!(app.selection(), None);
        let crumbs = app.breadcrumb();
        assert_eq!(crumbs.len(), 2);
        assert_eq!(crumbs[0].id, root_id);
        assert_eq!(crumbs[1].id, sub_id);
        assert_eq!(crumbs[1].label, "sub");
        assert!(app.can_go_back());
        assert!(!app.can_go_forward());
        let rows = app.rows();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].name, "c.txt");
        let c_id = rows[0].id;
        assert!(!app.select_node(root_id));
        assert!(app.select_node(c_id));
        assert_eq!(app.selection(), Some(Selection::Node(c_id)));

        assert!(app.go_up());
        assert_eq!(app.folder(), Some(root_id));
        assert_eq!(app.selection(), None);
        assert!(app.can_go_back());
        assert!(!app.can_go_forward());

        assert!(app.history_back());
        assert_eq!(app.folder(), Some(sub_id));
        assert_eq!(app.selection(), Some(Selection::Node(c_id)));
        assert_eq!(app.focus(), Focus::Results);
        assert!(app.can_go_back());
        assert!(app.can_go_forward());

        assert!(app.history_forward());
        assert_eq!(app.folder(), Some(root_id));
        assert_eq!(app.selection(), None);
        assert!(app.can_go_back());
        assert!(!app.can_go_forward());

        assert!(app.select_node(a_id));
        assert_eq!(app.view_mode(), ViewMode::List);
        app.toggle_view();
        assert_eq!(app.view_mode(), ViewMode::Map);
        assert_eq!(app.folder(), Some(root_id));
        assert_eq!(app.selection(), Some(Selection::Node(a_id)));
        app.toggle_view();
        assert_eq!(app.view_mode(), ViewMode::List);
        assert_eq!(app.folder(), Some(root_id));
        assert_eq!(app.selection(), Some(Selection::Node(a_id)));
        app.set_view_mode(ViewMode::Map);
        assert_eq!(app.view_mode(), ViewMode::Map);
        app.set_view_mode(ViewMode::List);

        app.clear_selection();
        assert_eq!(app.selection(), None);
        assert!(!app.open_folder(a_id));
        assert!(!app.go_up());
        assert_eq!(app.folder(), Some(root_id));
        assert!(app.open_folder(root_id));
        assert_eq!(app.folder(), Some(root_id));
    }

    #[test]
    fn explorer_command_and_show_in_explorer() {
        let temp = TempDir::new("explorer");
        let folder_name = "Analiza danych & Łódź";
        let folder_path = temp.path().join(folder_name);
        write_file(&folder_path.join("raport.txt"), 5);

        let mut app = scan_model(&temp);
        let dir_id = row_id(&app, folder_name);
        assert!(app.open_folder(dir_id));
        let expected_dir = absolute(temp.path()).join(folder_name);
        assert_eq!(app.explorer_target(), Some(expected_dir.clone()));

        let command = explorer_command(&expected_dir);
        assert_eq!(command.get_program(), OsStr::new("explorer.exe"));
        let args: Vec<&OsStr> = command.get_args().collect();
        assert_eq!(args.len(), 1);
        assert_eq!(args[0], expected_dir.as_os_str());
        assert!(!args.contains(&OsStr::new("/C")));
        assert!(!args.contains(&OsStr::new("cmd.exe")));
        assert!(!args.contains(&OsStr::new("powershell")));
        let encoded: Vec<u16> = expected_dir.as_os_str().encode_wide().collect();
        assert!(encoded.contains(&u16::from(b'&')));

        let mut launched: Option<PathBuf> = None;
        assert!(app.show_in_explorer_with(|path| {
            launched = Some(path.to_path_buf());
            Ok(())
        }));
        assert_eq!(launched, Some(expected_dir.clone()));
        assert!(app.message().is_none());

        let folder_before = app.folder();
        assert!(!app.show_in_explorer_with(|_| Err(io::Error::other("boom"))));
        assert!(app.message().unwrap_or("").contains("Eksplorator"));
        assert_eq!(app.folder(), folder_before);
        app.clear_message();
        assert!(app.message().is_none());

        let file_id = row_id(&app, "raport.txt");
        assert!(app.select_node(file_id));
        assert_eq!(app.explorer_target(), Some(expected_dir.join("raport.txt")));
        assert!(app.show_in_explorer_with(|path| {
            assert_eq!(path, expected_dir.join("raport.txt"));
            Ok(())
        }));
        assert!(app.message().is_none());
    }

    #[test]
    fn filter_through_model() {
        let temp = TempDir::new("filter");
        write_file(&temp.path().join("a.txt"), 100);
        write_file(&temp.path().join("b.txt"), 300);
        write_file(&temp.path().join("c.bin"), 500);
        fs::hard_link(temp.path().join("a.txt"), temp.path().join("d.txt")).unwrap();

        let mut app = scan_model(&temp);
        assert_eq!(app.rows().len(), 4);
        let view = app.filter_view();
        assert_eq!(view.matched_known_bytes, Some(1000));
        assert_eq!(view.base_known_bytes, Some(1000));
        assert!(!view.overflow);
        let summary = app.filter_summary();
        assert!(
            summary.contains("1000") || summary.contains("1 000"),
            "unexpected summary: {summary}"
        );
        assert!(!app.filter_active());
        assert_eq!(app.filter_draft(), FilterDraft::default());
        assert!(app.filter_error().is_none());

        let revision_before = view.filter_revision;
        let filter_before = app.filter().clone();
        app.set_filter_field(FilterField::Minimum, "abc");
        assert!(app.filter_error().is_some());
        assert_eq!(app.filter_view().filter_revision, revision_before);
        assert_eq!(app.filter(), &filter_before);
        assert_eq!(app.filter_draft().min_bytes, "abc");
        assert_eq!(app.rows().len(), 4);

        app.set_filter_field(FilterField::Minimum, "500");
        assert!(app.filter_error().is_none());
        assert!(app.filter_active());
        assert_eq!(app.filter().min_bytes, Some(500));
        assert!(app.filter_view().filter_revision > revision_before);
        let rows = app.rows();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].name, "c.bin");
        assert_eq!(rows[0].bytes, Some(500));
        assert_eq!(rows[0].size_text, "500 B");
        let summary = app.filter_summary();
        assert!(summary.contains("500 B"), "unexpected summary: {summary}");
        assert!(summary.contains("1000 B"), "unexpected summary: {summary}");
        assert_eq!(app.filter_view().matched_known_bytes, Some(500));
        assert_eq!(app.filter_view().base_known_bytes, Some(1000));

        app.set_filter_field(FilterField::Name, "d");
        assert!(app.filter_error().is_none());
        assert!(app.rows().is_empty());
        assert_eq!(app.filter_summary(), "Brak dopasowań w odczytanych danych.");

        app.clear_filter();
        assert!(app.filter_draft() == FilterDraft::default());
        assert!(app.filter_error().is_none());
        assert!(!app.filter_active());
        assert_eq!(app.rows().len(), 4);
        assert_eq!(app.filter_view().matched_known_bytes, Some(1000));
        let cleared_revision = app.filter_view().filter_revision;
        assert!(cleared_revision > revision_before);

        app.clear_filter();
        assert_eq!(app.filter_view().filter_revision, cleared_revision);

        app.set_filter_field(FilterField::Extension, ".txt");
        assert_eq!(app.filter().extension.as_deref(), Some("txt"));
        let rows = app.rows();
        assert_eq!(rows.len(), 3);
        assert!(rows.iter().all(|row| row.name.ends_with(".txt")));
        assert_eq!(app.filter_view().matched_known_bytes, Some(500));
        app.clear_filter();
        assert_eq!(app.rows().len(), 4);
    }

    #[test]
    fn map_and_click() {
        let temp = TempDir::new("map");
        write_file(&temp.path().join("big.bin"), 600);
        write_file(&temp.path().join("mid.bin"), 300);
        write_file(&temp.path().join("small.bin"), 100);
        write_file(&temp.path().join("sub").join("inside.bin"), 50);

        let mut app = scan_model(&temp);
        let root_id = app.folder().unwrap();
        let big_id = row_id(&app, "big.bin");
        let mid_id = row_id(&app, "mid.bin");
        let sub_id = row_id(&app, "sub");

        let key = app.ensure_layout(800.0, 600.0, 1.0).expect("layout key");
        assert_eq!(app.tile_meta(big_id).unwrap().share_tenths, Some(571));
        let snapshot_key = app.layout().expect("snapshot").key();
        assert_eq!(snapshot_key, key);
        assert_eq!(key.width(), 800.0);
        assert_eq!(key.height(), 600.0);
        assert_eq!(key.scale(), 1.0);
        let big_rect = app
            .layout()
            .unwrap()
            .tiles()
            .iter()
            .find(|tile| tile.id == TileId::Node(big_id))
            .copied()
            .expect("big tile")
            .rect;
        assert!(!app.layout().unwrap().tiles().is_empty());
        assert!(app.layout().unwrap().other().is_none());
        let cx = big_rect.x + big_rect.w / 2.0;
        let cy = big_rect.y + big_rect.h / 2.0;

        assert_eq!(app.click_tile(cx, cy), Some(TileId::Node(big_id)));
        assert_eq!(app.selection(), Some(Selection::Node(big_id)));
        assert_eq!(app.focus(), Focus::Results);
        assert_eq!(app.layout().unwrap().selected(), Some(big_id));

        assert_eq!(app.click_tile(-1.0, -1.0), None);
        assert_eq!(app.click_tile(800.5, 10.0), None);
        assert_eq!(app.selection(), Some(Selection::Node(big_id)));

        assert!(app.open_folder(sub_id));
        assert_eq!(app.click_tile(cx, cy), None);
        let new_key = app.ensure_layout(800.0, 600.0, 1.0).expect("sub key");
        assert_ne!(new_key, key);
        assert_eq!(app.layout().unwrap().key(), new_key);
        assert_eq!(app.layout().unwrap().selected(), None);
        assert!(app.layout().unwrap().other().is_none());

        assert!(app.go_up());
        assert_eq!(app.folder(), Some(root_id));
        app.set_layout_config(NestedConfig {
            max_tiles: 2,
            ..NestedConfig::default()
        });
        assert!(app.layout().is_none());
        let key2 = app.ensure_layout(800.0, 600.0, 1.0).expect("root key");
        assert_eq!(key2, key);
        let snapshot = app.layout().expect("configured snapshot");
        assert!(snapshot.other().is_some());
        assert_eq!(snapshot.key(), key2);
        let other_rect = snapshot
            .tiles()
            .iter()
            .find(|tile| tile.id == TileId::Other)
            .copied()
            .expect("other tile")
            .rect;

        assert!(app.select_node(mid_id));
        app.set_view_mode(ViewMode::Map);
        let ox = other_rect.x + other_rect.w / 2.0;
        let oy = other_rect.y + other_rect.h / 2.0;
        assert_eq!(app.click_tile(ox, oy), Some(TileId::Other));
        assert_eq!(app.view_mode(), ViewMode::List);
        assert_eq!(app.selection(), None);
        assert_eq!(app.focus(), Focus::Results);
    }

    #[test]
    fn keyboard_and_focus() {
        let temp = TempDir::new("keys");
        write_file(&temp.path().join("a.txt"), 10);
        write_file(&temp.path().join("b.txt"), 20);
        write_file(&temp.path().join("sub").join("c.bin"), 5);

        let mut app = scan_model(&temp);
        let root_id = app.folder().unwrap();
        let sub_id = row_id(&app, "sub");

        app.set_focus(Focus::Source);
        let mut expected = Focus::Source;
        for _ in 0..Focus::ALL.len() {
            app.focus_next();
            expected = expected.next();
            assert_eq!(app.focus(), expected);
        }
        assert_eq!(app.focus(), Focus::Source);
        for _ in 0..Focus::ALL.len() {
            app.focus_prev();
            expected = expected.previous();
            assert_eq!(app.focus(), expected);
        }
        assert_eq!(app.focus(), Focus::Source);

        let base_source = app.source_input().to_string();
        app.set_focus(Focus::Source);
        assert!(app.type_char('x'));
        assert_eq!(app.source_input(), format!("{base_source}x"));
        assert_eq!(app.filter_draft(), FilterDraft::default());
        assert!(!app.type_char('\n'));
        assert_eq!(app.source_input(), format!("{base_source}x"));
        app.set_source_input(&base_source);
        assert_eq!(app.source_input(), base_source);

        app.set_focus(Focus::Results);
        assert!(!app.type_char('x'));
        assert!(!app.backspace());
        assert!(!app.enter());

        app.set_focus(Focus::FilterName);
        assert!(app.type_char('a'));
        assert_eq!(app.filter_draft().name, "a");
        assert_eq!(app.filter().name.as_deref(), Some("a"));
        assert!(app.filter_active());
        assert_eq!(app.rows().len(), 1);
        assert_eq!(app.rows()[0].name, "a.txt");
        assert!(app.type_char('b'));
        assert_eq!(app.filter_draft().name, "ab");
        assert_eq!(app.filter().name.as_deref(), Some("ab"));
        assert!(app.rows().is_empty());
        assert!(app.backspace());
        assert_eq!(app.filter_draft().name, "a");
        assert_eq!(app.rows().len(), 1);
        assert!(app.backspace());
        assert_eq!(app.filter_draft().name, "");
        assert!(!app.filter_active());
        assert_eq!(app.rows().len(), 3);
        assert!(app.backspace());
        assert_eq!(app.filter_draft().name, "");

        app.clear_filter();
        let b_id = row_id(&app, "b.txt");
        let a_id = row_id(&app, "a.txt");
        app.clear_selection();
        app.set_focus(Focus::Source);
        assert!(app.select_next());
        assert_eq!(app.focus(), Focus::Results);
        assert_eq!(app.selection(), Some(Selection::Node(b_id)));
        assert!(app.select_next());
        assert_eq!(app.selection(), Some(Selection::Node(a_id)));
        assert!(app.select_next());
        assert_eq!(app.selection(), Some(Selection::Node(sub_id)));
        assert!(!app.select_next());
        assert_eq!(app.selection(), Some(Selection::Node(sub_id)));
        assert!(app.select_prev());
        assert_eq!(app.selection(), Some(Selection::Node(a_id)));
        assert!(app.select_prev());
        assert_eq!(app.selection(), Some(Selection::Node(b_id)));
        assert!(!app.select_prev());
        assert_eq!(app.selection(), Some(Selection::Node(b_id)));

        assert!(app.open_folder(sub_id));
        assert_eq!(app.folder(), Some(sub_id));
        assert!(app.alt_up());
        assert_eq!(app.folder(), Some(root_id));
        assert!(app.alt_left());
        assert_eq!(app.folder(), Some(sub_id));
        assert!(app.alt_right());
        assert_eq!(app.folder(), Some(root_id));
        assert!(!app.alt_up());
        assert_eq!(app.folder(), Some(root_id));

        assert!(app.details_open());
        app.set_focus(Focus::Details);
        assert!(app.escape());
        assert!(!app.details_open());
        assert_eq!(app.focus(), Focus::Results);
        assert!(!app.escape());

        app.toggle_details();
        assert!(app.details_open());
        app.toggle_issues();
        assert!(app.issues_open());
        app.set_focus(Focus::Issues);
        assert!(app.escape());
        assert!(!app.issues_open());
        assert_eq!(app.focus(), Focus::Results);
        app.set_focus(Focus::Details);
        assert!(app.escape());
        assert!(!app.details_open());
        app.toggle_details();
        app.toggle_details();
        assert!(!app.details_open());
        app.set_focus(Focus::FilterExtension);
        assert!(app.escape());
        assert_eq!(app.focus(), Focus::Results);
        app.set_focus(Focus::Source);
        assert!(app.escape());
        assert_eq!(app.focus(), Focus::Results);
        app.set_focus(Focus::Details);
        assert!(!app.escape());

        app.set_focus(Focus::Source);
        app.set_source_input(&base_source);
        let previous_generation = app.scan_generation();
        assert!(app.enter());
        app.wait_for_scan();
        assert!(!app.is_scanning());
        assert_eq!(app.status_view().phase_label, "Zakończono");
        assert_ne!(app.scan_generation(), previous_generation);
    }

    #[test]
    fn selection_disappears_with_filter_and_rescan() {
        let temp = TempDir::new("hide");
        write_file(&temp.path().join("keep.bin"), 1000);
        write_file(&temp.path().join("hide.txt"), 10);

        let mut app = scan_model(&temp);
        let root_id = app.folder().unwrap();
        let hide_id = row_id(&app, "hide.txt");
        let keep_id = row_id(&app, "keep.bin");
        assert_eq!(app.rows()[0].id, keep_id);
        assert_eq!(app.rows()[1].id, hide_id);

        assert!(app.select_node(hide_id));
        assert_eq!(app.selection(), Some(Selection::Node(hide_id)));
        let revision = app.filter_view().filter_revision;

        app.set_filter_field(FilterField::Extension, "bin");
        assert!(app.filter_view().filter_revision > revision);
        let rows = app.rows();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, keep_id);
        assert_eq!(app.selection(), Some(Selection::Node(keep_id)));
        assert_eq!(app.focus(), Focus::Results);
        let details = app.details().expect("replacement details");
        assert_eq!(details.subject, DetailsSubject::Node(keep_id));
        assert_eq!(details.name, "keep.bin");

        app.set_filter_field(FilterField::Extension, "zzz");
        assert!(app.rows().is_empty());
        assert_eq!(app.selection(), None);
        assert_eq!(app.focus(), Focus::Results);
        let details = app.details().expect("folder details");
        assert_eq!(details.subject, DetailsSubject::Node(root_id));
        assert_ne!(details.subject, DetailsSubject::Node(hide_id));
        app.clear_filter();
        assert_eq!(app.rows().len(), 2);
        assert_eq!(app.selection(), None);

        let outside = temp.path().join("outside_data");
        write_file(&outside.join("placeholder.bin"), 137);
        let junction = temp.path().join("link");
        let created = matches!(
            Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(&junction)
                .arg(&outside)
                .status(),
            Ok(status) if status.success()
        );
        if !created {
            eprintln!("mklink /J unavailable; skipping issue selection test");
            return;
        }

        assert!(app.rescan());
        app.wait_for_scan();
        assert_eq!(app.status_view().phase_label, "Zakończono z pominięciami");
        assert!(app.issue_count() >= 1);
        let issue_rows = app.issue_rows();
        assert!(!issue_rows.is_empty());
        assert_eq!(issue_rows[0].index, 0);
        assert!(issue_rows[0].path.contains("link"));
        assert!(!issue_rows[0].reason.is_empty());
        assert!(app.select_issue(0));
        assert_eq!(app.selection(), Some(Selection::Issue(0)));
        assert_eq!(app.focus(), Focus::Issues);
        let details = app.details().expect("issue details");
        assert_eq!(details.subject, DetailsSubject::Issue(0));
        assert_eq!(
            app.explorer_target(),
            Some(absolute(temp.path()).join("link"))
        );
        assert!(!app.select_issue(99));
        assert_eq!(app.coverage().issue_count(), app.issue_count());

        let _ = fs::remove_dir(&junction);
        assert!(app.rescan());
        app.wait_for_scan();
        assert_eq!(app.status_view().phase_label, "Zakończono");
        assert_eq!(app.issue_count(), 0);
        assert_eq!(app.selection(), None);
        assert!(!app.select_issue(0));
        assert_eq!(app.focus(), Focus::Results);
    }

    #[test]
    fn failed_root_and_empty_path() {
        let mut empty = AppModel::with_source("", 2);
        assert_eq!(empty.source_input(), "");
        let status = empty.status_view();
        assert_eq!(
            status.phase_label,
            "Wybierz dysk albo folder do sprawdzenia."
        );
        assert_eq!(status.detail, "");
        assert_eq!(status.bytes_text, "0 B");
        assert!(status.can_start);
        assert!(!status.can_cancel);
        assert!(!status.has_result);
        assert_eq!(status.files, 0);
        assert_eq!(status.directories, 0);
        assert_eq!(status.issues, 0);
        assert_eq!(empty.filter_summary(), "Brak danych");
        assert!(!empty.coverage().full);
        assert_eq!(empty.coverage().issue_count(), 0);
        assert!(empty.ensure_layout(800.0, 600.0, 1.0).is_none());
        assert!(empty.layout().is_none());
        assert!(empty.click_tile(10.0, 10.0).is_none());
        assert!(empty.folder().is_none());
        assert!(empty.selection().is_none());
        assert!(empty.scan_generation().is_none());
        assert!(empty.scan_root().is_none());
        assert!(!empty.is_scanning());
        assert!(!empty.can_cancel());
        assert!(!empty.can_go_back());
        assert!(!empty.can_go_forward());
        assert!(!empty.history_back());
        assert!(!empty.history_forward());
        assert!(!empty.select_next());
        assert!(!empty.select_prev());
        assert!(!empty.enter_selected());
        assert!(!empty.go_up());
        empty.set_focus(Focus::Source);
        assert!(!empty.enter());
        assert!(empty.message().is_some());
        assert!(!empty.start_scan());
        assert!(empty.message().is_some());
        empty.clear_message();
        assert!(empty.message().is_none());
        assert!(!empty.show_in_explorer_with(|_| Ok(())));
        assert!(
            empty
                .message()
                .unwrap_or("")
                .contains("Brak ścieżki do pokazania")
        );

        let temp = TempDir::new("missing");
        let missing = temp.path().join("nie-ma-takiego");
        let mut app = AppModel::with_source(missing.display().to_string(), 2);
        assert!(app.start_scan());
        app.wait_for_scan();
        let status = app.status_view();
        assert_eq!(status.phase_label, "Nie udało się");
        assert!(status.detail.starts_with("Nie udało się rozpocząć skanu. "));
        assert!(status.detail.len() > "Nie udało się rozpocząć skanu. ".len());
        assert!(!status.has_result);
        assert!(status.can_start);
        assert!(!status.can_cancel);
        assert_eq!(status.bytes_text, "0 B");
        assert!(!app.is_scanning());
        assert!(!app.can_cancel());
        assert!(app.rows().is_empty());
        assert!(app.details().is_none());
        assert!(app.explorer_target().is_none());
        assert!(app.folder().is_none());
        assert!(app.breadcrumb().is_empty());
        assert_eq!(app.path_text(), "");
        assert!(app.issue_rows().is_empty());
        assert_eq!(app.issue_count(), 0);
        assert!(app.scan_generation().is_some());
        assert_eq!(app.scan_root(), Some(absolute(&missing).as_path()));
        let coverage = app.coverage();
        assert_eq!(coverage.status, ScanPhase::RootFailed);
        assert!(!coverage.full);
        assert!(app.ensure_layout(800.0, 600.0, 1.0).is_none());
        assert!(!app.show_in_explorer_with(|_| Ok(())));
        assert!(app.message().is_some());
    }

    #[test]
    fn rescan_creates_new_generation() {
        let temp = TempDir::new("rescan");
        write_file(&temp.path().join("a.bin"), 10);

        let mut app = scan_model(&temp);
        let gen1 = app.scan_generation().expect("first generation");
        assert_eq!(app.rows().len(), 1);
        assert_eq!(app.rows()[0].name, "a.bin");
        assert_eq!(app.filter_view().generation, gen1);

        write_file(&temp.path().join("b.bin"), 20);
        assert!(app.rescan());
        let gen2 = app.scan_generation().expect("second generation");
        assert_ne!(gen2, gen1);
        assert_eq!(app.generation, Some(gen2));
        app.wait_for_scan();
        assert_eq!(app.scan_generation(), Some(gen2));
        let rows = app.rows();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].name, "b.bin");
        assert_eq!(rows[1].name, "a.bin");
        assert_eq!(app.filter_view().generation, gen2);
        assert_eq!(app.coverage().generation, gen2);
        assert_eq!(app.status_view().phase_label, "Zakończono");
    }

    #[test]
    fn wide_map_limits_top_level_and_keeps_other_group() {
        let temp = TempDir::new("map-wide");
        for i in 0..800 {
            write_file(&temp.path().join(format!("{i}.bin")), 1);
        }
        let mut app = scan_model(&temp);
        app.ensure_layout(1920., 1080., 1.).unwrap();
        let layout = app.layout().unwrap();
        assert_eq!(layout.top_level().len(), 720);
        assert_eq!(layout.other().unwrap().len(), 81);
    }

    #[test]
    fn a_saved_filter_brings_back_its_date() {
        let mut app = AppModel::with_source(String::new(), 1);
        let draft = FilterDraft {
            extension: "zip".into(),
            age: -365,
            ..Default::default()
        };
        app.set_filter_draft(&draft);
        assert_eq!(app.filter_draft(), draft);
        assert_eq!(app.filter().age, -365);
        app.set_filter_draft(&FilterDraft {
            age: 7,
            ..Default::default()
        });
        assert!(app.filter_active() && app.filter().extension.is_none());
        app.clear_filter();
        assert!(!app.filter_active());
    }

    #[test]
    fn map_levels_limit_visible_depth_and_keep_selection() {
        let temp = TempDir::new("map-levels");
        write_file(&temp.path().join("a/b/c/d/file.bin"), 100);
        let mut app = scan_model(&temp);
        let root = app.folder().unwrap();
        let a = find_child(&app, root, "a");
        let b = find_child(&app, a, "b");
        assert_eq!(app.map_levels(), 2);
        app.ensure_layout(1200., 900., 1.).unwrap();
        assert_eq!(app.layout().unwrap().tiles().len(), 2);
        assert!(app.tile_meta(a).unwrap().expanded);
        assert!(!app.tile_meta(b).unwrap().expanded);
        assert_eq!(app.tile_meta(b).unwrap().share_tenths, None);
        assert!(app.select_node(b));
        for (requested, expected) in [(0, 1), (3, 3), (255, MAX_MAP_LEVELS), (2, 2)] {
            app.set_map_levels(requested);
            assert_eq!(app.map_levels(), expected);
            assert!(app.layout().is_none());
            assert!(app.hit_test_tile(10., 10.).is_none());
            app.ensure_layout(1200., 900., 1.).unwrap();
            // The branch itself ends with the file on the fifth level.
            let shown = usize::from(expected.min(5));
            assert_eq!(app.layout().unwrap().tiles().len(), shown);
            assert_eq!(app.selection(), Some(Selection::Node(b)));
            assert_eq!(app.folder(), Some(root));
            app.set_map_levels(expected);
            assert!(app.layout().is_some());
        }
        app.set_map_levels(4);
        app.ensure_layout(90., 70., 1.).unwrap();
        assert_eq!(app.layout().unwrap().tiles().len(), 1);
    }

    #[test]
    fn nested_layout_subdivides_folder_and_selects_descendant() {
        let temp = TempDir::new("nested");
        write_file(&temp.path().join("root.bin"), 100);
        write_file(&temp.path().join("sub").join("large.bin"), 2000);
        write_file(&temp.path().join("sub").join("small.bin"), 1000);
        write_file(&temp.path().join("sub").join("inner").join("deep.bin"), 500);

        let mut app = scan_model(&temp);
        let root_id = app.folder().expect("root folder");
        let root_bin_id = find_child(&app, root_id, "root.bin");
        let sub_id = find_child(&app, root_id, "sub");
        let large_id = find_child(&app, sub_id, "large.bin");
        let small_id = find_child(&app, sub_id, "small.bin");
        let inner_id = find_child(&app, sub_id, "inner");

        assert_eq!(app.node_is_dir(root_id), Some(true));
        assert_eq!(app.node_is_dir(sub_id), Some(true));
        assert_eq!(app.node_is_dir(inner_id), Some(true));
        assert_eq!(app.node_is_dir(large_id), Some(false));

        let bigger = TempDir::new("nested-bigger");
        for index in 0..16 {
            write_file(&bigger.path().join(format!("f{index}.bin")), 10);
        }
        let bigger_app = scan_model(&bigger);
        let foreign_id = bigger_app
            .rows()
            .iter()
            .map(|row| row.id)
            .max()
            .expect("foreign id");
        assert_eq!(app.node_is_dir(foreign_id), None);
        let empty = AppModel::new(2);
        assert_eq!(empty.node_is_dir(root_id), None);
        assert_eq!(empty.node_is_dir(foreign_id), None);
        let mut failed = AppModel::with_source(temp.path().join("nie-ma").display().to_string(), 2);
        assert!(failed.start_scan());
        failed.wait_for_scan();
        assert_eq!(failed.status_view().phase_label, "Nie udało się");
        assert_eq!(failed.node_is_dir(root_id), None);

        let key = app.ensure_layout(1200.0, 900.0, 1.0).expect("layout key");
        let large_rect = {
            let snapshot = app.layout().expect("snapshot");
            assert_eq!(snapshot.key(), key);
            let tiles = snapshot.tiles();
            let depth0: Vec<TileId> = tiles
                .iter()
                .filter(|tile| tile.depth == 0)
                .map(|tile| tile.id)
                .collect();
            assert!(depth0.contains(&TileId::Node(sub_id)));
            assert!(depth0.contains(&TileId::Node(root_bin_id)));
            assert!(
                tiles
                    .iter()
                    .any(|t| t.depth == 1 && t.id == TileId::Node(small_id))
            );
            assert!(
                tiles
                    .iter()
                    .any(|t| t.depth == 1 && t.id == TileId::Node(inner_id))
            );
            tiles
                .iter()
                .find(|t| t.depth == 1 && t.id == TileId::Node(large_id))
                .copied()
                .expect("nested file tile")
                .rect
        };

        assert_eq!(
            app.click_tile(large_rect.x + 1.0, large_rect.y + 1.0),
            Some(TileId::Node(large_id))
        );
        assert_eq!(app.selection(), Some(Selection::Node(large_id)));
        assert_eq!(app.focus(), Focus::Results);
        let details = app.details().expect("nested details");
        assert_eq!(details.subject, DetailsSubject::Node(large_id));
        assert_eq!(details.name, "large.bin");
        assert_eq!(details.size, SizeState::Known(2000));

        app.reconcile(true);
        assert_eq!(app.selection(), Some(Selection::Node(large_id)));

        assert!(app.open_folder(sub_id));
        assert_eq!(app.folder(), Some(sub_id));
        assert!(app.open_folder(inner_id));
        assert_eq!(app.folder(), Some(inner_id));
        let rows = app.rows();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].name, "deep.bin");
    }

    #[test]
    fn filter_change_replaces_nested_selection() {
        let temp = TempDir::new("nested-filter");
        write_file(&temp.path().join("root.bin"), 100);
        write_file(&temp.path().join("sub").join("child.bin"), 2000);
        write_file(&temp.path().join("sub").join("other.bin"), 1000);

        let mut app = scan_model(&temp);
        let root_id = app.folder().expect("root folder");
        let sub_id = find_child(&app, root_id, "sub");
        let child_id = find_child(&app, sub_id, "child.bin");

        assert!(app.select_node(child_id));
        assert_eq!(app.selection(), Some(Selection::Node(child_id)));
        assert_eq!(
            app.details().map(|details| details.subject),
            Some(DetailsSubject::Node(child_id))
        );

        app.set_filter_field(FilterField::Minimum, "500");
        assert_ne!(app.selection(), Some(Selection::Node(child_id)));
        let rows = app.rows();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, sub_id);
        assert_eq!(app.selection(), Some(Selection::Node(sub_id)));
        let details = app.details().expect("replacement details");
        assert_eq!(details.subject, DetailsSubject::Node(sub_id));
        assert_eq!(details.name, "sub");

        app.clear_filter();
        assert_eq!(app.rows().len(), 2);
        assert!(app.select_node(child_id));
        assert_eq!(app.selection(), Some(Selection::Node(child_id)));
        app.set_filter_field(FilterField::Minimum, "abc");
        assert!(app.filter_error().is_some());
        assert_eq!(app.selection(), Some(Selection::Node(child_id)));
        let details = app.details().expect("nested details");
        assert_eq!(details.subject, DetailsSubject::Node(child_id));
        assert_eq!(details.name, "child.bin");
    }

    #[test]
    fn all_drives_mode_scans_roots_and_labels() {
        let temp = TempDir::new("all-drives");
        let drive_a = temp.path().join("drive-a");
        let drive_b = temp.path().join("drive-b");
        write_file(&drive_a.join("one.bin"), 100);
        write_file(&drive_b.join("two.bin"), 200);
        write_file(&drive_b.join("three.bin"), 50);
        let label_a = drive_a.display().to_string();
        let label_b = drive_b.display().to_string();

        let mut app = AppModel::new(2);
        assert!(app.start_roots(vec![drive_a.clone(), drive_b.clone()]));
        app.wait_for_scan();

        assert!(app.is_all_drives());
        let status = app.status_view();
        assert_eq!(status.phase_label, "Zakończono");
        assert!(status.has_result);
        let root_id = app.folder().expect("root folder");
        let rows = app.rows();
        assert_eq!(rows.len(), 2);
        let row_a = rows
            .iter()
            .find(|row| row.name == label_a)
            .expect("drive a row");
        let row_b = rows
            .iter()
            .find(|row| row.name == label_b)
            .expect("drive b row");
        assert!(row_a.is_dir);
        assert_eq!(row_a.bytes, Some(100));
        assert!(row_b.is_dir);
        assert_eq!(row_b.bytes, Some(250));

        let crumbs = app.breadcrumb();
        assert_eq!(crumbs.len(), 1);
        assert_eq!(crumbs[0].id, root_id);
        assert_eq!(crumbs[0].label, "Wszystkie dyski");
        assert_eq!(app.path_text(), "Wszystkie dyski");
        let folder_details = app.details().expect("root details");
        assert_eq!(folder_details.subject, DetailsSubject::Node(root_id));
        assert_eq!(folder_details.name, "Wszystkie dyski");
        assert_eq!(folder_details.path, PathBuf::from("Wszystkie dyski"));
        assert_eq!(app.explorer_target(), None);
        assert_eq!(app.node_name(root_id).as_deref(), Some("Wszystkie dyski"));

        assert!(app.open_folder(row_a.id));
        assert!(app.path_text().starts_with(&label_a));
        let crumbs = app.breadcrumb();
        assert_eq!(crumbs.len(), 2);
        assert_eq!(crumbs[0].label, "Wszystkie dyski");
        assert_eq!(crumbs[1].label, label_a);
        let file_id = row_id(&app, "one.bin");
        assert!(app.select_node(file_id));
        assert_eq!(
            app.explorer_target(),
            Some(PathBuf::from(&label_a).join("one.bin"))
        );

        let generation = app.scan_generation();
        assert!(app.rescan());
        let next_generation = app.scan_generation();
        assert_ne!(next_generation, generation);
        assert!(app.is_all_drives());
        app.wait_for_scan();
        assert_eq!(app.status_view().phase_label, "Zakończono");
        assert_eq!(app.rows().len(), 2);
    }

    #[test]
    fn all_drives_partial_when_one_root_missing() {
        let temp = TempDir::new("all-drives-partial");
        let existing = temp.path().join("existing");
        write_file(&existing.join("data.bin"), 512);
        let missing = temp.path().join("missing");
        let label_existing = existing.display().to_string();
        let label_missing = missing.display().to_string();

        let mut app = AppModel::new(2);
        assert!(app.start_roots(vec![existing.clone(), missing]));
        app.wait_for_scan();

        let status = app.status_view();
        assert_eq!(status.phase_label, "Zakończono z pominięciami");
        assert!(status.has_result);
        let issue_rows = app.issue_rows();
        assert_eq!(issue_rows.len(), 1);
        assert!(issue_rows[0].path.contains("missing"));
        let rows = app.rows();
        assert_eq!(rows.len(), 2);
        let row_existing = rows
            .iter()
            .find(|row| row.name == label_existing)
            .expect("existing root row");
        let row_missing = rows
            .iter()
            .find(|row| row.name == label_missing)
            .expect("missing root row");
        assert_eq!(row_existing.bytes, Some(512));
        assert_eq!(row_missing.bytes, Some(0));
        assert_eq!(app.status_view().bytes_text, "512 B");
        assert_eq!(app.filter_summary(), "Rozmiar plików: 512 B");
    }

    #[test]
    fn all_drives_all_missing_fails() {
        let temp = TempDir::new("all-drives-fail");
        let missing = temp.path().join("missing-a");
        let mut app = AppModel::new(2);
        assert!(app.start_roots(vec![missing]));
        app.wait_for_scan();

        let status = app.status_view();
        assert_eq!(status.phase_label, "Nie udało się");
        assert!(!status.has_result);
        assert!(app.rows().is_empty());
        assert!(app.details().is_none());
        assert!(app.explorer_target().is_none());
        assert!(app.breadcrumb().is_empty());
        assert_eq!(app.path_text(), "");
    }

    #[test]
    fn start_roots_empty_sets_message() {
        let mut app = AppModel::new(2);
        assert!(!app.start_roots(Vec::new()));
        assert!(app.message().is_some());
        assert!(!app.is_scanning());
        assert!(!app.is_all_drives());
    }

    #[test]
    fn formatting_helpers() {
        assert_eq!(format_bytes(0), "0 B");
        assert_eq!(format_bytes(1023), "1023 B");
        assert_eq!(format_bytes(1024), "1,0 KiB");
        assert_eq!(format_bytes(1536), "1,5 KiB");
        assert_eq!(format_bytes(1024 * 1024), "1,0 MiB");
        assert_eq!(format_bytes(1024 * 1024 * 1024), "1,0 GiB");
        assert_eq!(format_bytes(1024 * 1024 * 1024 * 1024), "1,0 TiB");
        assert!(format_bytes(u128::from(u64::MAX)).ends_with(" TiB"));
        assert_eq!(format_count(0), "0");
        assert_eq!(format_count(999), "999");
        assert_eq!(format_count(1000), "1 000");
        assert_eq!(format_count(18204), "18 204");
        assert_eq!(format_count(1_234_567), "1 234 567");
    }

    #[test]
    fn cached_rows_and_views_are_reused_between_calls() {
        let temp = TempDir::new("cache");
        write_file(&temp.path().join("a.bin"), 100);
        write_file(&temp.path().join("sub").join("b.bin"), 20);

        let mut app = scan_model(&temp);
        let root_id = app.folder().expect("root folder");

        let rows_a = app.rows();
        let rows_b = app.rows();
        assert!(Rc::ptr_eq(&rows_a, &rows_b));
        let view_a = app.filter_view();
        let view_b = app.filter_view();
        assert!(Arc::ptr_eq(&view_a, &view_b));
        let coverage_a = app.coverage();
        let coverage_b = app.coverage();
        assert!(Rc::ptr_eq(&coverage_a, &coverage_b));
        let crumbs_a = app.breadcrumb();
        let crumbs_b = app.breadcrumb();
        assert!(Rc::ptr_eq(&crumbs_a, &crumbs_b));
        let issues_a = app.issue_rows();
        let issues_b = app.issue_rows();
        assert!(Rc::ptr_eq(&issues_a, &issues_b));
        let status_a = app.status_view();
        let status_b = app.status_view();
        assert!(Rc::ptr_eq(&status_a, &status_b));

        // Polling without a data revision change keeps the cache.
        assert!(!app.poll());
        let rows_poll = app.rows();
        assert!(Rc::ptr_eq(&rows_a, &rows_poll));
        assert!(Rc::ptr_eq(&status_a, &app.status_view()));
        assert!(Arc::ptr_eq(&view_a, &app.filter_view()));
        assert!(Rc::ptr_eq(&coverage_a, &app.coverage()));
        assert!(Rc::ptr_eq(&crumbs_a, &app.breadcrumb()));
        assert!(Rc::ptr_eq(&issues_a, &app.issue_rows()));

        // Filter change invalidates the cache.
        app.set_filter_field(FilterField::Extension, "bin");
        let rows_filtered = app.rows();
        assert!(!Rc::ptr_eq(&rows_a, &rows_filtered));
        assert!(!Arc::ptr_eq(&view_a, &app.filter_view()));
        assert!(!Rc::ptr_eq(&coverage_a, &app.coverage()));
        let rows_filtered_again = app.rows();
        assert!(Rc::ptr_eq(&rows_filtered, &rows_filtered_again));

        // Folder change invalidates the cache.
        app.clear_filter();
        let rows_root = app.rows();
        let crumbs_root = app.breadcrumb();
        let sub_id = find_child(&app, root_id, "sub");
        assert!(app.open_folder(sub_id));
        let rows_sub = app.rows();
        assert!(!Rc::ptr_eq(&rows_root, &rows_sub));
        assert_eq!(rows_sub.len(), 1);
        assert_eq!(rows_sub[0].name, "b.bin");
        assert!(!Rc::ptr_eq(&crumbs_root, &app.breadcrumb()));
        let rows_sub_again = app.rows();
        assert!(Rc::ptr_eq(&rows_sub, &rows_sub_again));
    }

    #[test]
    fn tile_meta_matches_node_accessors() {
        let temp = TempDir::new("tile-meta");
        write_file(&temp.path().join("root.bin"), 100);
        write_file(&temp.path().join("sub").join("inner.bin"), 2000);
        write_file(&temp.path().join("sub").join("small.bin"), 1000);
        let mut app = scan_model(&temp);
        let root_id = app.folder().expect("root folder");
        let sub_id = find_child(&app, root_id, "sub");
        let inner_id = find_child(&app, sub_id, "inner.bin");

        let other = TempDir::new("tile-meta-foreign");
        for index in 0..16 {
            write_file(&other.path().join(format!("f{index}.bin")), 10);
        }
        let foreign = scan_model(&other);
        let foreign_id = foreign
            .rows()
            .iter()
            .map(|row| row.id)
            .max()
            .expect("foreign id");

        app.ensure_layout(800.0, 600.0, 1.0).expect("layout");
        let tile_ids: Vec<NodeId> = app
            .layout()
            .expect("snapshot")
            .tiles()
            .iter()
            .filter_map(|tile| match tile.id {
                TileId::Node(id) => Some(id),
                TileId::Other => None,
            })
            .collect();
        assert!(tile_ids.contains(&sub_id));
        assert!(tile_ids.contains(&inner_id));
        for id in &tile_ids {
            let meta = app.tile_meta(*id).expect("tile meta");
            assert_eq!(Some(meta.name.clone()), app.node_name(*id));
            assert_eq!(meta.size_text, app.node_size_text(*id));
            assert_eq!(Some(meta.is_dir), app.node_is_dir(*id));
        }
        assert!(app.tile_meta(foreign_id).is_none());

        app.set_layout_config(NestedConfig {
            max_tiles: 2,
            ..NestedConfig::default()
        });
        for id in &tile_ids {
            assert!(app.tile_meta(*id).is_none());
        }
        app.ensure_layout(800.0, 600.0, 1.0).expect("layout");
        assert!(app.tile_meta(sub_id).is_some());

        assert!(app.open_folder(sub_id));
        assert!(app.tile_meta(sub_id).is_none());
        assert!(app.tile_meta(inner_id).is_none());
        app.ensure_layout(800.0, 600.0, 1.0).expect("layout");
        let inner_meta = app.tile_meta(inner_id).expect("inner meta");
        assert_eq!(inner_meta.name, "inner.bin");
        assert_eq!(inner_meta.size_text, "2,0 KiB");
        assert!(!inner_meta.is_dir);

        app.set_filter_field(FilterField::Minimum, "10");
        assert!(app.tile_meta(inner_id).is_none());
        app.ensure_layout(800.0, 600.0, 1.0).expect("layout");
        assert!(app.tile_meta(inner_id).is_some());
    }

    #[test]
    fn hit_test_tile_returns_deepest_tile_without_selecting() {
        let temp = TempDir::new("hit-tile");
        write_file(&temp.path().join("root.bin"), 100);
        write_file(&temp.path().join("sub").join("large.bin"), 2000);
        write_file(&temp.path().join("sub").join("small.bin"), 1000);
        write_file(&temp.path().join("sub").join("inner").join("deep.bin"), 500);

        let mut app = scan_model(&temp);
        let root_id = app.folder().expect("root folder");
        let sub_id = find_child(&app, root_id, "sub");
        let large_id = find_child(&app, sub_id, "large.bin");

        app.ensure_layout(1200.0, 900.0, 1.0).expect("layout");
        let large_rect = app
            .layout()
            .expect("snapshot")
            .tiles()
            .iter()
            .find(|tile| tile.id == TileId::Node(large_id))
            .copied()
            .expect("large tile")
            .rect;
        let x = large_rect.x + 1.0;
        let y = large_rect.y + 1.0;
        assert_eq!(app.hit_test_tile(x, y), Some(TileId::Node(large_id)));
        assert_eq!(app.selection(), None);

        assert_eq!(app.click_tile(x, y), Some(TileId::Node(large_id)));
        assert_eq!(app.selection(), Some(Selection::Node(large_id)));

        assert_eq!(app.hit_test_tile(-1.0, -1.0), None);
        assert_eq!(app.hit_test_tile(1200.5, 10.0), None);

        assert!(app.open_folder(sub_id));
        assert_eq!(app.hit_test_tile(x, y), None);
    }

    #[test]
    fn layout_stays_current_across_hit_tests_and_selection_changes() {
        let gen_id = ScanId::next();
        let mut data = ScanData::new(gen_id);
        let root = data.tree.root();
        let big = data.tree.add_file(root, &[u16::from(b'b')], Some(600));
        data.tree.add_file(root, &[u16::from(b's')], Some(100));
        data.tree.seal_dir(root);
        data.tree.finalize();
        data.revision = 1;
        data.phase = ScanPhase::Complete;
        let data = Arc::new(std::sync::RwLock::new(data));
        let mut app = AppModel::new(2);
        app.data = Some(Arc::clone(&data));
        app.root = Some(PathBuf::from("C:\\fixture"));
        app.folder = Some(root);
        app.generation = Some(gen_id);
        assert!(app.poll());
        assert_eq!(app.pinned_revision.get(), 1);

        let key = app.ensure_layout(800., 600., 1.).expect("layout key");
        assert_eq!(app.layout().expect("snapshot").key(), key);
        assert!(app.tile_meta(big).is_some());
        let big_rect = app
            .layout()
            .unwrap()
            .tiles()
            .iter()
            .find(|tile| tile.id == TileId::Node(big))
            .copied()
            .expect("big tile")
            .rect;
        let x = big_rect.x + big_rect.w / 2.0;
        let y = big_rect.y + big_rect.h / 2.0;

        // Repeated renders and hover hit-tests keep the same key and revision.
        assert_eq!(app.ensure_layout(800., 600., 1.), Some(key));
        assert_eq!(app.hit_test_tile(x, y), Some(TileId::Node(big)));
        assert_eq!(app.layout().unwrap().key(), key);
        assert_eq!(app.pinned_revision.get(), 1);

        // Selection changes update the snapshot without invalidating the layout.
        assert_eq!(app.click_tile(x, y), Some(TileId::Node(big)));
        assert_eq!(app.selection(), Some(Selection::Node(big)));
        assert_eq!(app.layout().unwrap().key(), key);
        assert_eq!(app.layout().unwrap().selected(), Some(big));
        assert_eq!(app.pinned_revision.get(), 1);
        assert_eq!(app.ensure_layout(800., 600., 1.), Some(key));
        assert_eq!(app.hit_test_tile(x, y), Some(TileId::Node(big)));

        app.clear_selection();
        assert_eq!(app.layout().unwrap().selected(), None);
        assert_eq!(app.layout().unwrap().key(), key);
        assert_eq!(app.hit_test_tile(x, y), Some(TileId::Node(big)));

        // A newer live revision does not invalidate the pinned layout.
        {
            let mut d = write_data(&data);
            d.tree.add_file(root, &[u16::from(b'c')], Some(900));
            d.tree.seal_dir(root);
            d.tree.finalize();
            d.revision = 2;
        }
        assert_eq!(app.ensure_layout(800., 600., 1.), Some(key));
        assert_eq!(app.layout().unwrap().key(), key);
        assert_eq!(app.pinned_revision.get(), 1);
        assert_eq!(app.hit_test_tile(x, y), Some(TileId::Node(big)));
        assert_eq!(app.layout().unwrap().selected(), None);
    }

    #[test]
    fn navigation_uses_parent_links() {
        let temp = TempDir::new("nav-parents");
        write_file(
            &temp.path().join("a").join("b").join("c").join("leaf.bin"),
            42,
        );

        let mut app = scan_model(&temp);
        let root_id = app.folder().expect("root folder");
        let a_id = find_child(&app, root_id, "a");
        let b_id = find_child(&app, a_id, "b");
        let c_id = find_child(&app, b_id, "c");
        let leaf_id = find_child(&app, c_id, "leaf.bin");

        {
            let arc = app.data.as_ref().expect("scan data");
            let data = read_data(arc);
            assert_eq!(
                path_to(&data.tree, leaf_id),
                Some(vec![root_id, a_id, b_id, c_id, leaf_id])
            );
            assert_eq!(path_to(&data.tree, root_id), Some(vec![root_id]));

            let mut bigger = Tree::new();
            let bigger_root = bigger.root();
            let mut foreign = bigger_root;
            for _ in 0..20 {
                foreign = bigger.add_file(bigger_root, &[u16::from(b'x')], Some(1));
            }
            assert!(!data.tree.contains(foreign));
            assert_eq!(path_to(&data.tree, foreign), None);
            assert_eq!(data.tree.parent(foreign), None);
            assert!(is_strict_descendant(&data.tree, root_id, leaf_id));
            assert!(!is_strict_descendant(&data.tree, c_id, c_id));
            assert!(!is_strict_descendant(&data.tree, leaf_id, root_id));
        }

        assert!(app.open_folder(a_id));
        assert!(app.open_folder(b_id));
        assert!(app.open_folder(c_id));
        assert_eq!(app.folder(), Some(c_id));
        let crumbs = app.breadcrumb();
        let crumb_ids: Vec<NodeId> = crumbs.iter().map(|crumb| crumb.id).collect();
        assert_eq!(crumb_ids, vec![root_id, a_id, b_id, c_id]);
        assert_eq!(crumbs.last().map(|crumb| crumb.label.as_str()), Some("c"));

        assert!(app.go_up());
        assert_eq!(app.folder(), Some(b_id));
        let crumbs = app.breadcrumb();
        let labels: Vec<&str> = crumbs.iter().map(|crumb| crumb.label.as_str()).collect();
        assert_eq!(labels[1..], ["a", "b"]);
        assert!(app.go_up());
        assert_eq!(app.folder(), Some(a_id));
        assert!(app.go_up());
        assert_eq!(app.folder(), Some(root_id));
        assert!(!app.go_up());
        assert_eq!(app.folder(), Some(root_id));

        // Nested selection works from the root and has no row index.
        assert!(app.select_node(leaf_id));
        assert_eq!(app.selection(), Some(Selection::Node(leaf_id)));
        assert_eq!(app.selection_row_index(), None);

        assert!(app.open_folder(c_id));
        assert!(app.select_node(leaf_id));
        assert_eq!(app.selection(), Some(Selection::Node(leaf_id)));
        assert_eq!(app.selection_row_index(), Some(0));
    }

    #[test]
    fn row_index_is_consistent() {
        let temp = TempDir::new("row-index");
        write_file(&temp.path().join("big.bin"), 300);
        write_file(&temp.path().join("mid.bin"), 200);
        write_file(&temp.path().join("small.txt"), 100);
        write_file(&temp.path().join("sub").join("deep.txt"), 50);

        let mut app = scan_model(&temp);
        let root_id = app.folder().expect("root folder");
        assert_eq!(app.rows().len(), 4);
        let big_id = row_id(&app, "big.bin");
        let mid_id = row_id(&app, "mid.bin");
        let small_id = row_id(&app, "small.txt");
        assert_eq!(app.selection_row_index(), None);

        assert!(app.select_node(mid_id));
        assert_eq!(app.selection_row_index(), Some(1));
        assert!(app.select_next());
        assert_eq!(app.selection(), Some(Selection::Node(small_id)));
        assert_eq!(app.selection_row_index(), Some(2));
        assert!(app.select_prev());
        assert_eq!(app.selection(), Some(Selection::Node(mid_id)));
        assert_eq!(app.selection_row_index(), Some(1));
        assert!(app.select_prev());
        assert_eq!(app.selection(), Some(Selection::Node(big_id)));
        assert_eq!(app.selection_row_index(), Some(0));

        app.reconcile(true);
        assert_eq!(app.selection(), Some(Selection::Node(big_id)));
        assert_eq!(app.selection_index, Some(0));
        assert_eq!(app.selection_row_index(), Some(0));

        app.set_filter_field(FilterField::Extension, "txt");
        let rows = app.rows();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, small_id);
        // big.bin left the rows; reconcile selects the first remaining row.
        assert_eq!(app.selection(), Some(Selection::Node(small_id)));
        assert_eq!(app.selection_index, Some(0));
        assert_eq!(app.selection_row_index(), Some(0));

        app.set_filter_field(FilterField::Extension, "bin");
        let rows = app.rows();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].id, big_id);
        assert_eq!(app.selection(), Some(Selection::Node(big_id)));
        assert_eq!(app.selection_row_index(), Some(0));

        app.clear_filter();
        app.clear_selection();
        assert_eq!(app.selection_row_index(), None);

        let sub_id = find_child(&app, root_id, "sub");
        let deep_id = find_child(&app, sub_id, "deep.txt");
        assert!(app.select_node(deep_id));
        assert_eq!(app.selection(), Some(Selection::Node(deep_id)));
        assert_eq!(app.selection_row_index(), None);
        app.reconcile(true);
        assert_eq!(app.selection(), Some(Selection::Node(deep_id)));
        assert_eq!(app.selection_index, None);
        assert_eq!(app.selection_row_index(), None);
    }

    #[test]
    fn details_are_cached_and_invalidated() {
        let temp = TempDir::new("details-cache");
        write_file(&temp.path().join("big.bin"), 300);
        write_file(&temp.path().join("mid.bin"), 100);

        let mut app = scan_model(&temp);
        let root_id = app.folder().expect("root folder");
        let big_id = row_id(&app, "big.bin");
        let mid_id = row_id(&app, "mid.bin");

        let first = app.details().expect("folder details");
        let second = app.details().expect("cached folder details");
        assert_eq!(first, second);
        assert_eq!(first.subject, DetailsSubject::Node(root_id));
        assert_eq!(first.size, SizeState::Known(400));
        let share = first.share.expect("folder share");
        assert_eq!(share.numerator, 400);
        assert_eq!(share.denominator, 400);
        assert!(app.can_explore());

        assert!(app.select_node(big_id));
        let big = app.details().expect("big details");
        assert_eq!(big.subject, DetailsSubject::Node(big_id));
        assert_eq!(big.name, "big.bin");
        assert_eq!(big, app.details().expect("cached big details"));
        let share = big.share.expect("big share");
        assert_eq!(share.numerator, 300);
        assert_eq!(share.denominator, 400);

        app.set_filter_field(FilterField::Minimum, "200");
        assert!(app.can_explore());
        let filtered = app.details().expect("filtered details");
        assert_eq!(filtered.subject, DetailsSubject::Node(big_id));
        let share = filtered.share.expect("filtered share");
        assert_eq!(share.numerator, 300);
        assert_eq!(share.denominator, 300);
        assert_ne!(filtered, big);

        app.clear_filter();
        assert!(app.select_node(mid_id));
        let mid = app.details().expect("mid details");
        assert_eq!(mid.subject, DetailsSubject::Node(mid_id));
        assert_eq!(mid.name, "mid.bin");
        let share = mid.share.expect("mid share");
        assert_eq!(share.numerator, 100);
        assert_eq!(share.denominator, 400);

        let missing = TempDir::new("details-cache-missing");
        let mut failed =
            AppModel::with_source(missing.path().join("nie-ma").display().to_string(), 2);
        assert!(failed.start_scan());
        failed.wait_for_scan();
        assert_eq!(failed.status_view().phase_label, "Nie udało się");
        assert!(failed.details().is_none());
        assert!(!failed.can_explore());
        assert!(failed.details().is_none());
        assert!(!failed.can_explore());

        let drive_a = temp.path().join("drive-a");
        let drive_b = temp.path().join("drive-b");
        write_file(&drive_a.join("one.bin"), 100);
        write_file(&drive_b.join("two.bin"), 200);
        let label_a = drive_a.display().to_string();
        let mut multi = AppModel::new(2);
        assert!(multi.start_roots(vec![drive_a, drive_b]));
        multi.wait_for_scan();
        assert!(multi.details().is_some());
        // The synthetic multi-root has no explorer path.
        assert!(!multi.can_explore());
        let row_a = multi
            .rows()
            .iter()
            .find(|row| row.name == label_a)
            .cloned()
            .expect("drive a row");
        assert!(multi.open_folder(row_a.id));
        assert!(multi.can_explore());
        let file_id = row_id(&multi, "one.bin");
        assert!(multi.select_node(file_id));
        assert!(multi.can_explore());

        let idle = AppModel::new(2);
        assert!(!idle.can_explore());
        assert!(idle.details().is_none());
    }

    #[test]
    fn status_explains_the_wait_before_the_first_mft_records() {
        let waiting = "Windows przygotowuje wolumin do odczytu MFT.";
        let mut data = ScanData::new(ScanId::next());
        assert_ne!(status_from(Some(&data)).detail, waiting);
        data.mft_opening = true;
        assert_eq!(status_from(Some(&data)).detail, waiting);
        // The first published records replace the notice with their count.
        data.publish_mft();
        assert_ne!(status_from(Some(&data)).detail, waiting);
    }

    #[test]
    fn format_elapsed_ms_formats_ranges() {
        assert_eq!(format_elapsed_ms(0.0), "0 ms");
        assert_eq!(format_elapsed_ms(0.4), "0 ms");
        assert_eq!(format_elapsed_ms(999.0), "999 ms");
        assert_eq!(format_elapsed_ms(999.4), "999 ms");
        assert_eq!(format_elapsed_ms(999.6), "1,00 s");
        assert_eq!(format_elapsed_ms(1000.0), "1,00 s");
        assert_eq!(format_elapsed_ms(1234.0), "1,23 s");
        assert_eq!(format_elapsed_ms(59_994.0), "59,99 s");
        assert_eq!(format_elapsed_ms(59_995.0), "1 min 00 s");
        assert_eq!(format_elapsed_ms(60000.0), "1 min 00 s");
        assert_eq!(format_elapsed_ms(125000.0), "2 min 05 s");
        assert_eq!(format_elapsed_ms(3_599_499.0), "59 min 59 s");
        assert_eq!(format_elapsed_ms(3_599_999.0), "1 h 00 min");
        assert_eq!(format_elapsed_ms(3_600_000.0), "1 h 00 min");
        assert_eq!(format_elapsed_ms(-5.0), "0 ms");
        assert_eq!(format_elapsed_ms(f64::NAN), "0 ms");
        assert_eq!(format_elapsed_ms(f64::INFINITY), "0 ms");
    }

    #[test]
    fn normalized_extension_returns_full_upper_case_extension() {
        assert_eq!(normalized_extension("a.txt").as_deref(), Some("TXT"));
        assert_eq!(
            normalized_extension("dokument.abcdefghi").as_deref(),
            Some("ABCDEFGHI")
        );
        assert_eq!(normalized_extension("spacja. txt ").as_deref(), Some("TXT"));
        assert_eq!(normalized_extension("."), None);
        assert_eq!(normalized_extension("..x").as_deref(), Some("X"));
        assert_eq!(normalized_extension(" . "), None);
        assert_eq!(normalized_extension("😀.TXT").as_deref(), Some("TXT"));
        assert_eq!(normalized_extension("bez_kropki"), None);
        assert_eq!(normalized_extension(".gitignore"), None);
        assert_eq!(normalized_extension("koniec.   "), None);
    }

    #[test]
    fn file_extension_label_extracts_upper_case_tail() {
        assert_eq!(file_extension_label("a.txt").as_deref(), Some("TXT"));
        assert_eq!(
            file_extension_label("archive.tar.gz").as_deref(),
            Some("GZ")
        );
        assert_eq!(file_extension_label("FOTO.JPG").as_deref(), Some("JPG"));
        assert_eq!(
            file_extension_label(".config.json").as_deref(),
            Some("JSON")
        );
        assert_eq!(file_extension_label("bez_kropki"), None);
        assert_eq!(file_extension_label(".gitignore"), None);
        assert_eq!(file_extension_label("koniec."), None);
        assert_eq!(file_extension_label("koniec.   "), None);
        assert_eq!(file_extension_label("spacja. txt ").as_deref(), Some("TXT"));
        assert_eq!(
            file_extension_label("dokument.abcdefgh").as_deref(),
            Some("ABCDEFGH")
        );
        assert_eq!(
            file_extension_label("dokument.abcdefghi").as_deref(),
            Some("ABCDEFG…")
        );
        assert_eq!(
            file_extension_label("plik.zażółćgęślą").as_deref(),
            Some("ZAŻÓŁĆG…")
        );
    }

    #[test]
    fn rows_have_extensions_for_files_only() {
        let temp = TempDir::new("row-ext");
        write_file(&temp.path().join("raport.txt"), 30);
        write_file(&temp.path().join("dokument.abcdefghi"), 15);
        write_file(&temp.path().join("bez_rozszerzenia"), 20);
        write_file(&temp.path().join(".gitignore"), 10);
        write_file(&temp.path().join("sub").join("wewnatrz.csv"), 5);

        let mut app = scan_model(&temp);
        let rows = app.rows();
        let by_name = |name: &str| {
            rows.iter()
                .find(|row| row.name == name)
                .unwrap_or_else(|| panic!("missing row {name}"))
        };
        assert_eq!(by_name("raport.txt").extension.as_deref(), Some("TXT"));
        assert_eq!(
            by_name("dokument.abcdefghi").extension.as_deref(),
            Some("ABCDEFGHI")
        );
        assert_eq!(by_name("bez_rozszerzenia").extension, None);
        assert_eq!(by_name(".gitignore").extension, None);
        assert_eq!(by_name("sub").extension, None);

        assert!(app.open_folder(row_id(&app, "sub")));
        let rows = app.rows();
        let inner = rows
            .iter()
            .find(|row| row.name == "wewnatrz.csv")
            .expect("inner row");
        assert_eq!(inner.extension.as_deref(), Some("CSV"));
    }

    #[test]
    fn elapsed_text_is_none_before_scan_and_some_after() {
        let idle = AppModel::new(2);
        assert_eq!(idle.elapsed_text(), None);

        let temp = TempDir::new("elapsed");
        write_file(&temp.path().join("a.bin"), 64);
        let app = scan_model(&temp);
        let text = app.elapsed_text().expect("elapsed after scan");
        assert!(
            text.ends_with(" s") || text.ends_with(" ms"),
            "unexpected elapsed text: {text}"
        );

        let mut failed = AppModel::with_source(
            TempDir::new("elapsed-missing")
                .path()
                .join("nie-ma")
                .display()
                .to_string(),
            2,
        );
        assert!(failed.start_scan());
        assert!(failed.elapsed_text().is_some());
        failed.wait_for_scan();
        assert_eq!(failed.status_view().phase_label, "Nie udało się");
        let text = failed.elapsed_text().expect("elapsed after failed root");
        assert!(
            text.ends_with(" s") || text.ends_with(" ms"),
            "unexpected elapsed text: {text}"
        );
        assert_eq!(idle.elapsed_text(), None);
    }

    #[test]
    fn elapsed_text_is_some_after_cancel() {
        let temp = TempDir::new("elapsed-cancel");
        for index in 0..64 {
            write_file(&temp.path().join(format!("f{index}.bin")), 8);
        }
        let mut app = model_for(&temp);
        assert!(app.start_scan());
        app.cancel_scan();
        app.wait_for_scan();
        assert!(!app.is_scanning());
        let text = app.elapsed_text().expect("elapsed after cancel");
        assert!(
            text.ends_with(" s") || text.ends_with(" ms"),
            "unexpected elapsed text: {text}"
        );
    }

    #[test]
    fn activate_selected_with_opens_files_and_folders() {
        let temp = TempDir::new("activate");
        let dir_name = "Katalog & Łódź";
        write_file(&temp.path().join(dir_name).join("raport.txt"), 12);

        let mut app = scan_model(&temp);
        let root_id = app.folder().expect("root folder");
        let dir_id = row_id(&app, dir_name);

        assert!(app.select_node(dir_id));
        let mut called = false;
        assert!(app.activate_selected_with(|_| {
            called = true;
            Ok(())
        }));
        assert!(!called);
        assert_eq!(app.folder(), Some(dir_id));

        let file_id = row_id(&app, "raport.txt");
        assert!(app.select_node(file_id));
        let expected_file = absolute(temp.path()).join(dir_name).join("raport.txt");
        let mut launched: Option<PathBuf> = None;
        assert!(app.activate_selected_with(|path| {
            launched = Some(path.to_path_buf());
            Ok(())
        }));
        assert_eq!(launched, Some(expected_file));
        assert!(app.message().is_none());

        assert!(!app.activate_selected_with(|_| Err(io::Error::other("boom"))));
        assert!(
            app.message()
                .unwrap_or("")
                .contains("Nie udało się otworzyć pliku")
        );
        app.clear_message();

        app.selection = Some(Selection::Issue(0));
        let mut called = false;
        assert!(!app.activate_selected_with(|_| {
            called = true;
            Ok(())
        }));
        assert!(!called);
        app.clear_selection();
        assert!(!app.activate_selected_with(|_| {
            called = true;
            Ok(())
        }));
        assert!(!called);

        let mut idle = AppModel::new(2);
        assert!(!idle.activate_selected_with(|_| {
            called = true;
            Ok(())
        }));
        assert!(!called);

        assert!(app.open_folder(root_id));
        let dir_id = row_id(&app, dir_name);
        assert!(app.select_node(dir_id));
        app.set_focus(Focus::Results);
        assert!(app.enter_or_open());
        assert_eq!(app.folder(), Some(dir_id));

        let source = absolute(temp.path()).display().to_string();
        app.set_source_input(&source);
        app.set_focus(Focus::Source);
        assert!(app.enter_or_open());
        app.wait_for_scan();
        assert_eq!(app.status_view().phase_label, "Zakończono");
    }

    #[test]
    fn open_file_with_handles_subfolder_and_special_characters() {
        let temp = TempDir::new("open-file-special");
        let dir_name = "Analiza & Łódź";
        write_file(&temp.path().join(dir_name).join("raport & żółć.txt"), 9);
        let mut app = scan_model(&temp);
        let dir_id = row_id(&app, dir_name);
        assert!(app.open_folder(dir_id));
        let file_id = row_id(&app, "raport & żółć.txt");
        let expected = absolute(temp.path())
            .join(dir_name)
            .join("raport & żółć.txt");
        let mut launched: Option<PathBuf> = None;
        assert!(app.open_file_with(file_id, |path| {
            launched = Some(path.to_path_buf());
            Ok(())
        }));
        assert_eq!(launched, Some(expected));
        assert!(app.message().is_none());
    }

    #[test]
    fn open_file_with_launches_exact_path_and_reports_errors() {
        let temp = TempDir::new("open-file");
        write_file(&temp.path().join("raport.txt"), 12);
        write_file(&temp.path().join("sub").join("inner.bin"), 4);

        let mut app = scan_model(&temp);
        let root_id = app.folder().expect("root folder");
        let file_id = row_id(&app, "raport.txt");
        let dir_id = row_id(&app, "sub");
        let expected = absolute(temp.path()).join("raport.txt");

        assert!(app.select_node(file_id));
        assert_eq!(app.explorer_target(), Some(expected.clone()));
        let mut launched: Option<PathBuf> = None;
        assert!(app.open_file_with(file_id, |path| {
            launched = Some(path.to_path_buf());
            Ok(())
        }));
        assert_eq!(launched, Some(expected.clone()));
        assert!(app.message().is_none());

        // Path comes from the tree even when selection points at the folder.
        assert!(app.select_node(dir_id));
        let mut launched: Option<PathBuf> = None;
        assert!(app.open_file_with(file_id, |path| {
            launched = Some(path.to_path_buf());
            Ok(())
        }));
        assert_eq!(launched, Some(expected));

        let mut called = false;
        assert!(!app.open_file_with(dir_id, |_| {
            called = true;
            Ok(())
        }));
        assert!(!called);
        assert_eq!(app.message(), Some("Wybierz plik do otwarcia."));

        let mut called = false;
        assert!(!app.open_file_with(file_id, |_| {
            called = true;
            Err(io::Error::other("boom"))
        }));
        assert!(called);
        let message = app.message().expect("error message");
        assert!(
            message.contains("Nie udało się otworzyć pliku"),
            "unexpected message: {message}"
        );
        assert!(message.contains("boom"));

        app.clear_message();
        let foreign = TempDir::new("open-file-foreign");
        for index in 0..16 {
            write_file(&foreign.path().join(format!("f{index}.bin")), 1);
        }
        let foreign_app = scan_model(&foreign);
        let foreign_id = foreign_app
            .rows()
            .iter()
            .map(|row| row.id)
            .max()
            .expect("foreign id");
        let mut called = false;
        assert!(!app.open_file_with(foreign_id, |_| {
            called = true;
            Ok(())
        }));
        assert!(!called);
        assert_eq!(app.message(), Some("Wybierz plik do otwarcia."));
        assert_eq!(app.node_is_dir(foreign_id), None);

        let mut idle = AppModel::new(2);
        let mut called = false;
        assert!(!idle.open_file_with(root_id, |_| {
            called = true;
            Ok(())
        }));
        assert!(!called);
        assert_eq!(idle.message(), Some("Wybierz plik do otwarcia."));

        let missing = temp.path().join("nie-ma");
        let mut failed = AppModel::with_source(missing.display().to_string(), 2);
        assert!(failed.start_scan());
        failed.wait_for_scan();
        assert_eq!(failed.status_view().phase_label, "Nie udało się");
        let failed_root = {
            let arc = failed.data.as_ref().expect("scan data");
            let data = read_data(arc);
            data.tree.root()
        };
        let mut called = false;
        assert!(!failed.open_file_with(failed_root, |_| {
            called = true;
            Ok(())
        }));
        assert!(!called);
        assert_eq!(failed.message(), Some("Wybierz plik do otwarcia."));
        assert_eq!(app.folder(), Some(root_id));
    }

    #[test]
    #[ignore = "Release benchmark on 20 million synthetic files"]
    fn measure_sort_20m() {
        use crate::profile::current_memory;
        let gen_id = ScanId::next();
        let mut d = ScanData::new(gen_id);
        let t = &mut d.tree;
        let root = t.root();
        let names: Vec<[u16; 10]> = (0..1_000_000u64)
            .map(|i| {
                let mut n = i * 7919 % 1_000_000;
                let mut name = [48u16; 10];
                name[6..].copy_from_slice(&[46, 98, 105, 110]);
                for u in name[..6].iter_mut().rev() {
                    *u += (n % 10) as u16;
                    n /= 10;
                }
                name
            })
            .collect();
        let mut dirs = Vec::new();
        for i in 0..20 {
            let dir = t.add_dir(root, &[65 + i]);
            dirs.push(dir);
            t.add_mft_files(
                dir,
                names.iter().enumerate().map(|(j, n)| {
                    (
                        n.as_slice(),
                        ((j as u64 * 7919) % 4096) * 64,
                        Default::default(),
                    )
                }),
            );
            t.seal_dir(dir);
        }
        t.seal_dir(root);
        t.finalize();
        drop(names);
        let mut times = Vec::new();
        let mut checksum = 0u64;
        for (i, dir) in dirs.into_iter().enumerate() {
            let view = Filter::default().evaluate_tree(gen_id, 1, 0, &d.tree, dir);
            if i == 0 {
                let m = current_memory();
                println!(
                    "ws={} peak={}",
                    m.working_set_bytes, m.peak_working_set_bytes
                );
            }
            let start = std::time::Instant::now();
            let rows = rows_from(&d, &view);
            times.push(start.elapsed().as_secs_f64() * 1000.);
            assert_eq!(rows.len(), 1_000_000);
            for r in rows {
                checksum = checksum.wrapping_mul(31).wrapping_add(r.slot as u64);
            }
        }
        times.sort_by(f64::total_cmp);
        println!(
            "total_ms={} median_ms={} peak={} checksum={checksum}",
            times.iter().sum::<f64>(),
            (times[9] + times[10]) / 2.,
            current_memory().peak_working_set_bytes
        );
    }

    #[test]
    fn rows_from_sorts_equal_sizes_by_decoded_names_and_ids() {
        let gen_id = ScanId::next();
        let mut data = ScanData::new(gen_id);
        let root = data.tree.root();
        let names: Vec<Vec<u16>> = vec![
            "b".encode_utf16().collect(),
            "A".encode_utf16().collect(),
            "😀".encode_utf16().collect(),
            "ż".encode_utf16().collect(),
            vec![0xd800],
            "a".encode_utf16().collect(),
            "B".encode_utf16().collect(),
            "😀".encode_utf16().collect(),
        ];
        for name in &names {
            data.tree.add_file(root, name, Some(100));
        }
        data.tree.seal_dir(root);
        data.tree.finalize();
        let view = Filter::default().evaluate_tree(gen_id, 1, 0, &data.tree, root);
        let rows = rows_from(&data, &view);
        let decoded = |id: NodeId| -> String {
            char::decode_utf16(data.tree.name(id).iter().copied())
                .map(|result| result.unwrap_or(char::REPLACEMENT_CHARACTER))
                .collect()
        };
        let ordered: Vec<String> = rows.iter().map(|row| decoded(row.id)).collect();
        assert_eq!(ordered, ["A", "B", "a", "b", "ż", "\u{fffd}", "😀", "😀"]);
        // Duplicate names are ordered by ascending node id.
        assert!(rows[6].id < rows[7].id);
        assert!(rows.iter().all(|row| row.slot < u32::MAX));

        // The precomputed sort keys reproduce the reference comparator.
        let mut expected: Vec<NodeId> = view.matched.iter().map(|entry| entry.id).collect();
        expected.sort_unstable_by(|&a, &b| {
            let bytes = |id: NodeId| {
                view.matched
                    .iter()
                    .find(|entry| entry.id == id)
                    .and_then(|entry| entry.bytes)
            };
            let name = |id: NodeId| {
                char::decode_utf16(data.tree.name(id).iter().copied())
                    .map(|result| result.unwrap_or(char::REPLACEMENT_CHARACTER))
            };
            bytes(b)
                .cmp(&bytes(a))
                .then_with(|| name(a).cmp(name(b)))
                .then_with(|| a.cmp(&b))
        });
        let actual: Vec<NodeId> = rows.iter().map(|row| row.id).collect();
        assert_eq!(actual, expected);
    }

    #[test]
    fn rows_from_places_unresolved_rows_last() {
        let gen_id = ScanId::next();
        let mut data = ScanData::new(gen_id);
        let root = data.tree.root();
        let known = data.tree.add_file(root, &[u16::from(b'z')], Some(10));
        let unknown = data.tree.add_file(root, &[u16::from(b'a')], None);
        data.tree.seal_dir(root);
        data.tree.finalize();
        let filter = Filter {
            min_bytes: Some(1),
            ..Filter::default()
        };
        let view = filter.evaluate_tree(gen_id, 1, 0, &data.tree, root);
        let rows = rows_from(&data, &view);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].id, known);
        assert_eq!(rows[0].slot, 0);
        assert_eq!(rows[1].id, unknown);
        assert_eq!(rows[1].slot, u32::MAX);
        for (column, ascending, first) in [
            (SortColumn::Size, true, known),
            (SortColumn::Name, true, unknown),
            (SortColumn::Name, false, known),
            (SortColumn::Files, false, unknown),
        ] {
            let sorted = ordered_rows(&data, &view, RowOrder { column, ascending });
            assert_eq!(sorted[0].id, first);
        }
    }

    #[test]
    fn first_nonempty_batch_bypasses_empty_preview_throttle() {
        let generation = ScanId::next();
        let mut data = ScanData::new(generation);
        let root = data.tree.root();
        data.revision = 1;
        let shared = Arc::new(std::sync::RwLock::new(data));
        let mut app = AppModel::new(2);
        app.data = Some(shared.clone());
        app.generation = Some(generation);
        app.folder = Some(root);
        app.root = Some(PathBuf::from("F:\\"));
        assert!(app.poll());
        {
            let mut state = write_data(&shared);
            state.tree.add_file(root, &[97], Some(64));
            state.known_bytes = 64;
            state.revision += 1;
        }
        assert!(app.poll());
        assert_eq!(app.pinned_revision.get(), 2);
        assert_eq!(read_data(&shared).tree.total(root).known_bytes, Some(64));
        assert!(app.ensure_layout(900., 600., 1.).is_some());
        assert!(!app.layout().unwrap().top_level().is_empty());
    }

    #[test]
    fn mft_never_expands_a_folder_to_its_volume() {
        use crate::scan::volume_root;
        assert!(volume_root(Path::new("F:\\")).is_some());
        for path in [
            "F:",
            "F:\\folder",
            "\\\\server\\share",
            "F:relative",
            "D:\\..\\",
        ] {
            assert!(volume_root(Path::new(path)).is_none());
        }
        let mut app = AppModel::with_source("F:\\folder", 2);
        assert!(!app.start_mft());
        assert!(app.scan_generation().is_none());
    }

    #[test]
    fn poll_throttles_view_refresh_while_scanning() {
        let gen_id = ScanId::next();
        let mut data = ScanData::new(gen_id);
        let root = data.tree.root();
        data.tree.add_file(root, &[u16::from(b'a')], Some(10));
        data.tree.seal_dir(root);
        data.tree.finalize();
        data.revision = 1;
        let data = Arc::new(std::sync::RwLock::new(data));
        let mut app = AppModel::new(2);
        app.data = Some(Arc::clone(&data));
        app.root = Some(PathBuf::from("C:\\fixture"));
        app.folder = Some(root);
        app.generation = Some(gen_id);

        // The first poll has no previous refresh and rebuilds immediately.
        assert!(app.poll());
        assert_eq!(app.pinned_revision.get(), 1);
        assert_eq!(app.row_count(), 1);
        let first_view = app.filter_view();

        // A new batch increments the revision, but the view stays pinned.
        {
            let mut d = write_data(&data);
            d.tree.add_file(root, &[u16::from(b'b')], Some(20));
            d.tree.seal_dir(root);
            d.tree.finalize();
            d.revision = 2;
        }
        assert!(app.poll());
        assert_eq!(app.pinned_revision.get(), 1);
        assert_eq!(app.row_count(), 1);
        assert!(Arc::ptr_eq(&first_view, &app.filter_view()));

        // Another batch inside the interval still does not rebuild the view.
        {
            let mut d = write_data(&data);
            d.tree.add_file(root, &[u16::from(b'c')], Some(30));
            d.tree.seal_dir(root);
            d.tree.finalize();
            d.revision = 3;
        }
        assert!(app.poll());
        assert_eq!(app.pinned_revision.get(), 1);
        assert!(Arc::ptr_eq(&first_view, &app.filter_view()));

        // Once the interval elapses the pending revision is applied.
        app.last_view_refresh =
            Some(Instant::now() - VIEW_REFRESH_INTERVAL - Duration::from_millis(1));
        assert!(app.poll());
        assert_eq!(app.pinned_revision.get(), 3);
        assert_eq!(app.row_count(), 3);
        let refreshed = app.filter_view();
        assert!(!Arc::ptr_eq(&first_view, &refreshed));

        // Polling again without new data keeps the cache.
        assert!(!app.poll());
        assert!(Arc::ptr_eq(&refreshed, &app.filter_view()));

        // Terminal changes refresh immediately even inside the interval.
        {
            let mut d = write_data(&data);
            d.tree.add_file(root, &[u16::from(b'd')], Some(40));
            d.tree.seal_dir(root);
            d.tree.finalize();
            d.phase = ScanPhase::Complete;
            d.revision = 4;
        }
        assert!(app.poll());
        assert_eq!(app.pinned_revision.get(), 4);
        assert_eq!(app.row_count(), 4);
        assert_eq!(app.status_view().phase_label, "Zakończono");
        assert!(!app.poll());
    }

    /// A finished result with one folder that is too large for a single frame.
    fn wide_result() -> (Arc<SharedData>, NodeId, NodeId) {
        let mut data = ScanData::new(ScanId::next());
        let root = data.tree.root();
        let wide = data.tree.add_dir(root, &[u16::from(b'w')]);
        for n in 0..60_000_u64 {
            let name: Vec<u16> = format!("plik {:05}.bin", n * 7_919 % 60_000)
                .encode_utf16()
                .collect();
            data.tree.add_file(wide, &name, Some(n * 31 % 1_009));
        }
        for n in 0..30_u64 {
            let dir = data
                .tree
                .add_dir(root, &[u16::from(b'a') + (n % 26) as u16, n as u16 + 65]);
            for m in 0..20 {
                data.tree
                    .add_file(dir, &[u16::from(b'f'), 65 + m as u16], Some(n * 900 + m));
            }
            data.tree.seal_dir(dir);
        }
        data.tree.seal_dir(wide);
        data.tree.seal_dir(root);
        data.tree.finalize();
        data.phase = ScanPhase::Complete;
        data.revision = 1;
        (Arc::new(SharedData::new(data)), root, wide)
    }

    fn model_of(data: &Arc<SharedData>, root: NodeId) -> AppModel {
        let mut app = AppModel::new(2);
        app.generation = Some(read_data(data).generation);
        app.data = Some(Arc::clone(data));
        app.root = Some(PathBuf::from("C:\\fixture"));
        app.folder = Some(root);
        app
    }

    /// Draws frames until nothing is being built.
    fn settle(app: &mut AppModel) -> LayoutKey {
        let start = Instant::now();
        loop {
            app.poll();
            let key = app.ensure_layout(900., 600., 1.);
            if !app.building() {
                return key.expect("a finished map");
            }
            assert!(start.elapsed() < Duration::from_secs(30), "the view hangs");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn background_views_match_direct_ones() {
        let (data, root, wide) = wide_result();
        let mut direct = model_of(&data, root);
        let mut late = model_of(&data, root);
        late.build_in_background();
        late.view_budget = Duration::ZERO;
        let last = read_data(&data).tree.children(wide).last().unwrap();
        type Step<'a> = (&'a str, Box<dyn Fn(&mut AppModel)>);
        let steps: Vec<Step> = vec![
            ("start", Box::new(|_| {})),
            ("open", Box::new(move |app| assert!(app.open_folder(wide)))),
            (
                "select",
                Box::new(move |app| assert!(app.select_node(last))),
            ),
            ("name", Box::new(|app| app.sort_rows(SortColumn::Name))),
            ("reverse", Box::new(|app| app.sort_rows(SortColumn::Name))),
            (
                "filter",
                Box::new(|app| app.set_filter_field(FilterField::Name, "12")),
            ),
            (
                "none",
                Box::new(|app| app.set_filter_field(FilterField::Name, "brak")),
            ),
            ("clear", Box::new(|app| app.clear_filter())),
            ("allocation", Box::new(|app| app.set_by_allocation(true))),
            ("size", Box::new(|app| app.set_by_allocation(false))),
            ("levels", Box::new(|app| app.set_map_levels(2))),
            ("up", Box::new(|app| assert!(app.go_up()))),
            ("go to", Box::new(move |app| assert!(app.go_to(last)))),
        ];
        for (name, step) in steps {
            step(&mut direct);
            step(&mut late);
            let (expected, actual) = (settle(&mut direct), settle(&mut late));
            assert_eq!(actual, expected, "{name}");
            assert_eq!(late.view_cache().rows, direct.view_cache().rows, "{name}");
            assert_eq!(late.layout(), direct.layout(), "{name}");
            assert_eq!(late.selection(), direct.selection(), "{name}");
            assert_eq!(
                late.selection_row_index(),
                direct.selection_row_index(),
                "{name}"
            );
            assert_eq!(late.filter_view().matched, direct.filter_view().matched);
            let tiles = late.layout().unwrap().tiles().to_vec();
            for tile in tiles {
                if let TileId::Node(id) = tile.id {
                    let (ours, full) = (late.tile_meta(id), direct.tile_meta(id));
                    assert_eq!(ours.unwrap().name, full.unwrap().name);
                    assert_eq!(ours.unwrap().size_text, full.unwrap().size_text);
                }
            }
        }
    }

    #[test]
    fn a_large_view_keeps_the_previous_state_until_it_is_ready() {
        let (data, root, wide) = wide_result();
        let mut app = model_of(&data, root);
        app.build_in_background();
        settle(&mut app);
        app.view_budget = Duration::ZERO;

        // A new folder has nothing to show yet.
        assert!(app.open_folder(wide));
        assert!(app.loading_list());
        assert_eq!(app.row_count(), 0);
        assert_eq!(app.ensure_layout(900., 600., 1.), None);
        let key = settle(&mut app);
        assert!(!app.loading_list());
        assert_eq!(app.row_count(), 60_000);

        // Another order keeps the rows, another filter also keeps the map.
        let first = app.visible_rows(0..1)[0].id;
        assert!(app.select_node(first));
        app.sort_rows(SortColumn::Name);
        assert!(app.loading_list());
        assert_eq!(app.visible_rows(0..1)[0].id, first);
        app.set_filter_field(FilterField::Name, "00001");
        assert!(app.loading_list());
        assert_eq!(app.row_count(), 60_000);
        assert_eq!(app.selection(), Some(Selection::Node(first)));
        assert_eq!(app.ensure_layout(900., 600., 1.), Some(key));
        let filtered = settle(&mut app);
        assert_ne!(filtered, key);
        assert_eq!(app.row_count(), 1);
        assert_eq!(app.layout().unwrap().top_level().len(), 1);
        assert_ne!(app.selection(), Some(Selection::Node(first)));

        // Leaving while a view is being built abandons it.
        app.clear_filter();
        assert!(app.go_up());
        settle(&mut app);
        assert_eq!(app.row_count(), 31);
    }

    #[test]
    fn refreshes_during_a_scan_never_show_a_stand_in() {
        let (data, root, _) = wide_result();
        write_data(&data).phase = ScanPhase::Scanning;
        let mut app = model_of(&data, root);
        app.build_in_background();
        settle(&mut app);
        assert_eq!(app.pinned_revision.get(), 1);
        let key = app.ensure_layout(900., 600., 1.);
        for round in 2..5 {
            {
                let mut data = write_data(&data);
                data.tree
                    .add_file(root, &[u16::from(b'n'), 65 + round as u16], Some(round));
                data.tree.finalize();
                data.revision = round;
                if round == 4 {
                    data.phase = ScanPhase::Complete;
                }
            }
            app.last_view_refresh = None;
            app.poll();
            let start = Instant::now();
            while app.row_count() != 30 + round as usize {
                assert!(!app.loading_list());
                assert!(start.elapsed() < Duration::from_secs(30));
                app.poll();
            }
            assert_eq!(app.pinned_revision.get(), round);
            // The older map stays until the new one is ready.
            assert!(app.ensure_layout(900., 600., 1.).is_some());
        }
        let last = settle(&mut app);
        assert_ne!(Some(last), key);
        assert_eq!(last.data_revision, 4);
        assert!(!app.is_scanning());
    }

    #[test]
    fn user_actions_pin_the_current_revision() {
        let gen_id = ScanId::next();
        let mut data = ScanData::new(gen_id);
        let root = data.tree.root();
        data.tree.add_file(root, &[u16::from(b'a')], Some(10));
        let sub = data.tree.add_dir(root, &[u16::from(b's')]);
        data.tree.add_file(sub, &[u16::from(b'x')], Some(5));
        data.tree.seal_dir(sub);
        data.tree.seal_dir(root);
        data.tree.finalize();
        data.revision = 1;
        let data = Arc::new(std::sync::RwLock::new(data));
        let mut app = AppModel::new(2);
        app.data = Some(Arc::clone(&data));
        app.root = Some(PathBuf::from("C:\\fixture"));
        app.folder = Some(root);
        app.generation = Some(gen_id);
        assert!(app.poll());
        assert_eq!(app.pinned_revision.get(), 1);
        assert_eq!(app.row_count(), 2);

        {
            let mut d = write_data(&data);
            d.tree.add_file(root, &[u16::from(b'b')], Some(100));
            d.tree.seal_dir(root);
            d.tree.finalize();
            d.revision = 2;
        }
        assert!(app.poll());
        assert_eq!(app.pinned_revision.get(), 1);
        assert_eq!(app.row_count(), 2);

        // A filter change rebuilds the view from the current data immediately.
        app.set_filter_field(FilterField::Minimum, "1");
        assert_eq!(app.pinned_revision.get(), 2);
        assert_eq!(app.row_count(), 3);
        let rows = app.rows();
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].name, "b");
        app.clear_filter();
        assert_eq!(app.pinned_revision.get(), 2);
        assert_eq!(app.row_count(), 3);

        // Navigation pins the revision even while polling is throttled.
        {
            let mut d = write_data(&data);
            d.tree.add_file(root, &[u16::from(b'c')], Some(7));
            d.tree.seal_dir(root);
            d.tree.finalize();
            d.revision = 3;
        }
        assert!(app.poll());
        app.last_view_refresh = Some(Instant::now());
        assert!(app.open_folder(sub));
        assert_eq!(app.pinned_revision.get(), 3);
        let rows = app.rows();
        assert_eq!(rows.len(), 1);
        let file_id = rows[0].id;

        // Selection also pins the revision.
        {
            let mut d = write_data(&data);
            d.tree.add_file(root, &[u16::from(b'd')], Some(4));
            d.tree.seal_dir(root);
            d.tree.finalize();
            d.revision = 4;
        }
        app.last_view_refresh = Some(Instant::now());
        assert!(app.poll());
        assert!(app.select_node(file_id));
        assert_eq!(app.pinned_revision.get(), 4);
        assert_eq!(app.selection_index, Some(0));
    }

    #[test]
    fn issue_rows_cache_reuses_entries_and_invalidates_on_key_change() {
        use crate::scan::{CoverageIssue, IssueKind};

        let gen_id = ScanId::next();
        let mut data = ScanData::new(gen_id);
        let root = data.tree.root();
        let first = data.tree.add_file(root, &[u16::from(b'a')], None);
        let second = data.tree.add_file(root, &[u16::from(b'b')], None);
        data.issues.push(CoverageIssue {
            node: first,
            kind: IssueKind::UnknownSize,
            os_code: None,
        });
        data.tree.seal_dir(root);
        data.tree.finalize();
        data.revision = 1;
        data.phase = ScanPhase::Complete;
        let data = Arc::new(std::sync::RwLock::new(data));
        let mut app = AppModel::new(2);
        app.data = Some(Arc::clone(&data));
        app.root = Some(PathBuf::from("C:\\fixture"));
        app.folder = Some(root);
        app.generation = Some(gen_id);
        assert!(app.poll());

        let first_rows = app.issue_rows();
        assert_eq!(first_rows.len(), 1);
        assert_eq!(first_rows[0].index, 0);
        assert_eq!(
            first_rows[0].path,
            PathBuf::from("C:\\fixture").join("a").display().to_string()
        );
        assert_eq!(app.issue_count(), 1);
        assert_eq!(app.status_view().issues, 1);

        {
            let mut d = write_data(&data);
            d.issues.push(CoverageIssue {
                node: second,
                kind: IssueKind::AccessDenied,
                os_code: Some(5),
            });
            d.revision = 2;
        }
        assert!(app.poll());
        let second_rows = app.issue_rows();
        assert_eq!(second_rows.len(), 2);
        assert_eq!(second_rows[0], first_rows[0]);
        assert_eq!(second_rows[0].index, 0);
        assert_eq!(second_rows[1].index, 1);
        assert!(second_rows[1].path.ends_with('b'));
        assert!(second_rows[1].reason.contains("brak dostępu"));
        assert!(second_rows[1].reason.contains("kod 5"));
        assert!(!Rc::ptr_eq(&first_rows, &second_rows));
        assert_eq!(app.issue_count(), 2);

        // Same issue count across a refresh reuses the cached rows Rc.
        {
            let mut d = write_data(&data);
            d.revision = 3;
        }
        assert!(app.poll());
        assert!(Rc::ptr_eq(&second_rows, &app.issue_rows()));

        // A different root path invalidates the cached paths.
        app.root = Some(PathBuf::from("D:\\other"));
        {
            let mut d = write_data(&data);
            d.revision = 4;
        }
        assert!(app.poll());
        let moved_rows = app.issue_rows();
        assert_eq!(moved_rows.len(), 2);
        assert!(moved_rows[0].path.starts_with("D:\\other"));
        assert!(moved_rows[1].path.starts_with("D:\\other"));

        // Switching to all-drives mode also invalidates the cached rows.
        app.source_mode = SourceMode::Roots(vec![PathBuf::from("C:\\")]);
        {
            let mut d = write_data(&data);
            d.revision = 5;
        }
        assert!(app.poll());
        let all_drives_rows = app.issue_rows();
        assert_eq!(all_drives_rows.len(), 2);
        assert!(!Rc::ptr_eq(&moved_rows, &all_drives_rows));
    }

    #[test]
    fn details_follow_the_pinned_revision() {
        let gen_id = ScanId::next();
        let mut data = ScanData::new(gen_id);
        let root = data.tree.root();
        data.tree.add_file(root, &[u16::from(b'a')], Some(10));
        data.tree.seal_dir(root);
        data.tree.finalize();
        data.revision = 1;
        data.phase = ScanPhase::Complete;
        let data = Arc::new(std::sync::RwLock::new(data));
        let mut app = AppModel::new(2);
        app.data = Some(Arc::clone(&data));
        app.root = Some(PathBuf::from("C:\\fixture"));
        app.folder = Some(root);
        app.generation = Some(gen_id);
        assert!(app.poll());
        let first = app.details().expect("folder details");
        assert_eq!(first.size, SizeState::Known(10));

        // Live data changed, but the cached details stay on the pinned view.
        {
            let mut d = write_data(&data);
            d.tree.add_file(root, &[u16::from(b'b')], Some(90));
            d.tree.seal_dir(root);
            d.tree.finalize();
            d.revision = 2;
        }
        let cached = app.details().expect("cached details");
        assert_eq!(cached.size, SizeState::Known(10));
        assert_eq!(cached, first);

        // A refresh advances the pinned revision and invalidates the details.
        assert!(app.poll());
        let refreshed = app.details().expect("refreshed details");
        assert_eq!(refreshed.size, SizeState::Known(100));
        assert_ne!(refreshed, first);
    }

    #[test]
    fn normalized_extension_keeps_unicode_case_mapping() {
        assert_eq!(normalized_extension("plik.TxT").as_deref(), Some("TXT"));
        assert_eq!(normalized_extension("plik.ży").as_deref(), Some("ŻY"));
        assert_eq!(normalized_extension("a.ß").as_deref(), Some("SS"));
    }

    fn known_entry_bytes(tree: &Tree, id: NodeId) -> Option<u64> {
        if tree.is_dir(id) {
            tree.total(id).known_bytes
        } else {
            tree.file_bytes(id)
        }
    }

    #[test]
    fn borrowed_layout_matches_owned_reference() {
        let temp = TempDir::new("layout-borrowed");
        write_file(&temp.path().join("root.bin"), 300);
        write_file(&temp.path().join("sub").join("large.bin"), 2000);
        write_file(&temp.path().join("sub").join("small.bin"), 1000);
        write_file(&temp.path().join("sub").join("inner").join("deep.bin"), 500);
        write_file(&temp.path().join("other").join("one.bin"), 400);
        write_file(&temp.path().join("other").join("two.bin"), 400);

        let mut app = scan_model(&temp);
        let key = app.ensure_layout(1200.0, 900.0, 1.0).expect("layout key");
        let actual = app.layout().expect("snapshot").clone();
        let data_arc = app.data.clone().expect("data");
        let data = read_data(&data_arc);
        let tree = &data.tree;
        let root = tree.root();
        let config = app.layout_config;
        let owned_top: Vec<NestedItem> = tree
            .children(root)
            .filter_map(|id| {
                let bytes = known_entry_bytes(tree, id)?;
                (bytes > 0).then(|| NestedItem {
                    id,
                    bytes: u128::from(bytes),
                    name: tree.name(id).to_vec(),
                    is_dir: tree.is_dir(id),
                })
            })
            .collect();
        assert!(!owned_top.is_empty());
        let mut children_of = |dir: NodeId| -> Vec<NestedItem> {
            tree.children(dir)
                .filter_map(|id| {
                    let bytes = known_entry_bytes(tree, id)?;
                    (bytes > 0).then(|| NestedItem {
                        id,
                        bytes: u128::from(bytes),
                        name: tree.name(id).to_vec(),
                        is_dir: tree.is_dir(id),
                    })
                })
                .collect()
        };
        let expected = crate::layout::compute_nested_layout(
            key,
            &owned_top,
            config,
            actual.selected(),
            &mut children_of,
        );
        assert_eq!(actual, expected);
    }

    #[test]
    fn borrowed_layout_matches_owned_reference_with_filter() {
        let temp = TempDir::new("layout-borrowed-filter");
        write_file(&temp.path().join("big.bin"), 300);
        write_file(&temp.path().join("sub").join("large.bin"), 2000);
        write_file(&temp.path().join("sub").join("small.bin"), 50);
        write_file(&temp.path().join("sub").join("inner").join("deep.bin"), 500);

        let mut app = scan_model(&temp);
        app.set_filter_field(FilterField::Minimum, "100");
        let key = app.ensure_layout(1200.0, 900.0, 1.0).expect("layout key");
        let actual = app.layout().expect("snapshot").clone();
        let data_arc = app.data.clone().expect("data");
        let data = read_data(&data_arc);
        let tree = &data.tree;
        let root = tree.root();
        let filter = app.filter.clone();
        let filter_revision = app.filter_revision;
        let revision = app.pinned_revision.get();
        let generation = data.generation;
        let config = app.layout_config;
        let owned_top: Vec<NestedItem> = filter
            .evaluate_tree(generation, revision, filter_revision, tree, root)
            .matched
            .iter()
            .filter_map(|entry| {
                let bytes = entry.bytes?;
                (bytes > 0).then(|| NestedItem {
                    id: entry.id,
                    bytes: u128::from(bytes),
                    name: tree.name(entry.id).to_vec(),
                    is_dir: tree.is_dir(entry.id),
                })
            })
            .collect();
        let mut children_of = |dir: NodeId| -> Vec<NestedItem> {
            filter
                .evaluate_tree(generation, revision, filter_revision, tree, dir)
                .matched
                .iter()
                .filter_map(|entry| {
                    let bytes = entry.bytes?;
                    (bytes > 0).then(|| NestedItem {
                        id: entry.id,
                        bytes: u128::from(bytes),
                        name: tree.name(entry.id).to_vec(),
                        is_dir: tree.is_dir(entry.id),
                    })
                })
                .collect()
        };
        let expected = crate::layout::compute_nested_layout(
            key,
            &owned_top,
            config,
            actual.selected(),
            &mut children_of,
        );
        assert_eq!(actual, expected);
    }

    #[test]
    fn recent_layout_cache_reuses_navigation_and_tracks_selection() {
        let temp = TempDir::new("layout-cache");
        write_file(&temp.path().join("root.bin"), 500);
        write_file(&temp.path().join("a").join("a.bin"), 200);
        write_file(&temp.path().join("b").join("b.bin"), 100);

        let mut app = scan_model(&temp);
        let root = app.folder().expect("root folder");
        let a = find_child(&app, root, "a");
        let b = find_child(&app, root, "b");
        let root_file = find_child(&app, root, "root.bin");

        let root_key = app.ensure_layout(800.0, 600.0, 1.0).expect("root layout");
        let root_tiles = app.layout().unwrap().tiles().to_vec();
        let root_other = app.layout().unwrap().other().cloned();
        assert_eq!(app.layout_cache.len(), 1);
        assert_eq!(app.ensure_layout(800.0, 600.0, 1.0), Some(root_key));
        assert_eq!(app.layout_cache.len(), 1);

        assert!(app.select_node(root_file));
        assert!(app.open_folder(a));
        assert!(app.tile_meta(root_file).is_none());
        let a_key = app.ensure_layout(800.0, 600.0, 1.0).expect("a layout");
        assert_ne!(a_key, root_key);
        assert_eq!(app.layout().unwrap().key(), a_key);
        assert!(app.open_folder(b));
        let b_key = app.ensure_layout(800.0, 600.0, 1.0).expect("b layout");
        assert_ne!(b_key, root_key);
        assert_ne!(b_key, a_key);
        assert_eq!(app.layout_cache.len(), 3);

        // Returning to the root through history reuses the cached layout and
        // applies the restored selection.
        assert!(app.history_back());
        assert_eq!(app.folder(), Some(a));
        assert!(app.history_back());
        assert_eq!(app.folder(), Some(root));
        assert_eq!(app.selection(), Some(Selection::Node(root_file)));
        assert_eq!(app.ensure_layout(800.0, 600.0, 1.0), Some(root_key));
        let restored = app.layout().expect("restored root snapshot");
        assert_eq!(restored.key(), root_key);
        assert_eq!(restored.tiles(), root_tiles.as_slice());
        assert_eq!(restored.other(), root_other.as_ref());
        assert_eq!(restored.selected(), Some(root_file));
        assert_eq!(app.tile_meta(root_file).unwrap().name, "root.bin");
        assert_eq!(app.tile_meta(a).unwrap().name, "a");
        assert_eq!(app.layout_cache.len(), 3);

        // The cached copy is re-applied when returning with another selection.
        assert!(app.select_node(a));
        assert_eq!(app.layout().unwrap().selected(), Some(a));
        assert!(app.open_folder(a));
        let a_key_again = app.ensure_layout(800.0, 600.0, 1.0).expect("cached a");
        assert_eq!(a_key_again, a_key);
        assert_eq!(app.layout().unwrap().selected(), None);
        assert!(app.history_back());
        assert_eq!(app.selection(), Some(Selection::Node(a)));
        assert_eq!(app.ensure_layout(800.0, 600.0, 1.0), Some(root_key));
        assert_eq!(app.layout().unwrap().selected(), Some(a));

        // A configuration change clears the cached layouts.
        app.set_map_levels(3);
        assert!(app.layout().is_none());
        assert!(app.layout_cache.is_empty());
        app.ensure_layout(800.0, 600.0, 1.0).expect("recomputed");
        assert_eq!(app.layout_cache.len(), 1);
    }

    #[test]
    fn recent_layout_cache_evicts_oldest_and_prunes_stale_keys() {
        let temp = TempDir::new("layout-cache-evict");
        let mut dirs = Vec::new();
        for index in 0..(LAYOUT_CACHE_LIMIT + 2) {
            let name = format!("d{index}");
            write_file(&temp.path().join(&name).join("f.bin"), 10 + index);
            dirs.push(name);
        }
        let mut app = scan_model(&temp);
        let root = app.folder().expect("root folder");
        let ids: Vec<NodeId> = dirs
            .iter()
            .map(|name| find_child(&app, root, name))
            .collect();
        app.ensure_layout(800.0, 600.0, 1.0).expect("root layout");
        assert_eq!(app.layout_cache.len(), 1);
        for &id in &ids {
            assert!(app.open_folder(id));
            app.ensure_layout(800.0, 600.0, 1.0).expect("folder layout");
            assert!(app.layout_cache.len() <= LAYOUT_CACHE_LIMIT);
        }
        let cached_folders: Vec<NodeId> = app
            .layout_cache
            .iter()
            .map(|entry| entry.key.folder)
            .collect();
        let expected: Vec<NodeId> = ids[ids.len() - LAYOUT_CACHE_LIMIT..].to_vec();
        assert_eq!(cached_folders, expected);

        // A new viewport prunes entries from other geometries.
        app.ensure_layout(900.0, 700.0, 1.0)
            .expect("other viewport");
        assert_eq!(app.layout_cache.len(), 1);
        assert_eq!(app.layout_cache[0].key.width_bits, 900.0_f32.to_bits());

        // A filter change prunes entries from other filter revisions.
        app.set_filter_field(FilterField::Minimum, "1");
        app.ensure_layout(900.0, 700.0, 1.0).expect("filtered");
        assert_eq!(app.layout_cache.len(), 1);
        assert_eq!(app.layout_cache[0].key.filter_revision, app.filter_revision);
    }
}
