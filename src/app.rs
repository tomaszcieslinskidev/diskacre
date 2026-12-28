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
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use crate::filter::{
    Coverage, Details, DetailsSubject, Filter, FilterDraft, FilterView, issue_details, node_details,
};
use crate::layout::{
    LayoutKey, NESTED_MAX_CHILDREN, NestedConfig, NestedItem, NestedLayoutStore, NestedSnapshot,
    NestedTile, TileId, compute_nested_layout,
};
use crate::scan::{ScanData, ScanId, ScanPhase, ScanSession, TerminalStatus};
use crate::tree::{NodeId, Tree};

pub const MAX_MAP_LEVELS: u8 = 4;
const DEFAULT_MAP_LEVELS: u8 = 2;
/// Minimum time between view rebuilds while a scan is still running.
const VIEW_REFRESH_INTERVAL: Duration = Duration::from_millis(150);
/// Below this many rows a lookup scans linearly instead of building an index.
const ROW_LINEAR_SCAN_LIMIT: usize = 4096;

fn lock_data(arc: &Arc<Mutex<ScanData>>) -> MutexGuard<'_, ScanData> {
    arc.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ViewMode {
    List,
    Map,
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
}

struct RowKey {
    id: NodeId,
    slot: u32,
}
struct VisibleRows {
    start: usize,
    rows: Rc<Vec<Row>>,
}
impl ViewCache {
    /// Row position of `id` in the current view. Small lists are scanned
    /// linearly; large lists build the index lazily on the first lookup.
    fn index_of(&self, id: NodeId) -> Option<usize> {
        if self.rows.len() <= ROW_LINEAR_SCAN_LIMIT {
            return self.rows.iter().position(|row| row.id == id);
        }
        self.row_index
            .get_or_init(|| {
                let mut index = HashMap::with_capacity(self.rows.len());
                for (position, row) in self.rows.iter().enumerate() {
                    index.insert(row.id, position as u32);
                }
                index
            })
            .get(&id)
            .map(|&position| position as usize)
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
    has_data: bool,
    rows: Vec<RowKey>,
    visible: RefCell<Option<VisibleRows>>,
    row_index: std::cell::OnceCell<HashMap<NodeId, u32>>,
    view: Rc<FilterView>,
    coverage: Rc<Coverage>,
    breadcrumb: Rc<Vec<Crumb>>,
    path_text: String,
    issues: Rc<Vec<IssueRow>>,
    status: Rc<StatusView>,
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

/// "123 B", "1,5 KiB", "2,0 GiB" — one decimal digit, comma decimal separator.
pub fn format_bytes(bytes: u128) -> String {
    for (unit, scale) in [
        ("TiB", 1_u128 << 40),
        ("GiB", 1_u128 << 30),
        ("MiB", 1_u128 << 20),
        ("KiB", 1_u128 << 10),
    ] {
        if bytes >= scale {
            return format!("{:.1} {unit}", bytes as f64 / scale as f64).replace('.', ",");
        }
    }
    format!("{bytes} B")
}

/// Number with thousands separators: 18204 -> "18 204".
pub fn format_count(value: u64) -> String {
    let digits = value.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    let first = digits.len() % 3;
    if first > 0 {
        out.push_str(&digits[..first]);
    }
    let mut rest = &digits[first..];
    while !rest.is_empty() {
        if !out.is_empty() {
            out.push(' ');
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

/// Scan duration in a compact Polish form: "0 ms", "1,23 s", "2 min 05 s", "1 h 00 min".
pub fn format_elapsed_ms(ms: f64) -> String {
    if !ms.is_finite() || ms < 0.0 {
        return "0 ms".to_string();
    }
    let rounded = ms.round() as u64;
    if rounded < 1000 {
        return format!("{rounded} ms");
    }
    if ms < 59_995.0 {
        return format!("{:.2} s", ms / 1000.0).replace('.', ",");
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
    data: Option<Arc<Mutex<ScanData>>>,
    generation: Option<ScanId>,
    idle_generation: ScanId,
    folder: Option<NodeId>,
    selection: Option<Selection>,
    selection_index: Option<usize>,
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
    last_seen_revision: u64,
    pinned_revision: Cell<u64>,
    last_view_refresh: Option<Instant>,
    view_filter_revision: u64,
    last_viewport: Option<(f32, f32, f32)>,
    view_cache: RefCell<Option<Rc<ViewCache>>>,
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
            last_seen_revision: 0,
            pinned_revision: Cell::new(0),
            last_view_refresh: None,
            view_filter_revision: 0,
            last_viewport: None,
            view_cache: RefCell::new(None),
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
        let trimmed = self.source_input.trim();
        if trimmed.is_empty() {
            self.message = Some("Podaj ścieżkę folderu lub dysku do przeskanowania.".into());
            return false;
        }
        if self.is_scanning() {
            return false;
        }
        let root = std::path::absolute(trimmed).unwrap_or_else(|_| PathBuf::from(trimmed));
        let session = ScanSession::start(root.clone(), self.workers);
        let data = session.data();
        let generation = session.generation();
        let root_id = lock_data(&data).tree.root();
        self.root = Some(root);
        self.session = Some(session);
        #[cfg(feature = "gui")]
        if let Some(log) = &self.ram {
            log.attach(&mut lock_data(&data));
        }
        self.data = Some(data);
        self.generation = Some(generation);
        self.folder = Some(root_id);
        self.selection = None;
        self.selection_index = None;
        self.history_back.clear();
        self.history_forward.clear();
        self.message = None;
        self.last_seen_revision = 0;
        self.pinned_revision.set(0);
        self.last_view_refresh = None;
        self.view_filter_revision = self.filter_revision;
        self.layout.clear();
        self.layout_meta.clear();
        self.issues_open = false;
        self.focus = Focus::Results;
        self.source_mode = SourceMode::Path;
        *self.issue_rows_cache.borrow_mut() = None;
        true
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
            self.message = Some("Brak lokalnych dysków do przeskanowania.".into());
            return false;
        }
        if self.is_scanning() {
            return false;
        }
        let session = ScanSession::start_roots(roots.clone(), self.workers);
        let data = session.data();
        let generation = session.generation();
        let root_id = lock_data(&data).tree.root();
        self.root = Some(PathBuf::new());
        self.session = Some(session);
        #[cfg(feature = "gui")]
        if let Some(log) = &self.ram {
            log.attach(&mut lock_data(&data));
        }
        self.data = Some(data);
        self.generation = Some(generation);
        self.folder = Some(root_id);
        self.selection = None;
        self.selection_index = None;
        self.history_back.clear();
        self.history_forward.clear();
        self.message = None;
        self.last_seen_revision = 0;
        self.pinned_revision.set(0);
        self.last_view_refresh = None;
        self.view_filter_revision = self.filter_revision;
        self.layout.clear();
        self.layout_meta.clear();
        self.issues_open = false;
        self.focus = Focus::Results;
        self.source_mode = SourceMode::Roots(roots);
        *self.issue_rows_cache.borrow_mut() = None;
        true
    }

    pub fn is_all_drives(&self) -> bool {
        matches!(self.source_mode, SourceMode::Roots(_))
    }

    pub fn rescan(&mut self) -> bool {
        if self.is_scanning() {
            return false;
        }
        match self.source_mode.clone() {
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
    }

    pub fn poll(&mut self) -> bool {
        let Some(arc) = self.data.clone() else {
            return false;
        };
        let (revision, phase, generation) = {
            let data = lock_data(&arc);
            (data.revision, data.phase, data.generation)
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
        self.pinned_revision.set(revision);
        self.last_view_refresh = Some(Instant::now());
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
            Some(arc) => !lock_data(arc).phase.is_terminal(),
            None => false,
        }
    }

    pub fn can_cancel(&self) -> bool {
        if self.session.is_none() {
            return false;
        }
        match &self.data {
            Some(arc) => lock_data(arc).phase == ScanPhase::Scanning,
            None => false,
        }
    }

    /// Elapsed scan time as display text, computed on demand for the UI.
    pub fn elapsed_text(&self) -> Option<String> {
        let arc = self.data.as_ref()?;
        let data = lock_data(arc);
        if data.phase.is_terminal() {
            data.elapsed_ms.map(format_elapsed_ms)
        } else {
            Some(format_elapsed_ms(data.elapsed_ms_now()))
        }
    }

    pub fn status_view(&self) -> Rc<StatusView> {
        Rc::clone(&self.view_cache().status)
    }

    pub fn issue_rows(&self) -> Rc<Vec<IssueRow>> {
        Rc::clone(&self.view_cache().issues)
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
            ViewMode::Map => ViewMode::List,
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

    pub fn select_node(&mut self, id: NodeId) -> bool {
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
            let data = lock_data(arc);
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
                let data = lock_data(arc);
                data.phase != ScanPhase::RootFailed && index < data.issues.len()
            }
            None => false,
        };
        if !valid {
            return false;
        }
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
            let data = lock_data(&arc);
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
            let data = lock_data(arc);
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
            let data = lock_data(arc);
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
        let data = lock_data(arc);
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
        self.show_in_explorer_with(|path| explorer_command(path).spawn().map(|_| ()))
    }

    pub fn show_in_explorer_with(
        &mut self,
        launch: impl FnOnce(&Path) -> std::io::Result<()>,
    ) -> bool {
        let Some(target) = self.explorer_target() else {
            self.message = Some("Brak ścieżki do pokazania w Eksploratorze.".into());
            return false;
        };
        match launch(&target) {
            Ok(()) => {
                self.message = None;
                true
            }
            Err(error) => {
                self.message = Some(format!("Nie udało się otworzyć Eksploratora: {error}"));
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
            let data = lock_data(arc);
            if data.phase == ScanPhase::RootFailed
                || !data.tree.contains(id)
                || data.tree.is_dir(id)
            {
                return None;
            }
            Some(data.tree.path(id, root))
        })();
        let Some(path) = target else {
            self.message = Some("Wybierz plik do otwarcia.".into());
            return false;
        };
        match launch(&path) {
            Ok(()) => {
                self.message = None;
                true
            }
            Err(error) => {
                self.message = Some(format!("Nie udało się otworzyć pliku: {error}"));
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
                lock_data(data).ram = None;
            }
            self.ram_label = "RAM".into();
            if let Err(e) = log.finish() {
                self.message = Some(format!("Zapis dziennika RAM: {e}"));
            }
            return;
        }
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "AnalizatorDysku-RAM-{}-{stamp}.csv",
            std::process::id()
        ));
        match crate::ram::Logger::start(&path) {
            Ok(log) => {
                if let Some(data) = &self.data {
                    log.attach(&mut lock_data(data));
                }
                self.ram_path = Some(path);
                self.ram_label = "● RAM".into();
                self.ram = Some(log);
            }
            Err(e) => self.message = Some(format!("Tworzenie dziennika RAM: {e}")),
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
            self.message = Some(format!("Dziennik RAM — {} ({e})", path.display()));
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
            .map(|d| lock_data(d).memory())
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
            v.index = c
                .row_index
                .get()
                .map_or(0, |m| m.capacity() * size_of::<(NodeId, u32)>());
            v.filters = c.view.matched.capacity() * size_of::<crate::filter::FilterMatch>()
                + c.view.unresolved.capacity() * size_of::<NodeId>();
        }
        v.map += self.layout_meta.capacity() * size_of::<(NodeId, TileMeta)>()
            + self.layout.current().map_or(0, |s| size_of_val(s.tiles()));
        let event = if self.view_mode == ViewMode::Map {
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
            let data = lock_data(arc);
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
                rows.push(Row {
                    id,
                    name,
                    is_dir,
                    bytes,
                    size_text: bytes.map_or_else(
                        || "Rozmiar nieznany".into(),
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
                    self.layout_meta.clear();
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

    pub fn clear_filter(&mut self) {
        self.filter_draft = FilterDraft::default();
        let was_active = !self.filter.is_empty();
        self.filter = Filter::default();
        self.filter_error = None;
        if was_active {
            self.filter_revision += 1;
            self.layout_meta.clear();
        }
        self.pin_current_revision();
        self.reconcile(!was_active);
    }

    pub fn filter_view(&self) -> Rc<FilterView> {
        Rc::clone(&self.view_cache().view)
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
            let data = lock_data(arc);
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
            let data = lock_data(arc);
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
                details.name = "Wszystkie dyski".to_string();
                details.path = PathBuf::from("Wszystkie dyski");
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
            return "Brak danych".to_string();
        }
        let cache = self.view_cache();
        let view = &cache.view;
        let sum_text = |value: Option<u64>| match value {
            Some(bytes) => format_bytes(u128::from(bytes)),
            None => "Rozmiar przekracza zakres".to_string(),
        };
        if self.filter.is_empty() {
            format!("Rozmiar plików: {}", sum_text(view.base_known_bytes))
        } else if view.matched.is_empty() && view.unresolved.is_empty() {
            "Brak dopasowań w odczytanych danych.".to_string()
        } else {
            format!(
                "Dopasowania {} z {} odczytanych w tym folderze",
                sum_text(view.matched_known_bytes),
                sum_text(view.base_known_bytes)
            )
        }
    }

    pub fn filter_active(&self) -> bool {
        !self.filter.is_empty()
    }

    // --- T11/T12: map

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
        self.layout.clear();
        self.layout_meta.clear();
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
        if self.layout.is_current(&initial_key) {
            return Some(initial_key);
        }
        let cache = self.view_cache();
        let cached_has_data = cache.has_data;
        let cached_generation = cache.generation;
        let cached_data_revision = cache.data_revision;
        let cached_folder = cache.folder;
        let cached_filter_revision = cache.filter_revision;
        let cached_view = Rc::clone(&cache.view);
        let data = lock_data(&arc);
        if data.phase == ScanPhase::RootFailed {
            return None;
        }
        let pinned_revision = self.pinned_revision.get();
        let key = LayoutKey::new(
            data.generation,
            pinned_revision,
            folder,
            self.filter_revision,
            width,
            height,
            scale,
        );
        if key != initial_key && self.layout.is_current(&key) {
            return Some(key);
        }
        let fresh_view;
        let view: &FilterView = if cached_has_data
            && cached_generation == data.generation
            && cached_data_revision == pinned_revision
            && cached_folder == Some(folder)
            && cached_filter_revision == self.filter_revision
        {
            &cached_view
        } else {
            fresh_view = self.filter_view_from(&data, key.folder);
            &fresh_view
        };
        let items: Vec<NestedItem> = view
            .matched
            .iter()
            .filter_map(|entry| {
                let bytes = entry.bytes?;
                if bytes == 0 {
                    return None;
                }
                Some(nested_item(&data.tree, entry.id, bytes))
            })
            .collect();
        let selected = match self.selection {
            Some(Selection::Node(id)) => Some(id),
            _ => None,
        };
        let snapshot = {
            let tree = &data.tree;
            let generation = data.generation;
            let revision = pinned_revision;
            let mut children_of = |dir: NodeId| -> Vec<NestedItem> {
                // The unfiltered map needs only ids and weights until the cap is applied.
                // Avoid decoding and copying every name in very large directories.
                let mut matched: Vec<(NodeId, u64)> = if self.filter.is_empty() {
                    tree.children(dir)
                        .filter_map(|id| {
                            let bytes = if tree.is_dir(id) {
                                tree.total(id).known_bytes
                            } else {
                                tree.file_bytes(id)
                            }?;
                            (bytes > 0).then_some((id, bytes))
                        })
                        .collect()
                } else {
                    self.filter
                        .evaluate_tree(generation, revision, self.filter_revision, tree, dir)
                        .matched
                        .iter()
                        .filter_map(|entry| {
                            let bytes = entry.bytes?;
                            (bytes > 0).then_some((entry.id, bytes))
                        })
                        .collect()
                };
                if matched.len() > NESTED_MAX_CHILDREN {
                    matched.select_nth_unstable_by(NESTED_MAX_CHILDREN - 1, |a, b| {
                        b.1.cmp(&a.1)
                            .then_with(|| tree.name(a.0).cmp(tree.name(b.0)))
                            .then_with(|| a.0.cmp(&b.0))
                    });
                    matched.truncate(NESTED_MAX_CHILDREN);
                }
                matched
                    .into_iter()
                    .map(|(id, bytes)| NestedItem {
                        id,
                        bytes: u128::from(bytes),
                        name: tree.name(id).to_vec(),
                        is_dir: tree.is_dir(id),
                    })
                    .collect()
            };
            compute_nested_layout(key, &items, self.layout_config, selected, &mut children_of)
        };
        if self.layout.publish(&key, snapshot) {
            let total = view.share_denominator();
            if let Some(snapshot) = self.layout.current() {
                self.layout_meta = build_layout_meta(&data.tree, snapshot.tiles(), total);
            }
        }
        Some(key)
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
        self.layout.is_current(&key).then_some(key)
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
                self.set_view_mode(ViewMode::List);
                self.focus = Focus::Results;
                self.selection = None;
                self.selection_index = None;
                self.sync_layout_selection();
                Some(TileId::Other)
            }
        }
    }

    #[cfg(feature = "gui")]
    pub(crate) fn metadata_source(&self) -> Option<(Arc<Mutex<ScanData>>, PathBuf)> {
        Some((self.data.clone()?, self.root.clone()?))
    }

    pub fn node_name(&self, id: NodeId) -> Option<String> {
        let arc = self.data.as_ref()?;
        let data = lock_data(arc);
        if data.phase == ScanPhase::RootFailed {
            return None;
        }
        if self.is_all_drives() && id == data.tree.root() {
            return Some("Wszystkie dyski".to_string());
        }
        Some(String::from_utf16_lossy(data.tree.name(id)))
    }

    pub fn node_is_dir(&self, id: NodeId) -> Option<bool> {
        let arc = self.data.as_ref()?;
        let data = lock_data(arc);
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
        let data = lock_data(arc);
        if data.phase == ScanPhase::RootFailed {
            return String::new();
        }
        node_size_text_for(&data.tree, id)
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

    // --- internals

    fn has_data(&self) -> bool {
        let Some(arc) = &self.data else {
            return false;
        };
        lock_data(arc).phase != ScanPhase::RootFailed
    }

    fn filter_view_from(&self, data: &ScanData, folder: NodeId) -> FilterView {
        self.filter.evaluate_tree(
            data.generation,
            self.pinned_revision.get(),
            self.filter_revision,
            &data.tree,
            folder,
        )
    }

    /// Pins the view to the current data revision so user actions rebuild the
    /// view immediately instead of waiting for the next poll refresh.
    fn pin_current_revision(&mut self) {
        let revision = match &self.data {
            Some(arc) => lock_data(arc).revision,
            None => 0,
        };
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
                has_data: false,
                rows: Vec::new(),
                visible: Default::default(),
                row_index: Default::default(),
                view: Rc::new(view),
                coverage: Rc::new(coverage),
                breadcrumb: Rc::new(Vec::new()),
                path_text: String::new(),
                issues: Rc::new(Vec::new()),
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
        {
            return Rc::clone(cache);
        }
        let data = lock_data(arc);
        let key_generation = data.generation;
        let key_revision = data.revision;
        self.pinned_revision.set(key_revision);
        let folder = self.folder.unwrap_or_else(|| data.tree.root());
        let view = self.filter_view_from(&data, folder);
        let rows = if data.phase == ScanPhase::RootFailed {
            Vec::new()
        } else {
            rows_from(&data, &view)
        };
        let coverage = Coverage::from_view(&view, data.phase, data.reason.clone(), &data.issues);
        let (breadcrumb, path_text) = if data.phase == ScanPhase::RootFailed {
            (Vec::new(), String::new())
        } else {
            (self.breadcrumb_from(&data), self.path_text_from(&data))
        };
        let issues = self.issue_rows_from(&data);
        let status = status_from(Some(&data));
        let cache = Rc::new(ViewCache {
            generation: key_generation,
            data_revision: key_revision,
            folder: key_folder,
            filter_revision: self.filter_revision,
            has_data: true,
            rows,
            visible: Default::default(),
            row_index: Default::default(),
            view: Rc::new(view),
            coverage: Rc::new(coverage),
            breadcrumb: Rc::new(breadcrumb),
            path_text,
            issues,
            status: Rc::new(status),
        });
        *self.view_cache.borrow_mut() = Some(Rc::clone(&cache));
        cache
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
                        "Wszystkie dyski".to_string()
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
            return "Wszystkie dyski".to_string();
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
                Some(code) => format!("{} (kod {code})", issue.kind.label()),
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
            let data = lock_data(&arc);
            (data.generation, data.tree.root())
        };
        if self.generation != Some(generation) || self.folder.is_none() {
            self.folder = Some(root);
            self.selection = None;
            self.selection_index = None;
            self.layout_meta.clear();
        }
        let cache = self.view_cache();
        let rows = &cache.rows;

        let issue_count = cache.coverage.issues.len();
        let nested_valid = {
            let data = lock_data(&arc);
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
                let data = lock_data(&arc);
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
        phase_label: "Wybierz dysk albo folder do sprawdzenia.".into(),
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
    view.files = data.files;
    view.directories = data.directories;
    view.bytes_text = format_bytes(data.known_bytes);
    view.issues = data.issues.len();
    match data.phase {
        ScanPhase::Scanning => {
            view.phase_label = "Skanowanie…".into();
            let entries = data.files + data.directories;
            view.detail = if entries == 0 {
                "Szukamy plików w wybranym folderze.".into()
            } else {
                format!(
                    "Odczytano {} wpisów. Wynik może się zmienić.",
                    format_count(entries)
                )
            };
            view.can_cancel = true;
            view.can_start = false;
            view.has_result = false;
        }
        ScanPhase::Cancelling => {
            view.phase_label = "Anulowanie…".into();
            view.detail = "Przerywanie skanu…".into();
            view.can_cancel = false;
            view.can_start = false;
            view.has_result = false;
        }
        ScanPhase::Complete => {
            view.phase_label = TerminalStatus::Complete.label().into();
            view.detail = "Skan zakończony.".into();
            view.can_cancel = false;
            view.can_start = true;
            view.has_result = true;
        }
        ScanPhase::Partial => {
            view.phase_label = TerminalStatus::Partial.label().into();
            let count = data.issues.len();
            let noun = if count == 1 { "obszar" } else { "obszarów" };
            view.detail = format!("Odczytano część danych. Pominięto {count} {noun}.");
            view.can_cancel = false;
            view.can_start = true;
            view.has_result = true;
        }
        ScanPhase::Canceled => {
            view.phase_label = TerminalStatus::Canceled.label().into();
            view.detail = "Poniżej dane zebrane przed zatrzymaniem.".into();
            view.can_cancel = false;
            view.can_start = true;
            view.has_result = true;
        }
        ScanPhase::RootFailed => {
            view.phase_label = TerminalStatus::RootFailed.label().into();
            let reason = data.reason.as_deref().unwrap_or("Nieznany błąd.");
            view.detail = format!("Nie udało się rozpocząć skanu. {reason}");
            view.can_cancel = false;
            view.can_start = true;
            view.has_result = false;
        }
    }
    view
}

/// Size text for a tree node; shared by `node_size_text` and tile metadata.
fn node_size_text_for(tree: &Tree, id: NodeId) -> String {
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

/// Tile metadata keyed by node id for every node tile in a layout snapshot.
fn build_layout_meta(
    tree: &Tree,
    tiles: &[NestedTile],
    total: Option<u64>,
) -> HashMap<NodeId, TileMeta> {
    let mut meta: HashMap<NodeId, TileMeta> = HashMap::with_capacity(tiles.len());
    for tile in tiles {
        if let TileId::Node(id) = tile.id {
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
                        let bytes = if tree.is_dir(id) {
                            tree.total(id).known_bytes
                        } else {
                            tree.file_bytes(id)
                        }?;
                        Some(
                            ((u128::from(bytes) * 1000 + u128::from(den) / 2) / u128::from(den))
                                as u16,
                        )
                    }),
                name: String::from_utf16_lossy(tree.name(id)),
                size_text: node_size_text_for(tree, id),
                is_dir: tree.is_dir(id),
            });
        }
    }
    meta
}

fn rows_from(data: &ScanData, view: &FilterView) -> Vec<RowKey> {
    struct SortRow {
        key: RowKey,
        bytes: Option<u64>,
        name: String,
    }
    let decoded_name = |id: NodeId| -> String {
        char::decode_utf16(data.tree.name(id).iter().copied())
            .map(|result| result.unwrap_or(char::REPLACEMENT_CHARACTER))
            .collect()
    };
    // The tree limit leaves u32::MAX available for unresolved rows.
    let mut rows = Vec::with_capacity(view.matched.len() + view.unresolved.len());
    rows.extend(view.matched.iter().enumerate().map(|(i, m)| SortRow {
        key: RowKey {
            id: m.id,
            slot: i as u32,
        },
        bytes: m.bytes,
        name: decoded_name(m.id),
    }));
    rows.extend(view.unresolved.iter().map(|&id| SortRow {
        key: RowKey { id, slot: u32::MAX },
        bytes: None,
        name: decoded_name(id),
    }));
    rows.sort_unstable_by(|a, b| {
        b.bytes
            .cmp(&a.bytes)
            .then_with(|| a.name.cmp(&b.name))
            .then_with(|| a.key.id.cmp(&b.key.id))
    });
    rows.into_iter().map(|row| row.key).collect()
}

/// Returns the node chain from the root to `target`, inclusive.
fn path_to(tree: &Tree, target: NodeId) -> Option<Vec<NodeId>> {
    if !tree.contains(target) {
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
    tree.contains(target) && tree.is_dir(target)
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

fn nested_item(tree: &Tree, id: NodeId, bytes: u64) -> NestedItem {
    NestedItem {
        id,
        bytes: u128::from(bytes),
        name: tree.name(id).to_vec(),
        is_dir: tree.is_dir(id),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::filter::{DetailsSubject, SizeState};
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
        use std::time::Instant;
        fn measure(mut app: AppModel, label: &str) {
            let base = current_memory().working_set_bytes;
            let start = Instant::now();
            app.set_view_mode(ViewMode::Map);
            app.poll();
            app.ensure_layout(1920., 1080., 1.);
            let map = start.elapsed();
            let map_mem = current_memory().working_set_bytes;
            let start = Instant::now();
            app.set_view_mode(ViewMode::List);
            let first = app.visible_rows(0..50);
            std::hint::black_box(&first);
            let list = start.elapsed();
            let list_mem = current_memory().working_set_bytes;
            let start = Instant::now();
            app.set_filter_field(FilterField::Minimum, "100");
            let filtered = app.visible_rows(0..50);
            let filter = start.elapsed();
            let mem = current_memory().working_set_bytes;
            eprintln!(
                "VIEW {label} rows={} filtered={} base={base} map={map:?}/{map_mem} list={list:?}/{list_mem} filter={filter:?}/{mem}",
                first.len(),
                filtered.len()
            );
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
        app.data = Some(Arc::new(Mutex::new(d)));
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
        app.data = Some(Arc::new(Mutex::new(d)));
        app.folder = Some(root);
        app.generation = Some(gen_id);
        assert_eq!(app.row_count(), 301);
        let page = app.visible_rows(250..300);
        assert_eq!(page[0].bytes, Some(49));
        assert_eq!(page[49].name, "file-000");
        assert!(Rc::ptr_eq(&page, &app.visible_rows(250..300)));
        assert!(app.view_cache().row_index.get().is_none());
        assert_eq!(app.view_cache().index_of(page[0].id), Some(250));
        app.set_filter_field(FilterField::Minimum, "49");
        let tail = app.visible_rows(250..300);
        assert_eq!(tail.len(), 2);
        assert!(tail[1].is_unresolved);
        assert_eq!(tail[1].name, "�");
        assert!(app.visible_rows(300..310).is_empty());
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
        let data = lock_data(arc);
        data.tree
            .children(parent)
            .find(|&id| String::from_utf16_lossy(data.tree.name(id)) == name)
            .unwrap_or_else(|| panic!("missing child {name}"))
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
        for (requested, expected) in [(0, 1), (3, 3), (255, 4), (2, 2)] {
            app.set_map_levels(requested);
            assert_eq!(app.map_levels(), expected);
            assert!(app.layout().is_none());
            assert!(app.hit_test_tile(10., 10.).is_none());
            app.ensure_layout(1200., 900., 1.).unwrap();
            assert_eq!(app.layout().unwrap().tiles().len(), usize::from(expected));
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
        assert!(Rc::ptr_eq(&view_a, &view_b));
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
        assert!(Rc::ptr_eq(&view_a, &app.filter_view()));
        assert!(Rc::ptr_eq(&coverage_a, &app.coverage()));
        assert!(Rc::ptr_eq(&crumbs_a, &app.breadcrumb()));
        assert!(Rc::ptr_eq(&issues_a, &app.issue_rows()));

        // Filter change invalidates the cache.
        app.set_filter_field(FilterField::Extension, "bin");
        let rows_filtered = app.rows();
        assert!(!Rc::ptr_eq(&rows_a, &rows_filtered));
        assert!(!Rc::ptr_eq(&view_a, &app.filter_view()));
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
        let data = Arc::new(Mutex::new(data));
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
            let mut d = lock_data(&data);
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
            let data = lock_data(arc);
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
            let data = lock_data(arc);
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
        let data = Arc::new(Mutex::new(data));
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
            let mut d = lock_data(&data);
            d.tree.add_file(root, &[u16::from(b'b')], Some(20));
            d.tree.seal_dir(root);
            d.tree.finalize();
            d.revision = 2;
        }
        assert!(app.poll());
        assert_eq!(app.pinned_revision.get(), 1);
        assert_eq!(app.row_count(), 1);
        assert!(Rc::ptr_eq(&first_view, &app.filter_view()));

        // Another batch inside the interval still does not rebuild the view.
        {
            let mut d = lock_data(&data);
            d.tree.add_file(root, &[u16::from(b'c')], Some(30));
            d.tree.seal_dir(root);
            d.tree.finalize();
            d.revision = 3;
        }
        assert!(app.poll());
        assert_eq!(app.pinned_revision.get(), 1);
        assert!(Rc::ptr_eq(&first_view, &app.filter_view()));

        // Once the interval elapses the pending revision is applied.
        app.last_view_refresh =
            Some(Instant::now() - VIEW_REFRESH_INTERVAL - Duration::from_millis(1));
        assert!(app.poll());
        assert_eq!(app.pinned_revision.get(), 3);
        assert_eq!(app.row_count(), 3);
        let refreshed = app.filter_view();
        assert!(!Rc::ptr_eq(&first_view, &refreshed));

        // Polling again without new data keeps the cache.
        assert!(!app.poll());
        assert!(Rc::ptr_eq(&refreshed, &app.filter_view()));

        // Terminal changes refresh immediately even inside the interval.
        {
            let mut d = lock_data(&data);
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
        let data = Arc::new(Mutex::new(data));
        let mut app = AppModel::new(2);
        app.data = Some(Arc::clone(&data));
        app.root = Some(PathBuf::from("C:\\fixture"));
        app.folder = Some(root);
        app.generation = Some(gen_id);
        assert!(app.poll());
        assert_eq!(app.pinned_revision.get(), 1);
        assert_eq!(app.row_count(), 2);

        {
            let mut d = lock_data(&data);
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
            let mut d = lock_data(&data);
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
            let mut d = lock_data(&data);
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
        let data = Arc::new(Mutex::new(data));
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
            let mut d = lock_data(&data);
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
            let mut d = lock_data(&data);
            d.revision = 3;
        }
        assert!(app.poll());
        assert!(Rc::ptr_eq(&second_rows, &app.issue_rows()));

        // A different root path invalidates the cached paths.
        app.root = Some(PathBuf::from("D:\\other"));
        {
            let mut d = lock_data(&data);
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
            let mut d = lock_data(&data);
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
        let data = Arc::new(Mutex::new(data));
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
            let mut d = lock_data(&data);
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
}
