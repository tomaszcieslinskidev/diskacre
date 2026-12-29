//! Window layout, folder tree, draggable dividers and the start page.
use super::*;
use crate::branches::Branch;
use crate::settings::{DETAILS_WIDTH, LIST_SHARE, Settings, TREE_WIDTH};

/// Width of the grab area between two panes.
pub(super) const DIVIDER: f32 = 5.;
const CENTER_MIN: f32 = 360.;
const LIST_MIN: f32 = 96.;
const MAP_MIN: f32 = 150.;
const TREE_ROW: f32 = 22.;

#[derive(Clone, Copy, Default)]
pub(super) struct Chrome {
    pub source: bool,
    pub pins: bool,
    pub filter: bool,
    pub issues: bool,
    pub message: bool,
    pub report: bool,
}

/// Pane sizes for one window size. Zero means that the pane is hidden.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Frame {
    pub top: f32,
    pub tree: f32,
    pub details: f32,
    pub center: f32,
    pub height: f32,
    pub list: f32,
    pub map: (f32, f32),
}

impl Frame {
    pub fn new(viewport: (f32, f32), chrome: Chrome, s: &Settings, view: ViewMode) -> Self {
        let on = |shown: bool, size: f32| if shown { size } else { 0. };
        let top = TOOLBAR_HEIGHT
            + on(chrome.source, TOP_BAR_HEIGHT)
            + on(chrome.pins, PIN_BAR_HEIGHT)
            + on(chrome.filter, FILTER_BAR_HEIGHT);
        let bottom = STATUS_BAR_HEIGHT
            + on(!chrome.report, SELECTION_HEIGHT)
            + on(chrome.issues, ISSUES_HEIGHT)
            + on(chrome.message, MESSAGE_BAR_HEIGHT);
        let height = (viewport.1 - top - bottom).max(120.);
        let mut tree = on(s.tree_open, s.tree_width.min(viewport.0 * 0.4));
        let mut details = on(s.details_open, s.details_width.min(viewport.0 * 0.4));
        let center = |tree: f32, details: f32| {
            viewport.0 - tree - on(tree > 0., DIVIDER) - details - on(details > 0., DIVIDER)
        };
        // A narrow window first shrinks and then hides the side panes.
        for (pane, least) in [(0, DETAILS_WIDTH.0), (1, TREE_WIDTH.0)] {
            let missing = CENTER_MIN - center(tree, details);
            let size = if pane == 0 { &mut details } else { &mut tree };
            if missing > 0. && *size > 0. {
                *size = if *size - missing >= least {
                    *size - missing
                } else {
                    0.
                };
            }
        }
        let center = center(tree, details).max(120.);
        let list = match view {
            ViewMode::List => height,
            ViewMode::Map => 0.,
            ViewMode::Split if height < LIST_MIN + MAP_MIN + DIVIDER => 0.,
            ViewMode::Split => (height * s.list_share).clamp(LIST_MIN, height - MAP_MIN - DIVIDER),
        };
        let map = height
            - list
            - on(list > 0., DIVIDER)
            - LIST_HEADER_HEIGHT
            - on(s.legend_open, LEGEND_HEIGHT);
        Self {
            top,
            tree,
            details,
            center,
            height,
            list,
            map: (center, map.max(60.)),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Divider {
    Tree,
    Details,
    List,
}

/// Position of a divider while the mouse button is held. The panes and the
/// map are laid out again once, after the button is released.
#[derive(Clone, Copy)]
pub(super) struct Drag {
    pub divider: Divider,
    pub at: f32,
}

impl AppView {
    pub(super) fn frame(&self, window: &Window) -> Frame {
        let size = window.viewport_size();
        Frame::new(
            (f32::from(size.width), f32::from(size.height)),
            Chrome {
                source: self.source_visible(),
                pins: self.pins_visible(),
                filter: self.report.is_none() && self.filters_visible(),
                issues: self.model.issues_open(),
                message: self.model.message().is_some() || self.notice.is_some(),
                report: self.report.is_some(),
            },
            &self.settings,
            self.model.view_mode(),
        )
    }

    pub(super) fn pins_visible(&self) -> bool {
        !self.settings.favorites.is_empty()
            && !self.settings.tree_open
            && self.model.scan_generation().is_some()
    }

    pub(super) fn divider(&self, divider: Divider, cx: &mut Context<Self>) -> Stateful<Div> {
        let column = divider != Divider::List;
        div()
            .id(("divider", divider as usize))
            .flex_none()
            .bg(color(CANVAS))
            .hover(|el| el.bg(color(LINE_STRONG)))
            .map(|el| {
                if column {
                    el.w(px(DIVIDER)).h_full().cursor(CursorStyle::ResizeColumn)
                } else {
                    el.h(px(DIVIDER)).w_full().cursor(CursorStyle::ResizeRow)
                }
            })
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |v, event: &MouseDownEvent, window, cx| {
                    if event.click_count >= 2 {
                        // Double click restores the default size.
                        let d = Settings::default();
                        match divider {
                            Divider::Tree => v.settings.tree_width = d.tree_width,
                            Divider::Details => v.settings.details_width = d.details_width,
                            Divider::List => v.settings.list_share = d.list_share,
                        }
                    } else {
                        v.drag = Some(Drag { divider, at: 0. });
                        v.move_drag(event.position, window);
                    }
                    cx.notify();
                }),
            )
    }

    fn move_drag(&mut self, at: gpui::Point<Pixels>, window: &Window) {
        let frame = self.frame(window);
        let width = f32::from(window.viewport_size().width);
        if let Some(drag) = &mut self.drag {
            drag.at = match drag.divider {
                Divider::Tree => f32::from(at.x).clamp(TREE_WIDTH.0, TREE_WIDTH.1.min(width * 0.4)),
                Divider::Details => {
                    width
                        - (width - f32::from(at.x))
                            .clamp(DETAILS_WIDTH.0, DETAILS_WIDTH.1.min(width * 0.4))
                }
                Divider::List => (f32::from(at.y) - frame.top)
                    .clamp(LIST_MIN, (frame.height - MAP_MIN).max(LIST_MIN)),
            };
        }
    }

    fn finish_drag(&mut self, window: &Window) {
        let frame = self.frame(window);
        let width = f32::from(window.viewport_size().width);
        let Some(drag) = self.drag.take() else {
            return;
        };
        match drag.divider {
            Divider::Tree => self.settings.tree_width = drag.at,
            Divider::Details => self.settings.details_width = width - drag.at,
            Divider::List => {
                self.settings.list_share =
                    (drag.at / frame.height).clamp(LIST_SHARE.0, LIST_SHARE.1)
            }
        }
    }

    /// Covers the window while dragging, so no other element reacts.
    pub(super) fn drag_overlay(&self, frame: Frame, cx: &mut Context<Self>) -> Option<AnyElement> {
        let drag = self.drag?;
        let line = div().absolute().bg(color(LINK));
        let line = match drag.divider {
            Divider::List => line
                .top(px(frame.top + drag.at))
                .left(px(if frame.tree > 0. {
                    frame.tree + DIVIDER
                } else {
                    0.
                }))
                .w(px(frame.center))
                .h(px(2.)),
            _ => line
                .left(px(drag.at))
                .top(px(frame.top))
                .w(px(2.))
                .h(px(frame.height)),
        };
        Some(
            div()
                .id("drag-overlay")
                .absolute()
                .top_0()
                .left_0()
                .size_full()
                .occlude()
                .cursor(if drag.divider == Divider::List {
                    CursorStyle::ResizeRow
                } else {
                    CursorStyle::ResizeColumn
                })
                .child(line)
                .on_mouse_move(cx.listener(|v, event: &MouseMoveEvent, window, cx| {
                    if event.pressed_button == Some(MouseButton::Left) {
                        v.move_drag(event.position, window);
                    } else {
                        // The button was released outside of the window.
                        v.finish_drag(window);
                    }
                    cx.notify();
                }))
                .on_mouse_up(
                    MouseButton::Left,
                    cx.listener(|v, _: &MouseUpEvent, window, cx| {
                        v.finish_drag(window);
                        cx.notify();
                    }),
                )
                .into_any_element(),
        )
    }

    /// Keeps the tree on the folder shown in the other views.
    pub(super) fn follow_folder(&mut self) {
        let generation = self.model.scan_generation();
        if self.tree_generation != generation {
            self.tree_generation = generation;
            self.branches.clear();
            self.tree_folder = None;
        }
        let folder = self.model.folder();
        if self.tree_folder == folder || !self.settings.tree_open {
            return;
        }
        let Some((id, (data, _))) = folder.zip(self.model.metadata_source()) else {
            return;
        };
        let rows = {
            let data = data.read().unwrap_or_else(|e| e.into_inner());
            self.branches.reveal(&data.tree, id);
            if id == data.tree.root() {
                self.branches.set_open(id, true);
            }
            self.branches.rows(&data.tree, self.model.view_revision())
        };
        self.tree_folder = folder;
        if let Some(index) = rows.iter().position(|row| row.id == id) {
            self.tree_scroll
                .scroll_to_item(index, ScrollStrategy::Nearest);
        }
    }

    pub(super) fn render_tree(&mut self, width: f32, cx: &mut Context<Self>) -> AnyElement {
        let rows = self.model.metadata_source().map(|(data, _)| {
            let data = data.read().unwrap_or_else(|e| e.into_inner());
            if data.phase == ScanPhase::RootFailed {
                return Rc::default();
            }
            self.branches.rows(&data.tree, self.model.view_revision())
        });
        let mut panel = div()
            .flex()
            .flex_col()
            .flex_none()
            .w(px(width))
            .h_full()
            .min_h_0()
            .bg(color(SURFACE));
        if !self.settings.favorites.is_empty() {
            panel = panel.child(self.favorite_rows(cx));
        }
        panel = panel.child(
            pane_header("Foldery").child(
                action_button(
                    cx,
                    "collapse-tree",
                    "Zwiń",
                    "Zwiń wszystkie gałęzie",
                    ButtonState::new(ButtonKind::GhostSmall).enabled(rows.is_some()),
                    |_| {},
                )
                .on_click(cx.listener(|v, _, _, cx| {
                    v.branches.collapse_all();
                    v.tree_folder = None;
                    cx.notify();
                })),
            ),
        );
        let Some(rows) = rows.filter(|rows| !rows.is_empty()) else {
            return panel
                .child(
                    div()
                        .p(px(10.))
                        .text_size(px(12.))
                        .text_color(color(INK_DIM))
                        .child("Drzewo pojawi się po rozpoczęciu skanu."),
                )
                .into_any_element();
        };
        let list = uniform_list(
            "tree-rows",
            rows.len(),
            cx.processor(move |v, range: Range<usize>, _, cx| v.tree_rows(&rows, range, cx)),
        )
        .track_scroll(&self.tree_scroll)
        .flex_1()
        .min_h_0()
        .w_full();
        panel
            .child(
                div()
                    .id("tree")
                    .role(Role::Tree)
                    .aria_label("Drzewo folderów")
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h_0()
                    .child(list),
            )
            .into_any_element()
    }

    fn tree_rows(
        &self,
        rows: &[Branch],
        range: Range<usize>,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let Some((data, root)) = self.model.metadata_source() else {
            return Vec::new();
        };
        let current = self.model.folder();
        let selected = self.model.selection();
        let data = data.read().unwrap_or_else(|e| e.into_inner());
        let tree = &data.tree;
        range
            .filter_map(|index| Some((index, *rows.get(index)?)))
            .filter(|(_, row)| tree.contains(row.id))
            .map(|(index, row)| {
                let id = row.id;
                let bytes = tree.total(id).known_bytes;
                let share = tree
                    .parent(id)
                    .and_then(|p| tree.total(p).known_bytes)
                    .filter(|&n| n > 0)
                    .zip(bytes)
                    .map_or(0., |(all, part)| (part as f64 / all as f64) as f32);
                let name = if id != tree.root() {
                    String::from_utf16_lossy(tree.name(id))
                } else if root.as_os_str().is_empty() {
                    crate::app::ALL_DRIVES.to_owned()
                } else {
                    root.display().to_string()
                };
                let active = current == Some(id);
                let picked = selected == Some(Selection::Node(id));
                let indent = 4. + f32::from(row.depth.min(40)) * 13.;
                let mut chevron = div()
                    .id(("branch-toggle", index))
                    .flex_none()
                    .w(px(16.))
                    .h_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(px(11.))
                    .text_color(color(INK_DIM));
                if !row.leaf {
                    chevron = chevron
                        .hover(|el| el.text_color(color(INK)))
                        .child(if row.open { "▾" } else { "▸" })
                        .on_click(cx.listener(move |v, _, _, cx| {
                            cx.stop_propagation();
                            let open = !v.branches.is_open(id);
                            v.branches.set_open(id, open);
                            cx.notify();
                        }));
                }
                div()
                    .id(("branch", index))
                    .role(Role::TreeItem)
                    .aria_label(name.clone())
                    .aria_selected(active)
                    .relative()
                    .flex()
                    .items_center()
                    .w_full()
                    .h(px(TREE_ROW))
                    .pl(px(indent))
                    .pr(px(8.))
                    .gap(px(3.))
                    .cursor_pointer()
                    .text_size(px(12.5))
                    .bg(if active {
                        color(ROW_ACTIVE)
                    } else {
                        transparent_black()
                    })
                    .when(!active, |el| el.hover(|s| s.bg(color(HOVER))))
                    .when(picked && !active, |el| {
                        el.border_1().border_color(color(LINE_STRONG))
                    })
                    .child(chevron)
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_color(color(if active { INK } else { INK_SOFT }))
                            .when(active, |el| el.font_weight(FontWeight::SEMIBOLD))
                            .child(name),
                    )
                    .when(row.depth > 0, |el| {
                        el.child(
                            div()
                                .flex_none()
                                .w(px(30.))
                                .h(px(4.))
                                .bg(color(LINE))
                                .child(div().h_full().w(px(30. * share.min(1.))).bg(color(LINK))),
                        )
                    })
                    .child(
                        div()
                            .flex_none()
                            .min_w(px(66.))
                            .text_right()
                            .font_family(MONO)
                            .text_size(px(11.5))
                            .text_color(color(INK_MUTED))
                            .child(bytes.map_or("—".into(), |n| format_bytes(n.into()))),
                    )
                    .on_click(cx.listener(move |v, event: &ClickEvent, _, cx| {
                        v.report = None;
                        if v.model.folder() != Some(id) {
                            v.model.open_folder(id);
                            // The row is already in place, so do not scroll.
                            v.tree_folder = v.model.folder();
                        }
                        if event.click_count() >= 2 {
                            let open = !v.branches.is_open(id);
                            v.branches.set_open(id, open);
                        }
                        cx.notify();
                    }))
                    .on_mouse_down(
                        MouseButton::Right,
                        cx.listener(move |v, event: &MouseDownEvent, _, cx| {
                            v.open_entry_menu(vec![id], event.position, cx);
                        }),
                    )
                    .into_any_element()
            })
            .collect()
    }

    fn favorite_rows(&self, cx: &mut Context<Self>) -> Div {
        let mut list = div()
            .flex()
            .flex_none()
            .flex_col()
            .child(pane_header("Ulubione"));
        let mut rows = div()
            .id("favorites")
            .flex()
            .flex_col()
            .max_h(px(6. * TREE_ROW))
            .overflow_y_scroll();
        for (index, path) in self.settings.favorites.iter().enumerate() {
            rows = rows.child(self.favorite(index, path, cx).w_full());
        }
        list = list.child(rows);
        list
    }

    /// One favourite: opens inside the current result or starts a scan.
    pub(super) fn favorite(
        &self,
        index: usize,
        path: &str,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let active = self.model.path_text().eq_ignore_ascii_case(path);
        let name = std::path::Path::new(path)
            .file_name()
            .map_or_else(|| path.to_owned(), |n| n.to_string_lossy().into_owned());
        let hint = if index < 9 {
            format!("{path}  (Alt+{})", index + 1)
        } else {
            path.to_owned()
        };
        div()
            .id(("favorite", index))
            .role(Role::Button)
            .aria_label(hint.clone())
            .tooltip(tip(hint))
            .flex()
            .flex_none()
            .items_center()
            .h(px(TREE_ROW))
            .pl(px(8.))
            .pr(px(4.))
            .gap(px(6.))
            .cursor_pointer()
            .text_size(px(12.5))
            .text_color(color(INK_SOFT))
            .when(active, |el| el.bg(color(ROW_ACTIVE)))
            .hover(|el| el.bg(color(HOVER)))
            .child(div().flex_1().min_w_0().truncate().child(name))
            .child(
                div()
                    .id(("favorite-remove", index))
                    .role(Role::Button)
                    .aria_label("Usuń z ulubionych")
                    .flex_none()
                    .px(px(5.))
                    .text_color(color(INK_DIM))
                    .hover(|el| el.text_color(color(ERROR)))
                    .child("×")
                    .on_click(cx.listener(move |v, _, _, cx| {
                        cx.stop_propagation();
                        if index < v.settings.favorites.len() {
                            v.settings.favorites.remove(index);
                        }
                        cx.notify();
                    })),
            )
            .on_click(cx.listener(move |v, _, _, cx| v.open_favorite(index, cx)))
    }

    pub(super) fn open_favorite(&mut self, index: usize, cx: &mut Context<Self>) {
        let Some(path) = self.settings.favorites.get(index).cloned() else {
            return;
        };
        self.open_location(&path, cx);
    }

    /// Goes to `path` in the current result, or scans it when it is outside.
    pub(super) fn open_location(&mut self, path: &str, cx: &mut Context<Self>) {
        self.report = None;
        if let Some(id) = self.model.find_path(std::path::Path::new(path)) {
            if self.model.folder() != Some(id) {
                self.model.open_folder(id);
            }
            self.model.set_focus(Focus::Results);
        } else if !self.model.is_scanning() {
            if path == crate::app::ALL_DRIVES {
                self.model.start_all_drives();
            } else {
                self.model.set_source_input(path);
                self.model.start_scan();
            }
        }
        cx.notify();
    }

    pub(super) fn pin_bar(&self, cx: &mut Context<Self>) -> Stateful<Div> {
        let mut bar = div()
            .id("pins")
            .flex()
            .flex_none()
            .items_center()
            .overflow_x_scroll()
            .w_full()
            .h(px(PIN_BAR_HEIGHT))
            .bg(color(SURFACE))
            .px(px(8.))
            .gap(px(4.))
            .text_size(px(12.))
            .text_color(color(INK_DIM))
            .child("Ulubione");
        for (index, path) in self.settings.favorites.iter().enumerate() {
            bar = bar.child(self.favorite(index, path, cx).max_w(px(200.)));
        }
        bar
    }

    /// Drives, favourites and earlier scans, shown before the first scan.
    pub(super) fn start_page(&self, cx: &mut Context<Self>) -> AnyElement {
        let mut page = div()
            .flex()
            .flex_col()
            .w_full()
            .max_w(px(900.))
            .child(pane_header("Dyski"));
        for (i, d) in self.drives.iter().enumerate() {
            let root = d.name.clone();
            let mft_root = d.name.clone();
            let mut row = div()
                .flex()
                .flex_none()
                .items_center()
                .gap(px(12.))
                .h(px(34.))
                .px(px(8.))
                .border_b_1()
                .border_color(color(LINE))
                .child(
                    div()
                        .flex_none()
                        .w(px(34.))
                        .font_family(MONO)
                        .text_size(px(13.))
                        .child(d.label.clone()),
                );
            if let Some((total, free)) = d.usage {
                let used = total - free;
                let ratio = used as f32 / total as f32;
                let tone = if ratio >= 0.9 { WARNING } else { LINK };
                row = row
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(60.))
                            .h(px(8.))
                            .bg(color(LINE))
                            .child(div().w(gpui::relative(ratio)).h_full().bg(color(tone))),
                    )
                    .child(number(format!("{:.0}%", ratio * 100.), 44.).text_color(color(tone)))
                    .child(number(
                        format!(
                            "{} z {}",
                            format_bytes(used.into()),
                            format_bytes(total.into())
                        ),
                        170.,
                    ))
                    .child(number(format!("wolne {}", format_bytes(free.into())), 124.));
            } else {
                row = row.child(
                    div()
                        .flex_1()
                        .text_color(color(INK_DIM))
                        .child("Brak informacji o pojemności"),
                );
            }
            row = row.child(action_button(
                cx,
                ("quick-scan", i),
                "Skanuj",
                format!("Skanuj {root}"),
                ButtonState::new(ButtonKind::Outline),
                move |model| {
                    model.set_source_input(&root);
                    model.start_scan();
                },
            ));
            if self.elevated {
                row = row.child(action_button(
                    cx,
                    ("quick-mft", i),
                    "MFT",
                    format!("Skanuj tablicę MFT dysku {mft_root}"),
                    ButtonState::new(ButtonKind::Outline),
                    move |model| {
                        model.set_source_input(&mft_root);
                        model.start_mft();
                    },
                ));
            }
            page = page.child(row);
        }
        if !self.settings.favorites.is_empty() {
            page = page.child(pane_header("Ulubione").mt(px(16.)));
            for (index, path) in self.settings.favorites.iter().enumerate() {
                page = page.child(self.favorite(index, path, cx));
            }
        }
        if !self.settings.history.is_empty() {
            page = page
                .child(pane_header("Ostatnie skany").mt(px(16.)))
                .child(self.history_rows(8, cx));
        }
        div()
            .id("start-page")
            .flex()
            .flex_col()
            .items_center()
            .flex_1()
            .h_full()
            .min_w_0()
            .min_h_0()
            .overflow_y_scroll()
            .p(px(12.))
            .child(page)
            .into_any_element()
    }

    pub(super) fn history_rows(&self, limit: usize, cx: &mut Context<Self>) -> Div {
        let mut list = div().flex().flex_col();
        let count = self.settings.history.len();
        for (index, scan) in self.settings.history.iter().enumerate().rev().take(limit) {
            let growth = self.settings.growth(index);
            let path = scan.path.clone();
            list = list.child(
                div()
                    .id(("history", count - index))
                    .role(Role::Button)
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap(px(10.))
                    .h(px(24.))
                    .px(px(8.))
                    .cursor_pointer()
                    .border_b_1()
                    .border_color(color(LINE))
                    .hover(|el| el.bg(color(HOVER)))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_color(color(INK))
                            .child(scan.path.clone()),
                    )
                    .child(number(crate::metadata::stamp(scan.when), 124.))
                    .child(number(format!("{} plików", format_count(scan.files)), 136.))
                    .child(number(
                        format!(
                            "{}{}",
                            if scan.partial { "≥ " } else { "" },
                            format_bytes(scan.bytes.into())
                        ),
                        90.,
                    ))
                    .child(
                        number(
                            growth.map_or("—".into(), |n| {
                                let sign = match n {
                                    0 => "",
                                    1.. => "+",
                                    _ => "−",
                                };
                                format!("{sign}{}", format_bytes(n.unsigned_abs()))
                            }),
                            90.,
                        )
                        .text_color(color(match growth {
                            Some(1..) => WARNING,
                            Some(i128::MIN..=-1) => SUCCESS,
                            _ => INK_DIM,
                        })),
                    )
                    .child(number(
                        format!(
                            "{}{}",
                            crate::app::format_elapsed_ms(scan.elapsed_ms),
                            if scan.mft { " MFT" } else { "" }
                        ),
                        84.,
                    ))
                    .on_click(cx.listener(move |v, _, _, cx| {
                        v.dialog = None;
                        v.open_location(&path, cx);
                    })),
            );
        }
        list
    }
}

/// Right-aligned figure of a fixed width.
pub(super) fn number(text: impl Into<SharedString>, width: f32) -> Div {
    div()
        .flex_none()
        .w(px(width))
        .truncate()
        .text_right()
        .font_family(MONO)
        .text_size(px(12.))
        .text_color(color(INK_MUTED))
        .child(text.into())
}

pub(super) fn pane_header(title: &'static str) -> Div {
    div()
        .flex()
        .flex_none()
        .items_center()
        .justify_between()
        .w_full()
        .h(px(LIST_HEADER_HEIGHT))
        .px(px(8.))
        .bg(color(PANEL))
        .border_b_1()
        .border_color(color(LINE))
        .text_size(px(12.))
        .font_weight(FontWeight::MEDIUM)
        .text_color(color(INK_DIM))
        .child(title)
}

struct Tip(SharedString);

impl Render for Tip {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .max_w(px(420.))
            .px(px(8.))
            .py(px(4.))
            .bg(color(PANEL))
            .border_1()
            .border_color(color(LINE_STRONG))
            .rounded(px(3.))
            .font_family(SANS)
            .text_size(px(12.))
            .text_color(color(INK_SOFT))
            .child(self.0.clone())
    }
}

pub(super) fn tip(
    text: impl Into<SharedString>,
) -> impl Fn(&mut Window, &mut App) -> gpui::AnyView + 'static {
    let text = text.into();
    move |_, cx| cx.new(|_| Tip(text.clone())).into()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings() -> Settings {
        Settings {
            details_open: true,
            ..Settings::default()
        }
    }

    #[test]
    fn panes_fill_the_window_exactly() {
        let s = settings();
        for view in [ViewMode::List, ViewMode::Map, ViewMode::Split] {
            for (w, h) in [(1240., 800.), (900., 600.), (2560., 1400.)] {
                let f = Frame::new((w, h), Chrome::default(), &s, view);
                let used = f.tree + f.center + f.details + 2. * DIVIDER;
                assert!((used - w).abs() < 0.01, "{f:?}");
                assert_eq!(f.top + f.height + SELECTION_HEIGHT + STATUS_BAR_HEIGHT, h);
                if view == ViewMode::Split {
                    let map = f.map.1 + LIST_HEADER_HEIGHT + LEGEND_HEIGHT;
                    assert!((f.list + DIVIDER + map - f.height).abs() < 0.01);
                }
            }
        }
    }

    #[test]
    fn bars_and_hidden_panes_change_the_map() {
        let mut s = settings();
        let all = Chrome {
            source: true,
            pins: true,
            filter: true,
            issues: true,
            message: true,
            report: false,
        };
        let plain = Frame::new((1240., 800.), Chrome::default(), &s, ViewMode::Map);
        let busy = Frame::new((1240., 800.), all, &s, ViewMode::Map);
        assert_eq!(
            plain.height - busy.height,
            TOP_BAR_HEIGHT
                + PIN_BAR_HEIGHT
                + FILTER_BAR_HEIGHT
                + ISSUES_HEIGHT
                + MESSAGE_BAR_HEIGHT
        );
        s.tree_open = false;
        s.details_open = false;
        s.legend_open = false;
        let bare = Frame::new((1240., 800.), Chrome::default(), &s, ViewMode::Map);
        assert_eq!((bare.tree, bare.details, bare.center), (0., 0., 1240.));
        assert_eq!(bare.map.1, plain.map.1 + LEGEND_HEIGHT);
    }

    #[test]
    fn narrow_windows_give_up_side_panes_first() {
        let s = settings();
        let f = Frame::new((780., 600.), Chrome::default(), &s, ViewMode::Split);
        assert!(f.tree > 0. && f.center >= CENTER_MIN);
        let f = Frame::new((420., 300.), Chrome::default(), &s, ViewMode::Split);
        assert_eq!((f.tree, f.details), (0., 0.));
        let f = Frame::new((50., 50.), Chrome::default(), &s, ViewMode::Split);
        assert!(f.center >= 120. && f.map.1 >= 60. && f.list == 0.);
    }
}
