//! GPUI window for the disk analyzer.
//!
//! The view is a thin layer over [`AppModel`]: it renders the compact
//! dark chrome (top bar, toolbar, filter bar, nested map/list, details,
//! issues, status bar) and forwards clicks and keys to the model. No disk I/O
//! happens here.

use std::borrow::Cow;
use std::cell::Cell;
use std::ops::Range;
use std::path::PathBuf;
use std::process::ExitCode;
use std::rc::Rc;
use std::time::Duration;

use gpui::{
    AnyElement, App, Bounds, ClickEvent, Context, Div, Edges, ElementId, FocusHandle, FontWeight,
    Hsla, KeyDownEvent, MouseMoveEvent, Pixels, Render, Role, ScrollStrategy, SharedString,
    Stateful, TitlebarOptions, UniformListScrollHandle, Window, WindowBounds, WindowOptions,
    canvas, div, fill, point, prelude::*, px, rgb, size, transparent_black, uniform_list,
};

use crate::app::{
    AppModel, Focus, IssueRow, MAX_MAP_LEVELS, Row, Selection, ViewMode, format_bytes,
    format_count, normalized_extension,
};
use crate::filter::{Details, DetailsSubject, SizeState};
use crate::layout::{LayoutKey, NestedSnapshot, Rect, TileId};
use crate::scan::ScanPhase;
use crate::tree::NodeId;
use crate::windows::local_drives;

// Compact dark chrome. Warm folders and cool files share the same legend at all depths.
const CANVAS: u32 = 0x13171B;
const PANEL: u32 = 0x262B31;
const SURFACE: u32 = 0x191D21;
const LINE: u32 = 0x151A20;
const LINE_STRONG: u32 = 0x474F57;
const EDGE: u32 = 0xD5E8FB;
const INK: u32 = 0xEDF1F5;
const INK_SOFT: u32 = 0xDFE7F0;
const INK_MUTED: u32 = 0xC7CFD6;
const INK_DIM: u32 = 0xB1BCC7;
const BUTTON: u32 = 0x323941;
const BUTTON_HOVER: u32 = 0x414A53;
const HOVER: u32 = 0x394550;
const ROW_ACTIVE: u32 = 0x334E67;
const LINK: u32 = 0x90C8F5;
const ERROR: u32 = 0xFF9985;
const WARNING: u32 = 0xFFCB83;
const SUCCESS: u32 = 0x83CF9E;
const PRIMARY_HOVER: u32 = 0xFFFFFF;
const FOLDER_FILL: u32 = 0x805B39;
const SELECTED_EDGE: u32 = 0xFFDA84;
const GROUP_FILL: u32 = 0x43515E;
const FILL_ARCHIVE: u32 = 0x315675;
const FILL_VIDEO: u32 = 0x32648B;
const FILL_IMAGE: u32 = 0x32627D;
const FILL_AUDIO: u32 = 0x364F78;
const FILL_DOCUMENT: u32 = 0x2E5275;
const FILL_CODE: u32 = 0x284C6A;
const FILL_APPLICATION: u32 = 0x375979;
const FILL_OTHER: u32 = 0x2D587B;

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

const POLL_ACTIVE: Duration = Duration::from_millis(100);
const POLL_IDLE: Duration = Duration::from_millis(250);
const MAX_MAP_LABELS: usize = 192;
const MAP_HOVER_DELAY: Duration = Duration::from_millis(20);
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
const TOP_BAR_HEIGHT: f32 = 40.0;
const TOOLBAR_HEIGHT: f32 = 36.0;
const FILTER_BAR_HEIGHT: f32 = 38.0;
const STATUS_BAR_HEIGHT: f32 = 24.0;
const DETAILS_WIDTH: f32 = 296.0;
const ISSUES_HEIGHT: f32 = 150.0;
const LIST_ROW_HEIGHT: f32 = 25.0;
const LIST_HEADER_HEIGHT: f32 = 32.0;
const SELECTION_HEIGHT: f32 = 34.0;
const MAP_INSET: f32 = 4.0;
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
        let bounds = Bounds::centered(None, size(px(1240.), px(800.)), cx);
        let window = cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                window_min_size: Some(size(px(900.), px(600.))),
                titlebar: Some(TitlebarOptions {
                    title: Some("Analizator dysku".into()),
                    ..Default::default()
                }),
                ..Default::default()
            },
            move |window, cx| cx.new(|cx| AppView::new(path, workers, window, cx)),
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

struct AppView {
    model: AppModel,
    focus_handle: FocusHandle,
    drives: Vec<String>,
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
}

/// Selection-independent map data built once per layout key and level count.
struct MapBase {
    key: LayoutKey,
    levels: u8,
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
    value: String,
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TileKind {
    Folder,
    Archive,
    Video,
    Image,
    Audio,
    Document,
    Code,
    Application,
    Other,
}

impl AppView {
    fn new(path: PathBuf, workers: usize, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut model = AppModel::with_source(path.display().to_string(), workers);
        model.set_view_mode(ViewMode::Map);
        if model.details_open() {
            model.toggle_details();
        }
        let focus_handle = cx.focus_handle();
        let mut last_ram = std::time::Instant::now();
        cx.spawn(async move |entity, cx| {
            loop {
                let scanning = match entity.update(cx, |view, _cx| view.model.is_scanning()) {
                    Ok(scanning) => scanning,
                    Err(_) => break,
                };
                let interval = if scanning { POLL_ACTIVE } else { POLL_IDLE };
                cx.background_executor().timer(interval).await;
                let updated = entity.update(cx, |view, cx| {
                    let changed = view.model.poll();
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
                    if sample || changed || view.model.is_scanning() {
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
            model,
            focus_handle,
            drives: local_drives(),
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
        };
        window.focus(&view.focus_handle, cx);
        view
    }

    fn scroll_list_to_selected(&self) {
        if let Some(index) = self.model.selection_row_index() {
            self.list_scroll
                .scroll_to_item(index, ScrollStrategy::Nearest);
        }
    }

    fn on_key_down(&mut self, event: &KeyDownEvent, cx: &mut Context<Self>) {
        let keystroke = &event.keystroke;
        let key = keystroke.key.as_str();
        let modifiers = &keystroke.modifiers;
        if self.model.view_mode() == ViewMode::Map && modifiers.control && !modifiers.alt {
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
        let mut selection_changed = false;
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
            "up" => {
                if self.model.focus() == Focus::Results {
                    changed = self.model.select_prev();
                    selection_changed = changed;
                }
            }
            "down" => {
                if self.model.focus() == Focus::Results {
                    changed = self.model.select_next();
                    selection_changed = changed;
                }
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
        if selection_changed {
            self.scroll_list_to_selected();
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

    fn render_top_bar(&self, cx: &mut Context<Self>) -> AnyElement {
        let status = self.model.status_view();
        let source_value = self.model.source_input().to_string();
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
            let active = source_value == *drive;
            let aria = format!("Ustaw źródło na {drive}");
            let label = drive.clone();
            let target = drive.clone();
            bar = bar.child(action_button(
                cx,
                ("drive", index),
                label,
                aria,
                ButtonState::new(ButtonKind::Drive).active(active),
                move |model| model.set_source_input(&target),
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

    fn render_toolbar(&self, cx: &mut Context<Self>) -> AnyElement {
        let crumbs = self.model.breadcrumb();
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
                "Widok listy",
                view_mode == ViewMode::List,
                |model| model.set_view_mode(ViewMode::List),
            ))
            .child(segment_button(
                cx,
                "btn-view-map",
                "Mapa",
                "Widok mapy",
                view_mode == ViewMode::Map,
                |model| model.set_view_mode(ViewMode::Map),
            ));

        let mut crumbs_bar = div()
            .flex()
            .items_center()
            .gap(px(2.))
            .flex_1()
            .min_w_0()
            .overflow_hidden();
        if crumbs.is_empty() {
            let path_text = self.model.path_text();
            if !path_text.is_empty() {
                crumbs_bar = crumbs_bar.child(
                    div()
                        .min_w_0()
                        .truncate()
                        .font_family(MONO)
                        .text_size(px(12.))
                        .text_color(color(INK_MUTED))
                        .child(path_text),
                );
            }
        } else {
            let last = crumbs.len() - 1;
            for (index, crumb) in crumbs.iter().enumerate() {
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
                    let label = crumb.label.clone();
                    let aria = format!("Przejdź do folderu {label}");
                    crumbs_bar = crumbs_bar.child(
                        div()
                            .id(("crumb", index))
                            .role(Role::Button)
                            .aria_label(aria)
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
                            .child(label)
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
                        "Skanuj ponownie",
                        ButtonState::new(ButtonKind::Ghost),
                        |model| {
                            model.rescan();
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
            .child(action_button(
                cx,
                "ram-log",
                self.model.ram_label.clone(),
                if self.model.ram.is_some() {
                    "Zatrzymaj zapis użycia RAM"
                } else {
                    "Zapisuj użycie RAM do CSV"
                },
                ButtonState::new(ButtonKind::Ghost).active(self.model.ram.is_some()),
                AppModel::toggle_ram,
            ))
            .when(self.model.ram_path.is_some(), |bar| {
                bar.child(action_button(
                    cx,
                    "ram-file",
                    "CSV",
                    "Pokaż dziennik RAM w Eksploratorze",
                    ButtonState::new(ButtonKind::Ghost),
                    AppModel::show_ram_file,
                ))
            })
            .child(separator())
            .child(segments);
        if issue_count > 0 {
            let label = format!("Pominięcia ({issue_count})");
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
        bar.into_any_element()
    }

    fn render_filter_bar(&self, cx: &mut Context<Self>) -> AnyElement {
        let draft = self.model.filter_draft();
        let focus = self.model.focus();
        let filter_active = !self.model.filter().is_empty();
        let view = self.model.filter_view();
        let error = self.model.filter_error().map(str::to_string);
        let summary = self.model.filter_summary();
        let (status_text, is_error) = filter_bar_text(
            &summary,
            error.as_deref(),
            filter_active,
            view.matched.is_empty(),
            view.unresolved.is_empty(),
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
                    placeholder: "np. kopia",
                    value: draft.name.clone(),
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
                    placeholder: "np. zip",
                    value: draft.extension.clone(),
                    focus: Focus::FilterExtension,
                    focused: focus == Focus::FilterExtension,
                    width: Some(130.0),
                },
            ))
            .child(text_field(
                cx,
                FieldSpec {
                    id: "filter-minimum",
                    label: "Rozmiar od",
                    placeholder: "np. 500 MiB",
                    value: draft.min_bytes.clone(),
                    focus: Focus::FilterMinimum,
                    focused: focus == Focus::FilterMinimum,
                    width: Some(120.0),
                },
            ))
            .child(action_button(
                cx,
                "btn-filter-clear",
                "Wyczyść",
                "Wyczyść filtry",
                ButtonState::new(ButtonKind::GhostSmall),
                |model| model.clear_filter(),
            ))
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
        window: &Window,
        cx: &mut Context<Self>,
        details: Option<&Details>,
        can_explore: bool,
    ) -> AnyElement {
        let content = match self.model.view_mode() {
            ViewMode::List => self.render_list(cx),
            ViewMode::Map => self.render_map(window, cx),
        };
        let mut row = div()
            .flex()
            .flex_row()
            .items_stretch()
            .flex_1()
            .min_h_0()
            .overflow_hidden()
            .p(px(MAP_INSET))
            .child(content);
        if self.model.details_open() {
            row = row.child(self.render_details(cx, details, can_explore));
        }
        row.into_any_element()
    }

    fn render_list(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let count = self.model.row_count();
        let results_focused = self.model.focus() == Focus::Results;
        let folder = self.model.folder();
        if self.list_folder != folder {
            self.list_folder = folder;
            self.list_scroll.scroll_to_item(0, ScrollStrategy::Top);
        }

        let header_left = if results_focused {
            "Pozycje — fokus".to_string()
        } else {
            "Pozycje".to_string()
        };
        let mut column = div()
            .flex()
            .flex_col()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .child(view_header(header_left, Some("Rozmiar ↓")));

        let mut wrapper = div()
            .id("rows-list")
            .role(Role::List)
            .aria_label("Pozycje w folderze")
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .px(px(4.))
            .py(px(2.));

        if count == 0 {
            let filter_active = self.model.filter_active();
            let coverage = self.model.coverage();
            let total_entries = self.model.filter_view().total_entries;
            let scanning = self.model.is_scanning();
            let can_up = self.model.breadcrumb().len() > 1;
            let kind = list_empty_kind(
                scanning,
                total_entries,
                filter_active,
                coverage.full,
                coverage.issue_count(),
                coverage.status,
            );
            let (title, body): (&str, Option<&str>) = match kind {
                ListEmptyKind::Scanning => {
                    ("Skanowanie…", Some("Szukamy plików w wybranym folderze."))
                }
                ListEmptyKind::NoMatches => ("Brak dopasowań w odczytanych danych.", None),
                ListEmptyKind::NoEntries => ("Brak odczytanych pozycji.", None),
                ListEmptyKind::EmptyFolder => (
                    "Ten folder jest pusty.",
                    if can_up {
                        Some("Użyj „W górę”, aby wrócić.")
                    } else {
                        None
                    },
                ),
            };
            let mut block = div()
                .flex()
                .flex_col()
                .items_start()
                .gap(px(10.))
                .max_w(px(440.))
                .p(px(24.))
                .child(
                    div()
                        .text_size(px(14.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(color(INK))
                        .child(title.to_string()),
                );
            if let Some(body) = body {
                block = block.child(
                    div()
                        .text_size(px(13.))
                        .text_color(color(INK_SOFT))
                        .whitespace_normal()
                        .child(body.to_string()),
                );
            }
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
            wrapper = wrapper.child(
                div()
                    .flex()
                    .flex_1()
                    .w_full()
                    .items_center()
                    .justify_center()
                    .child(block),
            );
        } else {
            let list = uniform_list(
                "rows",
                count,
                cx.processor(move |this, range: Range<usize>, _window, cx| {
                    let selection = this.model.selection();
                    let results_focused = this.model.focus() == Focus::Results;
                    let mut items = Vec::with_capacity(range.end.saturating_sub(range.start));
                    let rows = this.model.visible_rows(range.clone());
                    for (index, row) in range.zip(rows.iter()) {
                        let selected = selection == Some(Selection::Node(row.id));
                        items.push(row_element(cx, index, row, selected, results_focused));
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

    fn render_map(&mut self, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let viewport = window.viewport_size();
        let vw = f32::from(viewport.width);
        let vh = f32::from(viewport.height);
        let details_open = self.model.details_open();
        let issues_open = self.model.issues_open();
        let has_message = self.model.message().is_some();
        let extra = if self.source_visible() {
            TOP_BAR_HEIGHT
        } else {
            0.
        } + if self.filters_visible() {
            FILTER_BAR_HEIGHT
        } else {
            0.
        };
        let (width, height) = map_geometry(vw, vh - extra, details_open, issues_open, has_message);
        let key = self
            .model
            .ensure_layout(width, height, window.scale_factor());
        let header_left = self.model.filter_summary();
        let levels = self.model.map_levels();
        let controls = div()
            .flex()
            .flex_none()
            .items_center()
            .gap(px(7.))
            .child(map_legend(FOLDER_FILL, "Foldery"))
            .child(map_legend(FILL_VIDEO, "Pliki"))
            .when(
                self.model.layout().is_some_and(|s| s.other().is_some()),
                |bar| bar.child(map_legend(GROUP_FILL, "Pozostałe")),
            )
            .child(div().w(px(1.)).h(px(16.)).bg(color(LINE_STRONG)))
            .child(action_button(
                cx,
                "map-less",
                "−",
                "Pokaż mniej poziomów (Ctrl+−)",
                ButtonState::new(ButtonKind::Outline).enabled(levels > 1),
                move |model| model.set_map_levels(levels - 1),
            ))
            .child(div().text_color(color(INK_SOFT)).child(format!(
                "{levels} {}",
                if levels == 1 { "poziom" } else { "poziomy" }
            )))
            .child(action_button(
                cx,
                "map-more",
                "+",
                "Pokaż więcej poziomów (Ctrl++)",
                ButtonState::new(ButtonKind::Outline).enabled(levels < MAX_MAP_LEVELS),
                move |model| model.set_map_levels(levels + 1),
            ));
        let column = div()
            .flex()
            .flex_col()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .child(view_header(header_left, None).child(controls));
        let Some(key) = key else {
            return column
                .child(map_placeholder("Brak danych do narysowania mapy."))
                .into_any_element();
        };
        let Some(snapshot) = self.model.layout().filter(|snapshot| snapshot.key() == key) else {
            return column
                .child(map_placeholder("Aktualizowanie mapy…"))
                .into_any_element();
        };

        if snapshot.top_level().is_empty() {
            let message = empty_map_message(
                self.model.filter_active(),
                self.model.folder().is_some(),
                self.model.row_count() > 0,
            );
            let map = div()
                .relative()
                .flex_none()
                .w(px(width))
                .h(px(height))
                .bg(color(CANVAS))
                .rounded(px(5.))
                .border_1()
                .border_color(color(LINE))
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
            Some(cache) if cache.base.key == key && cache.base.levels == levels => {
                (Rc::clone(&cache.base), false)
            }
            previous => {
                let changed = previous
                    .is_some_and(|cache| cache.base.levels != levels || cache.base.key != key);
                let base = Rc::new(build_map_base(&self.model, snapshot, key, levels));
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
                    let fill_color = if selected {
                        paint_tile.selected_fill
                    } else {
                        paint_tile.fill
                    };
                    let border_color = if selected {
                        selected_border
                    } else if hovered {
                        color(EDGE)
                    } else {
                        paint_tile.border
                    };
                    let border_width = if selected {
                        2.0
                    } else if hovered {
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
                .min(label.rect.h);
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
                            .text_size(px(if label.rect.w < 84. { 10. } else { 11. }))
                            .line_height(px(14.))
                            .font_weight(FontWeight::NORMAL)
                            .text_color(color(if label.centered { 0xFFE0AF } else { INK_SOFT }))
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
                cx.notify();
            }))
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
                                if view.hover_tile == hit && view.model.view_mode() == ViewMode::Map
                                {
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
        match self.model.view_mode() {
            ViewMode::Map => match self.hover_tile {
                Some(TileId::Node(id)) => Some(id),
                _ => None,
            },
            ViewMode::List => self.hover_row,
        }
    }

    fn request_metadata(&mut self, cx: &mut Context<Self>) {
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };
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
        let list = self.model.view_mode() == ViewMode::List;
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
        cx: &mut Context<Self>,
        details: Option<&Details>,
        can_explore: bool,
    ) -> AnyElement {
        let focused = self.model.focus() == Focus::Details;
        let title = div()
            .flex()
            .items_center()
            .h(px(24.))
            .px(px(6.))
            .rounded(px(4.))
            .text_size(px(13.))
            .font_weight(FontWeight::SEMIBOLD)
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
            .w(px(DETAILS_WIDTH))
            .min_h_0()
            .bg(color(PANEL))
            .border_l_1()
            .border_color(color(LINE))
            .child(
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .justify_between()
                    .h(px(36.))
                    .px(px(14.))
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
            .px(px(14.))
            .py(px(12.))
            .gap(px(10.));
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
        let name = if details.name.is_empty() {
            match details.subject {
                DetailsSubject::Node(id) => self
                    .model
                    .node_name(id)
                    .filter(|name| !name.is_empty())
                    .unwrap_or_else(|| "(katalog główny)".to_string()),
                DetailsSubject::Issue(_) => "(katalog główny)".to_string(),
            }
        } else {
            details.name.clone()
        };
        let (kind, extension) = match details.subject {
            DetailsSubject::Issue(_) => ("Luka pokrycia".to_string(), None),
            DetailsSubject::Node(_) => details_kind_badge(&name, details.is_dir),
        };
        let mut kind_line = div()
            .flex()
            .items_center()
            .gap(px(6.))
            .text_size(px(12.))
            .text_color(color(INK_MUTED))
            .child(kind);
        if let Some(extension) = extension {
            kind_line = kind_line.child(extension_badge(
                &extension,
                tile_fill(false, false, 0, &name),
            ));
        }
        content = content
            .child(
                div()
                    .text_size(px(14.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(color(INK))
                    .whitespace_normal()
                    .child(name.clone()),
            )
            .child(kind_line)
            .child(
                div()
                    .font_family(MONO)
                    .text_size(px(11.5))
                    .text_color(color(INK_MUTED))
                    .whitespace_normal()
                    .child(details.display_path()),
            );

        let mut size_section = div().flex().flex_col().gap(px(2.)).child(
            div()
                .text_size(px(12.))
                .text_color(color(INK_DIM))
                .child("Rozmiar"),
        );
        match details.size {
            SizeState::Known(bytes) => {
                size_section = size_section.child(
                    div()
                        .font_family(MONO)
                        .text_size(px(16.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(color(INK))
                        .child(format_bytes(u128::from(bytes))),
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
                            .child(line.clone()),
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
        if let Some(reason) = &details.reason {
            content = content.child(
                div()
                    .text_size(px(12.))
                    .text_color(color(INK_MUTED))
                    .whitespace_normal()
                    .child(format!("Powód: {reason}")),
            );
        }
        if let Some(share) = details.share {
            let percent = share.fraction() * 100.0;
            content = content.child(
                div()
                    .text_size(px(12.))
                    .text_color(color(INK_MUTED))
                    .child(format!("Udział: {percent:.1}% z dopasowanych").replace('.', ",")),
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
                    format!("Otwórz plik {name} w domyślnej aplikacji"),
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
                    format!("Otwórz folder {name}"),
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
        let title = format!("{}Pominięcia ({count})", if focused { "▸ " } else { "" });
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
        let message = self.model.message().unwrap_or_default().to_string();
        let text = format!("Błąd: {message}");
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
                    .text_color(color(ERROR))
                    .child(text),
            )
            .child(action_button(
                cx,
                "btn-message-ok",
                "OK",
                "Zamknij komunikat",
                ButtonState::new(ButtonKind::GhostSmall),
                |model| model.clear_message(),
            ))
            .into_any_element()
    }

    fn render_selection(
        &self,
        cx: &mut Context<Self>,
        details: Option<&Details>,
        can_explore: bool,
    ) -> AnyElement {
        let path = details
            .map(|d| d.display_path())
            .unwrap_or_else(|| "Wybierz źródło skanowania".into());
        let mut info = String::new();
        if let Some(d) = details {
            if let SizeState::Known(bytes) = d.size {
                info = format_bytes(u128::from(bytes));
            }
            if let Some(share) = d.share {
                info.push_str(&format!("  ·  {:.1}%", share.fraction() * 100.).replace('.', ","));
            }
        }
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
                "Przełącz panel szczegółów",
                ButtonState::new(ButtonKind::Ghost).active(self.model.details_open()),
                |model| model.toggle_details(),
            ));
        if !self.model.details_open() {
            bar = bar.child(action_button(
                cx,
                "quick-explorer",
                "Pokaż w Eksploratorze",
                "Pokaż w Eksploratorze",
                ButtonState::new(ButtonKind::Outline).enabled(can_explore),
                |model| {
                    model.show_in_explorer();
                },
            ));
        }
        bar.into_any_element()
    }

    fn render_status_bar(&self) -> AnyElement {
        let status = self.model.status_view();
        let phase = self
            .model
            .scan_generation()
            .map(|_| self.model.coverage().status);
        let (dot_color, label_color) = phase_colors(phase);
        let elapsed = self.model.elapsed_text();
        let status_aria = match &elapsed {
            Some(text) => format!("{}, czas {text}", status.phase_label),
            None => status.phase_label.clone(),
        };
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
                    .text_size(px(11.5))
                    .text_color(color(label_color))
                    .child(status.phase_label.clone()),
            );
        if !status.detail.is_empty()
            && !matches!(phase, Some(ScanPhase::Complete | ScanPhase::Partial))
        {
            left = left
                .child(
                    div()
                        .flex_none()
                        .text_size(px(11.5))
                        .text_color(color(INK_DIM))
                        .child("·"),
                )
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .text_size(px(11.5))
                        .text_color(color(INK_DIM))
                        .child(status.detail.clone()),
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
                    .child(format_count(status.files)),
            )
            .child(div().text_color(color(INK_DIM)).child("plików ·"))
            .child(
                div()
                    .font_family(MONO)
                    .text_color(color(INK_MUTED))
                    .child(format_count(status.directories)),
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
            .text_size(px(11.5))
            .child(left);
        if let Some(text) = elapsed {
            bar = bar.child(
                div()
                    .flex_none()
                    .text_size(px(11.5))
                    .text_color(color(INK_DIM))
                    .child(elapsed_label(&text)),
            );
        }
        let hover = if self.model.view_mode() == ViewMode::Map {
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
        if self.model.view_mode() != ViewMode::List || self.list_folder != self.model.folder() {
            self.hover_row = None;
        }
        if self.model.view_mode() != ViewMode::Map || self.model.is_scanning() {
            self.clear_map_hover();
        }
        self.request_metadata(cx);
        let details = self.model.details();
        let can_explore = details.is_some() && self.model.can_explore();
        let mut root = div()
            .id("app-root")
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
        if self.filters_visible() {
            root = root.child(self.render_filter_bar(cx));
        }
        root = root
            .child(self.render_main(window, cx, details.as_ref(), can_explore))
            .child(self.render_selection(cx, details.as_ref(), can_explore));
        if self.model.issues_open() {
            root = root.child(self.render_issues(cx));
        }
        if self.model.message().is_some() {
            root = root.child(self.render_message(cx));
        }
        root = root.child(self.render_status_bar());
        root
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
        ButtonKind::Ghost => (24.0, 8.0, 5.0, 12.0, FontWeight::NORMAL, false),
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
        action(&mut view.model);
        cx.notify();
    }))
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
    let marker = if focused { "▸ " } else { "" };
    let caption = format!("{marker}{label}");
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
            .text_size(px(11.5))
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
        .text_size(px(10.5))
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

fn row_element(
    cx: &mut Context<AppView>,
    index: usize,
    row: &Row,
    selected: bool,
    results_focused: bool,
) -> Stateful<Div> {
    let aria = row_aria(
        selected,
        row.is_dir,
        &row.name,
        row.extension.as_deref(),
        &row.size_text,
        row.is_unresolved,
    );
    let (badge_label, badge_fill) = row_badge(&row.name, row.is_dir, row.extension.as_deref());
    let display_name = if selected {
        format!("▸ {}", row.name)
    } else {
        row.name.clone()
    };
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
        .border_color(if selected && results_focused {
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
                .flex()
                .items_center()
                .flex_none()
                .w(px(64.))
                .overflow_hidden()
                .child(match badge_fill {
                    Some(fill) => extension_badge(badge_label, fill),
                    None => div()
                        .text_size(px(11.5))
                        .text_color(color(INK_DIM))
                        .child(SharedString::new(badge_label)),
                }),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .text_size(px(13.))
                .text_color(color(INK))
                .when(selected, |el| el.font_weight(FontWeight::SEMIBOLD))
                .child(display_name),
        )
        .child(
            div()
                .flex()
                .flex_none()
                .items_center()
                .gap(px(6.))
                .child(
                    div()
                        .flex_none()
                        .font_family(MONO)
                        .text_size(px(12.5))
                        .text_color(if selected {
                            color(INK)
                        } else {
                            color(INK_MUTED)
                        })
                        .child(row.size_text.clone()),
                )
                .when(row.is_unresolved, |el| {
                    el.child(
                        div()
                            .flex_none()
                            .text_size(px(11.5))
                            .text_color(color(INK_DIM))
                            .child("· nierozstrzygnięte"),
                    )
                }),
        );
    element = element.on_click(cx.listener(move |view, event: &ClickEvent, _, cx| {
        if event.click_count() >= 2 {
            view.model.select_node(row_id);
            if is_dir {
                view.model.open_folder(row_id);
            } else {
                view.model.open_file(row_id);
            }
        } else {
            view.model.select_node(row_id);
            view.model.set_focus(Focus::Results);
        }
        cx.notify();
    }));
    element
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
                .text_size(px(11.5))
                .text_color(color(INK))
                .child(path_text),
        )
        .child(
            div()
                .flex_none()
                .truncate()
                .text_size(px(11.5))
                .text_color(color(INK_DIM))
                .child(issue.reason.clone()),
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

fn extension_in(ext: &str, candidates: &[&str]) -> bool {
    candidates
        .iter()
        .any(|candidate| ext.eq_ignore_ascii_case(candidate))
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
    if extension_in(
        ext,
        &[
            "zip", "rar", "7z", "tar", "gz", "xz", "bz2", "tgz", "iso", "cab",
        ],
    ) {
        TileKind::Archive
    } else if extension_in(
        ext,
        &[
            "mp4", "mkv", "avi", "mov", "wmv", "webm", "flv", "m4v", "mpg", "mpeg", "ts", "m2ts",
        ],
    ) {
        TileKind::Video
    } else if extension_in(
        ext,
        &[
            "jpg", "jpeg", "png", "gif", "bmp", "webp", "tif", "tiff", "svg", "ico", "psd", "raw",
            "heic", "avif",
        ],
    ) {
        TileKind::Image
    } else if extension_in(
        ext,
        &[
            "mp3", "wav", "flac", "aac", "ogg", "wma", "m4a", "opus", "mid",
        ],
    ) {
        TileKind::Audio
    } else if extension_in(
        ext,
        &[
            "pdf", "doc", "docx", "xls", "xlsx", "ppt", "pptx", "txt", "md", "rtf", "odt", "ods",
            "odp", "csv",
        ],
    ) {
        TileKind::Document
    } else if extension_in(
        ext,
        &[
            "rs", "py", "js", "ts", "tsx", "jsx", "c", "h", "cpp", "hpp", "cs", "java", "go", "rb",
            "php", "json", "toml", "yaml", "yml", "xml", "html", "css", "scss", "sh", "ps1", "bat",
            "cmd", "sql", "lock", "ini", "cfg",
        ],
    ) {
        TileKind::Code
    } else if extension_in(
        ext,
        &[
            "exe", "dll", "msi", "sys", "bin", "so", "dylib", "com", "scr", "appx", "msix",
        ],
    ) {
        TileKind::Application
    } else {
        TileKind::Other
    }
}

fn tile_fill(is_other: bool, is_dir: bool, _depth: u8, name: &str) -> u32 {
    if is_other {
        return GROUP_FILL;
    }
    match tile_kind(name, is_dir) {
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

fn build_map_base(
    model: &AppModel,
    snapshot: &NestedSnapshot,
    key: LayoutKey,
    levels: u8,
) -> MapBase {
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
        let fill_u32 = if is_dir {
            match tile.depth {
                0 => base_fill,
                1 => 0x714D30,
                2 => 0x62422D,
                _ => 0x553826,
            }
        } else if !is_other {
            // Subtle variations separate adjacent files even when their borders are culled.
            let shade = name
                .bytes()
                .rev()
                .take(12)
                .fold(0u32, |v, b| v.wrapping_mul(31).wrapping_add(u32::from(b)))
                % 4;
            base_fill - shade * 0x030403
        } else {
            base_fill
        };
        let fill = color(fill_u32);
        let selected_fill = if is_dir { color(0x91622D) } else { fill };
        let border = color(tile_border_color(false, is_other, tile.depth));
        let border_width = tile_border_width(false, tile.rect.w.min(tile.rect.h));
        paints.push(TilePaint {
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
        let (font_px, line_px) = if is_dir {
            (font_px.min(13.), line_px.min(15.))
        } else {
            (font_px.min(14.), line_px.min(17.))
        };
        let two_lines =
            !expanded && !is_other && tile.rect.w >= 60. && tile.rect.h >= line_px + 18.;
        let text = if is_other {
            format!("Pozostałe ({other_count})")
        } else if is_dir && !two_lines && (show_size || tile.rect.w >= 108.) {
            let measure = tile_measure(size_text, share.filter(|_| tile.rect.w >= 210.));
            folder_caption(name, &measure, tile.rect.w, font_px)
        } else {
            name.to_owned()
        };
        let weight = if is_dir {
            FontWeight::SEMIBOLD
        } else {
            FontWeight::NORMAL
        };
        let label_color = if is_dir {
            0xFFF1D8
        } else if tile.depth == 0 {
            INK
        } else {
            INK_SOFT
        };
        let selected_color = if is_dir { 0xFFF1D8 } else { INK };
        candidates.push(LabelCandidate {
            id: tile.id,
            centered: is_dir,
            second_line: two_lines.then(|| tile_measure(size_text, share).into()),
            rect: tile.rect,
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
        key,
        levels,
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

fn view_header(left: String, right: Option<&str>) -> Div {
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
        header = header.child(div().flex_none().child(right.to_string()));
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

/// Map viewport geometry shared with the layout key. The constants stay the
/// same across frames; only the details, issues panels and message bar change
/// the result.
fn map_geometry(
    viewport_width: f32,
    viewport_height: f32,
    details_open: bool,
    issues_open: bool,
    has_message: bool,
) -> (f32, f32) {
    let details_width = if details_open { DETAILS_WIDTH } else { 0.0 };
    let issues_height = if issues_open { ISSUES_HEIGHT } else { 0.0 };
    let message_height = if has_message { MESSAGE_BAR_HEIGHT } else { 0.0 };
    let width = (viewport_width - details_width - MAP_INSET * 2.0).max(120.0);
    let height = (viewport_height
        - (TOOLBAR_HEIGHT + SELECTION_HEIGHT + STATUS_BAR_HEIGHT)
        - LIST_HEADER_HEIGHT
        - MAP_INSET * 2.0
        - issues_height
        - message_height)
        .max(80.0);
    (width, height)
}

fn elapsed_label(text: &str) -> String {
    format!("Czas: {text}")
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
        let path = std::env::var("DISK_MAP_FIXTURE").unwrap();
        let mut model = AppModel::with_source(path, 4);
        assert!(model.start_scan());
        model.wait_for_scan();
        let files = model.status_view().files;
        let base = crate::profile::current_memory().working_set_bytes;
        assert!(files >= 100_000);
        for (levels, width, height) in [(2, 1920, 1080), (4, 1920, 1080), (4, 3840, 2160)] {
            model.set_map_levels(levels);
            let mut timings = Vec::new();
            for offset in (0..9).rev() {
                let start = std::time::Instant::now();
                let key = model
                    .ensure_layout((width + offset % 2 + 1) as f32, height as f32, 1.)
                    .unwrap();
                std::hint::black_box(build_map_base(&model, model.layout().unwrap(), key, levels));
                timings.push(start.elapsed());
            }
            timings.sort();
            let start = std::time::Instant::now();
            let key = model
                .ensure_layout(width as f32, height as f32, 1.)
                .unwrap();
            let snapshot = model.layout().unwrap();
            let tile_count = snapshot.tiles().len();
            let map_base = Rc::new(build_map_base(&model, snapshot, key, levels));
            let cache = MapCache::new(Rc::clone(&map_base), None);
            let layout_time = start.elapsed();

            eprintln!(
                "median={:?} painted={} sizes={} ram_delta={} B",
                timings[4],
                map_base.paints.len(),
                cache
                    .labels
                    .iter()
                    .filter(|l| l.second_line.is_some() || l.text.contains(" · "))
                    .count(),
                crate::profile::current_memory().working_set_bytes as i128 - base as i128
            );
            assert!(tile_count <= crate::layout::TILE_TARGET);
            assert!(cache.labels.len() <= MAX_MAP_LABELS);
            let start = std::time::Instant::now();
            for i in 0..10_000 {
                std::hint::black_box(
                    model.hit_test_tile((i * 37 % width) as f32, (i * 71 % height) as f32),
                );
            }
            eprintln!(
                "files={files} levels={levels} width={width} tiles={} labels={} layout_cache={layout_time:?} hit_10k={:?}",
                tile_count,
                cache.labels.len(),
                start.elapsed()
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
    fn map_geometry_matches_fixed_chrome() {
        assert_eq!(
            map_geometry(1240.0, 800.0, false, false, false),
            (1232.0, 666.0)
        );
        assert_eq!(
            map_geometry(1240.0, 800.0, true, false, false),
            (936.0, 666.0)
        );
        assert_eq!(
            map_geometry(1240.0, 800.0, false, true, false),
            (1232.0, 516.0)
        );
        assert_eq!(
            map_geometry(1240.0, 800.0, true, true, false),
            (936.0, 516.0)
        );
        assert_eq!(
            map_geometry(900.0, 600.0, true, true, false),
            (596.0, 316.0)
        );
        assert_eq!(map_geometry(100.0, 100.0, true, true, false), (120.0, 80.0));
        assert_eq!(
            map_geometry(1240.0, 800.0, false, false, true),
            (1232.0, 640.0)
        );
        assert_eq!(
            map_geometry(1240.0, 800.0, true, true, true),
            (936.0, 490.0)
        );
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
        for index in 0..200_u32 {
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
                id: TileId::Other,
                rect: rect(0.0, 100.0),
                fill: color(FILL_OTHER),
                selected_fill: color(FILL_OTHER),
                border: color(LINE),
                border_width: 1.0,
                paint_visible: true,
            },
            TilePaint {
                id: TileId::Node(selected),
                rect: rect(100.0, 80.0),
                fill: color(FOLDER_FILL),
                selected_fill: color(0x91622D),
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
