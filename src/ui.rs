//! GPUI window for the disk analyzer.
//!
//! The view is a thin layer over [`AppModel`]: it renders the compact
//! dark chrome (top bar, toolbar, filter bar, nested map/list, details,
//! issues, status bar) and forwards clicks and keys to the model. No disk I/O
//! happens here.

mod commands;
#[cfg(all(test, feature = "gui-test"))]
mod headless;
mod panels;
mod reports;
use commands::{Command, Toggle};
use panels::Divider;
use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::fmt::Write as _;
use std::ops::Range;
use std::path::PathBuf;
use std::process::ExitCode;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use gpui::{
    AnyElement, App, Bounds, ClickEvent, Context, CursorStyle, Div, Edges, ElementId, FocusHandle,
    FontWeight, Hsla, KeyDownEvent, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent,
    Pixels, Render, Role, ScrollStrategy, SharedString, Stateful, TitlebarOptions,
    UniformListScrollHandle, Window, WindowBounds, WindowOptions, canvas, div, fill, point,
    prelude::*, px, rgb, size, transparent_black, uniform_list,
};

use crate::app::{
    AppModel, Crumb, Focus, IssueRow, MAX_MAP_LEVELS, Row, Selection, StatusView, ViewMode,
    format_bytes, format_count, normalized_extension,
};
use crate::filter::{Details, DetailsSubject, FilterView, Share, SizeState};
use crate::layout::{NestedSnapshot, Rect, TileId};
use crate::scan::{ScanId, ScanPhase};
use crate::settings::{Columns, Settings};
use crate::tree::NodeId;
use crate::windows::local_drives;

// Compact dark chrome. Warm folders and cool files share the same legend at all depths.
const CANVAS: u32 = 0x13171B;
const PANEL: u32 = 0x262B31;
const SURFACE: u32 = 0x191D21;
const LINE: u32 = 0x394550;
const LINE_STRONG: u32 = 0x586776;
const EDGE: u32 = 0xD5E8FB;
const INK: u32 = 0xEDF1F5;
const INK_SOFT: u32 = 0xDFE7F0;
const INK_MUTED: u32 = 0xC7CFD6;
const INK_DIM: u32 = 0xB1BCC7;
const BUTTON: u32 = 0x323941;
const BUTTON_HOVER: u32 = 0x414A53;
const HOVER: u32 = 0x303E4B;
const ROW_ACTIVE: u32 = 0x254967;
const LINK: u32 = 0x90C8F5;
const ERROR: u32 = 0xFF9985;
const WARNING: u32 = 0xFFCB83;
const SUCCESS: u32 = 0x83CF9E;
const PRIMARY_HOVER: u32 = 0xFFFFFF;
const FOLDER_FILL: u32 = 0x805B39;
const SELECTED_EDGE: u32 = 0xFFDA84;
const GROUP_FILL: u32 = 0x43515E;
const FILL_ARCHIVE: u32 = 0x75518B;
const FILL_VIDEO: u32 = 0x32648B;
const FILL_IMAGE: u32 = 0x246C65;
const FILL_AUDIO: u32 = 0x92475C;
const FILL_DOCUMENT: u32 = 0x526498;
const FILL_CODE: u32 = 0x46683E;
const FILL_APPLICATION: u32 = 0x8B503E;
const FILL_OTHER: u32 = 0x45596B;

const SANS: &str = "IBM Plex Sans";
const MONO: &str = "JetBrains Mono NL";

const FONT_FILES: [&[u8]; 7] = [
    include_bytes!("../assets/fonts/IBMPlexSans-Regular.ttf"),
    include_bytes!("../assets/fonts/IBMPlexSans-Italic.ttf"),
    include_bytes!("../assets/fonts/IBMPlexSans-Medium.ttf"),
    include_bytes!("../assets/fonts/IBMPlexSans-SemiBold.ttf"),
    include_bytes!("../assets/fonts/JetBrainsMonoNL-Regular.ttf"),
    include_bytes!("../assets/fonts/JetBrainsMonoNL-SemiBold.ttf"),
    include_bytes!("../assets/fonts/JetBrainsMonoNL-SemiBoldItalic.ttf"),
];

/// Rows skipped by Page Up and Page Down.
const PAGE_ROWS: isize = 20;
const POLL_ACTIVE: Duration = Duration::from_millis(100);
const POLL_IDLE: Duration = Duration::from_millis(250);
const MAX_MAP_LABELS: usize = 256;
const MAP_HOVER_DELAY: Duration = Duration::from_millis(20);
const NOTICE_TIME: Duration = Duration::from_secs(6);
const SAVE_INTERVAL: Duration = Duration::from_secs(3);
const LIST_HOVER_DELAY: Duration = Duration::from_millis(250);

fn popup_origin((x, y): (f32, f32), width: f32, height: f32, w: f32, h: f32) -> (f32, f32) {
    fn axis(at: f32, limit: f32, span: f32) -> f32 {
        let start = if at + 16. + span <= limit {
            at + 16.
        } else {
            at - 16. - span
        };
        start.clamp(0., (limit - span).max(0.))
    }
    (axis(x, width, w), axis(y, height, h))
}

// Fixed layout dimensions shared by the renderer and the map geometry.
const TOP_BAR_HEIGHT: f32 = 36.0;
const TOOLBAR_HEIGHT: f32 = 36.0;
const PIN_BAR_HEIGHT: f32 = 26.0;
const FILTER_BAR_HEIGHT: f32 = 34.0;
const STATUS_BAR_HEIGHT: f32 = 24.0;
const ISSUES_HEIGHT: f32 = 150.0;
const LIST_ROW_HEIGHT: f32 = 24.0;
const LIST_HEADER_HEIGHT: f32 = 26.0;
const LEGEND_HEIGHT: f32 = 26.0;
const SELECTION_HEIGHT: f32 = 30.0;
const MESSAGE_BAR_HEIGHT: f32 = 26.0;

fn color(hex: u32) -> Hsla {
    rgb(hex).into()
}

pub(crate) fn run(path: PathBuf, workers: usize) -> ExitCode {
    let failed = Rc::new(Cell::new(false));
    let window_failed = failed.clone();
    gpui_platform::application().run(move |cx: &mut App| {
        let fonts: Vec<Cow<'static, [u8]>> =
            FONT_FILES.iter().map(|font| Cow::Borrowed(*font)).collect();
        if let Err(error) = cx.text_system().add_fonts(fonts) {
            eprintln!("fonts: {error}");
        }
        // Benchmark runs keep their fixed layout and never touch user files.
        let store = std::env::var_os("DISK_GUI_PROFILE")
            .is_none()
            .then(Settings::directory)
            .flatten();
        let settings = store.as_deref().map_or_else(
            || Settings {
                view: ViewMode::Map,
                tree_open: false,
                ..Settings::default()
            },
            Settings::load,
        );
        let bounds = window_bounds(&settings, cx);
        let window = cx.open_window(
            WindowOptions {
                window_bounds: Some(bounds),
                window_min_size: Some(size(px(760.), px(480.))),
                titlebar: Some(TitlebarOptions {
                    title: Some("Analizator dysku".into()),
                    ..Default::default()
                }),
                ..Default::default()
            },
            move |window, cx| {
                cx.new(|cx| AppView::new(path, workers, (settings, store), window, cx))
            },
        );
        cx.spawn(async move |cx| {
            if let Err(error) = window.await {
                eprintln!("GPUI: {error}");
                window_failed.set(true);
                cx.update(|cx| cx.quit());
            }
        })
        .detach();
        cx.on_window_closed(|cx, _| {
            if cx.windows().is_empty() {
                cx.quit();
            }
        })
        .detach();
        cx.activate(true);
    });
    if failed.get() {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

/// Restores the last window, unless its display is no longer connected.
fn window_bounds(settings: &Settings, cx: &App) -> WindowBounds {
    let saved = settings.window.map(|[x, y, w, h]| Bounds {
        origin: point(px(x), px(y)),
        size: size(px(w), px(h)),
    });
    let visible = saved.filter(|bounds| {
        // The title bar has to stay reachable.
        let grip = point(
            bounds.origin.x + bounds.size.width / 2.,
            bounds.origin.y + px(12.),
        );
        cx.displays().iter().any(|d| d.bounds().contains(&grip))
    });
    let bounds = visible.unwrap_or_else(|| Bounds::centered(None, size(px(1240.), px(800.)), cx));
    if settings.maximized {
        WindowBounds::Maximized(bounds)
    } else {
        WindowBounds::Windowed(bounds)
    }
}

fn drive_usage(root: &str) -> Option<(u64, u64)> {
    let path: Vec<_> = root.encode_utf16().chain([0]).collect();
    let (mut total, mut free) = (0, 0);
    // SAFETY: NUL terminated local root and two writable u64 outputs.
    let ok = unsafe {
        windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW(
            path.as_ptr(),
            std::ptr::null_mut(),
            &mut total,
            &mut free,
        )
    };
    (ok != 0 && total > 0 && free <= total).then_some((total, free))
}

struct DriveButton {
    usage: Option<(u64, u64)>,
    name: String,
    label: SharedString,
    aria: SharedString,
}

impl DriveButton {
    fn new(name: String) -> Self {
        let aria = SharedString::from(format!("Ustaw źródło na {name}"));
        let label = SharedString::new(&name);
        Self {
            name,
            label,
            aria,
            usage: None,
        }
    }
}

struct CrumbButton {
    id: NodeId,
    label: SharedString,
    aria: SharedString,
}

/// Cached breadcrumb labels and aria text for the toolbar.
struct ToolbarCrumbs {
    breadcrumb: Rc<Vec<Crumb>>,
    path_text: Option<SharedString>,
    crumbs: Vec<CrumbButton>,
}

impl ToolbarCrumbs {
    fn matches(&self, breadcrumb: &Rc<Vec<Crumb>>) -> bool {
        if breadcrumb.is_empty() {
            Rc::ptr_eq(&self.breadcrumb, breadcrumb)
        } else {
            toolbar_crumbs_match(&self.crumbs, breadcrumb)
        }
    }

    fn build(model: &AppModel, breadcrumb: Rc<Vec<Crumb>>) -> Self {
        let path_text = if breadcrumb.is_empty() {
            let text = model.path_text();
            (!text.is_empty()).then(|| SharedString::from(text))
        } else {
            None
        };
        let last = breadcrumb.len().saturating_sub(1);
        let crumbs = breadcrumb
            .iter()
            .enumerate()
            .map(|(index, crumb)| {
                let label = SharedString::new(&crumb.label);
                let aria = if index == last {
                    SharedString::default()
                } else {
                    SharedString::from(format!("Przejdź do folderu {label}"))
                };
                CrumbButton {
                    id: crumb.id,
                    label,
                    aria,
                }
            })
            .collect();
        Self {
            breadcrumb,
            path_text,
            crumbs,
        }
    }
}

fn toolbar_crumbs_match(cached: &[CrumbButton], breadcrumb: &[Crumb]) -> bool {
    cached.len() == breadcrumb.len()
        && cached
            .iter()
            .zip(breadcrumb.iter())
            .all(|(view, crumb)| view.id == crumb.id && view.label.as_str() == crumb.label)
}

struct FilterSummaryCache {
    view: Arc<FilterView>,
    active: bool,
    text: SharedString,
}

struct FilterBarCache {
    summary: SharedString,
    error: Option<String>,
    active: bool,
    matched_empty: bool,
    unresolved_empty: bool,
    text: SharedString,
    is_error: bool,
}

/// Formatted status-bar strings shared by the top bar and status bar.
struct StatusTexts {
    view: Rc<StatusView>,
    phase_label: SharedString,
    detail: SharedString,
    files: SharedString,
    directories: SharedString,
}

impl StatusTexts {
    fn build(view: Rc<StatusView>) -> Self {
        let phase_label = SharedString::new(&view.phase_label);
        let detail = SharedString::new(&view.detail);
        let files = SharedString::from(format_count(view.files));
        let directories = SharedString::from(format_count(view.directories));
        Self {
            view,
            phase_label,
            detail,
            files,
            directories,
        }
    }
}

#[derive(Default)]
struct StatusLineCache {
    elapsed: Option<String>,
    label: SharedString,
    aria_status: Option<Rc<StatusView>>,
    aria_valid: bool,
    aria: SharedString,
}

#[derive(Clone, Copy, PartialEq)]
struct SelectionKey {
    generation: Option<ScanId>,
    folder: Option<NodeId>,
    subject: DetailsSubject,
    size: SizeState,
    share: Option<Share>,
}

struct SelectionText {
    key: SelectionKey,
    path: SharedString,
    info: SharedString,
}

impl SelectionText {
    fn build(details: &Details, key: SelectionKey) -> Self {
        Self {
            key,
            path: SharedString::from(details.display_path()),
            info: SharedString::from(selection_info_text(details.size, details.share)),
        }
    }
}

/// Derived strings for the details panel, rebuilt when the details projection changes.
struct DetailsText {
    generation: Option<ScanId>,
    folder: Option<NodeId>,
    subject: DetailsSubject,
    is_dir: bool,
    source_name: String,
    reason: Option<String>,
    size: SizeState,
    share: Option<Share>,
    name: SharedString,
    kind: &'static str,
    extension: Option<SharedString>,
    fill: u32,
    known_size: Option<SharedString>,
    reason_line: Option<SharedString>,
    share_line: Option<SharedString>,
    open_file_aria: Option<SharedString>,
    open_folder_aria: Option<SharedString>,
}

impl DetailsText {
    fn matches(
        &self,
        generation: Option<ScanId>,
        folder: Option<NodeId>,
        details: &Details,
    ) -> bool {
        self.generation == generation
            && self.folder == folder
            && self.subject == details.subject
            && self.is_dir == details.is_dir
            && self.source_name == details.name
            && self.reason == details.reason
            && self.size == details.size
            && self.share == details.share
    }

    fn build(
        model: &AppModel,
        generation: Option<ScanId>,
        folder: Option<NodeId>,
        details: &Details,
    ) -> Self {
        let name: SharedString = if details.name.is_empty() {
            match details.subject {
                DetailsSubject::Node(id) => model
                    .node_name(id)
                    .filter(|name| !name.is_empty())
                    .map_or_else(
                        || SharedString::new_static("(katalog główny)"),
                        SharedString::from,
                    ),
                DetailsSubject::Issue(_) => SharedString::new_static("(katalog główny)"),
            }
        } else {
            SharedString::new(&details.name)
        };
        let (kind, extension) = match details.subject {
            DetailsSubject::Issue(_) => ("Luka pokrycia", None),
            DetailsSubject::Node(_) => {
                let (_, extension) = details_kind_badge(&name, details.is_dir);
                let kind = if details.is_dir { "Katalog" } else { "Plik" };
                (kind, extension.map(SharedString::from))
            }
        };
        let fill = tile_fill(false, false, 0, &name);
        let known_size = match details.size {
            SizeState::Known(bytes) => Some(SharedString::from(format_bytes(u128::from(bytes)))),
            SizeState::Unknown | SizeState::Overflow => None,
        };
        let reason_line = details
            .reason
            .as_ref()
            .map(|reason| SharedString::from(format!("Powód: {reason}")));
        let share_line = details
            .share
            .map(|share| SharedString::from(share_caption(share)));
        let open_file_aria = match details.subject {
            DetailsSubject::Node(_) if !details.is_dir => Some(SharedString::from(format!(
                "Otwórz plik {name} w domyślnej aplikacji"
            ))),
            _ => None,
        };
        let open_folder_aria = match details.subject {
            DetailsSubject::Node(id) if details.is_dir && folder != Some(id) => {
                Some(SharedString::from(format!("Otwórz folder {name}")))
            }
            _ => None,
        };
        Self {
            generation,
            folder,
            subject: details.subject,
            is_dir: details.is_dir,
            source_name: details.name.clone(),
            reason: details.reason.clone(),
            size: details.size,
            share: details.share,
            name,
            kind,
            extension,
            fill,
            known_size,
            reason_line,
            share_line,
            open_file_aria,
            open_folder_aria,
        }
    }
}

/// Per-row base aria labels for one cached visible range.
struct RowAriaCache {
    rows: Rc<Vec<Row>>,
    base: HashMap<NodeId, SharedString>,
    selected: Option<(NodeId, SharedString)>,
}

/// Highlighted group of files on the map and in the list.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Spotlight {
    /// Default fill of a category, a folder or the remainder group.
    Category(u32),
    /// Upper-case extension without the dot.
    Extension(String),
}

impl Spotlight {
    fn covers(&self, category: u32, extension: u64) -> bool {
        match self {
            Self::Category(key) => *key == category,
            Self::Extension(name) => extension == extension_key(name),
        }
    }
}

/// Compact key comparing extensions regardless of letter case.
fn extension_key(extension: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hash = std::hash::DefaultHasher::new();
    for ch in extension.chars().flat_map(char::to_uppercase) {
        ch.hash(&mut hash);
    }
    hash.finish() | 1
}

struct AppView {
    settings: Settings,
    /// Folder of the settings, absent in benchmark runs.
    store: Option<PathBuf>,
    saved: Settings,
    elevated: bool,
    branches: crate::branches::Branches,
    tree_scroll: UniformListScrollHandle,
    tree_folder: Option<NodeId>,
    tree_generation: Option<ScanId>,
    drag: Option<panels::Drag>,
    menu: Option<commands::Menu>,
    /// Entries the open menu refers to.
    targets: Vec<NodeId>,
    dialog: Option<commands::Dialog>,
    export: Option<commands::ExportJob>,
    notice: Option<SharedString>,
    notice_since: Option<std::time::Instant>,
    structure: u64,
    recorded: Option<ScanId>,
    spotlight: Option<Spotlight>,
    report: Option<reports::Panel>,
    baseline: Option<std::sync::Arc<crate::changes::Snapshot>>,
    alternate_baseline: Option<std::sync::Arc<crate::changes::Snapshot>>,
    deep_changes: bool,
    model: AppModel,
    awaiting_view: bool,
    first_paint: Rc<Cell<Option<std::time::Instant>>>,
    paint_generation: Option<crate::scan::ScanId>,
    focus_handle: FocusHandle,
    drives: Vec<DriveButton>,
    list_scroll: UniformListScrollHandle,
    list_folder: Option<NodeId>,
    issues_scroll: UniformListScrollHandle,
    map_bounds: Rc<Cell<Bounds<Pixels>>>,
    hover_tile: Option<TileId>,
    hover_anchor: (f32, f32),
    hover_delay: Option<gpui::Task<()>>,
    hover_ready: bool,
    hover_row: Option<NodeId>,
    metadata: crate::metadata::Cache,
    requests: [Option<crate::metadata::Pending>; 2],
    /// Last node handled by each metadata slot (pending, cached, or none).
    metadata_targets: [Option<NodeId>; 2],
    map_cache: Option<Rc<MapCache>>,
    crumb_cache: RefCell<Option<Rc<ToolbarCrumbs>>>,
    issue_label_cache: RefCell<Option<(usize, SharedString)>>,
    filter_summary_cache: RefCell<Option<FilterSummaryCache>>,
    filter_bar_cache: RefCell<Option<FilterBarCache>>,
    status_cache: RefCell<Option<Rc<StatusTexts>>>,
    status_line_cache: RefCell<StatusLineCache>,
    selection_cache: RefCell<Option<SelectionText>>,
    details_text_cache: RefCell<Option<Rc<DetailsText>>>,
    row_aria_cache: RefCell<Option<RowAriaCache>>,
    levels_cache: RefCell<(u8, SharedString)>,
    issues_title_cache: RefCell<Option<(usize, bool, SharedString)>>,
}

/// Selection-independent map data built once per layout key and level count.
struct MapBase {
    /// `AppModel::map_version` of the map this was derived from.
    version: u64,
    paints: Vec<TilePaint>,
    /// Label candidates ordered without selection priority.
    labels: Vec<LabelCandidate>,
    aria_label: SharedString,
    other_pattern: gpui::Background,
}

/// Selection-dependent overlay over a shared [`MapBase`].
struct MapCache {
    base: Rc<MapBase>,
    selected: Option<NodeId>,
    selected_index: Option<usize>,
    labels: Vec<LabelSpec>,
}

impl MapCache {
    fn new(base: Rc<MapBase>, selected: Option<NodeId>) -> Self {
        let selected_index = selected_paint_index(&base.paints, selected);
        let labels = select_map_labels(&base.labels, selected);
        Self {
            base,
            selected,
            selected_index,
            labels,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct TilePaint {
    category: u32,
    /// Extension key, zero for folders and files without one.
    extension: u64,
    id: TileId,
    rect: Rect,
    fill: Hsla,
    selected_fill: Hsla,
    border: Hsla,
    border_width: f32,
    /// Whether the tile is painted when not selected (tiny slivers are skipped).
    paint_visible: bool,
}

#[derive(Clone, Debug, PartialEq)]
struct LabelSpec {
    centered: bool,
    second_line: Option<SharedString>,
    rect: Rect,
    text: SharedString,
    font_px: f32,
    line_px: f32,
    color: u32,
    weight: FontWeight,
}

/// Selection-independent tile label inputs, computed once per layout.
#[derive(Clone, Debug, PartialEq)]
struct LabelCandidate {
    id: TileId,
    centered: bool,
    second_line: Option<SharedString>,
    rect: Rect,
    text: SharedString,
    font_px: f32,
    line_px: f32,
    color: u32,
    weight: FontWeight,
    selected_color: u32,
    selected_weight: FontWeight,
    area: f32,
    depth: u8,
}

struct FieldSpec {
    id: &'static str,
    label: &'static str,
    placeholder: &'static str,
    value: SharedString,
    focus: Focus,
    focused: bool,
    /// Fixed width for filter fields; `None` lets the source field flex.
    width: Option<f32>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ButtonKind {
    Outline,
    Drive,
    Primary,
    Secondary,
    Ghost,
    GhostSmall,
}

#[derive(Clone, Copy)]
struct ButtonState {
    kind: ButtonKind,
    enabled: bool,
    active: bool,
}

impl ButtonState {
    const fn new(kind: ButtonKind) -> Self {
        Self {
            kind,
            enabled: true,
            active: false,
        }
    }

    const fn enabled(mut self, enabled: bool) -> Self {
        self.enabled = enabled;
        self
    }

    const fn active(mut self, active: bool) -> Self {
        self.active = active;
        self
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ListEmptyKind {
    Scanning,
    NoMatches,
    NoEntries,
    EmptyFolder,
}

use crate::analysis::kinds::{FILE_KINDS, TileKind};

impl AppView {
    fn new(
        path: PathBuf,
        workers: usize,
        (settings, store): (Settings, Option<PathBuf>),
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        crate::windows::hurry_this_thread();
        let mut model = AppModel::with_source(path.display().to_string(), workers);
        model.build_in_background();
        model.set_view_mode(settings.view);
        model.set_map_levels(settings.levels);
        model.set_by_allocation(settings.by_allocation);
        model.set_row_order(settings.order);
        if model.details_open() != settings.details_open {
            model.toggle_details();
        }
        set_palette(&settings.colors);
        let profile = (!path.as_os_str().is_empty())
            .then(|| std::env::var("DISK_GUI_PROFILE").ok())
            .flatten()
            .filter(|v| matches!(v.as_str(), "mft" | "win32"));
        let mut finished = false;
        let focus_handle = cx.focus_handle();
        let mut last_ram = std::time::Instant::now();
        let mut last_save = std::time::Instant::now();
        cx.spawn(async move |entity, cx| {
            if let Some(mode) = &profile {
                cx.background_executor()
                    .timer(Duration::from_millis(650))
                    .await;
                if !matches!(
                    entity.update(cx, |view, cx| {
                        let started = if mode == "mft" {
                            view.model.start_mft()
                        } else {
                            view.model.start_scan()
                        };
                        if !started {
                            eprintln!("GUI scan unavailable");
                            cx.quit();
                        }
                        cx.notify();
                        started
                    }),
                    Ok(true)
                ) {
                    return;
                }
            }
            loop {
                let interval = match entity.update(cx, |view, _cx| {
                    if !view.model.is_scanning() {
                        if view.working() || view.model.building() {
                            POLL_ACTIVE
                        } else {
                            POLL_IDLE
                        }
                    } else if view.first_paint.get().is_none() {
                        Duration::from_millis(16)
                    } else {
                        POLL_ACTIVE
                    }
                }) {
                    Ok(interval) => interval,
                    Err(_) => break,
                };
                cx.background_executor().timer(interval).await;
                let updated = entity.update(cx, |view, cx| {
                    let changed = view.model.poll();
                    if view.expire_notice() {
                        cx.notify();
                    }
                    if last_save.elapsed() >= SAVE_INTERVAL {
                        last_save = std::time::Instant::now();
                        view.save_settings(cx);
                    }
                    if !view.model.is_scanning() {
                        view.record_scan();
                    }
                    if profile.is_some() && !view.model.is_scanning() {
                        if finished
                            && let Some(metrics) = view.model.gui_metrics(view.first_paint.get())
                        {
                            println!("{metrics}");
                            cx.quit();
                        }
                        finished = true;
                    }
                    let sample = view.model.ram.is_some() && last_ram.elapsed() >= POLL_IDLE;
                    if sample {
                        last_ram = std::time::Instant::now();
                        let (cached, metadata) = view.metadata.memory();
                        let map = view.map_cache.as_ref().map_or(0, |m| {
                            m.base.paints.capacity() * size_of::<TilePaint>()
                                + m.base.labels.capacity() * size_of::<LabelCandidate>()
                                + m.labels.capacity() * size_of::<LabelSpec>()
                        });
                        view.model.log_view(crate::ram::View {
                            cached,
                            metadata,
                            map,
                            ..Default::default()
                        });
                    }
                    if sample || changed || view.model.is_scanning() || view.working() {
                        cx.notify();
                    }
                });
                if updated.is_err() {
                    break;
                }
            }
        })
        .detach();
        let view = Self {
            saved: settings.clone(),
            settings,
            store,
            elevated: crate::mft::is_elevated(),
            branches: Default::default(),
            tree_scroll: UniformListScrollHandle::default(),
            tree_folder: None,
            tree_generation: None,
            drag: None,
            menu: None,
            targets: Vec::new(),
            dialog: None,
            export: None,
            notice: None,
            notice_since: None,
            structure: 0,
            recorded: None,
            spotlight: None,
            report: None,
            baseline: None,
            alternate_baseline: None,
            deep_changes: false,
            awaiting_view: false,
            first_paint: Rc::new(Cell::new(None)),
            paint_generation: None,
            model,
            focus_handle,
            drives: local_drives().into_iter().map(DriveButton::new).collect(),
            list_scroll: UniformListScrollHandle::default(),
            list_folder: None,
            issues_scroll: UniformListScrollHandle::default(),
            map_bounds: Rc::new(Cell::new(Bounds::default())),
            hover_tile: None,
            hover_anchor: (0., 0.),
            hover_delay: None,
            hover_ready: false,
            hover_row: None,
            metadata: Default::default(),
            requests: [None, None],
            metadata_targets: [None, None],
            map_cache: None,
            crumb_cache: RefCell::new(None),
            issue_label_cache: RefCell::new(None),
            filter_summary_cache: RefCell::new(None),
            filter_bar_cache: RefCell::new(None),
            status_cache: RefCell::new(None),
            status_line_cache: RefCell::new(StatusLineCache::default()),
            selection_cache: RefCell::new(None),
            details_text_cache: RefCell::new(None),
            row_aria_cache: RefCell::new(None),
            levels_cache: RefCell::new((0, SharedString::default())),
            issues_title_cache: RefCell::new(None),
        };
        let roots: Vec<_> = view.drives.iter().map(|d| d.name.clone()).collect();
        for (index, root) in roots.into_iter().enumerate() {
            let job = cx
                .background_executor()
                .spawn(async move { drive_usage(&root) });
            cx.spawn(async move |entity, cx| {
                let usage = job.await;
                let _ = entity.update(cx, |v, cx| {
                    v.drives[index].usage = usage;
                    if v.model.scan_generation().is_none() {
                        cx.notify();
                    }
                });
            })
            .detach();
        }
        window.focus(&view.focus_handle, cx);
        let entity = cx.weak_entity();
        window.on_window_should_close(cx, move |window, cx| {
            let _ = entity.update(cx, |view, _| view.save_on_close(window));
            true
        });
        view
    }

    /// Shows a large list or map as soon as it is ready. The regular polling
    /// would leave the previous one on screen for too long.
    fn await_view(&mut self, cx: &mut Context<Self>) {
        if self.awaiting_view || !self.model.building() {
            return;
        }
        self.awaiting_view = true;
        cx.spawn(async move |entity, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(4))
                    .await;
                let waiting = entity.update(cx, |view, cx| {
                    if view.model.poll() {
                        cx.notify();
                    }
                    view.awaiting_view = view.model.building();
                    view.awaiting_view
                });
                if !matches!(waiting, Ok(true)) {
                    break;
                }
            }
        })
        .detach();
    }

    /// Whether background work needs its progress redrawn.
    fn working(&self) -> bool {
        self.export.is_some()
            || self.model.refreshing().is_some()
            || self.report.as_ref().is_some_and(reports::Panel::searching)
    }

    /// Hides a confirmation after a few seconds. Errors stay until closed.
    fn expire_notice(&mut self) -> bool {
        if self.notice.is_none() {
            self.notice_since = None;
            return false;
        }
        let since = *self
            .notice_since
            .get_or_insert_with(std::time::Instant::now);
        if since.elapsed() < NOTICE_TIME {
            return false;
        }
        self.notice = None;
        true
    }

    /// Copies choices owned by the model into the settings.
    fn current_settings(&self) -> Settings {
        Settings {
            details_open: self.model.details_open(),
            view: self.model.view_mode(),
            levels: self.model.map_levels(),
            by_allocation: self.model.by_allocation(),
            order: self.model.row_order(),
            ..self.settings.clone()
        }
    }

    /// Writes changed settings in the background, at most every few seconds.
    fn save_settings(&mut self, cx: &mut Context<Self>) {
        let Some(store) = self.store.clone() else {
            return;
        };
        let current = self.current_settings();
        if current == self.saved || self.drag.is_some() {
            return;
        }
        self.saved = current.clone();
        cx.background_executor()
            .spawn(async move {
                if let Err(error) = current.save(&store) {
                    eprintln!("settings: {error}");
                }
            })
            .detach();
    }

    fn save_on_close(&mut self, window: &Window) {
        let Some(store) = &self.store else {
            return;
        };
        let mut current = self.current_settings();
        let (maximized, bounds) = match window.window_bounds() {
            WindowBounds::Windowed(bounds) => (false, bounds),
            WindowBounds::Maximized(bounds) | WindowBounds::Fullscreen(bounds) => (true, bounds),
        };
        current.maximized = maximized;
        current.window = Some([
            bounds.origin.x.into(),
            bounds.origin.y.into(),
            bounds.size.width.into(),
            bounds.size.height.into(),
        ]);
        if let Err(error) = current.save(store) {
            eprintln!("settings: {error}");
        }
    }

    /// Adds a finished scan to the history once.
    fn record_scan(&mut self) {
        let generation = self.model.scan_generation();
        if generation.is_none() || self.recorded == generation {
            return;
        }
        self.recorded = generation;
        if let Some(record) = self.model.finished_record() {
            self.settings.record(record);
        }
    }

    /// Drops cached views of entries that were removed or replaced.
    fn follow_structure(&mut self) {
        if self.structure == self.model.structure() {
            return;
        }
        self.structure = self.model.structure();
        self.metadata.generation = None;
        self.tree_folder = None;
        self.prune_report();
    }

    /// Selects an entry found in a report and shows it in the list.
    fn show_entry(&mut self, id: NodeId) {
        if !self.model.go_to(id) {
            return;
        }
        if !self.model.view_mode().shows_list() {
            self.model.set_view_mode(ViewMode::Split);
        }
        self.list_folder = self.model.folder();
        self.scroll_list_to_selected();
    }

    fn scroll_list_to_selected(&self) {
        if let Some(index) = self.model.selection_row_index() {
            self.list_scroll
                .scroll_to_item(index, ScrollStrategy::Nearest);
        }
    }

    /// Shortcuts that work in every view. Returns whether one was handled.
    fn global_key(&mut self, event: &KeyDownEvent, cx: &mut Context<Self>) -> bool {
        let keystroke = &event.keystroke;
        let key = keystroke.key.as_str();
        let m = &keystroke.modifiers;
        if self.menu.is_some() || self.dialog.is_some() {
            // Only Escape reaches an open menu or dialog, so typing cannot
            // confirm anything by accident.
            if key == "escape" {
                self.close_overlay();
                cx.notify();
            }
            return true;
        }
        let control = m.control && !m.alt;
        let command = match key {
            "1" if control => Command::View(ViewMode::List),
            "2" if control => Command::View(ViewMode::Split),
            "3" if control => Command::View(ViewMode::Map),
            "b" if control => Command::Toggle(Toggle::Tree),
            "p" if control => Command::Toggle(Toggle::Details),
            "e" if control && self.report.is_none() => Command::Show,
            "f5" if control => Command::Rescan,
            "f5" => {
                if let Some(folder) = self.model.folder() {
                    self.model.refresh_branch(folder);
                    cx.notify();
                }
                return true;
            }
            "f1" => Command::Shortcuts,
            "enter" if m.alt && self.report.is_none() => Command::Properties,
            _ => return false,
        };
        self.run(command, cx);
        true
    }

    fn on_key_down(&mut self, event: &KeyDownEvent, cx: &mut Context<Self>) {
        let keystroke = &event.keystroke;
        let key = keystroke.key.as_str();
        let modifiers = &keystroke.modifiers;
        if self.global_key(event, cx) {
            return;
        }
        if modifiers.control && !modifiers.alt && key == "j" {
            self.find_identical(1 << 20, cx);
            return;
        }
        if modifiers.control && !modifiers.alt && key == "g" {
            self.toggle_delta(cx);
            return;
        }
        if modifiers.control && !modifiers.alt && key == "i" {
            self.toggle_report(cx);
            return;
        }
        if self.report.is_some() {
            if modifiers.control && key == "f" {
                self.report = None;
                self.model.set_focus(Focus::FilterName);
                cx.notify();
                return;
            }
            match key {
                "escape" => {
                    self.report = None;
                    cx.notify();
                }
                "a" if modifiers.control => self.pick_report_files(true, cx),
                "c" if modifiers.control => self.copy_report(cx),
                "delete" => self.recycle_from_report(cx),
                "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" => {
                    self.report_page((key.as_bytes()[0] - b'1') as usize, cx)
                }
                _ => {}
            }
            return;
        }
        if modifiers.control && !modifiers.alt && key == "d" {
            self.toggle_pin(cx);
            return;
        }
        if modifiers.alt
            && !modifiers.control
            && matches!(key, "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9")
        {
            self.open_favorite((key.as_bytes()[0] - b'1') as usize, cx);
            return;
        }
        if modifiers.control && !modifiers.alt && key == "v" {
            if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
                let value = text.lines().next().unwrap_or("").trim();
                use crate::app::FilterField;
                match self.model.focus() {
                    Focus::FilterName => self.model.set_filter_field(FilterField::Name, value),
                    Focus::FilterExtension => {
                        self.model.set_filter_field(FilterField::Extension, value)
                    }
                    Focus::FilterMinimum => {
                        self.model.set_filter_field(FilterField::Minimum, value)
                    }
                    Focus::Source => self.model.set_source_input(value.trim_matches('"')),
                    _ => return,
                }
                cx.notify();
            }
            return;
        }
        if modifiers.control && !modifiers.alt && key == "f" {
            self.model.set_focus(Focus::FilterName);
            cx.notify();
            return;
        }
        if modifiers.control && key == "enter" && self.filters_visible() {
            self.search_files(cx);
            return;
        }
        if self.model.focus() == Focus::Results {
            let moved = match key {
                "c" if modifiers.control => {
                    self.run(Command::CopyPath, cx);
                    return;
                }
                "a" if modifiers.control => self.model.mark_all(),
                "delete" => {
                    self.run(Command::Recycle, cx);
                    return;
                }
                "backspace" => {
                    self.model.go_up();
                    cx.notify();
                    return;
                }
                "escape" => self.model.clear_marks() || self.spotlight.take().is_some(),
                "home" => self.model.move_selection(isize::MIN, modifiers.shift),
                "end" => self.model.move_selection(isize::MAX, modifiers.shift),
                "pageup" => self.model.move_selection(-PAGE_ROWS, modifiers.shift),
                "pagedown" => self.model.move_selection(PAGE_ROWS, modifiers.shift),
                "up" if !modifiers.alt => self.model.move_selection(-1, modifiers.shift),
                "down" if !modifiers.alt => self.model.move_selection(1, modifiers.shift),
                _ => false,
            };
            if moved {
                if key != "a" && key != "escape" {
                    self.scroll_list_to_selected();
                }
                cx.notify();
                return;
            }
        }
        if self.model.view_mode().shows_map() && modifiers.control && !modifiers.alt {
            let levels = self.model.map_levels();
            let next = match key {
                "+" | "=" | "add" => Some(levels + 1),
                "-" | "subtract" => Some(levels - 1),
                _ => None,
            };
            if let Some(next) = next {
                self.model.set_map_levels(next);
                cx.notify();
                return;
            }
        }
        let mut changed = false;
        match key {
            "tab" => {
                let before = self.model.focus();
                if modifiers.shift {
                    self.model.focus_prev();
                } else {
                    self.model.focus_next();
                }
                changed = self.model.focus() != before;
            }
            "enter" => {
                changed = self.model.enter_or_open();
            }
            "backspace" => {
                changed = self.model.backspace();
            }
            "escape" => {
                changed = self.model.escape();
            }
            "up" if modifiers.alt => {
                changed = self.model.alt_up();
            }
            "left" if modifiers.alt => {
                changed = self.model.alt_left();
            }
            "right" if modifiers.alt => {
                changed = self.model.alt_right();
            }
            _ => {
                if let Some(text) = &keystroke.key_char
                    && (event.prefer_character_input || (!modifiers.control && !modifiers.alt))
                {
                    for ch in text.chars() {
                        if self.model.type_char(ch) {
                            changed = true;
                        }
                    }
                }
            }
        }
        if changed {
            cx.notify();
        }
    }

    fn source_visible(&self) -> bool {
        self.model.scan_generation().is_none() || self.model.focus() == Focus::Source
    }

    fn filters_visible(&self) -> bool {
        matches!(
            self.model.focus(),
            Focus::FilterName | Focus::FilterExtension | Focus::FilterMinimum
        ) || self.model.filter_active()
            || self.model.filter_error().is_some()
    }

    fn toolbar_crumbs(&self, breadcrumb: &Rc<Vec<Crumb>>) -> Rc<ToolbarCrumbs> {
        {
            let cache = self.crumb_cache.borrow();
            if let Some(cached) = cache.as_ref()
                && cached.matches(breadcrumb)
            {
                return Rc::clone(cached);
            }
        }
        let built = Rc::new(ToolbarCrumbs::build(&self.model, Rc::clone(breadcrumb)));
        *self.crumb_cache.borrow_mut() = Some(Rc::clone(&built));
        built
    }

    fn issue_button_label(&self, count: usize) -> SharedString {
        {
            let cache = self.issue_label_cache.borrow();
            if let Some((cached, text)) = cache.as_ref()
                && *cached == count
            {
                return text.clone();
            }
        }
        let text = SharedString::from(format!("Pominięcia ({count})"));
        *self.issue_label_cache.borrow_mut() = Some((count, text.clone()));
        text
    }

    fn issue_title(&self, count: usize, focused: bool) -> SharedString {
        {
            let cache = self.issues_title_cache.borrow();
            if let Some((cached_count, cached_focused, text)) = cache.as_ref()
                && *cached_count == count
                && *cached_focused == focused
            {
                return text.clone();
            }
        }
        let text = SharedString::from(format!(
            "{}Pominięcia ({count})",
            if focused { "▸ " } else { "" }
        ));
        *self.issues_title_cache.borrow_mut() = Some((count, focused, text.clone()));
        text
    }

    fn filter_summary_text(&self, view: &Arc<FilterView>, active: bool) -> SharedString {
        {
            let cache = self.filter_summary_cache.borrow();
            if let Some(cached) = cache.as_ref()
                && cached.active == active
                && Arc::ptr_eq(&cached.view, view)
            {
                return cached.text.clone();
            }
        }
        let text = SharedString::from(self.model.filter_summary());
        *self.filter_summary_cache.borrow_mut() = Some(FilterSummaryCache {
            view: Arc::clone(view),
            active,
            text: text.clone(),
        });
        text
    }

    fn filter_bar_line(
        &self,
        summary: &SharedString,
        error: Option<&str>,
        active: bool,
        matched_empty: bool,
        unresolved_empty: bool,
    ) -> (SharedString, bool) {
        {
            let cache = self.filter_bar_cache.borrow();
            if let Some(cached) = cache.as_ref()
                && cached.summary == *summary
                && cached.error.as_deref() == error
                && cached.active == active
                && cached.matched_empty == matched_empty
                && cached.unresolved_empty == unresolved_empty
            {
                return (cached.text.clone(), cached.is_error);
            }
        }
        let (text, is_error) = filter_bar_text(
            summary.as_ref(),
            error,
            active,
            matched_empty,
            unresolved_empty,
        );
        let text = SharedString::from(text);
        *self.filter_bar_cache.borrow_mut() = Some(FilterBarCache {
            summary: summary.clone(),
            error: error.map(str::to_string),
            active,
            matched_empty,
            unresolved_empty,
            text: text.clone(),
            is_error,
        });
        (text, is_error)
    }

    fn status_texts(&self) -> Rc<StatusTexts> {
        let view = self.model.status_view();
        {
            let cache = self.status_cache.borrow();
            if let Some(cached) = cache.as_ref()
                && Rc::ptr_eq(&cached.view, &view)
            {
                return Rc::clone(cached);
            }
        }
        let built = Rc::new(StatusTexts::build(view));
        *self.status_cache.borrow_mut() = Some(Rc::clone(&built));
        built
    }

    fn status_line_texts(
        &self,
        texts: &StatusTexts,
        elapsed: Option<String>,
    ) -> (Option<SharedString>, SharedString) {
        let mut cache = self.status_line_cache.borrow_mut();
        if cache.elapsed != elapsed {
            cache.label = match &elapsed {
                Some(text) => SharedString::from(elapsed_label(text)),
                None => SharedString::default(),
            };
            cache.elapsed = elapsed;
            cache.aria_valid = false;
        }
        let same_status = cache
            .aria_status
            .as_ref()
            .is_some_and(|status| Rc::ptr_eq(status, &texts.view));
        if !cache.aria_valid || !same_status {
            cache.aria = match &cache.elapsed {
                Some(text) => {
                    SharedString::from(format!("{}, czas {text}", texts.view.phase_label))
                }
                None => texts.phase_label.clone(),
            };
            cache.aria_status = Some(Rc::clone(&texts.view));
            cache.aria_valid = true;
        }
        let label = cache.elapsed.as_ref().map(|_| cache.label.clone());
        (label, cache.aria.clone())
    }

    fn selection_texts(&self, details: &Details) -> (SharedString, SharedString) {
        let key = SelectionKey {
            generation: self.model.scan_generation(),
            folder: self.model.folder(),
            subject: details.subject,
            size: details.size,
            share: details.share,
        };
        {
            let cache = self.selection_cache.borrow();
            if let Some(cached) = cache.as_ref()
                && cached.key == key
            {
                return (cached.path.clone(), cached.info.clone());
            }
        }
        let built = SelectionText::build(details, key);
        let result = (built.path.clone(), built.info.clone());
        *self.selection_cache.borrow_mut() = Some(built);
        result
    }

    fn details_text(&self, details: &Details) -> Rc<DetailsText> {
        let generation = self.model.scan_generation();
        let folder = self.model.folder();
        {
            let cache = self.details_text_cache.borrow();
            if let Some(cached) = cache.as_ref()
                && cached.matches(generation, folder, details)
            {
                return Rc::clone(cached);
            }
        }
        let built = Rc::new(DetailsText::build(&self.model, generation, folder, details));
        *self.details_text_cache.borrow_mut() = Some(Rc::clone(&built));
        built
    }

    fn levels_label(&self, levels: u8) -> SharedString {
        {
            let cache = self.levels_cache.borrow();
            if cache.0 == levels {
                return cache.1.clone();
            }
        }
        let text = SharedString::from(levels_text(levels));
        *self.levels_cache.borrow_mut() = (levels, text.clone());
        text
    }

    fn render_top_bar(&self, cx: &mut Context<Self>) -> AnyElement {
        let status = self.model.status_view();
        let source_value = SharedString::new(self.model.source_input());
        let source_focused = self.model.focus() == Focus::Source;
        let scanning = self.model.is_scanning();
        let has_generation = self.model.scan_generation().is_some();
        let scan_label = scan_button_label(status.has_result, has_generation, scanning);
        let all_active = self.model.is_all_drives();

        let mut bar = div()
            .flex()
            .flex_none()
            .items_center()
            .w_full()
            .h(px(TOP_BAR_HEIGHT))
            .px(px(8.))
            .gap(px(8.))
            .bg(color(PANEL))
            .border_b_1()
            .border_color(color(LINE))
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_w(px(200.))
                    .max_w(px(460.))
                    .child(text_field(
                        cx,
                        FieldSpec {
                            id: "source-input",
                            label: "Źródło",
                            placeholder: "Wpisz ścieżkę folderu lub dysku…",
                            value: source_value.clone(),
                            focus: Focus::Source,
                            focused: source_focused,
                            width: None,
                        },
                    )),
            );

        for (index, drive) in self.drives.iter().enumerate() {
            let active = source_value.as_ref() == drive.name;
            let label = drive.label.clone();
            let aria = drive.aria.clone();
            let target = drive.label.clone();
            bar = bar.child(action_button(
                cx,
                ("drive", index),
                label,
                aria,
                ButtonState::new(ButtonKind::Drive).active(active),
                move |model| model.set_source_input(target.as_ref()),
            ));
        }

        bar = bar
            .child(action_button(
                cx,
                "all-drives",
                "Wszystkie dyski",
                "Skanuj wszystkie lokalne dyski",
                ButtonState::new(ButtonKind::Outline).active(all_active),
                |model| {
                    model.start_all_drives();
                },
            ))
            .child(action_button(
                cx,
                "btn-scan",
                scan_label,
                scan_label,
                ButtonState::new(ButtonKind::Primary).enabled(status.can_start),
                |model| {
                    if model.is_scanning() {
                        return;
                    }
                    if model.is_all_drives() && model.source_input().trim().is_empty() {
                        model.rescan();
                    } else {
                        model.start_scan();
                    }
                },
            ));
        if !scanning
            && crate::scan::volume_root(std::path::Path::new(source_value.trim())).is_some()
        {
            bar = bar.child(action_button(
                cx,
                "btn-mft",
                "Skan MFT",
                "Skanuj tablicę MFT całego dysku NTFS jako administrator",
                ButtonState::new(ButtonKind::Outline),
                |model| {
                    model.start_mft();
                },
            ));
        }
        if status.can_cancel {
            bar = bar.child(action_button(
                cx,
                "btn-cancel",
                "Anuluj",
                "Anuluj skanowanie",
                ButtonState::new(ButtonKind::Secondary),
                |model| model.cancel_scan(),
            ));
        }
        bar.into_any_element()
    }

    fn toggle_pin(&mut self, cx: &mut Context<Self>) {
        if let Some(path) = self.model.folder().and_then(|id| self.model.path_of(id)) {
            self.settings.toggle_favorite(&path.display().to_string());
            cx.notify();
        }
    }

    fn render_toolbar(&self, cx: &mut Context<Self>) -> AnyElement {
        let crumbs = self.model.breadcrumb();
        let toolbar_crumbs = self.toolbar_crumbs(&crumbs);
        let can_back = self.model.can_go_back();
        let can_forward = self.model.can_go_forward();
        let can_up = crumbs.len() > 1;
        let view_mode = self.model.view_mode();
        let source_visible = self.source_visible();
        let issues_open = self.model.issues_open();
        let issue_count = self.model.issue_count();

        let separator = || div().flex_none().w(px(1.)).h(px(18.)).bg(color(LINE));

        let segments = div()
            .flex()
            .flex_none()
            .items_center()
            .p(px(1.))
            .gap(px(2.))
            .border_1()
            .border_color(color(LINE_STRONG))
            .rounded(px(5.))
            .child(segment_button(
                cx,
                "btn-view-list",
                "Lista",
                "Widok listy (Ctrl+1)",
                self.report.is_none() && view_mode == ViewMode::List,
                |model| model.set_view_mode(ViewMode::List),
            ))
            .child(segment_button(
                cx,
                "btn-view-split",
                "Obie",
                "Lista i mapa razem (Ctrl+2)",
                self.report.is_none() && view_mode == ViewMode::Split,
                |model| model.set_view_mode(ViewMode::Split),
            ))
            .child(segment_button(
                cx,
                "btn-view-map",
                "Mapa",
                "Widok mapy (Ctrl+3)",
                self.report.is_none() && view_mode == ViewMode::Map,
                |model| model.set_view_mode(ViewMode::Map),
            ))
            .when(
                !self.model.is_scanning() && self.model.folder().is_some(),
                |bar| {
                    bar.child(self.report_toggle(cx))
                        .child(self.delta_toggle(cx))
                },
            );

        let mut crumbs_bar = div()
            .flex()
            .items_center()
            .gap(px(2.))
            .flex_1()
            .min_w_0()
            .overflow_hidden();
        if crumbs.is_empty() {
            if let Some(path_text) = &toolbar_crumbs.path_text {
                crumbs_bar = crumbs_bar.child(
                    div()
                        .min_w_0()
                        .truncate()
                        .font_family(MONO)
                        .text_size(px(12.))
                        .text_color(color(INK_MUTED))
                        .child(path_text.clone()),
                );
            }
        } else {
            let last = toolbar_crumbs.crumbs.len() - 1;
            for (index, crumb) in toolbar_crumbs.crumbs.iter().enumerate() {
                if index > 0 {
                    crumbs_bar = crumbs_bar.child(
                        div()
                            .flex_none()
                            .px(px(2.))
                            .text_size(px(12.))
                            .text_color(color(INK_DIM))
                            .child("›"),
                    );
                }
                if index == last {
                    crumbs_bar = crumbs_bar.child(
                        div()
                            .flex()
                            .items_center()
                            .min_w_0()
                            .h(px(22.))
                            .px(px(4.))
                            .text_size(px(12.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(color(INK))
                            .child(div().min_w_0().truncate().child(crumb.label.clone())),
                    );
                } else {
                    let id = crumb.id;
                    crumbs_bar = crumbs_bar.child(
                        div()
                            .id(("crumb", index))
                            .role(Role::Button)
                            .aria_label(crumb.aria.clone())
                            .flex()
                            .flex_none()
                            .items_center()
                            .h(px(22.))
                            .px(px(4.))
                            .rounded(px(4.))
                            .text_size(px(12.5))
                            .text_color(color(INK_MUTED))
                            .cursor_pointer()
                            .hover(|style| style.text_color(color(LINK)).bg(color(HOVER)))
                            .child(crumb.label.clone())
                            .on_click(cx.listener(move |view, _, _, cx| {
                                view.model.open_folder(id);
                                cx.notify();
                            })),
                    );
                }
            }
        }

        let mut bar = div()
            .flex()
            .flex_none()
            .items_center()
            .w_full()
            .h(px(TOOLBAR_HEIGHT))
            .px(px(8.))
            .gap(px(6.))
            .bg(color(PANEL))
            .border_b_1()
            .border_color(color(LINE))
            .child(
                action_button(
                    cx,
                    "btn-tree",
                    "Drzewo",
                    "Panel drzewa folderów (Ctrl+B)",
                    ButtonState::new(ButtonKind::Ghost).active(self.settings.tree_open),
                    |_| {},
                )
                .on_click(cx.listener(|v, _, _, cx| v.run(Command::Toggle(Toggle::Tree), cx))),
            )
            .child(action_button(
                cx,
                "btn-back",
                "←",
                "Wstecz (Alt+Strzałka w lewo)",
                ButtonState::new(ButtonKind::Ghost).enabled(can_back),
                |model| {
                    model.history_back();
                },
            ))
            .child(action_button(
                cx,
                "btn-forward",
                "→",
                "Dalej (Alt+Strzałka w prawo)",
                ButtonState::new(ButtonKind::Ghost).enabled(can_forward),
                |model| {
                    model.history_forward();
                },
            ))
            .child(action_button(
                cx,
                "btn-up",
                "↑",
                "Przejdź do folderu nadrzędnego (Alt+Strzałka w górę)",
                ButtonState::new(ButtonKind::Ghost).enabled(can_up),
                |model| {
                    model.go_up();
                },
            ))
            .child(action_button(
                cx,
                "btn-source",
                "Dyski",
                "Wybierz dysk lub folder",
                ButtonState::new(ButtonKind::Ghost).active(source_visible),
                |model| {
                    model.set_focus(if model.focus() == Focus::Source {
                        Focus::Results
                    } else {
                        Focus::Source
                    })
                },
            ))
            .child(
                crumbs_bar
                    .bg(color(SURFACE))
                    .h(px(26.))
                    .px(px(4.))
                    .border_1()
                    .border_color(color(LINE_STRONG)),
            )
            .when(!crumbs.is_empty() && !self.model.is_scanning(), |bar| {
                let active = self.settings.is_favorite(&self.model.path_text());
                bar.child(
                    div()
                        .id("toggle-pin")
                        .role(Role::Button)
                        .aria_label("Ulubiony folder (Ctrl+D)")
                        .tooltip(panels::tip("Ulubiony folder (Ctrl+D)"))
                        .cursor_pointer()
                        .px(px(5.))
                        .text_size(px(18.))
                        .text_color(color(if active { WARNING } else { INK_DIM }))
                        .hover(|s| s.bg(color(HOVER)))
                        .child(if active { "★" } else { "☆" })
                        .on_click(cx.listener(|v, _, _, cx| v.toggle_pin(cx))),
                )
            })
            .when(!source_visible, |bar| {
                if self.model.is_scanning() {
                    bar.child(action_button(
                        cx,
                        "cancel-active",
                        "Anuluj",
                        "Anuluj skanowanie",
                        ButtonState::new(ButtonKind::Secondary),
                        |model| model.cancel_scan(),
                    ))
                } else {
                    bar.child(action_button(
                        cx,
                        "refresh-current",
                        "Odśwież",
                        "Odśwież bieżący folder (F5). Ctrl+F5 skanuje wszystko",
                        ButtonState::new(ButtonKind::Ghost)
                            .enabled(self.model.refreshing().is_none()),
                        |model| match model.folder() {
                            Some(folder) => {
                                model.refresh_branch(folder);
                            }
                            None => {
                                model.rescan();
                            }
                        },
                    ))
                }
            })
            .child(action_button(
                cx,
                "btn-filter",
                "Filtr",
                "Pokaż pola filtrów",
                ButtonState::new(ButtonKind::Ghost).active(self.filters_visible()),
                |model| {
                    model.set_focus(
                        if matches!(
                            model.focus(),
                            Focus::FilterName | Focus::FilterExtension | Focus::FilterMinimum
                        ) {
                            Focus::Results
                        } else {
                            Focus::FilterName
                        },
                    )
                },
            ))
            .child(separator())
            .child(segments);
        if issue_count > 0 {
            let label = self.issue_button_label(issue_count);
            bar = bar.child(
                action_button(
                    cx,
                    "btn-toggle-issues",
                    label,
                    if issues_open {
                        "Ukryj listę pominięć"
                    } else {
                        "Pokaż listę pominięć"
                    },
                    ButtonState::new(ButtonKind::Ghost).active(issues_open),
                    |model| model.toggle_issues(),
                )
                .text_color(color(WARNING)),
            );
        }
        bar.child(
            menu_button("btn-menu", "⋯", "Eksport, ustawienia i narzędzia")
                .text_size(px(16.))
                .on_click(cx.listener(|v, event: &ClickEvent, _, cx| {
                    v.open_main_menu(event.position(), cx);
                })),
        )
        .into_any_element()
    }

    fn render_filter_bar(&self, cx: &mut Context<Self>) -> AnyElement {
        let draft = self.model.filter_draft();
        let focus = self.model.focus();
        let filter_active = !self.model.filter().is_empty();
        let view = self.model.filter_view();
        let error = self.model.filter_error();
        let summary = self.filter_summary_text(&view, filter_active);
        let matched_empty = view.matched.is_empty();
        let unresolved_empty = view.unresolved.is_empty();
        let (status_text, is_error) = self.filter_bar_line(
            &summary,
            error,
            filter_active,
            matched_empty,
            unresolved_empty,
        );
        div()
            .flex()
            .flex_none()
            .items_center()
            .w_full()
            .h(px(FILTER_BAR_HEIGHT))
            .px(px(8.))
            .gap(px(10.))
            .overflow_hidden()
            .bg(color(PANEL))
            .border_b_1()
            .border_color(color(LINE))
            .child(text_field(
                cx,
                FieldSpec {
                    id: "filter-name",
                    label: "Nazwa",
                    placeholder: "kopia lub *.tmp",
                    value: SharedString::new(&draft.name),
                    focus: Focus::FilterName,
                    focused: focus == Focus::FilterName,
                    width: Some(170.0),
                },
            ))
            .child(text_field(
                cx,
                FieldSpec {
                    id: "filter-extension",
                    label: "Rozszerzenie",
                    placeholder: "zip, rar lub !tmp",
                    value: SharedString::new(&draft.extension),
                    focus: Focus::FilterExtension,
                    focused: focus == Focus::FilterExtension,
                    width: Some(130.0),
                },
            ))
            .child(text_field(
                cx,
                FieldSpec {
                    id: "filter-minimum",
                    label: "Rozmiar",
                    placeholder: "1 MiB..1 GiB",
                    value: SharedString::new(&draft.min_bytes),
                    focus: Focus::FilterMinimum,
                    focused: focus == Focus::FilterMinimum,
                    width: Some(145.0),
                },
            ))
            .when(
                filter_active
                    && error.is_none()
                    && !self.model.is_scanning()
                    && self.model.folder().is_some()
                    && self.report.is_none(),
                |bar| {
                    bar.child(
                        div()
                            .id("search-subtree")
                            .role(Role::Button)
                            .cursor_pointer()
                            .px(px(9.))
                            .py(px(4.))
                            .rounded(px(4.))
                            .bg(color(ROW_ACTIVE))
                            .text_color(color(LINK))
                            .hover(|s| s.bg(color(HOVER)))
                            .child("W podfolderach  Ctrl+Enter")
                            .on_click(cx.listener(|v, _, _, cx| v.search_files(cx))),
                    )
                },
            )
            .child(action_button(
                cx,
                "btn-filter-clear",
                "Wyczyść",
                "Wyczyść filtry",
                ButtonState::new(ButtonKind::GhostSmall),
                |model| model.clear_filter(),
            ))
            .child(
                menu_button("btn-filter-menu", "Zapisane ▾", "Zapisane filtry").on_click(
                    cx.listener(|v, event: &ClickEvent, _, cx| {
                        v.open_filter_menu(event.position(), cx);
                    }),
                ),
            )
            .child(
                div().flex().flex_1().min_w_0().justify_end().child(
                    div()
                        .min_w_0()
                        .truncate()
                        .text_size(px(12.))
                        .text_color(if is_error {
                            color(ERROR)
                        } else {
                            color(INK_MUTED)
                        })
                        .child(status_text),
                ),
            )
            .into_any_element()
    }

    fn render_main(
        &mut self,
        frame: panels::Frame,
        window: &Window,
        cx: &mut Context<Self>,
        details: Option<&Details>,
        can_explore: bool,
    ) -> AnyElement {
        let mut row = div()
            .flex()
            .flex_row()
            .flex_none()
            .w_full()
            .h(px(frame.height))
            .overflow_hidden();
        if frame.tree > 0. {
            row = row
                .child(self.render_tree(frame.tree, cx))
                .child(self.divider(Divider::Tree, cx));
        }
        if self.report.is_some() {
            return row.child(self.render_report(cx)).into_any_element();
        }
        if self.model.scan_generation().is_none() {
            return row.child(self.start_page(cx)).into_any_element();
        }
        let mut center = div()
            .flex()
            .flex_col()
            .flex_none()
            .w(px(frame.center))
            .h_full()
            .overflow_hidden();
        let view = self.model.view_mode();
        if frame.list > 0. {
            center = center.child(self.render_list(frame.center, frame.list, cx));
        }
        if frame.list > 0. && view.shows_map() {
            center = center.child(self.divider(Divider::List, cx));
        }
        if view.shows_map() {
            center = center.child(self.render_map(frame.map, window, cx));
        }
        row = row.child(center);
        if frame.details > 0. {
            row = row
                .child(self.divider(Divider::Details, cx))
                .child(self.render_details(frame.details, cx, details, can_explore));
        }
        row.into_any_element()
    }

    fn render_list(&mut self, width: f32, height: f32, cx: &mut Context<Self>) -> AnyElement {
        let columns = visible_columns(width, self.settings.columns);
        let count = self.model.row_count();
        let results_focused = self.model.focus() == Focus::Results;
        let folder = self.model.folder();
        if self.list_folder != folder {
            self.list_folder = folder;
            self.list_scroll.scroll_to_item(0, ScrollStrategy::Top);
        }

        use crate::app::SortColumn;
        let order = self.model.row_order();
        let mut header = div()
            .flex()
            .flex_none()
            .items_center()
            .h(px(LIST_HEADER_HEIGHT))
            .px(px(8.))
            .gap(px(COLUMN_GAP))
            .border_b_1()
            .border_color(color(if results_focused { LINE_STRONG } else { LINE }))
            .bg(color(PANEL))
            .text_size(px(12.))
            .font_weight(FontWeight::MEDIUM)
            .text_color(color(INK_DIM))
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(|v, event: &MouseDownEvent, _, cx| {
                    v.open_column_menu(event.position, cx);
                }),
            );
        if columns.kind {
            header = header.child(div().flex_none().w(px(KIND_WIDTH)).child("Typ"));
        }
        for (i, (shown, label, column, width)) in [
            (true, "Nazwa", SortColumn::Name, 0.),
            (true, "Rozmiar", SortColumn::Size, SIZE_WIDTH),
            (
                columns.allocated,
                "Na dysku",
                SortColumn::Allocated,
                SIZE_WIDTH,
            ),
            (columns.share, "Udział", SortColumn::Size, SHARE_WIDTH),
            (columns.files, "Pliki", SortColumn::Files, FILES_WIDTH),
            (
                columns.modified,
                "Zmodyfikowano",
                SortColumn::Modified,
                MODIFIED_WIDTH,
            ),
        ]
        .into_iter()
        .enumerate()
        {
            if !shown {
                continue;
            }
            let active = order.column == column && label != "Udział";
            let arrow = match (active, order.ascending) {
                (false, _) => "",
                (true, true) => " ↑",
                (true, false) => " ↓",
            };
            header = header.child(
                div()
                    .id(("sort-column", i))
                    .role(Role::Button)
                    .cursor_pointer()
                    .truncate()
                    .hover(|el| el.text_color(color(INK)))
                    .when(i == 0, |el| el.flex_1().min_w_0())
                    .when(i != 0, |el| el.flex_none().w(px(width)).text_right())
                    .when(active, |el| el.text_color(color(LINK)))
                    .child(format!("{label}{arrow}"))
                    .on_click(cx.listener(move |v, _, _, cx| {
                        v.model.sort_rows(column);
                        v.list_scroll.scroll_to_item(0, ScrollStrategy::Top);
                        v.scroll_list_to_selected();
                        cx.notify();
                    })),
            );
        }
        let mut column = div()
            .flex()
            .flex_col()
            .flex_none()
            .w(px(width))
            .h(px(height))
            .min_h_0()
            .child(header);

        let mut wrapper = div()
            .id("rows-list")
            .role(Role::List)
            .aria_label("Pozycje w folderze")
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0();

        if count == 0 {
            let filter_active = self.model.filter_active();
            let coverage = self.model.coverage();
            let total_entries = self.model.filter_view().total_entries;
            let scanning = self.model.is_scanning();
            let kind = list_empty_kind(
                scanning,
                total_entries,
                filter_active,
                coverage.full,
                coverage.issue_count(),
                coverage.status,
            );
            let title = match kind {
                _ if self.model.loading_list() => "Wczytywanie listy…",
                ListEmptyKind::Scanning => "Skanowanie…",
                ListEmptyKind::NoMatches => "Brak dopasowań w odczytanych danych.",
                ListEmptyKind::NoEntries => "Brak odczytanych pozycji.",
                ListEmptyKind::EmptyFolder => "Ten folder jest pusty.",
            };
            let mut block = div()
                .flex()
                .items_center()
                .gap(px(10.))
                .p(px(12.))
                .text_color(color(INK_MUTED))
                .child(title);
            if kind == ListEmptyKind::NoMatches {
                block = block.child(action_button(
                    cx,
                    "btn-clear-filters",
                    "Wyczyść filtry",
                    "Wyczyść filtry",
                    ButtonState::new(ButtonKind::Secondary),
                    |model| model.clear_filter(),
                ));
            }
            wrapper = wrapper.child(block);
        } else {
            // A tile deep inside a folder also points at its row.
            let related = self.model.selected_branch();
            let list = uniform_list(
                "rows",
                count,
                cx.processor(move |this, range: Range<usize>, _window, cx| {
                    let selection = this.model.selection();
                    let focused = this.model.focus() == Focus::Results;
                    let highlight = match &this.spotlight {
                        Some(Spotlight::Extension(extension)) => Some(extension.as_str()),
                        _ => None,
                    };
                    let mut items = Vec::with_capacity(range.end.saturating_sub(range.start));
                    let rows = this.model.visible_rows(range.clone());
                    let mut cache = this.row_aria_cache.borrow_mut();
                    let reusable = cache
                        .as_ref()
                        .is_some_and(|cached| Rc::ptr_eq(&cached.rows, &rows));
                    if !reusable {
                        let base = rows
                            .iter()
                            .map(|row| (row.id, SharedString::from(row_aria_for_row(row, false))))
                            .collect();
                        *cache = Some(RowAriaCache {
                            rows: Rc::clone(&rows),
                            base,
                            selected: None,
                        });
                    }
                    let cache = cache.as_mut().expect("row aria cache initialized");
                    for (index, row) in range.zip(rows.iter()) {
                        let selected = selection == Some(Selection::Node(row.id));
                        let base =
                            || {
                                cache.base.get(&row.id).cloned().unwrap_or_else(|| {
                                    SharedString::from(row_aria_for_row(row, false))
                                })
                            };
                        let aria = if !selected {
                            base()
                        } else if let Some((_, text)) =
                            cache.selected.as_ref().filter(|(id, _)| *id == row.id)
                        {
                            text.clone()
                        } else {
                            let text = row_aria_selected(&base());
                            cache.selected = Some((row.id, text.clone()));
                            text
                        };
                        let look = RowLook {
                            selected,
                            marked: this.model.is_marked(row.id),
                            related: related == Some(row.id),
                            focused,
                            highlighted: highlight.is_some()
                                && row.extension.as_deref() == highlight,
                            columns,
                        };
                        items.push(row_element(cx, index, row, look, aria));
                    }
                    items
                }),
            )
            .track_scroll(&self.list_scroll)
            .flex_1()
            .min_h_0()
            .w_full();
            wrapper = wrapper.child(list);
        }
        column = column.child(wrapper);
        column.into_any_element()
    }

    fn category_strip(&self, cx: &mut Context<Self>) -> Stateful<Div> {
        let mut strip = div()
            .id("map-categories")
            .flex()
            .flex_none()
            .items_center()
            .overflow_x_scroll()
            .w_full()
            .h(px(LEGEND_HEIGHT))
            .px(px(6.))
            .gap(px(2.))
            .bg(color(SURFACE))
            .text_size(px(12.));
        let entries = std::iter::once((FOLDER_FILL, "Foldery", None))
            .chain(FILE_KINDS.map(|(kind, label)| (default_fill(kind), label, Some(kind))))
            .chain(std::iter::once((GROUP_FILL, "Pozostałe", None)));
        for (index, (key, name, kind)) in entries.enumerate() {
            if key == GROUP_FILL
                && self.spotlight != Some(Spotlight::Category(key))
                && !self.model.layout().is_some_and(|s| s.other().is_some())
            {
                continue;
            }
            let active = self.spotlight == Some(Spotlight::Category(key));
            let fill = match kind {
                Some(kind) => kind_fill(kind),
                None if key == FOLDER_FILL => kind_fill(TileKind::Folder),
                None => key,
            };
            strip = strip.child(
                div()
                    .id(("category", index))
                    .role(Role::Button)
                    .cursor_pointer()
                    .flex_none()
                    .px(px(6.))
                    .py(px(3.))
                    .rounded(px(3.))
                    .when(active, |el| {
                        el.bg(color(ROW_ACTIVE))
                            .border_b_1()
                            .border_color(color(LINK))
                    })
                    .hover(|el| el.bg(color(HOVER)))
                    .child(map_legend(fill, name))
                    .tooltip(panels::tip(if kind.is_some() {
                        "Kliknij, aby wyróżnić. Ctrl + klik pokazuje największe pliki"
                    } else {
                        "Kliknij, aby wyróżnić"
                    }))
                    .on_click(cx.listener(move |v, _, window, cx| {
                        if window.modifiers().control
                            && let Some(kind) = kind
                            && !v.model.is_scanning()
                        {
                            v.start_report(
                                Some(crate::analysis::Group::Category(kind)),
                                name.to_owned(),
                                cx,
                            );
                            return;
                        }
                        let next = Spotlight::Category(key);
                        v.spotlight = (v.spotlight.as_ref() != Some(&next)).then_some(next);
                        cx.notify();
                    })),
            );
        }
        strip
    }

    fn render_map(
        &mut self,
        (width, height): (f32, f32),
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let key = self
            .model
            .ensure_layout(width, height, window.scale_factor());
        let filter_view = self.model.filter_view();
        let header_left = self.filter_summary_text(&filter_view, self.model.filter_active());
        let levels = self.model.map_levels();
        let levels_text = self.levels_label(levels);
        let controls = div()
            .flex()
            .flex_none()
            .items_center()
            .gap(px(7.))
            .when(self.spotlight.is_some(), |bar| {
                bar.child(
                    div()
                        .id("reset-highlight")
                        .role(Role::Button)
                        .cursor_pointer()
                        .text_color(color(LINK))
                        .child(match &self.spotlight {
                            Some(Spotlight::Extension(e)) => {
                                format!("Wyróżnione .{} ×", e.to_lowercase())
                            }
                            _ => "Wyczyść wyróżnienie ×".to_owned(),
                        })
                        .on_click(cx.listener(|v, _, _, cx| {
                            v.spotlight = None;
                            cx.notify();
                        })),
                )
            })
            .child(div().w(px(1.)).h(px(16.)).bg(color(LINE_STRONG)))
            .child(action_button(
                cx,
                "map-less",
                "−",
                "Pokaż mniej poziomów (Ctrl+−)",
                ButtonState::new(ButtonKind::Outline).enabled(levels > 1),
                move |model| model.set_map_levels(levels - 1),
            ))
            .child(div().text_color(color(INK_SOFT)).child(levels_text))
            .child(action_button(
                cx,
                "map-more",
                "+",
                "Pokaż więcej poziomów (Ctrl++)",
                ButtonState::new(ButtonKind::Outline).enabled(levels < MAX_MAP_LEVELS),
                move |model| model.set_map_levels(levels + 1),
            ))
            .child(menu_button("map-menu", "Widok ▾", "Opcje mapy").on_click(
                cx.listener(|v, event: &ClickEvent, _, cx| v.open_map_menu(event.position(), cx)),
            ));
        let column = div()
            .flex()
            .flex_col()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .child(view_header(header_left, None).child(controls))
            .when(self.settings.legend_open, |el| {
                el.child(self.category_strip(cx))
            });
        let Some(key) = key else {
            return column
                .child(map_placeholder(if self.model.building() {
                    "Wczytywanie mapy…"
                } else {
                    "Brak danych do narysowania mapy."
                }))
                .into_any_element();
        };
        let Some(snapshot) = self.model.layout().filter(|snapshot| snapshot.key() == key) else {
            return column
                .child(map_placeholder("Aktualizowanie mapy…"))
                .into_any_element();
        };

        if snapshot.top_level().is_empty() {
            let message = if self.model.is_scanning() && !self.model.filter_active() {
                "Odczytywanie rozmiarów plików…"
            } else {
                empty_map_message(
                    self.model.filter_active(),
                    self.model.folder().is_some(),
                    self.model.row_count() > 0,
                )
            };
            let map = div()
                .relative()
                .flex_none()
                .w(px(width))
                .h(px(height))
                .bg(color(CANVAS))
                .overflow_hidden()
                .child(
                    div()
                        .p(px(16.))
                        .text_size(px(12.))
                        .text_color(color(INK_MUTED))
                        .child(message),
                );
            return column.child(map).into_any_element();
        }

        let selected_node = snapshot.selected().or(match self.model.selection() {
            Some(Selection::Node(id)) => Some(id),
            _ => None,
        });
        let (base, reset_hover) = match self.map_cache.as_ref() {
            Some(cache) if cache.base.version == self.model.map_version() => {
                (Rc::clone(&cache.base), false)
            }
            previous => {
                let changed = previous.is_some();
                let base = Rc::new(build_map_base(
                    &self.model,
                    snapshot,
                    self.settings.tile_counts,
                ));
                (base, changed)
            }
        };
        if reset_hover {
            self.clear_map_hover();
        }
        let cache = match self.map_cache.as_ref() {
            Some(cache) if cache.selected == selected_node && Rc::ptr_eq(&cache.base, &base) => {
                Rc::clone(cache)
            }
            _ => {
                let updated = Rc::new(MapCache::new(base, selected_node));
                self.map_cache = Some(Rc::clone(&updated));
                updated
            }
        };

        let first_paint = self.first_paint.clone();
        let spotlight = self.spotlight.clone();
        let paint_cache = Rc::clone(&cache);
        let hovered_tile = self.hover_tile;
        let bounds_slot = self.map_bounds.clone();
        let paint = canvas(
            move |bounds, _window, _cx| {
                bounds_slot.set(bounds);
            },
            move |bounds, _state, window, _cx| {
                let base = &paint_cache.base;
                let selected_border = color(SELECTED_EDGE);
                for (index, paint_tile) in base.paints.iter().enumerate() {
                    let selected = Some(index) == paint_cache.selected_index;
                    if !paint_tile.paint_visible && !selected {
                        continue;
                    }
                    let hovered = !selected && hovered_tile == Some(paint_tile.id);
                    let lit = spotlight
                        .as_ref()
                        .map(|s| s.covers(paint_tile.category, paint_tile.extension));
                    let fill_color = if selected {
                        paint_tile.selected_fill
                    } else if !hovered && lit == Some(false) {
                        color(0x232B32)
                    } else {
                        paint_tile.fill
                    };
                    let border_color = if selected {
                        selected_border
                    } else if hovered || lit == Some(true) {
                        color(EDGE)
                    } else {
                        paint_tile.border
                    };
                    let border_width = if selected {
                        2.0
                    } else if hovered || lit == Some(true) {
                        1.0
                    } else {
                        paint_tile.border_width
                    };
                    let quad_bounds = Bounds {
                        origin: point(
                            bounds.origin.x + px(paint_tile.rect.x),
                            bounds.origin.y + px(paint_tile.rect.y),
                        ),
                        size: size(px(paint_tile.rect.w), px(paint_tile.rect.h)),
                    };
                    if border_width > 0.0 {
                        window.paint_quad(
                            fill(quad_bounds, fill_color)
                                .border_widths(Edges::all(px(border_width)))
                                .border_color(border_color),
                        );
                    } else {
                        window.paint_quad(fill(quad_bounds, fill_color));
                    }
                    if first_paint.get().is_none() {
                        first_paint.set(Some(std::time::Instant::now()));
                    }
                    if paint_tile.id == TileId::Other {
                        window.paint_quad(fill(quad_bounds, base.other_pattern));
                    }
                }
                if let Some(selected) = paint_cache
                    .selected_index
                    .and_then(|index| base.paints.get(index))
                {
                    let quad_bounds = Bounds {
                        origin: point(
                            bounds.origin.x + px(selected.rect.x),
                            bounds.origin.y + px(selected.rect.y),
                        ),
                        size: size(px(selected.rect.w), px(selected.rect.h)),
                    };
                    window.paint_quad(
                        fill(quad_bounds, transparent_black())
                            .border_widths(Edges::all(px(2.0)))
                            .border_color(selected_border),
                    );
                }
            },
        )
        .absolute()
        .top_0()
        .left_0()
        .w(px(width))
        .h(px(height));

        let label_elements = cache.labels.iter().map(|label| {
            let inset_x = 5.0;
            let inset_y = if label.centered { 0.0 } else { 2.0 };
            let label_width = (label.rect.w - 2.0 * inset_x).max(0.0);
            let label_height = (label.line_px + if label.second_line.is_some() { 21. } else { 4. })
                .min(label.rect.h - inset_y);
            div()
                .absolute()
                .left(px(label.rect.x + inset_x))
                .top(px(label.rect.y + inset_y))
                .w(px(label_width))
                .h(px(label_height))
                .overflow_hidden()
                .whitespace_nowrap()
                .flex()
                .flex_col()
                .justify_center()
                .when(label.centered, |el| el.items_center())
                .line_height(px(label.line_px))
                .text_size(px(label.font_px))
                .font_weight(label.weight)
                .text_color(color(label.color))
                .child(
                    div()
                        .max_w_full()
                        .min_w_0()
                        .truncate()
                        .child(label.text.clone()),
                )
                .when_some(label.second_line.clone(), |el, size| {
                    el.child(
                        div()
                            .text_size(px(if label.rect.w < 130. { 11.5 } else { 13. }))
                            .line_height(px(16.))
                            .font_weight(FontWeight::NORMAL)
                            .text_color(color(if label.centered { 0xFFE8C5 } else { INK_SOFT }))
                            .truncate()
                            .child(size),
                    )
                })
                .into_any_element()
        });

        let map = div()
            .id("map")
            .role(Role::Button)
            .aria_label(cache.base.aria_label.clone())
            .relative()
            .flex_none()
            .w(px(width))
            .h(px(height))
            .bg(color(CANVAS))
            .overflow_hidden()
            .cursor_pointer()
            .child(paint)
            .children(label_elements)
            .children(self.tile_popup(width, height))
            .on_click(cx.listener(|view, event: &ClickEvent, _window, cx| {
                if event.is_keyboard() {
                    return;
                }
                let position = event.position();
                let bounds = view.map_bounds.get();
                let rx = f32::from(position.x - bounds.origin.x);
                let ry = f32::from(position.y - bounds.origin.y);
                let hit = view.model.click_tile(rx, ry);
                if event.click_count() >= 2
                    && let Some(TileId::Node(id)) = hit
                {
                    match double_click_action(hit, view.model.node_is_dir(id)) {
                        DoubleClickAction::OpenFolder => {
                            view.model.open_folder(id);
                        }
                        DoubleClickAction::OpenFile => {
                            view.model.open_file(id);
                        }
                        DoubleClickAction::None => {}
                    }
                }
                view.clear_map_hover();
                view.scroll_list_to_selected();
                cx.notify();
            }))
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(|view, event: &MouseDownEvent, _, cx| {
                    let bounds = view.map_bounds.get();
                    let hit = view.model.hit_test_tile(
                        f32::from(event.position.x - bounds.origin.x),
                        f32::from(event.position.y - bounds.origin.y),
                    );
                    if let Some(TileId::Node(id)) = hit {
                        view.open_menu_for(id, event.position, cx);
                    }
                }),
            )
            .on_mouse_move(cx.listener(|view, event: &MouseMoveEvent, _window, cx| {
                let bounds = view.map_bounds.get();
                let hit = if bounds.contains(&event.position) {
                    let rx = f32::from(event.position.x - bounds.origin.x);
                    let ry = f32::from(event.position.y - bounds.origin.y);
                    if !view.hover_ready {
                        view.hover_anchor = (rx, ry);
                    }
                    view.model.hit_test_tile(rx, ry)
                } else {
                    None
                };
                if hit != view.hover_tile {
                    view.clear_map_hover();
                    view.hover_tile = hit;
                    if hit.is_some() && !view.model.is_scanning() {
                        view.hover_anchor = (
                            f32::from(event.position.x - bounds.origin.x),
                            f32::from(event.position.y - bounds.origin.y),
                        );
                        // One delay for both cached and uncached map previews.
                        view.hover_delay = Some(cx.spawn(async move |entity, cx| {
                            cx.background_executor().timer(MAP_HOVER_DELAY).await;
                            let _ = entity.update(cx, |view, cx| {
                                if view.hover_tile == hit && view.model.view_mode().shows_map() {
                                    view.hover_ready = true;
                                    cx.notify();
                                }
                            });
                        }));
                    }
                    cx.notify();
                }
            }))
            .on_mouse_exit(cx.listener(|view, _, _, cx| {
                if view.hover_tile.is_some() {
                    view.clear_map_hover();
                    cx.notify();
                }
            }));
        column.child(map).into_any_element()
    }
    fn clear_map_hover(&mut self) {
        self.hover_tile = None;
        self.hover_ready = false;
        self.hover_delay = None;
    }

    fn tile_popup(&self, width: f32, height: f32) -> Option<Div> {
        if !self.hover_ready || width < 140. || height < 68. {
            return None;
        }
        let (name, subtitle, accent, lines) = match self.hover_tile? {
            TileId::Other => {
                let group = self.model.layout()?.other()?;
                (
                    "Pozostałe",
                    format!(
                        "{} wpisów · {}",
                        format_count(group.len() as u64),
                        format_bytes(group.known_bytes)
                    ),
                    INK_SOFT,
                    vec!["Kliknij, aby zobaczyć listę"],
                )
            }
            TileId::Node(id) => {
                let meta = self.model.tile_meta(id)?;
                let (kind, accent) = if meta.is_dir {
                    ("Folder", WARNING)
                } else {
                    ("Plik", LINK)
                };
                let subtitle = format!(
                    "{kind} · {}",
                    tile_measure(&meta.size_text, meta.share_tenths)
                );
                let lines = match self.metadata.get(id) {
                    Some(info) if meta.is_dir => {
                        info.lines.iter().take(3).map(String::as_str).collect()
                    }
                    Some(info) if !info.summary.is_empty() => vec![info.summary.as_str()],
                    Some(_) => vec!["Brak dodatkowych danych"],
                    None => vec!["Pobieranie danych…"],
                };
                (meta.name.as_str(), subtitle, accent, lines)
            }
        };
        let w = width.min(324.);
        let h = (58. + lines.len() as f32 * 18.).min(height);
        let (x, y) = popup_origin(self.hover_anchor, width, height, w, h);
        Some(
            div()
                .absolute()
                .left(px(x))
                .top(px(y))
                .w(px(w))
                .h(px(h))
                .flex()
                .flex_col()
                .overflow_hidden()
                .px(px(11.))
                .py(px(8.))
                .bg(color(SURFACE))
                .border_1()
                .border_color(color(LINE_STRONG))
                .rounded(px(5.))
                .text_size(px(12.))
                .line_height(px(18.))
                .text_color(color(INK_MUTED))
                .child(
                    div()
                        .truncate()
                        .text_size(px(13.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(color(INK))
                        .child(name.to_owned()),
                )
                .child(div().truncate().text_color(color(accent)).child(subtitle))
                .children(
                    lines
                        .into_iter()
                        .map(|line| div().truncate().child(line.to_owned())),
                ),
        )
    }

    fn hover_node(&self) -> Option<NodeId> {
        match self.hover_tile {
            Some(TileId::Node(id)) => Some(id),
            Some(TileId::Other) => None,
            None => self.hover_row,
        }
    }

    fn request_metadata(&mut self, cx: &mut Context<Self>) {
        use std::sync::atomic::{AtomicBool, Ordering};
        let generation = self.model.scan_generation();
        if self.metadata.generation != generation {
            self.requests = [None, None];
            self.metadata_targets = [None, None];
            self.hover_row = None;
            self.clear_map_hover();
            self.metadata = Default::default();
            self.metadata.generation = generation;
        }
        if self.model.is_scanning() || generation.is_none() {
            return;
        }
        let detail = if self.model.details_open() {
            match self.model.selection() {
                Some(Selection::Node(id)) => Some(id),
                None => self.model.folder(),
                _ => None,
            }
        } else {
            None
        };
        let list = self.hover_tile.is_none();
        let hover = self
            .hover_node()
            .filter(|v| (list || self.hover_ready) && Some(*v) != detail);
        for (slot, target) in [hover, detail].into_iter().enumerate() {
            if self.metadata_targets[slot] == target {
                let pending = self.requests[slot]
                    .as_ref()
                    .is_some_and(|pending| Some(pending.id) == target);
                let cached = match target {
                    Some(id) => self.metadata.peek(id).is_some(),
                    None => true,
                };
                if pending || cached {
                    continue;
                }
            } else {
                self.requests[slot] = None;
                self.metadata_targets[slot] = target;
            }
            let Some(id) = target else { continue };
            if self.metadata.touch(id) {
                continue;
            }
            let Some((data, root)) = self.model.metadata_source() else {
                continue;
            };
            let cancel = Arc::new(AtomicBool::new(false));
            let flag = cancel.clone();
            let task = cx.spawn(async move |entity, cx| {
                if slot == 0 && list {
                    cx.background_executor().timer(LIST_HOVER_DELAY).await;
                }
                let worker = flag.clone();
                let result = cx
                    .background_executor()
                    .spawn(async move { crate::metadata::inspect(&data, &root, id, &worker) })
                    .await;
                let _ = entity.update(cx, |view, cx| {
                    if !flag.load(Ordering::Relaxed)
                        && view.model.scan_generation() == generation
                        && let Some(info) = result
                    {
                        view.metadata.insert(id, info);
                        view.requests[slot] = None;
                        cx.notify();
                    }
                });
            });
            self.requests[slot] = Some(crate::metadata::Pending {
                id,
                cancel,
                _task: task,
            });
        }
    }

    fn render_details(
        &self,
        width: f32,
        cx: &mut Context<Self>,
        details: Option<&Details>,
        can_explore: bool,
    ) -> AnyElement {
        let focused = self.model.focus() == Focus::Details;
        let title = div()
            .flex()
            .items_center()
            .h(px(20.))
            .px(px(4.))
            .text_size(px(12.))
            .font_weight(FontWeight::MEDIUM)
            .text_color(color(INK))
            .when(focused, |el| el.bg(color(ROW_ACTIVE)))
            .child(if focused {
                "▸ Szczegóły"
            } else {
                "Szczegóły"
            });
        let panel = div()
            .flex()
            .flex_none()
            .flex_col()
            .w(px(width))
            .h_full()
            .min_h_0()
            .bg(color(PANEL))
            .child(
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .justify_between()
                    .h(px(LIST_HEADER_HEIGHT))
                    .px(px(8.))
                    .border_b_1()
                    .border_color(color(LINE))
                    .child(title)
                    .child(action_button(
                        cx,
                        "btn-hide-details",
                        "Ukryj",
                        "Ukryj panel szczegółów",
                        ButtonState::new(ButtonKind::GhostSmall),
                        |model| model.toggle_details(),
                    )),
            );
        let mut content = div()
            .id("details-content")
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .px(px(10.))
            .py(px(8.))
            .gap(px(7.));
        let Some(details) = details else {
            return panel
                .child(
                    content.child(
                        div()
                            .text_size(px(12.))
                            .text_color(color(INK_MUTED))
                            .child("Brak danych."),
                    ),
                )
                .into_any_element();
        };
        let (path_text, _) = self.selection_texts(details);
        let text = self.details_text(details);
        let mut kind_line = div()
            .flex()
            .items_center()
            .gap(px(6.))
            .text_size(px(12.))
            .text_color(color(INK_MUTED))
            .child(text.kind);
        if let Some(extension) = &text.extension {
            kind_line = kind_line.child(extension_badge(extension, text.fill));
        }
        content = content
            .child(
                div()
                    .text_size(px(14.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(color(INK))
                    .whitespace_normal()
                    .child(text.name.clone()),
            )
            .child(kind_line)
            .child(
                div()
                    .font_family(MONO)
                    .text_size(px(12.5))
                    .text_color(color(INK_MUTED))
                    .whitespace_normal()
                    .child(path_text),
            );

        let mut size_section = div().flex().flex_col().gap(px(2.)).child(
            div()
                .text_size(px(12.))
                .text_color(color(INK_DIM))
                .child("Rozmiar"),
        );
        match details.size {
            SizeState::Known(_) => {
                size_section = size_section.child(
                    div()
                        .font_family(MONO)
                        .text_size(px(16.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(color(INK))
                        .child(text.known_size.clone().unwrap_or_default()),
                );
            }
            SizeState::Unknown => {
                let text = match details.subject {
                    DetailsSubject::Node(id) => self.model.node_size_text(id),
                    DetailsSubject::Issue(_) => String::new(),
                };
                let text = if text.is_empty() {
                    "Rozmiar nieznany".to_string()
                } else {
                    text
                };
                size_section = size_section.child(
                    div()
                        .text_size(px(13.))
                        .text_color(color(INK_SOFT))
                        .child(text),
                );
            }
            SizeState::Overflow => {
                let text = match details.subject {
                    DetailsSubject::Node(id) => self.model.node_size_text(id),
                    DetailsSubject::Issue(_) => String::new(),
                };
                let text = if text.is_empty() {
                    "Rozmiar przekracza zakres".to_string()
                } else {
                    text
                };
                size_section = size_section.child(
                    div()
                        .text_size(px(13.))
                        .text_color(color(INK_SOFT))
                        .child(text),
                );
            }
        }
        content = content.child(size_section);
        if let DetailsSubject::Node(id) = details.subject {
            if let Some(info) = self.metadata.get(id) {
                for line in &info.lines {
                    content = content.child(
                        div()
                            .text_size(px(12.))
                            .text_color(color(INK_SOFT))
                            .whitespace_normal()
                            .child(SharedString::new(line)),
                    );
                }
            } else {
                content = content.child(if self.model.is_scanning() {
                    "Metadane po skanowaniu"
                } else {
                    "Odczyt metadanych…"
                });
            }
        }
        if let Some(reason_line) = &text.reason_line {
            content = content.child(
                div()
                    .text_size(px(12.))
                    .text_color(color(INK_MUTED))
                    .whitespace_normal()
                    .child(reason_line.clone()),
            );
        }
        if let Some(share_line) = &text.share_line {
            content = content.child(
                div()
                    .text_size(px(12.))
                    .text_color(color(INK_MUTED))
                    .child(share_line.clone()),
            );
        }

        let file_subject = match details.subject {
            DetailsSubject::Node(id) if !details.is_dir => Some(id),
            _ => None,
        };
        let explorer_enabled = can_explore;
        let explorer_kind = if file_subject.is_some() {
            ButtonKind::Secondary
        } else {
            ButtonKind::Primary
        };
        let mut buttons = div().flex().flex_col().gap(px(6.)).flex_none();
        if let Some(id) = file_subject {
            buttons = buttons.child(
                action_button(
                    cx,
                    "btn-open-file",
                    "Otwórz plik",
                    text.open_file_aria.clone().unwrap_or_default(),
                    ButtonState::new(ButtonKind::Primary),
                    move |model| {
                        model.open_file(id);
                    },
                )
                .w_full(),
            );
        }
        buttons = buttons.child(
            action_button(
                cx,
                "btn-show-explorer",
                "Pokaż w Eksploratorze",
                "Pokaż w Eksploratorze",
                ButtonState::new(explorer_kind).enabled(explorer_enabled),
                |model| {
                    model.show_in_explorer();
                },
            )
            .w_full(),
        );
        if let DetailsSubject::Node(id) = details.subject
            && details.is_dir
            && self.model.folder() != Some(id)
        {
            buttons = buttons.child(
                action_button(
                    cx,
                    "btn-open-folder",
                    "Otwórz folder",
                    text.open_folder_aria.clone().unwrap_or_default(),
                    ButtonState::new(ButtonKind::Secondary),
                    move |model| {
                        model.open_folder(id);
                    },
                )
                .w_full(),
            );
        }
        panel.child(content.child(buttons)).into_any_element()
    }

    fn render_issues(&self, cx: &mut Context<Self>) -> AnyElement {
        let focused = self.model.focus() == Focus::Issues;
        let count = self.model.issue_count();
        let title = self.issue_title(count, focused);
        let header = div()
            .flex()
            .flex_none()
            .items_center()
            .justify_between()
            .h(px(28.))
            .px(px(8.))
            .border_b_1()
            .border_color(color(LINE))
            .text_size(px(12.))
            .text_color(color(INK_DIM))
            .child(
                div()
                    .flex()
                    .items_center()
                    .h(px(22.))
                    .px(px(6.))
                    .rounded(px(4.))
                    .when(focused, |el| {
                        el.bg(color(ROW_ACTIVE)).text_color(color(INK))
                    })
                    .child(title),
            )
            .child(action_button(
                cx,
                "btn-hide-issues",
                "Ukryj",
                "Ukryj listę pominięć",
                ButtonState::new(ButtonKind::GhostSmall),
                |model| model.toggle_issues(),
            ));
        let panel = div()
            .flex()
            .flex_none()
            .flex_col()
            .w_full()
            .h(px(ISSUES_HEIGHT))
            .bg(color(PANEL))
            .border_t_1()
            .border_color(color(LINE))
            .child(header);
        let issues = self.model.issue_rows();
        if issues.is_empty() {
            return panel
                .child(
                    div()
                        .p(px(12.))
                        .text_size(px(12.))
                        .text_color(color(INK_MUTED))
                        .child("Brak pominięć."),
                )
                .into_any_element();
        }
        let issues_for_items = issues.clone();
        let list = uniform_list(
            "issues",
            issues.len(),
            cx.processor(move |this, range: Range<usize>, _window, cx| {
                let selection = this.model.selection();
                let focused = this.model.focus() == Focus::Issues;
                let mut items = Vec::with_capacity(range.end.saturating_sub(range.start));
                for index in range {
                    let Some(issue) = issues_for_items.get(index) else {
                        continue;
                    };
                    let selected = selection == Some(Selection::Issue(issue.index));
                    items.push(issue_element(cx, issue, selected, focused));
                }
                items
            }),
        )
        .track_scroll(&self.issues_scroll)
        .flex_1()
        .min_h_0()
        .w_full();
        panel
            .child(
                div()
                    .id("issues-list")
                    .role(Role::List)
                    .aria_label("Pominięcia")
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h_0()
                    .px(px(4.))
                    .py(px(2.))
                    .child(list),
            )
            .into_any_element()
    }

    fn render_message(&self, cx: &mut Context<Self>) -> AnyElement {
        let (text, tone) = match (self.model.message(), &self.notice) {
            (Some(message), _) => (SharedString::from(message.to_owned()), ERROR),
            (None, Some(notice)) => (notice.clone(), INK_SOFT),
            (None, None) => (SharedString::default(), INK_SOFT),
        };
        div()
            .id("message-bar")
            .role(Role::Status)
            .aria_label(text.clone())
            .flex()
            .flex_none()
            .items_center()
            .w_full()
            .h(px(MESSAGE_BAR_HEIGHT))
            .px(px(12.))
            .gap(px(8.))
            .bg(color(PANEL))
            .border_t_1()
            .border_color(color(LINE))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_size(px(12.))
                    .text_color(color(tone))
                    .child(text),
            )
            .child(
                action_button(
                    cx,
                    "btn-message-ok",
                    "OK",
                    "Zamknij komunikat",
                    ButtonState::new(ButtonKind::GhostSmall),
                    |model| model.clear_message(),
                )
                .on_click(cx.listener(|v, _, _, cx| {
                    v.notice = None;
                    cx.notify();
                })),
            )
            .into_any_element()
    }

    fn render_selection(
        &self,
        cx: &mut Context<Self>,
        details: Option<&Details>,
        can_explore: bool,
    ) -> AnyElement {
        let (path, info) = match details {
            Some(d) => self.selection_texts(d),
            None => (
                SharedString::new_static("Wybierz źródło skanowania"),
                SharedString::default(),
            ),
        };
        let (marked, marked_bytes) = self.model.marked_summary();
        let (path, info) = if marked > 1 {
            (
                SharedString::from(format!(
                    "Zaznaczono {} pozycji",
                    format_count(marked as u64)
                )),
                SharedString::from(format_bytes(marked_bytes)),
            )
        } else {
            (path, info)
        };
        let can_recycle = !self.model.is_scanning() && !self.model.chosen().is_empty();
        let can_zoom = details.is_some_and(|d| {
            d.is_dir
                && matches!(d.subject,DetailsSubject::Node(id) if Some(id)!=self.model.folder())
        });
        let mut bar = div()
            .flex()
            .flex_none()
            .items_center()
            .h(px(SELECTION_HEIGHT))
            .bg(color(PANEL))
            .px(px(10.))
            .gap(px(10.))
            .text_size(px(12.))
            .child(div().flex_1().min_w_0().truncate().child(path))
            .child(div().flex_none().text_color(color(INK_MUTED)).child(info))
            .child(
                action_button(
                    cx,
                    "quick-recycle",
                    "Do Kosza…",
                    "Przenieś zaznaczenie do Kosza po potwierdzeniu (Delete)",
                    ButtonState::new(ButtonKind::Ghost).enabled(can_recycle),
                    |_| {},
                )
                .when(can_recycle, |el| {
                    el.on_click(cx.listener(|v, _, _, cx| v.run(Command::Recycle, cx)))
                }),
            )
            .child(action_button(
                cx,
                "zoom-folder",
                "Powiększ",
                "Wejdź do zaznaczonego folderu",
                ButtonState::new(ButtonKind::Ghost).enabled(can_zoom),
                |model| {
                    model.enter_selected();
                },
            ))
            .child(action_button(
                cx,
                "btn-show-details",
                "Szczegóły",
                "Panel szczegółów (Ctrl+P)",
                ButtonState::new(ButtonKind::Ghost).active(self.model.details_open()),
                |model| model.toggle_details(),
            ));
        if !self.model.details_open() {
            bar = bar.child(action_button(
                cx,
                "quick-explorer",
                "Pokaż w Eksploratorze",
                "Pokaż w Eksploratorze (Ctrl+E)",
                ButtonState::new(ButtonKind::Outline).enabled(can_explore),
                |model| {
                    model.show_in_explorer();
                },
            ));
        }
        bar.into_any_element()
    }

    fn render_status_bar(&self, cx: &mut Context<Self>) -> AnyElement {
        let texts = self.status_texts();
        let phase = self
            .model
            .scan_generation()
            .map(|_| self.model.coverage().status);
        let (dot_color, label_color) = phase_colors(phase);
        let elapsed = self.model.elapsed_text();
        let (elapsed_label, status_aria) = self.status_line_texts(&texts, elapsed);
        let mut left = div()
            .id("scan-status")
            .role(Role::Status)
            .aria_label(status_aria)
            .flex()
            .items_center()
            .gap(px(6.))
            .min_w_0()
            .overflow_hidden()
            .child(
                div()
                    .flex_none()
                    .size(px(7.))
                    .rounded_full()
                    .bg(color(dot_color)),
            )
            .child(
                div()
                    .flex_none()
                    .text_size(px(12.5))
                    .text_color(color(label_color))
                    .child(texts.phase_label.clone()),
            );
        if !texts.detail.is_empty()
            && (!matches!(phase, Some(ScanPhase::Complete | ScanPhase::Partial))
                || texts.view.show_result_detail)
        {
            left = left
                .child(
                    div()
                        .flex_none()
                        .text_size(px(12.5))
                        .text_color(color(INK_DIM))
                        .child("·"),
                )
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .text_size(px(12.5))
                        .text_color(color(INK_DIM))
                        .child(texts.detail.clone()),
                );
        }
        let counts = div()
            .flex()
            .flex_none()
            .items_center()
            .gap(px(4.))
            .child(
                div()
                    .font_family(MONO)
                    .text_color(color(INK_MUTED))
                    .child(texts.files.clone()),
            )
            .child(div().text_color(color(INK_DIM)).child("plików ·"))
            .child(
                div()
                    .font_family(MONO)
                    .text_color(color(INK_MUTED))
                    .child(texts.directories.clone()),
            )
            .child(div().text_color(color(INK_DIM)).child("katalogów"));
        let mut bar = div()
            .flex()
            .flex_none()
            .items_center()
            .w_full()
            .h(px(STATUS_BAR_HEIGHT))
            .px(px(12.))
            .gap(px(18.))
            .bg(color(0x20252A))
            .border_t_1()
            .border_color(color(LINE))
            .text_size(px(12.5))
            .child(left);
        if let Some(progress) = self.model.mft_progress() {
            bar = bar.child(
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap(px(6.))
                    .child(
                        div()
                            .w(px(100.))
                            .h(px(4.))
                            .rounded_full()
                            .bg(color(LINE_STRONG))
                            .child(
                                div()
                                    .w(px(progress as f32))
                                    .h_full()
                                    .rounded_full()
                                    .bg(color(LINK)),
                            ),
                    )
                    .child(
                        div()
                            .font_family(MONO)
                            .text_color(color(INK))
                            .child(format!("{progress}%")),
                    ),
            );
        }
        if let Some(label) = elapsed_label {
            bar = bar.child(
                div()
                    .flex_none()
                    .text_size(px(12.5))
                    .text_color(color(INK_DIM))
                    .child(label),
            );
        }
        if let Some(work) = self.background_work(cx) {
            bar = bar.child(work);
        }
        let hover = if self.model.view_mode().shows_map() {
            match self.hover_tile {
                Some(TileId::Node(id)) => self
                    .model
                    .tile_meta(id)
                    .map(|meta| format!("{} · {}", meta.name, meta.size_text)),
                Some(TileId::Other) => Some("Pozostałe · kliknij, aby przejść do listy".into()),
                None => None,
            }
        } else {
            None
        };
        bar.child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .text_color(color(INK))
                .child(
                    match self.hover_node().and_then(|id| self.metadata.get(id)) {
                        Some(info) => match hover {
                            Some(text) => format!("{text} · {}", info.summary),
                            None => info.summary.clone(),
                        },
                        None => hover.unwrap_or_default(),
                    },
                ),
        )
        .child(counts)
        .into_any_element()
    }
}

impl Render for AppView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.report.as_ref().is_some_and(|p| {
            self.model.focus() != Focus::Results
                || Some(p.key) != self.model.scan_generation().zip(self.model.folder())
        }) {
            self.report = None;
        }
        self.follow_structure();
        self.await_view(cx);
        if self.paint_generation != self.model.scan_generation() {
            self.spotlight = None;
            self.paint_generation = self.model.scan_generation();
            self.first_paint = Rc::new(Cell::new(None));
            // A click can arrive just after the idle timer started. Wake the
            // first frames separately, then leave ordinary refresh throttled.
            if let Some(id) = self.paint_generation {
                cx.spawn(async move |entity, cx| {
                    for _ in 0..15 {
                        cx.background_executor()
                            .timer(Duration::from_millis(16))
                            .await;
                        if !matches!(
                            entity.update(cx, |view, cx| {
                                if view.model.scan_generation() != Some(id)
                                    || view.first_paint.get().is_some()
                                    || !view.model.is_scanning()
                                {
                                    return false;
                                }
                                if view.model.poll() {
                                    cx.notify();
                                }
                                true
                            }),
                            Ok(true)
                        ) {
                            break;
                        }
                    }
                })
                .detach();
            }
        }
        if !self.model.view_mode().shows_list() || self.list_folder != self.model.folder() {
            self.hover_row = None;
        }
        if !self.model.view_mode().shows_map() || self.model.is_scanning() {
            self.clear_map_hover();
        }
        self.request_metadata(cx);
        self.follow_folder();
        let frame = self.frame(window);
        let details = self.model.details();
        let can_explore = details.is_some() && self.model.can_explore();
        let mut root = div()
            .id("app-root")
            .relative()
            .size_full()
            .overflow_hidden()
            .flex()
            .flex_col()
            .bg(color(CANVAS))
            .text_color(color(INK))
            .font_family(SANS)
            .text_size(px(13.))
            .track_focus(&self.focus_handle)
            .on_key_down(cx.listener(|view, event: &KeyDownEvent, _window, cx| {
                view.on_key_down(event, cx);
            }));
        if self.source_visible() {
            root = root.child(self.render_top_bar(cx));
        }
        root = root.child(self.render_toolbar(cx));
        if self.pins_visible() {
            root = root.child(self.pin_bar(cx));
        }
        if self.report.is_none() && self.filters_visible() {
            root = root.child(self.render_filter_bar(cx));
        }
        root = root
            .child(self.render_main(frame, window, cx, details.as_ref(), can_explore))
            .when(self.report.is_none(), |root| {
                // The bar acts on the list, which a report hides.
                root.child(self.render_selection(cx, details.as_ref(), can_explore))
            });
        if self.model.issues_open() {
            root = root.child(self.render_issues(cx));
        }
        if self.model.message().is_some() || self.notice.is_some() {
            root = root.child(self.render_message(cx));
        }
        root.child(self.render_status_bar(cx))
            .children(self.drag_overlay(frame, cx))
            .children(self.render_menu(window, cx))
            .children(self.render_dialog(cx))
    }
}

/// Button text that keeps static literals allocation-free.
enum ButtonText {
    Static(&'static str),
    Shared(SharedString),
}

impl ButtonText {
    fn into_shared(self) -> SharedString {
        match self {
            Self::Static(text) => SharedString::new_static(text),
            Self::Shared(text) => text,
        }
    }
}

impl From<&'static str> for ButtonText {
    fn from(text: &'static str) -> Self {
        Self::Static(text)
    }
}

impl From<String> for ButtonText {
    fn from(text: String) -> Self {
        Self::Shared(SharedString::from(text))
    }
}

impl From<SharedString> for ButtonText {
    fn from(text: SharedString) -> Self {
        Self::Shared(text)
    }
}

fn action_button(
    cx: &mut Context<AppView>,
    id: impl Into<ElementId>,
    label: impl Into<ButtonText>,
    aria: impl Into<ButtonText>,
    state: ButtonState,
    action: impl Fn(&mut AppModel) + 'static,
) -> Stateful<Div> {
    let label = label.into().into_shared();
    let aria = aria.into().into_shared();
    let hint = (aria != label).then(|| aria.clone());
    let (height, pad, radius, font_size, weight, mono) = match state.kind {
        ButtonKind::Outline | ButtonKind::Drive => (
            24.0,
            8.0,
            5.0,
            12.0,
            FontWeight::NORMAL,
            state.kind == ButtonKind::Drive,
        ),
        ButtonKind::Primary => (26.0, 10.0, 5.0, 12.5, FontWeight::SEMIBOLD, false),
        ButtonKind::Secondary => (26.0, 10.0, 5.0, 12.5, FontWeight::NORMAL, false),
        ButtonKind::Ghost => (26.0, 7.0, 4.0, 13.0, FontWeight::MEDIUM, false),
        ButtonKind::GhostSmall => (22.0, 6.0, 4.0, 11.5, FontWeight::NORMAL, false),
    };
    let mut element = div()
        .id(id)
        .role(Role::Button)
        .aria_label(aria)
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .h(px(height))
        .px(px(pad))
        .rounded(px(radius))
        .border_1()
        .text_size(px(font_size))
        .font_weight(weight)
        .when(!state.enabled, |el| {
            el.opacity(0.45).aria_description("Przycisk wyłączony")
        })
        .when_some(hint, |el, hint| el.tooltip(panels::tip(hint)))
        .child(label);
    if mono {
        element = element.font_family(MONO);
    }
    match state.kind {
        ButtonKind::Outline | ButtonKind::Drive => {
            element = element
                .bg(color(BUTTON))
                .text_color(color(INK))
                .border_color(if state.active {
                    color(LINK)
                } else {
                    color(LINE_STRONG)
                });
            if state.enabled {
                element = element
                    .cursor_pointer()
                    .hover(|style| style.bg(color(BUTTON_HOVER)));
            }
        }
        ButtonKind::Primary => {
            element = element
                .bg(color(INK))
                .text_color(color(PANEL))
                .border_color(color(INK));
            if state.enabled {
                element = element.cursor_pointer().hover(|style| {
                    style
                        .bg(color(PRIMARY_HOVER))
                        .border_color(color(PRIMARY_HOVER))
                });
            }
        }
        ButtonKind::Secondary => {
            element = element
                .bg(color(BUTTON))
                .text_color(color(INK))
                .border_color(color(LINE_STRONG));
            if state.enabled {
                element = element
                    .cursor_pointer()
                    .hover(|style| style.bg(color(BUTTON_HOVER)));
            }
        }
        ButtonKind::Ghost | ButtonKind::GhostSmall => {
            if state.active {
                element = element
                    .bg(color(ROW_ACTIVE))
                    .text_color(color(INK))
                    .border_color(color(LINK));
            } else {
                element = element
                    .bg(transparent_black())
                    .text_color(color(INK_MUTED))
                    .border_color(transparent_black());
            }
            if state.enabled {
                element = element.cursor_pointer();
                if state.active {
                    element = element.hover(|style| style.text_color(color(INK)));
                } else {
                    element =
                        element.hover(|style| style.bg(color(BUTTON_HOVER)).text_color(color(INK)));
                }
            }
        }
    }
    let enabled = state.enabled;
    element.on_click(cx.listener(move |view, _, _, cx| {
        if !enabled {
            return;
        }
        action(&mut view.model);
        cx.notify();
    }))
}

/// Button that opens a menu at the pointer.
fn menu_button(id: &'static str, label: &'static str, hint: &'static str) -> Stateful<Div> {
    div()
        .id(id)
        .role(Role::Button)
        .aria_label(hint)
        .tooltip(panels::tip(hint))
        .flex()
        .flex_none()
        .items_center()
        .h(px(22.))
        .px(px(7.))
        .rounded(px(3.))
        .cursor_pointer()
        .text_size(px(12.))
        .text_color(color(INK_MUTED))
        .hover(|el| el.bg(color(BUTTON_HOVER)).text_color(color(INK)))
        .child(label)
}

fn segment_button(
    cx: &mut Context<AppView>,
    id: &'static str,
    label: &'static str,
    aria: &'static str,
    active: bool,
    action: impl Fn(&mut AppModel) + 'static,
) -> Stateful<Div> {
    let mut element = div()
        .id(id)
        .role(Role::Tab)
        .aria_label(SharedString::new_static(aria))
        .tooltip(panels::tip(aria))
        .aria_selected(active)
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .h(px(22.))
        .px(px(9.))
        .rounded(px(4.))
        .border_1()
        .text_size(px(12.))
        .child(label);
    if active {
        element = element
            .bg(color(ROW_ACTIVE))
            .border_color(color(LINK))
            .text_color(color(INK))
            .font_weight(FontWeight::MEDIUM);
    } else {
        element = element
            .bg(transparent_black())
            .border_color(transparent_black())
            .text_color(color(INK_MUTED))
            .cursor_pointer()
            .hover(|style| style.bg(color(HOVER)).text_color(color(INK)));
    }
    element.on_click(cx.listener(move |view, _, _, cx| {
        view.report = None;
        action(&mut view.model);
        cx.notify();
    }))
}

fn field_caption(label: &'static str, focused: bool) -> &'static str {
    if !focused {
        return label;
    }
    match label {
        "Źródło" => "▸ Źródło",
        "Nazwa" => "▸ Nazwa",
        "Rozszerzenie" => "▸ Rozszerzenie",
        "Rozmiar" => "▸ Rozmiar",
        _ => label,
    }
}

fn text_field(cx: &mut Context<AppView>, spec: FieldSpec) -> AnyElement {
    let FieldSpec {
        id,
        label,
        placeholder,
        value,
        focus,
        focused,
        width,
    } = spec;
    let caption = field_caption(label, focused);
    let display = if value.is_empty() {
        div()
            .text_color(color(INK_DIM))
            .child(placeholder)
            .into_any_element()
    } else {
        div()
            .text_color(color(INK))
            .child(value.clone())
            .into_any_element()
    };
    let mut input = div()
        .id(id)
        .role(Role::TextInput)
        .aria_label(label)
        .aria_placeholder(placeholder)
        .aria_value(value)
        .flex()
        .items_center()
        .h(px(26.))
        .px(px(8.))
        .overflow_hidden()
        .rounded(px(5.))
        .bg(color(SURFACE))
        .border_1()
        .border_color(if focused {
            color(LINK)
        } else {
            color(LINE_STRONG)
        })
        .text_size(px(12.5))
        .cursor_pointer()
        .child(div().min_w_0().truncate().child(display))
        .on_click(cx.listener(move |view, _, _, cx| {
            view.model.set_focus(focus);
            cx.notify();
        }));
    match width {
        Some(width) => input = input.w(px(width)).flex_none(),
        None => input = input.flex_1().min_w_0(),
    }
    let mut row = div().flex().items_center().gap(px(6.));
    row = match width {
        Some(_) => row.flex_none(),
        None => row.flex_1().min_w_0(),
    };
    row.child(
        div()
            .flex_none()
            .text_size(px(12.5))
            .text_color(color(INK_DIM))
            .child(caption),
    )
    .child(input)
    .into_any_element()
}

/// Left list-column badge: (text, category background or None for plain text).
/// Directories and files without an extension stay plain labels; files with an
/// extension get the same category fill as their map tile.
fn row_badge<'a>(name: &str, is_dir: bool, extension: Option<&'a str>) -> (&'a str, Option<u32>) {
    if is_dir {
        ("Katalog", None)
    } else if let Some(extension) = extension {
        (extension, Some(tile_fill(false, false, 0, name)))
    } else {
        ("Plik", None)
    }
}

/// Details-panel kind line: ("Katalog", None) for directories,
/// ("Plik", Some(EXT)) for files with an extension, ("Plik", None) otherwise.
fn details_kind_badge(name: &str, is_dir: bool) -> (String, Option<String>) {
    if is_dir {
        ("Katalog".to_string(), None)
    } else {
        ("Plik".to_string(), normalized_extension(name))
    }
}

/// Badge label: the full extension up to 8 characters, otherwise 7 + ellipsis.
fn badge_text(ext: &str) -> SharedString {
    if ext.chars().count() > 8 {
        let mut text = String::with_capacity(ext.len() + 3);
        text.extend(ext.chars().take(7));
        text.push('…');
        SharedString::from(text)
    } else {
        SharedString::new(ext)
    }
}

fn extension_badge(label: &str, fill: u32) -> Div {
    div()
        .flex_none()
        .max_w(px(60.))
        .font_family(MONO)
        .text_size(px(11.5))
        .text_color(color(INK))
        .bg(color(fill))
        .rounded(px(3.))
        .px(px(5.))
        .py(px(1.))
        .overflow_hidden()
        .truncate()
        .child(badge_text(label))
}

fn row_aria(
    selected: bool,
    is_dir: bool,
    name: &str,
    extension: Option<&str>,
    size_text: &str,
    is_unresolved: bool,
) -> String {
    let mut aria = String::with_capacity(name.len() + size_text.len() + 32);
    if selected {
        aria.push_str("▸ ");
    }
    if is_dir {
        aria.push_str("Katalog");
    } else if let Some(extension) = extension {
        aria.push_str("Plik ");
        aria.push_str(extension);
    } else {
        aria.push_str("Plik");
    }
    aria.push(' ');
    aria.push_str(name);
    aria.push(' ');
    aria.push_str(size_text);
    if is_unresolved {
        aria.push_str(" · nierozstrzygnięte");
    }
    aria
}

fn row_aria_for_row(row: &Row, selected: bool) -> String {
    row_aria(
        selected,
        row.is_dir,
        &row.name,
        row.extension.as_deref(),
        &row.size_text,
        row.is_unresolved,
    )
}

fn row_aria_selected(base: &SharedString) -> SharedString {
    SharedString::from(format!("▸ {base}"))
}

/// Appearance of one list row, separate from its data.
#[derive(Clone, Copy)]
struct RowLook {
    selected: bool,
    marked: bool,
    related: bool,
    focused: bool,
    highlighted: bool,
    columns: Columns,
}

const COLUMN_GAP: f32 = 10.;
const KIND_WIDTH: f32 = 58.;
const SIZE_WIDTH: f32 = 84.;
const SHARE_WIDTH: f32 = 98.;
const FILES_WIDTH: f32 = 76.;
const MODIFIED_WIDTH: f32 = 116.;
const NAME_MIN: f32 = 170.;

/// Drops optional columns until the name keeps a readable width.
fn visible_columns(width: f32, mut columns: Columns) -> Columns {
    fn used(c: Columns) -> f32 {
        [
            (true, NAME_MIN),
            (true, SIZE_WIDTH),
            (c.kind, KIND_WIDTH),
            (c.allocated, SIZE_WIDTH),
            (c.share, SHARE_WIDTH),
            (c.files, FILES_WIDTH),
            (c.modified, MODIFIED_WIDTH),
        ]
        .into_iter()
        .filter(|c| c.0)
        .map(|c| c.1 + COLUMN_GAP)
        .sum::<f32>()
            + 16.
    }
    let drops: [fn(&mut Columns); 5] = [
        |c| c.modified = false,
        |c| c.files = false,
        |c| c.kind = false,
        |c| c.share = false,
        |c| c.allocated = false,
    ];
    for drop in drops {
        if used(columns) <= width {
            break;
        }
        drop(&mut columns);
    }
    columns
}

fn row_element(
    cx: &mut Context<AppView>,
    index: usize,
    row: &Row,
    look: RowLook,
    aria: SharedString,
) -> Stateful<Div> {
    let RowLook {
        selected, columns, ..
    } = look;
    let (badge_label, badge_fill) = row_badge(&row.name, row.is_dir, row.extension.as_deref());
    let row_id = row.id;
    let is_dir = row.is_dir;
    let mut element = div()
        .id(("row", index))
        .on_mouse_move(cx.listener(move |view, _: &MouseMoveEvent, _, cx| {
            if view.hover_row != Some(row_id) {
                view.hover_row = Some(row_id);
                cx.notify();
            }
        }))
        .on_mouse_exit(cx.listener(move |view, _, _, cx| {
            if view.hover_row == Some(row_id) {
                view.hover_row = None;
                cx.notify();
            }
        }))
        .role(Role::ListItem)
        .aria_label(aria)
        .aria_selected(selected || look.marked)
        .flex()
        .flex_none()
        .items_center()
        .w_full()
        .h(px(LIST_ROW_HEIGHT))
        .px(px(7.))
        .gap(px(COLUMN_GAP))
        .border_1()
        .border_color(if selected && look.focused {
            color(LINK)
        } else if look.related && !selected {
            color(LINE_STRONG)
        } else {
            transparent_black()
        })
        .bg(if selected || look.marked {
            color(ROW_ACTIVE)
        } else if index.is_multiple_of(2) {
            color(SURFACE)
        } else {
            color(CANVAS)
        })
        .cursor_pointer()
        .when(!selected && !look.marked, |el| {
            el.hover(|style| style.bg(color(HOVER)))
        });
    if columns.kind {
        element = element.child(
            div()
                .flex()
                .items_center()
                .flex_none()
                .w(px(KIND_WIDTH))
                .overflow_hidden()
                .child(match badge_fill {
                    Some(fill) => extension_badge(badge_label, fill),
                    None => div()
                        .text_size(px(12.))
                        .text_color(color(INK_DIM))
                        .child(SharedString::new(badge_label)),
                }),
        );
    }
    element = element
        .child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .text_size(px(13.))
                .text_color(color(if look.highlighted { WARNING } else { INK }))
                .when(is_dir, |el| el.font_weight(FontWeight::MEDIUM))
                .child(SharedString::new(&row.name)),
        )
        .child(
            panels::number(SharedString::new(&row.size_text), SIZE_WIDTH)
                .text_color(color(if row.is_unresolved { WARNING } else { INK })),
        );
    if columns.allocated {
        element = element.child(panels::number(
            row.allocated
                .map_or("—".into(), |n| format_bytes(u128::from(n))),
            SIZE_WIDTH,
        ));
    }
    if columns.share {
        let percent = match row.share {
            Some(0) if row.bytes.unwrap_or_default() > 0 => "<0,1%".to_owned(),
            Some(n) => format!("{},{}%", n / 10, n % 10),
            None => "—".to_owned(),
        };
        let fill = (44. * f32::from(row.share.unwrap_or_default()) / 1000.).min(44.);
        element = element.child(
            div()
                .flex_none()
                .flex()
                .items_center()
                .justify_between()
                .w(px(SHARE_WIDTH))
                .child(
                    div()
                        .w(px(44.))
                        .h(px(6.))
                        .bg(color(LINE))
                        .child(div().h_full().w(px(fill)).bg(color(LINK))),
                )
                .child(panels::number(percent, 48.)),
        );
    }
    if columns.files {
        element = element.child(panels::number(
            if is_dir {
                format_count(row.files)
            } else {
                String::new()
            },
            FILES_WIDTH,
        ));
    }
    if columns.modified {
        element = element.child(panels::number(
            crate::metadata::stamp(row.modified),
            MODIFIED_WIDTH,
        ));
    }
    element
        .on_click(cx.listener(move |view, event: &ClickEvent, _, cx| {
            let modifiers = event.modifiers();
            if modifiers.control {
                view.model.toggle_mark(index, row_id);
            } else if modifiers.shift {
                view.model.mark_range(index);
            } else {
                view.model.select_visible_row(index, row_id);
                if event.click_count() >= 2 {
                    if is_dir {
                        view.model.open_folder(row_id);
                    } else {
                        view.model.open_file(row_id);
                    }
                } else {
                    view.model.set_focus(Focus::Results);
                }
            }
            cx.notify();
        }))
        .on_mouse_down(
            MouseButton::Right,
            cx.listener(move |view, event: &MouseDownEvent, _, cx| {
                view.open_menu_for(row_id, event.position, cx);
            }),
        )
}

fn issue_element(
    cx: &mut Context<AppView>,
    issue: &IssueRow,
    selected: bool,
    focused: bool,
) -> Stateful<Div> {
    let prefix = if selected { "▸ " } else { "" };
    let aria = format!("{prefix}Pominięto {}: {}", issue.path, issue.reason);
    let path_text = format!("{prefix}{}", issue.path);
    let index = issue.index;
    div()
        .id(("issue", index))
        .role(Role::ListItem)
        .aria_label(aria)
        .aria_selected(selected)
        .flex()
        .flex_none()
        .items_center()
        .w_full()
        .h(px(LIST_ROW_HEIGHT))
        .px(px(8.))
        .gap(px(8.))
        .rounded(px(4.))
        .border_1()
        .border_color(if selected && focused {
            color(LINK)
        } else {
            transparent_black()
        })
        .bg(if selected {
            color(ROW_ACTIVE)
        } else {
            transparent_black()
        })
        .cursor_pointer()
        .when(!selected, |el| el.hover(|style| style.bg(color(HOVER))))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .font_family(MONO)
                .text_size(px(12.5))
                .text_color(color(INK))
                .child(path_text),
        )
        .child(
            div()
                .flex_none()
                .truncate()
                .text_size(px(12.5))
                .text_color(color(INK_DIM))
                .child(SharedString::new(&issue.reason)),
        )
        .on_click(cx.listener(move |view, _, _, cx| {
            view.model.select_issue(index);
            cx.notify();
        }))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DoubleClickAction {
    None,
    OpenFolder,
    OpenFile,
}

fn double_click_action(hit: Option<TileId>, is_dir: Option<bool>) -> DoubleClickAction {
    if !matches!(hit, Some(TileId::Node(_))) {
        return DoubleClickAction::None;
    }
    match is_dir {
        Some(true) => DoubleClickAction::OpenFolder,
        Some(false) => DoubleClickAction::OpenFile,
        None => DoubleClickAction::None,
    }
}

/// Raw extension slice after the last dot, matching `normalized_extension`
/// without allocating: a leading dot (`.gitignore`) is not a separator,
/// surrounding spaces are trimmed, and an empty extension is missing.
fn raw_extension(name: &str) -> Option<&str> {
    let index = name.rfind('.')?;
    if index == 0 {
        return None;
    }
    let extension = name[index + 1..].trim();
    if extension.is_empty() {
        None
    } else {
        Some(extension)
    }
}

/// File category derived from the raw extension, matching the badge logic:
/// leading dots (`.gitignore`) are not separators, surrounding spaces are
/// trimmed, and a missing or empty extension yields `Other`. Comparisons are
/// ASCII case-insensitive without allocating.
fn tile_kind(name: &str, is_dir: bool) -> TileKind {
    if is_dir {
        return TileKind::Folder;
    }
    let Some(ext) = raw_extension(name) else {
        return TileKind::Other;
    };
    crate::analysis::kinds::classify(ext)
}

fn tile_fill(is_other: bool, is_dir: bool, _depth: u8, name: &str) -> u32 {
    if is_other {
        return GROUP_FILL;
    }
    kind_fill(tile_kind(name, is_dir))
}
/// Built-in fills in the order of [`TileKind`].
const DEFAULT_FILLS: [u32; 9] = [
    FOLDER_FILL,
    FILL_ARCHIVE,
    FILL_VIDEO,
    FILL_IMAGE,
    FILL_AUDIO,
    FILL_DOCUMENT,
    FILL_CODE,
    FILL_APPLICATION,
    FILL_OTHER,
];
static PALETTE: [std::sync::atomic::AtomicU32; 9] =
    [const { std::sync::atomic::AtomicU32::new(u32::MAX) }; 9];

/// Applies user colours. `None` restores the built-in fill of a category.
fn set_palette(colors: &[Option<u32>; 9]) {
    for (slot, value) in PALETTE.iter().zip(colors) {
        slot.store(
            value.unwrap_or(u32::MAX),
            std::sync::atomic::Ordering::Relaxed,
        );
    }
}

fn kind_fill(kind: TileKind) -> u32 {
    match PALETTE[kind as usize].load(std::sync::atomic::Ordering::Relaxed) {
        u32::MAX => default_fill(kind),
        custom => custom,
    }
}

/// Darkens every channel without wrapping, whatever the base colour is.
fn darken(fill: u32, step: u32) -> u32 {
    [16, 8, 0].into_iter().fold(0, |out, shift| {
        let channel = (fill >> shift) & 0xFF;
        let part = (step >> shift) & 0xFF;
        out | (channel.saturating_sub(part) << shift)
    })
}

fn default_fill(kind: TileKind) -> u32 {
    match kind {
        TileKind::Folder => FOLDER_FILL,
        TileKind::Archive => FILL_ARCHIVE,
        TileKind::Video => FILL_VIDEO,
        TileKind::Image => FILL_IMAGE,
        TileKind::Audio => FILL_AUDIO,
        TileKind::Document => FILL_DOCUMENT,
        TileKind::Code => FILL_CODE,
        TileKind::Application => FILL_APPLICATION,
        TileKind::Other => FILL_OTHER,
    }
}

fn tile_border_color(selected: bool, is_other: bool, depth: u8) -> u32 {
    if selected {
        SELECTED_EDGE
    } else if is_other || depth == 0 {
        CANVAS
    } else {
        LINE
    }
}

fn tile_paint_visible(rect: Rect, selected: bool) -> bool {
    if selected {
        rect.w > 0.0 && rect.h > 0.0
    } else {
        rect.w >= 1.5 && rect.h >= 1.5
    }
}

fn tile_border_width(selected: bool, min_dim: f32) -> f32 {
    if selected {
        2.0
    } else if min_dim < 6.0 {
        0.0
    } else {
        1.0
    }
}

/// Font size, line height and whether the size is shown for a tile label.
fn label_tier(rect: Rect, depth: u8) -> Option<(f32, f32, bool)> {
    let (w, h) = (rect.w, rect.h);
    if depth == 0 {
        if w >= 520.0 && h >= 150.0 {
            Some((22.0, 26.0, true))
        } else if w >= 300.0 && h >= 84.0 {
            Some((16.0, 20.0, true))
        } else if w >= 160.0 && h >= 48.0 {
            Some((13.0, 16.0, w >= 190.0))
        } else if w >= 96.0 && h >= 28.0 {
            Some((11.0, 14.0, false))
        } else if w >= 46.0 && h >= 16.0 {
            Some((10.0, 12.0, false))
        } else {
            None
        }
    } else if w >= 320.0 && h >= 96.0 {
        Some((15.0, 18.0, w >= 190.0))
    } else if w >= 160.0 && h >= 40.0 {
        Some((12.0, 15.0, w >= 190.0 && h >= 40.0))
    } else if w >= 84.0 && h >= 22.0 {
        Some((10.5, 13.0, false))
    } else if w >= 38.0 && h >= 15.0 {
        Some((9.5, 11.0, false))
    } else {
        None
    }
}

fn label_candidate_order(a: &LabelCandidate, b: &LabelCandidate) -> std::cmp::Ordering {
    b.area
        .total_cmp(&a.area)
        .then(a.depth.cmp(&b.depth))
        .then(a.rect.x.total_cmp(&b.rect.x))
        .then(a.rect.y.total_cmp(&b.rect.y))
}

impl LabelCandidate {
    fn label_spec(&self, selected: bool) -> LabelSpec {
        let text = if selected {
            let mut prefixed = String::with_capacity(self.text.len() + 4);
            prefixed.push_str("▸ ");
            prefixed.push_str(&self.text);
            SharedString::from(prefixed)
        } else {
            self.text.clone()
        };
        let (color, weight) = if selected {
            (self.selected_color, self.selected_weight)
        } else {
            (self.color, self.weight)
        };
        LabelSpec {
            centered: self.centered,
            second_line: self.second_line.clone(),
            rect: self.rect,
            text,
            font_px: self.font_px,
            line_px: self.line_px,
            color,
            weight,
        }
    }
}

/// Picks up to [`MAX_MAP_LABELS`] labels from pre-sorted base candidates.
/// The selected candidate always comes first when it has a label.
fn select_map_labels(candidates: &[LabelCandidate], selected: Option<NodeId>) -> Vec<LabelSpec> {
    let selected_tile = selected.map(TileId::Node);
    let selected_index =
        selected_tile.and_then(|tile| candidates.iter().position(|candidate| candidate.id == tile));
    let mut labels = Vec::with_capacity(MAX_MAP_LABELS.min(candidates.len()));
    if let Some(index) = selected_index {
        labels.push(candidates[index].label_spec(true));
    }
    for (index, candidate) in candidates.iter().enumerate() {
        if labels.len() >= MAX_MAP_LABELS {
            break;
        }
        if Some(index) == selected_index {
            continue;
        }
        labels.push(candidate.label_spec(false));
    }
    labels
}

fn selected_paint_index(paints: &[TilePaint], selected: Option<NodeId>) -> Option<usize> {
    let tile = selected.map(TileId::Node)?;
    paints.iter().position(|paint| paint.id == tile)
}

fn tile_measure(size: &str, share: Option<u16>) -> String {
    match share {
        Some(0) => format!("{size} · <0,1%"),
        Some(n) => format!("{size} · {},{}%", n / 10, n % 10),
        None => size.to_owned(),
    }
}

fn with_files(measure: String, files: Option<u64>) -> String {
    match files {
        Some(n) => format!("{measure} · {} pl.", format_count(n)),
        None => measure,
    }
}

fn file_caption(name: &str, width: f32, font: f32) -> String {
    let capacity = ((width - 12.) / (font * 0.59)) as usize;
    if capacity < 8 || name.chars().count() <= capacity {
        return name.to_owned();
    }
    let tail = (capacity / 2).min(9);
    let start = name.char_indices().nth(capacity - tail - 1).unwrap().0;
    let end = name.char_indices().rev().nth(tail - 1).unwrap().0;
    format!("{}…{}", &name[..start], &name[end..])
}

fn folder_caption(name: &str, measure: &str, width: f32, font: f32) -> String {
    let capacity = ((width - 14.) / (font * 0.59)) as usize;
    let available = capacity.saturating_sub(measure.chars().count() + 3);
    if available < 3 {
        return name.to_owned();
    }
    if name.chars().count() > available {
        let prefix: String = name.chars().take(available - 1).collect();
        format!("{prefix}… · {measure}")
    } else {
        format!("{name} · {measure}")
    }
}

fn build_map_base(model: &AppModel, snapshot: &NestedSnapshot, counts: bool) -> MapBase {
    let tiles = snapshot.tiles();
    let tile_count = tiles.len();
    let other_count = snapshot.other().map_or(0, |other| other.len());
    let mut paints = Vec::with_capacity(tile_count);
    let mut candidates = Vec::new();
    for tile in tiles {
        if !(tile.rect.w > 0.0 && tile.rect.h > 0.0) {
            continue;
        }
        let is_other = matches!(tile.id, TileId::Other);
        let (name, size_text, is_dir, share, expanded) = match tile.id {
            TileId::Node(id) => match model.tile_meta(id) {
                Some(meta) => (
                    meta.name.as_str(),
                    meta.size_text.as_str(),
                    meta.is_dir,
                    meta.share_tenths,
                    meta.expanded,
                ),
                None => ("", "", false, None, false),
            },
            TileId::Other => ("", "", false, None, false),
        };
        let base_fill = tile_fill(is_other, is_dir, tile.depth, name);
        let category = if is_other {
            GROUP_FILL
        } else {
            default_fill(tile_kind(name, is_dir))
        };
        let extension = raw_extension(name)
            .filter(|_| !is_dir && !is_other)
            .map_or(0, extension_key);
        let files = match tile.id {
            TileId::Node(id) if counts && is_dir && tile.rect.w >= 150. => {
                model.tile_meta(id).map(|meta| meta.files)
            }
            _ => None,
        };
        let fill_u32 = if is_dir {
            let tone = name
                .bytes()
                .rev()
                .take(16)
                .fold(0usize, |x, b| x.wrapping_mul(31).wrapping_add(b as usize))
                % 5;
            let base = if base_fill == FOLDER_FILL {
                [FOLDER_FILL, 0x76513E, 0x805046, 0x756039, 0x785339][tone]
            } else {
                darken(base_fill, tone as u32 * 0x030303)
            };
            darken(base, u32::from(tile.depth.min(3)) * 0x0B0906)
        } else if !is_other {
            // Subtle variations separate adjacent files even when their borders are culled.
            let shade = name
                .bytes()
                .rev()
                .take(12)
                .fold(0u32, |v, b| v.wrapping_mul(31).wrapping_add(u32::from(b)))
                % 4;
            darken(base_fill, shade * 0x030403)
        } else {
            base_fill
        };
        let fill = color(fill_u32);
        let selected_fill = if is_dir { color(0x765122) } else { fill };
        let border = color(tile_border_color(false, is_other, tile.depth));
        let border_width = tile_border_width(false, tile.rect.w.min(tile.rect.h));
        paints.push(TilePaint {
            category,
            extension,
            id: tile.id,
            rect: tile.rect,
            fill,
            selected_fill,
            border,
            border_width,
            paint_visible: tile_paint_visible(tile.rect, false),
        });
        let Some((font_px, line_px, show_size)) = label_tier(tile.rect, tile.depth) else {
            continue;
        };
        let mut label_rect = tile.rect;
        if expanded {
            label_rect.h = model.map_header_height(tile.rect).min(tile.rect.h);
        }
        if label_rect.h < 16. || label_rect.w < 48. {
            continue;
        }
        let line_px = line_px.clamp(14., 23.).min(label_rect.h - 2.);
        let font_px = font_px.clamp(11.5, 19.).min(line_px - 2.);
        let two_lines =
            !expanded && !is_other && tile.rect.w >= 78. && tile.rect.h >= line_px + 21.;
        let text = if is_other {
            format!("Pozostałe ({other_count})")
        } else if is_dir && !two_lines && (show_size || tile.rect.w >= 108.) {
            let measure = with_files(
                tile_measure(size_text, share.filter(|_| tile.rect.w >= 210.)),
                files.filter(|_| tile.rect.w >= 260.),
            );
            folder_caption(name, &measure, tile.rect.w, font_px)
        } else if !is_dir {
            file_caption(name, tile.rect.w, font_px)
        } else {
            name.to_owned()
        };
        let weight = if is_dir {
            FontWeight::SEMIBOLD
        } else {
            FontWeight::MEDIUM
        };
        let label_color = if is_dir { 0xFFF1D8 } else { INK };
        let selected_color = label_color;
        candidates.push(LabelCandidate {
            id: tile.id,
            centered: is_dir,
            second_line: two_lines.then(|| {
                let measure = tile_measure(size_text, share.filter(|_| tile.rect.w >= 145.));
                with_files(measure, files.filter(|_| tile.rect.w >= 200.)).into()
            }),
            rect: label_rect,
            text: text.into(),
            font_px,
            line_px,
            color: label_color,
            weight,
            selected_color,
            selected_weight: FontWeight::SEMIBOLD,
            area: tile.rect.w * tile.rect.h,
            depth: tile.depth,
        });
    }
    candidates.sort_unstable_by(label_candidate_order);
    MapBase {
        version: model.map_version(),
        paints,
        labels: candidates,
        aria_label: format!(
            "Mapa zajętości: {tile_count} kafli. Kliknij kafel, aby zaznaczyć; podwójny klik na folderze otwiera folder, a na pliku otwiera plik w domyślnej aplikacji. Pełna lista wpisów jest w widoku listy."
        )
        .into(),
        other_pattern: gpui::pattern_slash(color(0x5D7183), 1., 7.),
    }
}

fn map_legend(fill: u32, name: &'static str) -> Div {
    div()
        .flex()
        .items_center()
        .gap(px(5.))
        .text_color(color(INK_MUTED))
        .child(div().size(px(11.)).bg(color(fill)))
        .child(name)
}

fn view_header(left: impl IntoElement, right: Option<&'static str>) -> Div {
    let mut header = div()
        .flex()
        .flex_none()
        .items_center()
        .justify_between()
        .w_full()
        .h(px(LIST_HEADER_HEIGHT))
        .px(px(8.))
        .border_b_1()
        .border_color(color(LINE))
        .text_size(px(12.))
        .text_color(color(INK_DIM))
        .child(div().min_w_0().truncate().child(left));
    if let Some(right) = right {
        header = header.child(div().flex_none().child(right));
    }
    header
}

fn map_placeholder(message: &'static str) -> Div {
    div()
        .p(px(16.))
        .text_size(px(12.))
        .text_color(color(INK_MUTED))
        .child(message)
}

fn elapsed_label(text: &str) -> String {
    format!("Czas: {text}")
}

fn levels_text(levels: u8) -> String {
    format!(
        "{levels} {}",
        if levels == 1 { "poziom" } else { "poziomy" }
    )
}

/// "Udział: 12,3% z dopasowanych" for the details panel.
fn share_caption(share: Share) -> String {
    format!("Udział: {:.1}% z dopasowanych", share.fraction() * 100.0).replace('.', ",")
}

/// Selection-bar size and share line: "1,5 KiB  ·  12,5%".
fn selection_info_text(size: SizeState, share: Option<Share>) -> String {
    let mut info = String::new();
    if let SizeState::Known(bytes) = size {
        info.push_str(&format_bytes(u128::from(bytes)));
    }
    if let Some(share) = share {
        let start = info.len();
        let _ = write!(info, "  ·  {:.1}%", share.fraction() * 100.0);
        if let Some(dot) = info[start..].find('.') {
            let at = start + dot;
            info.replace_range(at..=at, ",");
        }
    }
    info
}

fn scan_button_label(has_result: bool, has_generation: bool, scanning: bool) -> &'static str {
    if has_result || (has_generation && !scanning) {
        "Skanuj ponownie"
    } else {
        "Skanuj"
    }
}

fn filter_bar_text(
    summary: &str,
    error: Option<&str>,
    filter_active: bool,
    matched_empty: bool,
    unresolved_empty: bool,
) -> (String, bool) {
    if let Some(error) = error {
        return (format!("Błąd: {error}"), true);
    }
    if filter_active && matched_empty && unresolved_empty {
        return ("Brak dopasowań w odczytanych danych.".to_string(), false);
    }
    (summary.to_string(), false)
}

fn empty_map_message(filter_active: bool, folder_exists: bool, has_rows: bool) -> &'static str {
    if filter_active {
        "Brak dopasowań w odczytanych danych."
    } else if folder_exists && has_rows {
        "Brak wpisów o znanym dodatnim rozmiarze."
    } else {
        "Brak danych do narysowania mapy."
    }
}

fn list_empty_kind(
    scanning: bool,
    total_entries: usize,
    filter_active: bool,
    coverage_full: bool,
    issue_count: usize,
    status: ScanPhase,
) -> ListEmptyKind {
    if scanning && total_entries == 0 {
        ListEmptyKind::Scanning
    } else if filter_active {
        ListEmptyKind::NoMatches
    } else if !coverage_full
        && total_entries == 0
        && (issue_count > 0 || status != ScanPhase::Complete)
    {
        ListEmptyKind::NoEntries
    } else {
        ListEmptyKind::EmptyFolder
    }
}

/// Returns the status dot colour and the phase label colour.
fn phase_colors(phase: Option<ScanPhase>) -> (u32, u32) {
    match phase {
        None => (INK_DIM, INK_MUTED),
        Some(ScanPhase::Scanning | ScanPhase::Cancelling) => (LINK, INK_MUTED),
        Some(ScanPhase::Complete) => (SUCCESS, INK_MUTED),
        Some(ScanPhase::Partial) => (WARNING, INK_MUTED),
        Some(ScanPhase::Canceled) => (INK_DIM, INK_MUTED),
        Some(ScanPhase::RootFailed) => (ERROR, ERROR),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "requires a synthetic --scale directory in DISK_MAP_FIXTURE"]
    fn measure_dense_map() {
        use crate::app::FilterField;
        use crate::profile::current_memory;
        use std::time::Instant;

        fn median(mut samples: Vec<Duration>) -> Duration {
            samples.sort();
            samples[samples.len() / 2]
        }

        let path = std::env::var("DISK_MAP_FIXTURE").unwrap();
        let mut model = AppModel::with_source(path, 4);
        assert!(model.start_scan());
        model.wait_for_scan();
        let files = model.status_view().files;
        assert!(files >= 100_000);
        let start_mem = current_memory();
        eprintln!(
            "DENSE source files={files} ws={} peak_ws={} private={} peak_private={}",
            start_mem.working_set_bytes,
            start_mem.peak_working_set_bytes,
            start_mem.private_bytes,
            start_mem.peak_private_bytes
        );

        for (levels, width, height) in [
            (2u8, 1920f32, 1080f32),
            (4, 1920.0, 1080.0),
            (4, 3840.0, 2160.0),
        ] {
            // Clearing an active filter rebuilds the view cache, so the first
            // visible_rows call below starts with a cold visible-window cache.
            model.clear_filter();
            model.set_map_levels(levels);
            let mem_base = current_memory();
            let base_ws = mem_base.working_set_bytes;

            // Unfiltered layout: distinct viewport widths bypass the app's
            // recent-layout cache so every sample is a fresh build.
            let mut layout_times = Vec::with_capacity(5);
            for i in 0..5 {
                let start = Instant::now();
                let key = model
                    .ensure_layout(width + i as f32 + 0.5, height, 1.)
                    .unwrap();
                std::hint::black_box((key, model.layout()));
                layout_times.push(start.elapsed());
            }
            let layout_median = median(layout_times);
            let start = Instant::now();
            model.ensure_layout(width, height, 1.).unwrap();
            let layout_exact = start.elapsed();
            let snapshot = model.layout().unwrap();
            let tile_count = snapshot.tiles().len();
            let after_layout = current_memory().working_set_bytes;

            // MapBase: selection-independent tile/label data for the snapshot.
            let mut base_times = Vec::with_capacity(5);
            let mut built_base = None;
            for _ in 0..5 {
                let start = Instant::now();
                let built = build_map_base(&model, snapshot, false);
                base_times.push(start.elapsed());
                built_base = Some(built);
            }
            let map_base = Rc::new(built_base.unwrap());
            let base_median = median(base_times);
            let after_base = current_memory().working_set_bytes;

            // Selection change: only MapCache is rebuilt over the shared MapBase.
            let selected_node = map_base.paints.iter().find_map(|paint| match paint.id {
                TileId::Node(id) => Some(id),
                TileId::Other => None,
            });
            let mut clear_selection_times = Vec::with_capacity(10);
            for _ in 0..10 {
                let start = Instant::now();
                let cache = MapCache::new(Rc::clone(&map_base), None);
                std::hint::black_box(&cache);
                clear_selection_times.push(start.elapsed());
            }
            let mut select_times = Vec::with_capacity(10);
            for _ in 0..10 {
                let start = Instant::now();
                let cache = MapCache::new(Rc::clone(&map_base), selected_node);
                std::hint::black_box(&cache);
                select_times.push(start.elapsed());
            }
            let cache = MapCache::new(Rc::clone(&map_base), None);
            let selected_cache = MapCache::new(Rc::clone(&map_base), selected_node);
            let after_selection = current_memory().working_set_bytes;
            assert!(tile_count <= crate::layout::TILE_TARGET);
            assert!(cache.labels.len() <= MAX_MAP_LABELS);
            assert!(selected_cache.labels.len() <= MAX_MAP_LABELS);

            // Hit-testing across the viewport, without changing the selection.
            let start = Instant::now();
            for i in 0..10_000usize {
                std::hint::black_box(model.hit_test_tile(
                    (i * 37 % width as usize) as f32,
                    (i * 71 % height as usize) as f32,
                ));
            }
            let hit_10k = start.elapsed();

            // List rows: first call populates the visible-window cache, the
            // second call returns the cached Rc.
            let row_count = model.row_count();
            let row_range = 0..row_count.min(40);
            let start = Instant::now();
            let first_rows = model.visible_rows(row_range.clone());
            let list_first = start.elapsed();
            let start = Instant::now();
            let cached_rows = model.visible_rows(row_range);
            let list_cached = start.elapsed();
            std::hint::black_box((&first_rows, &cached_rows));
            let after_rows = current_memory().working_set_bytes;

            // Active filter: set_filter_field rebuilds the filtered view, and
            // the next ensure_layout builds a fresh filtered layout + MapBase.
            // Scale fixtures name their top-level folders `d###`, so "d"
            // matches the root children on every fixture size.
            let start = Instant::now();
            model.set_filter_field(FilterField::Name, "d");
            let filter_apply = start.elapsed();
            let after_filter = current_memory().working_set_bytes;
            let start = Instant::now();
            model.ensure_layout(width, height, 1.).unwrap();
            let layout_filtered = start.elapsed();
            let filtered_snapshot = model.layout().unwrap();
            let filtered_tiles = filtered_snapshot.tiles().len();
            let start = Instant::now();
            let filtered_base = build_map_base(&model, filtered_snapshot, false);
            let base_filtered = start.elapsed();
            let filtered_paints = filtered_base.paints.len();
            let filtered_labels = filtered_base.labels.len();
            let filtered_rows = model.row_count();
            assert!(filtered_rows > 0, "filter \"d\" should match scale dirs");
            std::hint::black_box((filtered_tiles, filtered_paints, filtered_labels));
            let after_filtered = current_memory().working_set_bytes;

            eprintln!(
                "DENSE levels={levels} viewport={width}x{height} tiles={tile_count} paints={} labels={} selected_labels={} filtered(tiles={filtered_tiles} paints={filtered_paints} labels={filtered_labels} rows={filtered_rows})",
                map_base.paints.len(),
                cache.labels.len(),
                selected_cache.labels.len(),
            );
            eprintln!(
                "DENSE_TIMES levels={levels} viewport={width}x{height} layout_median={layout_median:?} layout_exact={layout_exact:?} map_base_median={base_median:?} select_none_median={:?} select_node_median={:?} hit_10k={hit_10k:?} visible_first={list_first:?} visible_cached={list_cached:?} rows={row_count} filter_apply={filter_apply:?} layout_filtered={layout_filtered:?} map_base_filtered={base_filtered:?}",
                median(clear_selection_times),
                median(select_times),
            );
            let end_mem = current_memory();
            eprintln!(
                "DENSE_MEM levels={levels} viewport={width}x{height} base_ws={base_ws} delta(layout={} map_base={} selection={} rows={} filter={} filtered={}) peak_ws={} private={} peak_private={}",
                after_layout.saturating_sub(base_ws),
                after_base.saturating_sub(base_ws),
                after_selection.saturating_sub(base_ws),
                after_rows.saturating_sub(base_ws),
                after_filter.saturating_sub(base_ws),
                after_filtered.saturating_sub(base_ws),
                end_mem.peak_working_set_bytes,
                end_mem.private_bytes,
                end_mem.peak_private_bytes,
            );
        }
    }

    #[test]
    fn embedded_fonts_are_present() {
        assert_eq!(FONT_FILES.len(), 7);
        assert!(FONT_FILES.iter().all(|font| !font.is_empty()));
        assert_eq!(SANS, "IBM Plex Sans");
        assert_eq!(MONO, "JetBrains Mono NL");
    }

    #[test]
    fn columns_give_way_to_the_name() {
        let all = Columns {
            kind: true,
            files: true,
            share: true,
            allocated: true,
            modified: true,
        };
        assert_eq!(visible_columns(1200., all), all);
        let some = visible_columns(500., all);
        assert!(!some.modified && !some.files && some.allocated);
        let none = visible_columns(200., all);
        assert_eq!(
            none,
            Columns {
                kind: false,
                files: false,
                share: false,
                allocated: false,
                modified: false,
            }
        );
    }

    #[test]
    fn spotlight_and_colours_are_stable() {
        let pdf = Spotlight::Extension("PDF".into());
        assert!(pdf.covers(1, extension_key("pdf")) && !pdf.covers(1, extension_key("png")));
        assert!(!pdf.covers(1, 0));
        assert!(Spotlight::Category(5).covers(5, 0));
        assert_eq!(darken(0x010203, 0x050102), 0x000101);
        for kind in [TileKind::Folder, TileKind::Video, TileKind::Other] {
            assert_eq!(default_fill(kind), DEFAULT_FILLS[kind as usize]);
        }
        assert_eq!(with_files("1 B".into(), Some(1200)), "1 B · 1 200 pl.");
    }

    #[test]
    fn scan_button_label_switches_after_a_scan() {
        assert_eq!(scan_button_label(false, false, false), "Skanuj");
        assert_eq!(scan_button_label(false, false, true), "Skanuj");
        assert_eq!(scan_button_label(false, true, true), "Skanuj");
        assert_eq!(scan_button_label(false, true, false), "Skanuj ponownie");
        assert_eq!(scan_button_label(true, false, false), "Skanuj ponownie");
        assert_eq!(scan_button_label(true, true, false), "Skanuj ponownie");
    }

    #[test]
    fn filter_bar_prefers_error_then_no_matches() {
        assert_eq!(
            filter_bar_text("Rozmiar plików: 1 KiB", Some("zły próg"), true, true, true),
            ("Błąd: zły próg".to_string(), true)
        );
        assert_eq!(
            filter_bar_text("Rozmiar plików: 1 KiB", None, true, true, true),
            ("Brak dopasowań w odczytanych danych.".to_string(), false)
        );
        assert_eq!(
            filter_bar_text("Rozmiar plików: 1 KiB", None, true, true, false),
            ("Rozmiar plików: 1 KiB".to_string(), false)
        );
        assert_eq!(
            filter_bar_text("Brak danych", None, false, true, true),
            ("Brak danych".to_string(), false)
        );
    }

    #[test]
    fn empty_map_message_selects_the_reason() {
        assert_eq!(
            empty_map_message(true, true, true),
            "Brak dopasowań w odczytanych danych."
        );
        assert_eq!(
            empty_map_message(false, true, true),
            "Brak wpisów o znanym dodatnim rozmiarze."
        );
        assert_eq!(
            empty_map_message(false, true, false),
            "Brak danych do narysowania mapy."
        );
        assert_eq!(
            empty_map_message(false, false, true),
            "Brak danych do narysowania mapy."
        );
    }

    #[test]
    fn empty_list_kind_follows_scan_and_filter_state() {
        assert_eq!(
            list_empty_kind(true, 0, true, false, 0, ScanPhase::Scanning),
            ListEmptyKind::Scanning
        );
        assert_eq!(
            list_empty_kind(false, 10, true, true, 0, ScanPhase::Complete),
            ListEmptyKind::NoMatches
        );
        assert_eq!(
            list_empty_kind(false, 0, false, false, 1, ScanPhase::Partial),
            ListEmptyKind::NoEntries
        );
        assert_eq!(
            list_empty_kind(false, 0, false, false, 0, ScanPhase::Canceled),
            ListEmptyKind::NoEntries
        );
        assert_eq!(
            list_empty_kind(false, 0, false, false, 0, ScanPhase::Complete),
            ListEmptyKind::EmptyFolder
        );
        assert_eq!(
            list_empty_kind(false, 0, false, true, 0, ScanPhase::Complete),
            ListEmptyKind::EmptyFolder
        );
    }

    #[test]
    fn phase_colors_match_status_semantics() {
        assert_eq!(phase_colors(None), (INK_DIM, INK_MUTED));
        assert_eq!(phase_colors(Some(ScanPhase::Scanning)), (LINK, INK_MUTED));
        assert_eq!(phase_colors(Some(ScanPhase::Cancelling)), (LINK, INK_MUTED));
        assert_eq!(
            phase_colors(Some(ScanPhase::Complete)),
            (SUCCESS, INK_MUTED)
        );
        assert_eq!(phase_colors(Some(ScanPhase::Partial)), (WARNING, INK_MUTED));
        assert_eq!(
            phase_colors(Some(ScanPhase::Canceled)),
            (INK_DIM, INK_MUTED)
        );
        assert_eq!(phase_colors(Some(ScanPhase::RootFailed)), (ERROR, ERROR));
    }

    #[test]
    fn tile_kind_maps_representative_extensions() {
        let archive = [
            "zip", "rar", "7z", "tar", "gz", "xz", "bz2", "tgz", "iso", "cab",
        ];
        let video = [
            "mp4", "mkv", "avi", "mov", "wmv", "webm", "flv", "m4v", "mpg", "mpeg", "ts", "m2ts",
        ];
        let image = [
            "jpg", "jpeg", "png", "gif", "bmp", "webp", "tif", "tiff", "svg", "ico", "psd", "raw",
            "heic", "avif",
        ];
        let audio = [
            "mp3", "wav", "flac", "aac", "ogg", "wma", "m4a", "opus", "mid",
        ];
        let document = [
            "pdf", "doc", "docx", "xls", "xlsx", "ppt", "pptx", "txt", "md", "rtf", "odt", "ods",
            "odp", "csv",
        ];
        // `ts` appears in both Video and Code; the first category in the
        // mapping order (Video) wins and is asserted separately below.
        let code = [
            "rs", "py", "js", "tsx", "jsx", "c", "h", "cpp", "hpp", "cs", "java", "go", "rb",
            "php", "json", "toml", "yaml", "yml", "xml", "html", "css", "scss", "sh", "ps1", "bat",
            "cmd", "sql", "lock", "ini", "cfg",
        ];
        let application = [
            "exe", "dll", "msi", "sys", "bin", "so", "dylib", "com", "scr", "appx", "msix",
        ];
        let cases: [(&[&str], TileKind); 7] = [
            (&archive, TileKind::Archive),
            (&video, TileKind::Video),
            (&image, TileKind::Image),
            (&audio, TileKind::Audio),
            (&document, TileKind::Document),
            (&code, TileKind::Code),
            (&application, TileKind::Application),
        ];
        for (extensions, kind) in cases {
            for ext in extensions {
                assert_eq!(tile_kind(&format!("file.{ext}"), false), kind);
                assert_eq!(
                    tile_kind(&format!("FILE.{}", ext.to_uppercase()), false),
                    kind
                );
                assert_eq!(
                    tile_kind(
                        &format!("Mixed.{}", ext[..1].to_uppercase() + &ext[1..]),
                        false
                    ),
                    kind
                );
            }
        }

        assert_eq!(tile_kind("archive.tar.gz", false), TileKind::Archive);
        assert_eq!(tile_kind("ARCHIVE.TAR.GZ", false), TileKind::Archive);
        assert_eq!(tile_kind("stream.ts", false), TileKind::Video);
        assert_eq!(tile_kind("module.TS", false), TileKind::Video);
        assert_eq!(tile_kind(".gitignore", false), TileKind::Other);
        assert_eq!(tile_kind(".zip", false), TileKind::Other);
        assert_eq!(tile_kind("Makefile", false), TileKind::Other);
        assert_eq!(tile_kind("trailing.", false), TileKind::Other);
        assert_eq!(tile_kind("photo.unknown", false), TileKind::Other);
        assert_eq!(tile_kind("", false), TileKind::Other);
        assert_eq!(tile_kind(".zip", true), TileKind::Folder);
        assert_eq!(tile_kind("plain", true), TileKind::Folder);
        assert_eq!(tile_kind("movie.mp4", true), TileKind::Folder);
    }

    #[test]
    fn tile_colors_distinguish_categories_deterministically() {
        let samples = [
            ("folder", true, TileKind::Folder, FOLDER_FILL),
            ("a.zip", false, TileKind::Archive, FILL_ARCHIVE),
            ("a.mkv", false, TileKind::Video, FILL_VIDEO),
            ("a.png", false, TileKind::Image, FILL_IMAGE),
            ("a.flac", false, TileKind::Audio, FILL_AUDIO),
            ("a.pdf", false, TileKind::Document, FILL_DOCUMENT),
            ("a.rs", false, TileKind::Code, FILL_CODE),
            ("a.exe", false, TileKind::Application, FILL_APPLICATION),
            ("a.unknown", false, TileKind::Other, FILL_OTHER),
        ];
        let mut fills = std::collections::BTreeSet::new();
        for (name, is_dir, kind, fill) in samples {
            assert_eq!(tile_kind(name, is_dir), kind);
            assert_eq!(tile_fill(false, is_dir, 0, name), fill);
            assert_eq!(tile_fill(false, is_dir, 2, name), fill);
            assert_eq!(
                tile_fill(false, is_dir, 0, name),
                tile_fill(false, is_dir, 1, name)
            );
            assert!(fills.insert(fill), "fill {fill:#08X} is not distinct");
        }
        // Uppercase spelling resolves to the same deterministic colour.
        assert_eq!(
            tile_fill(false, false, 0, "PHOTO.JPG"),
            tile_fill(false, false, 0, "photo.jpg")
        );
    }

    #[test]
    fn tile_colors_follow_kind_depth_and_selection() {
        assert_eq!(tile_fill(true, false, 0, "a.zip"), GROUP_FILL);
        assert_eq!(tile_fill(true, true, 0, "folder"), GROUP_FILL);
        assert_eq!(tile_fill(false, true, 0, "folder"), FOLDER_FILL);
        assert_eq!(tile_fill(false, true, 1, "folder"), FOLDER_FILL);
        assert_eq!(tile_fill(false, true, 2, "folder"), FOLDER_FILL);
        assert_eq!(tile_fill(false, false, 0, "a.zip"), FILL_ARCHIVE);
        assert_eq!(tile_fill(false, false, 1, "a.mp4"), FILL_VIDEO);
        assert_eq!(tile_fill(false, false, 1, "a.png"), FILL_IMAGE);
        assert_eq!(tile_fill(false, false, 2, "a.mp3"), FILL_AUDIO);
        assert_eq!(tile_fill(false, false, 0, "a.pdf"), FILL_DOCUMENT);
        assert_eq!(tile_fill(false, false, 1, "a.rs"), FILL_CODE);
        assert_eq!(tile_fill(false, false, 1, "a.exe"), FILL_APPLICATION);
        assert_eq!(tile_fill(false, false, 1, "a.unknown"), FILL_OTHER);
        assert_eq!(tile_fill(false, false, 1, ""), FILL_OTHER);

        assert_eq!(tile_border_color(true, false, 2), SELECTED_EDGE);
        assert_eq!(tile_border_color(true, true, 0), SELECTED_EDGE);
        assert_eq!(tile_border_color(false, true, 1), CANVAS);
        assert_eq!(tile_border_color(false, false, 0), CANVAS);
        assert_eq!(tile_border_color(false, false, 1), LINE);

        assert_eq!(tile_border_width(true, 2.0), 2.0);
        assert_eq!(tile_border_width(false, 8.0), 1.0);
    }

    fn label_candidate(id: TileId, text: &str, rect: Rect, depth: u8) -> LabelCandidate {
        let (font_px, line_px) = label_tier(rect, depth)
            .map(|(font, line, _)| (font, line))
            .unwrap_or((10.0, 12.0));
        LabelCandidate {
            id,
            centered: false,
            second_line: None,
            rect,
            text: text.to_string().into(),
            font_px,
            line_px,
            color: INK,
            weight: FontWeight::NORMAL,
            selected_color: INK,
            selected_weight: FontWeight::SEMIBOLD,
            area: rect.w * rect.h,
            depth,
        }
    }

    #[test]
    fn popup_avoids_pointer_and_stays_inside_map() {
        assert_eq!(popup_origin((5., 10.), 800., 600., 324., 112.), (21., 26.));
        assert_eq!(
            popup_origin((799., 599.), 800., 600., 324., 112.),
            (459., 471.)
        );
        assert_eq!(popup_origin((100., 50.), 200., 100., 200., 100.), (0., 0.));
    }

    #[test]
    fn tile_size_and_share_remain_readable() {
        assert_eq!(tile_measure("2,0 GiB", Some(123)), "2,0 GiB · 12,3%");
        assert_eq!(tile_measure("1 B", Some(0)), "1 B · <0,1%");
        assert_eq!(tile_measure("1 B", None), "1 B");
        let caption = folder_caption("Łódź i bardzo długi folder", "2,0 GiB", 120., 10.);
        assert!(caption.ends_with("… · 2,0 GiB"));
    }

    #[test]
    fn label_tier_scales_for_large_tiles() {
        let rect = |w, h| Rect {
            x: 0.0,
            y: 0.0,
            w,
            h,
        };
        assert_eq!(label_tier(rect(600.0, 400.0), 0), Some((22.0, 26.0, true)));
        assert_eq!(label_tier(rect(520.0, 150.0), 0), Some((22.0, 26.0, true)));
        assert_eq!(label_tier(rect(519.0, 150.0), 0), Some((16.0, 20.0, true)));
        assert_eq!(label_tier(rect(320.0, 120.0), 0), Some((16.0, 20.0, true)));
        assert_eq!(label_tier(rect(180.0, 60.0), 0), Some((13.0, 16.0, false)));
        assert_eq!(label_tier(rect(200.0, 60.0), 0), Some((13.0, 16.0, true)));
        assert_eq!(label_tier(rect(100.0, 32.0), 0), Some((11.0, 14.0, false)));
        assert_eq!(label_tier(rect(56.0, 18.0), 0), Some((10.0, 12.0, false)));
        assert_eq!(label_tier(rect(40.0, 20.0), 0), None);

        assert_eq!(label_tier(rect(340.0, 110.0), 1), Some((15.0, 18.0, true)));
        assert_eq!(label_tier(rect(200.0, 40.0), 1), Some((12.0, 15.0, true)));
        assert_eq!(label_tier(rect(160.0, 40.0), 1), Some((12.0, 15.0, false)));
        assert_eq!(label_tier(rect(150.0, 40.0), 1), Some((10.5, 13.0, false)));
        assert_eq!(label_tier(rect(100.0, 30.0), 1), Some((10.5, 13.0, false)));
        assert_eq!(label_tier(rect(50.0, 18.0), 1), Some((9.5, 11.0, false)));
        assert_eq!(label_tier(rect(30.0, 10.0), 1), None);
    }

    #[test]
    fn map_culling_hides_slivers_and_borders() {
        let rect = |w, h| Rect {
            x: 0.0,
            y: 0.0,
            w,
            h,
        };
        assert!(!tile_paint_visible(rect(1.4, 100.0), false));
        assert!(!tile_paint_visible(rect(100.0, 1.4), false));
        assert!(tile_paint_visible(rect(1.5, 1.5), false));
        assert!(!tile_paint_visible(rect(0.0, 0.0), true));
        assert!(tile_paint_visible(rect(0.5, 0.5), true));

        assert_eq!(tile_border_width(true, 2.0), 2.0);
        assert_eq!(tile_border_width(false, 2.0), 0.0);
        assert_eq!(tile_border_width(false, 6.0), 1.0);
        assert_eq!(tile_border_width(false, 100.0), 1.0);
    }

    #[test]
    fn map_labels_are_capped_and_prioritise_large_tiles() {
        let tree = crate::tree::Tree::new();
        let selected = tree.root();
        let mut candidates = Vec::new();
        for index in 0..300_u32 {
            let width = 60.0 + index as f32;
            candidates.push(label_candidate(
                TileId::Other,
                &format!("tile-{index}"),
                Rect {
                    x: index as f32 * 10.0,
                    y: 0.0,
                    w: width,
                    h: 20.0,
                },
                0,
            ));
        }
        candidates.push(label_candidate(
            TileId::Node(selected),
            "selected",
            Rect {
                x: 0.0,
                y: 100.0,
                w: 56.0,
                h: 18.0,
            },
            0,
        ));
        candidates.sort_unstable_by(label_candidate_order);
        let labels = select_map_labels(&candidates, Some(selected));
        assert_eq!(labels.len(), MAX_MAP_LABELS);
        assert_eq!(labels[0].text.as_ref(), "▸ selected");
        assert_eq!(labels[0].weight, FontWeight::SEMIBOLD);
        assert!(labels.iter().any(|label| label.text.as_ref() == "tile-199"));
        assert!(!labels.iter().any(|label| label.text.as_ref() == "tile-0"));
    }

    #[test]
    fn selection_updates_only_selected_tile_and_label() {
        let mut tree = crate::tree::Tree::new();
        let selected = tree.root();
        let other_node = tree.add_dir(selected, &[b'x' as u16]);
        let rect = |x: f32, w: f32| Rect {
            x,
            y: 0.0,
            w,
            h: 30.0,
        };
        let paints = vec![
            TilePaint {
                extension: 0,
                category: GROUP_FILL,
                id: TileId::Other,
                rect: rect(0.0, 100.0),
                fill: color(FILL_OTHER),
                selected_fill: color(FILL_OTHER),
                border: color(LINE),
                border_width: 1.0,
                paint_visible: true,
            },
            TilePaint {
                extension: 0,
                category: FOLDER_FILL,
                id: TileId::Node(selected),
                rect: rect(100.0, 80.0),
                fill: color(FOLDER_FILL),
                selected_fill: color(0x765122),
                border: color(LINE),
                border_width: 1.0,
                paint_visible: false,
            },
        ];
        let mut labels = vec![
            label_candidate(TileId::Other, "Pozostałe", rect(0.0, 100.0), 0),
            label_candidate(TileId::Node(selected), "folder", rect(100.0, 80.0), 0),
        ];
        labels.sort_unstable_by(label_candidate_order);
        let base_labels = labels.clone();

        assert_eq!(selected_paint_index(&paints, None), None);
        assert_eq!(selected_paint_index(&paints, Some(other_node)), None);
        assert_eq!(selected_paint_index(&paints, Some(selected)), Some(1));

        let without = select_map_labels(&labels, None);
        assert_eq!(without.len(), 2);
        assert!(without.iter().all(|label| !label.text.starts_with("▸ ")));

        let with = select_map_labels(&labels, Some(selected));
        assert_eq!(labels, base_labels);
        assert_eq!(with[0].text.as_ref(), "▸ folder");
        assert_eq!(with[0].weight, FontWeight::SEMIBOLD);
        assert_eq!(with[0].color, INK);
        assert_eq!(with[1].text.as_ref(), "Pozostałe");
        assert_eq!(with[1].weight, FontWeight::NORMAL);
    }

    #[test]
    fn tile_kind_handles_dots_spaces_case_and_non_ascii_extensions() {
        assert_eq!(tile_kind(".gitignore", false), TileKind::Other);
        assert_eq!(tile_kind("a.", false), TileKind::Other);
        assert_eq!(tile_kind("plik.JPG", false), TileKind::Image);
        assert_eq!(tile_kind("plik.zip ", false), TileKind::Archive);
        assert_eq!(tile_kind("plik.ß", false), TileKind::Other);
        assert_eq!(tile_kind("plik.é", false), TileKind::Other);
        assert_eq!(raw_extension(".gitignore"), None);
        assert_eq!(raw_extension("a."), None);
        assert_eq!(raw_extension("plik.JPG"), Some("JPG"));
        assert_eq!(raw_extension("plik.zip "), Some("zip"));
        assert_eq!(raw_extension("plik.ß"), Some("ß"));
    }

    #[test]
    fn double_click_action_opens_folders_and_files() {
        let id = crate::tree::Tree::new().root();
        assert_eq!(
            double_click_action(Some(TileId::Node(id)), Some(true)),
            DoubleClickAction::OpenFolder
        );
        assert_eq!(
            double_click_action(Some(TileId::Node(id)), Some(false)),
            DoubleClickAction::OpenFile
        );
        assert_eq!(
            double_click_action(Some(TileId::Node(id)), None),
            DoubleClickAction::None
        );
        assert_eq!(
            double_click_action(Some(TileId::Other), Some(true)),
            DoubleClickAction::None
        );
        assert_eq!(
            double_click_action(Some(TileId::Other), Some(false)),
            DoubleClickAction::None
        );
        assert_eq!(
            double_click_action(Some(TileId::Other), None),
            DoubleClickAction::None
        );
        assert_eq!(
            double_click_action(None, Some(true)),
            DoubleClickAction::None
        );
        assert_eq!(
            double_click_action(None, Some(false)),
            DoubleClickAction::None
        );
        assert_eq!(double_click_action(None, None), DoubleClickAction::None);
    }

    #[test]
    fn elapsed_label_formats_prefix() {
        assert_eq!(elapsed_label("1,2 s"), "Czas: 1,2 s");
        assert_eq!(elapsed_label("0 ms"), "Czas: 0 ms");
    }

    #[test]
    fn badge_text_truncates_long_extensions() {
        assert_eq!(badge_text("PDF").as_str(), "PDF");
        assert_eq!(badge_text("ABCDEFGH").as_str(), "ABCDEFGH");
        assert_eq!(badge_text("ABCDEFGHI").as_str(), "ABCDEFG…");
    }

    #[test]
    fn tile_and_badge_share_extension_parity() {
        assert_eq!(tile_kind("film. mp4", false), TileKind::Video);
        assert_eq!(tile_kind("film.mp4 ", false), TileKind::Video);
        assert_eq!(
            row_badge("film. mp4", false, Some("MP4")).1,
            Some(FILL_VIDEO)
        );
        assert_eq!(
            details_kind_badge("raport.pdf", false),
            ("Plik".to_string(), Some("PDF".to_string()))
        );
    }

    #[test]
    fn row_aria_marks_selection_kind_and_unresolved() {
        assert_eq!(
            row_aria(true, true, "folder", None, "1,5 GiB", false),
            "▸ Katalog folder 1,5 GiB"
        );
        assert_eq!(
            row_aria(false, false, "a.bin", None, "12 B", false),
            "Plik a.bin 12 B"
        );
        assert_eq!(
            row_aria(false, false, "b.bin", None, "Rozmiar nieznany", true),
            "Plik b.bin Rozmiar nieznany · nierozstrzygnięte"
        );
        assert_eq!(
            row_aria(false, false, "raport.pdf", Some("PDF"), "12 B", false),
            "Plik PDF raport.pdf 12 B"
        );
    }

    #[test]
    fn row_badge_uses_category_color_for_extensions() {
        assert_eq!(row_badge("folder", true, None), ("Katalog", None));
        assert_eq!(
            row_badge("folder.mp4", true, Some("MP4")),
            ("Katalog", None)
        );
        assert_eq!(
            row_badge("film.mp4", false, Some("MP4")),
            ("MP4", Some(FILL_VIDEO))
        );
        assert_eq!(
            row_badge("raport.pdf", false, Some("PDF")),
            ("PDF", Some(FILL_DOCUMENT))
        );
        assert_eq!(
            row_badge("backup.zip", false, Some("ZIP")),
            ("ZIP", Some(FILL_ARCHIVE))
        );
        assert_eq!(row_badge("unknown", false, None), ("Plik", None));
    }

    #[test]
    fn field_caption_marks_only_focused_known_labels() {
        assert_eq!(field_caption("Nazwa", false), "Nazwa");
        assert_eq!(field_caption("Nazwa", true), "▸ Nazwa");
        assert_eq!(field_caption("Źródło", true), "▸ Źródło");
        assert_eq!(field_caption("Rozszerzenie", true), "▸ Rozszerzenie");
        assert_eq!(field_caption("Rozmiar", true), "▸ Rozmiar");
        assert_eq!(field_caption("Inne", true), "Inne");
    }

    #[test]
    fn drive_button_caches_label_and_aria() {
        let button = DriveButton::new("C:".to_string());
        assert_eq!(button.label.as_str(), "C:");
        assert_eq!(button.aria.as_str(), "Ustaw źródło na C:");
        assert_eq!(button.name, "C:");
    }

    #[test]
    fn toolbar_crumbs_match_compares_ids_and_labels() {
        let crumb = |id, label: &str| Crumb {
            id,
            label: label.to_string(),
        };
        let view = |id, label: &str| CrumbButton {
            id,
            label: SharedString::new(label),
            aria: SharedString::default(),
        };
        let tree = crate::tree::Tree::new();
        let root = tree.root();
        let cached = vec![view(root, "C:\\")];
        assert!(toolbar_crumbs_match(&cached, &[crumb(root, "C:\\")]));
        assert!(!toolbar_crumbs_match(&cached, &[crumb(root, "D:\\")]));
        assert!(!toolbar_crumbs_match(&cached, &[]));
    }

    #[test]
    fn selection_info_formats_size_and_share_with_commas() {
        assert_eq!(selection_info_text(SizeState::Known(1536), None), "1,5 KiB");
        let share = Share {
            numerator: 1,
            denominator: 8,
        };
        assert_eq!(
            selection_info_text(SizeState::Known(1536), Some(share)),
            "1,5 KiB  ·  12,5%"
        );
        assert_eq!(selection_info_text(SizeState::Unknown, None), "");
        assert_eq!(
            share_caption(Share {
                numerator: 123,
                denominator: 1000
            }),
            "Udział: 12,3% z dopasowanych"
        );
    }

    #[test]
    fn levels_text_keeps_singular_and_plural_forms() {
        assert_eq!(levels_text(1), "1 poziom");
        assert_eq!(levels_text(2), "2 poziomy");
        assert_eq!(levels_text(12), "12 poziomy");
    }

    #[test]
    fn status_texts_format_counts_and_labels() {
        let view = Rc::new(StatusView {
            phase_label: "Skanowanie".to_string(),
            show_result_detail: false,
            detail: "C:\\".to_string(),
            files: 18_204,
            directories: 1_002,
            bytes_text: "1 B".to_string(),
            can_cancel: true,
            can_start: false,
            has_result: false,
            issues: 0,
        });
        let texts = StatusTexts::build(Rc::clone(&view));
        assert_eq!(texts.phase_label.as_str(), "Skanowanie");
        assert_eq!(texts.detail.as_str(), "C:\\");
        assert_eq!(texts.files.as_str(), "18 204");
        assert_eq!(texts.directories.as_str(), "1 002");
    }

    #[test]
    fn row_aria_helpers_keep_selected_prefix() {
        let tree = crate::tree::Tree::new();
        let row = Row {
            allocated: None,
            modified: 0,
            files: 0,
            share: None,
            id: tree.root(),
            name: "folder".to_string(),
            is_dir: true,
            bytes: None,
            size_text: "1,5 GiB".to_string(),
            is_unresolved: false,
            in_map: true,
            extension: None,
        };
        let base = row_aria_for_row(&row, false);
        assert_eq!(base, "Katalog folder 1,5 GiB");
        assert_eq!(
            row_aria_selected(&SharedString::from(base)).as_str(),
            row_aria_for_row(&row, true)
        );
    }

    #[test]
    fn details_kind_badge_shows_extension_for_files() {
        assert_eq!(
            details_kind_badge("raport.pdf", false),
            ("Plik".to_string(), Some("PDF".to_string()))
        );
        assert_eq!(
            details_kind_badge("folder", true),
            ("Katalog".to_string(), None)
        );
        assert_eq!(
            details_kind_badge("folder.pdf", true),
            ("Katalog".to_string(), None)
        );
        assert_eq!(
            details_kind_badge("Makefile", false),
            ("Plik".to_string(), None)
        );
        assert_eq!(
            details_kind_badge("dokument.abcdefghi", false),
            ("Plik".to_string(), Some("ABCDEFGHI".to_string()))
        );
    }
}
