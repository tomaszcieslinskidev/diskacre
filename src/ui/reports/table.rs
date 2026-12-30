//! Frame, navigation and tables shared by all reports.
use super::*;
use crate::ui::kit::{file_icon, folder_icon, meter};

pub(super) const ROW: f32 = 26.;
const NAV_WIDTH: f32 = 206.;
/// Below this width the navigation moves into a menu.
const NAV_LIMIT: f32 = 800.;
pub(super) const SIZE: f32 = 84.;
const COUNT: f32 = 84.;
const SHARE: f32 = 128.;

/// Heading of a report.
pub(super) struct Head {
    pub title: SharedString,
    pub note: SharedString,
    pub back: bool,
    /// Whether the list of reports belongs next to this one.
    pub nav: bool,
    pub actions: Vec<AnyElement>,
}

/// Columns that fit into the width of a table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Fit {
    pub count: bool,
    pub allocated: bool,
    pub share: bool,
}

pub(super) fn fit(width: f32) -> Fit {
    Fit {
        count: width >= 420.,
        share: width >= 520.,
        allocated: width >= 640.,
    }
}

/// Table heading cell. A sortable one reacts to clicks.
pub(super) fn head_cell(label: impl Into<SharedString>, width: Option<f32>) -> Div {
    div()
        .flex()
        .items_center()
        .h_full()
        .min_w_0()
        .map(|el| match width {
            Some(width) => el.flex_none().w(px(width)).justify_end(),
            None => el.flex_1(),
        })
        .child(div().truncate().child(label.into()))
}

pub(super) fn head_row() -> Div {
    div()
        .flex()
        .flex_none()
        .items_center()
        .w_full()
        .h(px(LIST_HEADER_HEIGHT))
        .px(px(12.))
        .gap(px(12.))
        .bg(color(PANEL))
        .border_y_1()
        .border_color(color(LINE))
        .text_size(px(12.))
        .font_weight(FontWeight::MEDIUM)
        .text_color(color(INK_DIM))
}

/// Table row. The full width keeps the columns under their headings.
pub(super) fn body_row(id: (&'static str, usize), selected: bool, active: bool) -> Stateful<Div> {
    div()
        .id(id)
        .flex()
        .items_center()
        .w_full()
        .h(px(ROW))
        .px(px(12.))
        .gap(px(12.))
        .text_size(px(13.))
        .bg(color(if selected {
            ROW_ACTIVE
        } else if id.1.is_multiple_of(2) {
            SURFACE
        } else {
            CANVAS
        }))
        .when(active, |el| {
            el.cursor_pointer()
                .when(!selected, |el| el.hover(|s| s.bg(color(HOVER))))
        })
}

pub(super) fn share_cell(ratio: f64, tint: u32) -> Div {
    div()
        .flex()
        .flex_none()
        .items_center()
        .justify_between()
        .w(px(SHARE))
        .child(meter(ratio as f32, 6., tint).w(px(66.)))
        .child(panels::number(percent(ratio), 54.))
}

pub(super) fn tick(on: bool) -> Div {
    div()
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .size(px(14.))
        .rounded(px(3.))
        .border_1()
        .border_color(color(if on { LINK } else { LINE_STRONG }))
        .bg(color(if on { ROW_ACTIVE } else { SURFACE }))
        .text_size(px(11.))
        .text_color(color(INK))
        .child(if on { "✓" } else { "" })
}

fn columns_of(page: usize) -> &'static str {
    match page {
        LENGTHS => tr!("Characters"),
        _ => tr!("Files"),
    }
}

/// Name and folder of a path, the folder relative to the scanned one.
pub(super) fn split(path: &str, base: &str) -> (String, String) {
    let path = std::path::Path::new(path);
    let name = path.file_name().map_or_else(
        || path.display().to_string(),
        |n| n.to_string_lossy().into(),
    );
    let parent = path.parent().unwrap_or(path);
    let folder = match parent.strip_prefix(base) {
        Ok(rest) if rest.as_os_str().is_empty() => tr!("in this folder").to_owned(),
        Ok(rest) => rest.display().to_string(),
        Err(_) => parent.display().to_string(),
    };
    (name, folder)
}

impl AppView {
    pub(super) fn report_frame(
        &self,
        width: f32,
        head: Head,
        content: Vec<AnyElement>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let wide = head.nav && width >= NAV_LIMIT;
        let mut title = div()
            .flex()
            .flex_none()
            .items_center()
            .gap(px(8.))
            .px(px(12.))
            .pt(px(10.))
            .pb(px(8.));
        if head.nav && !wide {
            title = title.child(chip("report-menu", tr!("Reports ▾"), false).on_click(
                cx.listener(|v, event: &ClickEvent, _, cx| {
                    v.open_report_menu(event.position(), cx)
                }),
            ));
        }
        if head.back {
            title = title.child(
                chip("report-back", tr!("← Back"), false).on_click(cx.listener(|v, _, _, cx| {
                    let page = v
                        .report
                        .as_ref()
                        .and_then(|p| p.parent.as_ref())
                        .map(|p| p.page);
                    if let Some(page) = page {
                        v.restore_report(page, cx);
                    }
                })),
            );
        }
        title = title
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w_0()
                    .child(
                        div()
                            .truncate()
                            .text_size(px(17.))
                            .line_height(px(22.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(head.title),
                    )
                    .child(
                        div()
                            .truncate()
                            .text_size(px(12.5))
                            .text_color(color(INK_DIM))
                            .child(head.note),
                    ),
            )
            .children(head.actions)
            .child(
                chip("report-close", tr!("Close"), false)
                    .tooltip(panels::tip(tr!("Back to the list and map (Esc)")))
                    .on_click(cx.listener(|v, _, _, cx| {
                        v.report = None;
                        cx.notify();
                    })),
            );
        div()
            .flex()
            .flex_none()
            .w(px(width))
            .h_full()
            .min_h_0()
            .overflow_hidden()
            .bg(color(CANVAS))
            .when(wide, |el| el.child(self.report_nav(cx)))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w_0()
                    .min_h_0()
                    .child(title)
                    .children(content),
            )
            .into_any_element()
    }

    fn report_nav(&self, cx: &mut Context<Self>) -> Stateful<Div> {
        let current = self.current_place();
        let mut nav = div()
            .id("report-nav")
            .role(Role::Navigation)
            .aria_label(tr!("Reports"))
            .flex()
            .flex_col()
            .flex_none()
            .w(px(NAV_WIDTH))
            .h_full()
            .min_h_0()
            .overflow_y_scroll()
            .px(px(8.))
            .pb(px(12.))
            .bg(color(SURFACE))
            .border_r_1()
            .border_color(color(LINE));
        let item = |place: Place, label: &'static str, index: usize| {
            let active = current == Some(place);
            div()
                .id(("nav", index))
                .role(Role::Button)
                .flex()
                .flex_none()
                .items_center()
                .h(px(26.))
                .px(px(8.))
                .rounded(px(4.))
                .cursor_pointer()
                .text_size(px(13.))
                .text_color(color(if active { INK } else { INK_SOFT }))
                .when(active, |el| {
                    el.bg(color(ROW_ACTIVE)).font_weight(FontWeight::MEDIUM)
                })
                .when(!active, |el| el.hover(|s| s.bg(color(HOVER))))
                .child(div().truncate().child(label))
                .on_click(cx.listener(move |v, _, _, cx| v.open_place(place, cx)))
        };
        let mut index = 0;
        for (group, places) in NAV {
            nav = nav.child(kit::section(crate::lang::get(group)).px(px(8.)));
            for &(place, label) in places {
                nav = nav.child(item(place, crate::lang::get(label), index));
                index += 1;
            }
        }
        nav = nav.child(kit::section(tr!("Ready-made searches")).px(px(8.)));
        for (i, preset) in PRESETS.iter().enumerate() {
            nav = nav.child(item(Place::Preset(i), crate::lang::get(preset.0), index));
            index += 1;
        }
        nav
    }

    pub(in crate::ui) fn render_report(&self, width: f32, cx: &mut Context<Self>) -> AnyElement {
        let Some(p) = self.report.as_ref() else {
            return div().into_any_element();
        };
        if let Some(state) = &p.delta {
            return self.render_delta(state, width, cx);
        }
        if let Some(state) = &p.dupes {
            return self.render_dupes(state, width, cx);
        }
        let mut actions = Vec::new();
        if p.result.is_some() {
            let label = if p.copied {
                tr!("Copied")
            } else if p.picked.is_empty() {
                tr!("Copy CSV")
            } else {
                tr!("Copy CSV of the selection")
            };
            actions.push(
                chip("report-copy", label, false)
                    .tooltip(panels::tip(tr!("Copy the table to the clipboard (Ctrl+C)")))
                    .on_click(cx.listener(|v, _, _, cx| v.copy_report(cx)))
                    .into_any_element(),
            );
        }
        // The legend of the map opens a category without any filter.
        let legend = crate::analysis::kinds::FILE_KINDS
            .iter()
            .any(|(_, name)| p.title == crate::lang::get(name));
        let (title, note): (SharedString, SharedString) = if p.copies.is_some() {
            (
                tr!("Same names").into(),
                tr!("The same name and size do not confirm identical contents").into(),
            )
        } else if p.title.is_empty() {
            let (title, note) = describe(p.page);
            (title.into(), note.into())
        } else {
            let from = match &p.parent {
                Some(parent) if parent.copies.is_some() => tr!("Same names"),
                Some(_) if p.preset.is_some() => tr!("Ready-made search"),
                Some(parent) => describe(parent.page).0,
                None if legend => tr!("Category from the map legend"),
                None => tr!("Filter results in subfolders"),
            };
            (p.title.clone().into(), from.into())
        };
        if p.parent.is_none() && !p.title.is_empty() && p.copies.is_none() && !legend {
            actions.insert(
                0,
                chip("edit-search", tr!("Change filters"), false)
                    .on_click(cx.listener(|v, _, _, cx| {
                        v.report = None;
                        v.model.set_focus(Focus::FilterName);
                        cx.notify();
                    }))
                    .into_any_element(),
            );
        }
        let head = Head {
            title,
            note,
            back: p.parent.is_some() && p.preset.is_none(),
            nav: !self.shows_types(),
            actions,
        };
        let table = if head.nav && width >= NAV_LIMIT {
            width - NAV_WIDTH
        } else {
            width
        };
        let Some(r) = &p.result else {
            let text = if p.copies.is_some() {
                tr!("Grouping names and sizes…")
            } else {
                tr!("Computing folder statistics…")
            };
            let wait = empty(text, tr!("Esc cancels")).into_any_element();
            return self.report_frame(width, head, vec![wait], cx);
        };
        let content = if p.general() && matches!(p.page, EXTENSIONS | CATEGORIES) {
            self.types_content(p, r, table, cx)
        } else {
            self.page_content(p, r, table, cx)
        };
        self.report_frame(width, head, content, cx)
    }

    /// Key figures of the whole report.
    pub(super) fn figures(&self, p: &Panel, r: &analysis::Report, cx: &mut Context<Self>) -> Div {
        let mut row = div()
            .flex()
            .flex_none()
            .flex_wrap()
            .items_end()
            .gap_x(px(26.))
            .gap_y(px(6.))
            .px(px(12.))
            .pb(px(10.));
        if let Some(groups) = r.copy_groups {
            row = row.child(figure(tr!("Groups"), format_count(groups), INK));
        }
        row = row
            .child(figure(tr!("Size"), format_bytes(r.bytes), INK))
            .when_some(r.allocated, |el, n| {
                el.child(figure(tr!("On disk"), format_bytes(n), INK))
            })
            .child(figure(tr!("Files"), format_count(r.files), INK));
        if p.general() {
            if p.page == EMPTY {
                row = row.child(figure(tr!("Empty folders"), format_count(r.empty), INK));
            }
            if p.page == LINKS {
                row = row.child(figure(tr!("Links"), format_count(r.links), INK));
            }
        } else if p.copies.is_none() {
            row = row.child(figure(
                tr!("Folders with results"),
                format_count(r.locations),
                INK,
            ));
        }
        if p.general() && matches!(p.page, EXTENSIONS | CATEGORIES) {
            let types = r.pages[EXTENSIONS].iter().filter(|r| r.count > 0).count();
            row = row.child(figure(tr!("Types"), format_count(types as u64), INK));
        }
        let gaps = self.model.issue_count();
        row.when(r.partial || r.unknown > 0, |el| {
            let text = match (r.partial, r.unknown) {
                (true, 0) => trn!(
                    gaps as u64,
                    "The scan skipped {0} item|The scan skipped {0} items",
                    format_count(gaps as u64)
                ),
                (_, n) => trn!(
                    n,
                    "{0} file without a size|{0} files without a size",
                    format_count(n)
                ),
            };
            el.child(
                div()
                    .id("report-gaps")
                    .role(Role::Button)
                    .cursor_pointer()
                    .pb(px(3.))
                    .text_size(px(12.5))
                    .text_color(color(WARNING))
                    .hover(|s| s.text_color(color(INK)))
                    .child(text)
                    .on_click(cx.listener(|v, _, _, cx| {
                        v.model.toggle_issues();
                        v.model.set_focus(Focus::Results);
                        cx.notify();
                    })),
            )
        })
    }

    /// Two-way switch between shares of size and of the number of files.
    pub(super) fn unit_switch(&self, by_count: bool, cx: &mut Context<Self>) -> Div {
        let mut row = div().flex().flex_none().gap(px(4.));
        for (i, label) in [tr!("Size"), tr!("File count")].into_iter().enumerate() {
            row = row.child(
                chip(("report-unit", i), label, by_count == (i == 1)).on_click(cx.listener(
                    move |v, _, _, cx| {
                        if let Some(p) = &mut v.report {
                            p.by_count = i == 1;
                            if let Some(r) = &p.result {
                                p.types.by_count = p.by_count;
                                p.types.arrange(r);
                            }
                            cx.notify();
                        }
                    },
                )),
            );
        }
        row
    }

    /// One bar split into the groups of a page.
    pub(super) fn split_bar(
        &self,
        page: usize,
        r: &analysis::Report,
        by_count: bool,
        cx: &mut Context<Self>,
    ) -> Div {
        let total = if by_count {
            u128::from(r.files)
        } else {
            r.bytes
        };
        let mut bar = div()
            .flex()
            .flex_none()
            .h(px(24.))
            .mx(px(12.))
            .mb(px(10.))
            .gap(px(1.))
            .rounded(px(4.))
            .overflow_hidden()
            .bg(color(PANEL));
        if total == 0 {
            return bar;
        }
        for (i, row) in r.pages[page].iter().enumerate() {
            let amount = if by_count {
                u128::from(row.count)
            } else {
                row.bytes
            };
            let (Some(group), true) = (analysis::Group::from_row(page, row), amount > 0) else {
                continue;
            };
            let Some(tint) = group_tint(&group) else {
                continue;
            };
            let ratio = amount as f64 / total as f64;
            let label = row.label.clone();
            let text = if ratio > 0.16 {
                format!("{label} {}", percent(ratio))
            } else if ratio > 0.07 {
                percent(ratio)
            } else {
                String::new()
            };
            bar = bar.child(
                div()
                    .id(("band", i))
                    .role(Role::Button)
                    .aria_label(label.clone())
                    .tooltip(panels::tip(format!(
                        "{label}: {}, {}, {}",
                        format_bytes(row.bytes),
                        trn!(row.count, "{0} file|{0} files", format_count(row.count)),
                        percent(ratio)
                    )))
                    .flex()
                    .flex_none()
                    .w(gpui::relative(ratio as f32))
                    .h_full()
                    .items_center()
                    .justify_center()
                    .overflow_hidden()
                    .cursor_pointer()
                    .bg(color(tint))
                    .hover(|s| s.opacity(0.8))
                    .text_size(px(12.))
                    .child(div().truncate().child(text))
                    .on_click(cx.listener(move |v, _, _, cx| {
                        v.open_group(page, group.clone(), label.clone(), cx);
                    })),
            );
        }
        bar
    }

    /// Shows the files of a group: beside the types, or as a drill-down.
    pub(super) fn open_group(
        &mut self,
        page: usize,
        group: analysis::Group,
        label: String,
        cx: &mut Context<Self>,
    ) {
        let current = self.model.scan_generation().zip(self.model.folder());
        let Some(p) = &self.report else { return };
        if p.parent.is_some() || Some(p.key) != current {
            return;
        }
        if self.shows_types() && p.types.beside.get() {
            self.load_type(group, label, cx);
        } else if p.page == page || p.copies.is_some() || self.shows_types() {
            self.start_report(Some(group), label, cx);
        }
    }

    fn page_content(
        &self,
        p: &Panel,
        r: &analysis::Report,
        width: f32,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let page = p.page;
        let drill = !p.title.is_empty() && p.copies.is_none();
        let split_page = p.general() && matches!(page, SIZES | AGES);
        let mut content = Vec::new();
        let mut top = div()
            .flex()
            .flex_none()
            .items_end()
            .child(self.figures(p, r, cx).flex_1().min_w_0());
        if drill {
            let mut views = div().flex().flex_none().gap(px(4.)).pr(px(12.)).pb(px(12.));
            for (id, label) in [
                (FILES, tr!("Files")),
                (FOLDERS, tr!("Folders by size")),
                (CROWDED, tr!("Folders by count")),
            ] {
                views = views.child(
                    chip(("group-view", id), label, page == id)
                        .on_click(cx.listener(move |v, _, _, cx| v.report_page(id, cx))),
                );
            }
            top = top.child(views);
        }
        if let Some(min) = p.copies {
            let mut sizes = div().flex().flex_none().gap(px(4.)).pr(px(12.)).pb(px(12.));
            for (i, (value, label)) in [
                (1, tr!("All")),
                (1 << 20, tr!("From 1 MiB")),
                (100 << 20, tr!("From 100 MiB")),
                (1 << 30, tr!("From 1 GiB")),
            ]
            .into_iter()
            .enumerate()
            {
                sizes = sizes.child(chip(("min-copy", i), label, min == value).on_click(
                    cx.listener(move |v, _, _, cx| {
                        if min != value {
                            v.find_copies(value, cx);
                        }
                    }),
                ));
            }
            top = top.child(sizes);
        }
        if split_page {
            top = top.child(self.unit_switch(p.by_count, cx).pr(px(12.)).pb(px(12.)));
        }
        content.push(top.into_any_element());
        if split_page {
            content.push(self.split_bar(page, r, p.by_count, cx).into_any_element());
        }
        let count = r.pages[page].len();
        if count == 0 {
            let hint = if page == EMPTY {
                tr!("Every folder contains files or subfolders.")
            } else {
                tr!("This folder has no matching items.")
            };
            content.push(empty(tr!("Nothing found"), hint).into_any_element());
            return content;
        }
        content.push(self.page_header(p, page, width, cx).into_any_element());
        let list = uniform_list(
            ("report-list", page + usize::from(drill) * analysis::PAGES),
            count,
            cx.processor(move |v, range: Range<usize>, _, cx| v.page_rows(page, range, width, cx)),
        )
        .flex_1()
        .min_h_0()
        .w_full();
        content.push(list.into_any_element());
        if pickable(page) && p.copies.is_none() {
            content.push(self.pick_bar(p, r, cx).into_any_element());
        }
        content
    }

    fn page_header(&self, p: &Panel, page: usize, width: f32, cx: &mut Context<Self>) -> Div {
        let entries = matches!(page, FILES | FOLDERS | EMPTY | CROWDED | LENGTHS | LINKS)
            && p.copies.is_none();
        let fit = fit(width);
        let sortable = |index: usize, label: &'static str, cell: Div| {
            let arrow = match p.sort[page] {
                Some((column, down)) if column == index => {
                    if down {
                        " ↓"
                    } else {
                        " ↑"
                    }
                }
                _ => "",
            };
            cell.id(("report-sort", index))
                .role(Role::Button)
                .aria_label(tr!("Sort: {0}", label))
                .cursor_pointer()
                .when(!arrow.is_empty(), |el| el.text_color(color(LINK)))
                .hover(|s| s.text_color(color(INK)))
                .child(arrow)
                .on_click(cx.listener(move |v, _, _, cx| v.sort_report(index, cx)))
        };
        let mut row = head_row();
        if pickable(page) && p.copies.is_none() {
            row = row.child(div().flex_none().w(px(14.)));
        }
        row = row.child(sortable(0, tr!("Name"), head_cell(tr!("Name"), None)));
        if entries {
            row = row.child(head_cell(tr!("Folder"), None));
        }
        if page == LINKS {
            return row.child(head_cell(tr!("Target"), None));
        }
        if page == EMPTY {
            return row;
        }
        let counted = !matches!(page, FILES) || p.copies.is_some();
        if counted && fit.count {
            let label = columns_of(page);
            row = row.child(sortable(1, label, head_cell(label, Some(COUNT))));
        }
        row = row.child(sortable(2, tr!("Size"), head_cell(tr!("Size"), Some(SIZE))));
        if fit.allocated {
            row = row.child(head_cell(tr!("On disk"), Some(SIZE)));
        }
        if fit.share && page != LENGTHS {
            row = row.child(head_cell(tr!("Share"), Some(SHARE)));
        }
        row
    }

    fn page_rows(
        &self,
        page: usize,
        range: Range<usize>,
        width: f32,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let Some((p, r)) = self
            .report
            .as_ref()
            .filter(|p| p.page == page)
            .and_then(|p| Some((p, p.result.as_ref()?)))
        else {
            return Vec::new();
        };
        let base = self.model.path_text();
        let selected = self.model.selection();
        let fit = fit(width);
        let copies = p.copies.is_some();
        let by_count = p.by_count && matches!(page, SIZES | AGES) || page == CROWDED;
        let mut rows = Vec::with_capacity(range.len());
        for index in range {
            let Some(row) = r.pages[page].get(index) else {
                break;
            };
            let group = analysis::Group::from_row(page, row);
            let target = row.target.map(|t| t.0);
            let picked = target.is_some_and(|id| p.picked.contains(&id));
            let current = target.is_some_and(|id| selected == Some(Selection::Node(id)));
            let active = target.is_some() || group.is_some();
            let ratio = if by_count {
                row.count as f64 / r.files.max(1) as f64
            } else {
                row.bytes as f64 / r.bytes.max(1) as f64
            };
            let mut el = body_row(("report-row", index), picked || current, active);
            if pickable(page) && !copies {
                el = el.child(tick(picked).id(("pick", index)).on_click(cx.listener(
                    move |v, _, _, cx| {
                        cx.stop_propagation();
                        v.toggle_pick(target, cx);
                    },
                )));
            }
            let named = |icon: Div, name: String| {
                div()
                    .flex()
                    .flex_1()
                    .items_center()
                    .gap(px(8.))
                    .min_w_0()
                    .child(
                        div()
                            .flex()
                            .flex_none()
                            .w(px(16.))
                            .justify_center()
                            .child(icon),
                    )
                    .child(div().min_w_0().truncate().child(name))
            };
            if target.is_some() {
                let (name, folder) = split(&row.label, &base);
                let dir = matches!(page, FOLDERS | EMPTY | CROWDED);
                let icon = if dir {
                    folder_icon(15.)
                } else {
                    file_icon(14., tile_fill(false, false, 0, &name))
                };
                el = el.child(named(icon, name)).child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_ellipsis_start()
                        .text_color(color(INK_DIM))
                        .child(folder),
                );
            } else {
                let tint = group.as_ref().and_then(group_tint);
                let icon = match tint {
                    Some(tint) => div().size(px(11.)).rounded(px(2.)).bg(color(tint)),
                    None if copies => file_icon(14., tile_fill(false, false, 0, &row.label)),
                    None => div(),
                };
                el = el.child(
                    named(icon, row.label.clone())
                        .when(!active, |el| el.text_color(color(INK_FAINT))),
                );
            }
            if page == LINKS {
                el = el.child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_color(color(INK_MUTED))
                        .child(row.note.clone().unwrap_or_else(|| "—".into())),
                );
            } else if page != EMPTY {
                if (page != FILES || copies) && fit.count {
                    el = el.child(
                        panels::number(format_count(row.count), COUNT)
                            .when(!active, |el| el.text_color(color(INK_FAINT))),
                    );
                }
                el = el.child(
                    panels::number(
                        format!(
                            "{}{}",
                            if row.partial { "≥ " } else { "" },
                            format_bytes(row.bytes)
                        ),
                        SIZE,
                    )
                    .text_color(color(if active { INK } else { INK_FAINT })),
                );
                if fit.allocated {
                    el = el.child(
                        panels::number(row.allocated.map_or("—".into(), format_bytes), SIZE)
                            .when(!active, |el| el.text_color(color(INK_FAINT))),
                    );
                }
                if fit.share && page != LENGTHS {
                    let tint = group.as_ref().and_then(group_tint).unwrap_or(LINK);
                    el = el.child(share_cell(ratio, tint));
                }
            }
            if let Some(id) = target {
                el = self.entry_clicks(el, id, page, cx);
            } else if let Some(group) = group {
                let label = row.label.clone();
                el = el.on_click(cx.listener(move |v, _, _, cx| {
                    v.open_group(page, group.clone(), label.clone(), cx);
                }));
            }
            rows.push(el.into_any_element());
        }
        rows
    }

    /// Entries behave as in the list: a click selects and shows the details,
    /// Ctrl adds to the choice, a double click goes to the entry.
    pub(super) fn entry_clicks(
        &self,
        el: Stateful<Div>,
        id: NodeId,
        page: usize,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        el.on_click(cx.listener(move |v, event: &ClickEvent, _, cx| {
            if event.modifiers().control && pickable(page) {
                v.toggle_pick(Some(id), cx);
            } else if event.click_count() >= 2 {
                v.go_to_entry(id, cx);
            } else {
                v.model.select_node(id);
                cx.notify();
            }
        }))
        .on_mouse_down(
            MouseButton::Right,
            cx.listener(move |v, event: &MouseDownEvent, _, cx| {
                v.model.select_node(id);
                v.open_entry_menu(vec![id], event.position, cx);
            }),
        )
    }

    /// Leaves the report and shows the entry in the list.
    pub(super) fn go_to_entry(&mut self, id: NodeId, cx: &mut Context<Self>) {
        self.report = None;
        if self.model.filter_active() {
            self.model.clear_filter();
        }
        if self.model.node_is_dir(id) == Some(true) {
            self.model.open_folder(id);
        } else {
            self.show_entry(id);
        }
        cx.notify();
    }

    fn toggle_pick(&mut self, id: Option<NodeId>, cx: &mut Context<Self>) {
        if let (Some(id), Some(p)) = (id, &mut self.report) {
            if !p.picked.remove(&id) {
                p.picked.insert(id);
            }
            p.copied = false;
            p.copied_path = false;
            cx.notify();
        }
    }

    /// Bar under a table with rows to choose. It is always there, so the table
    /// does not jump when the first row is chosen.
    fn pick_bar(&self, p: &Panel, r: &analysis::Report, cx: &mut Context<Self>) -> Div {
        let rows = &r.pages[p.page];
        let mut bar = div()
            .flex()
            .flex_none()
            .items_center()
            .gap(px(6.))
            .w_full()
            .h(px(40.))
            .px(px(12.))
            .bg(color(PANEL))
            .border_t_1()
            .border_color(color(LINE));
        if p.picked.is_empty() {
            bar = bar.child(div().pr(px(4.)).text_color(color(INK_DIM)).child(
                if p.page == EMPTY {
                    tr!("Select")
                } else {
                    tr!("Select largest")
                },
            ));
            for limit in [10usize, 50, 100].into_iter().filter(|&n| n < rows.len()) {
                bar = bar.child(
                    chip(("pick-largest", limit), limit.to_string(), false)
                        .on_click(cx.listener(move |v, _, _, cx| v.pick_largest(limit, cx))),
                );
            }
            return bar.child(
                chip("pick-every", tr!("All ({0})", rows.len()), false)
                    .on_click(cx.listener(|v, _, _, cx| v.pick_report_files(true, cx))),
            );
        }
        let sum: u128 = rows
            .iter()
            .filter(|row| row.target.is_some_and(|t| p.picked.contains(&t.0)))
            .map(|row| row.bytes)
            .sum();
        bar.child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .font_weight(FontWeight::MEDIUM)
                .child(tr!(
                    "Selected {0} of {1}, {2}",
                    p.picked.len(),
                    rows.len(),
                    format_bytes(sum)
                )),
        )
        .child(
            chip("pick-none", tr!("Deselect"), false)
                .on_click(cx.listener(|v, _, _, cx| v.pick_report_files(false, cx))),
        )
        .child(
            chip(
                "pick-copy",
                if p.copied_path {
                    tr!("Copied")
                } else {
                    tr!("Copy paths")
                },
                false,
            )
            .on_click(cx.listener(|v, _, _, cx| v.copy_picked_paths(cx))),
        )
        .child(
            chip("pick-recycle", tr!("Move to Recycle Bin…"), true)
                .on_click(cx.listener(|v, _, _, cx| v.recycle_from_report(cx))),
        )
    }
}

/// Pages whose rows can be chosen and moved to the Recycle Bin.
pub(super) fn pickable(page: usize) -> bool {
    matches!(page, FILES | EMPTY)
}

pub(super) fn group_tint(group: &analysis::Group) -> Option<u32> {
    Some(match group {
        analysis::Group::Size(band) | analysis::Group::Age(band) => BAND_COLORS[*band],
        analysis::Group::Category(kind) => kind_fill(*kind),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_split_into_a_name_and_a_relative_folder() {
        let text = |a: &str, b: &str| (a.to_owned(), b.to_owned());
        assert_eq!(split(r"D:\a\b\c.txt", r"D:\a"), text("c.txt", "b"));
        assert_eq!(
            split(r"D:\a\c.txt", r"D:\a"),
            text("c.txt", "w tym folderze")
        );
        assert_eq!(split(r"E:\x\c.txt", r"D:\a"), text("c.txt", r"E:\x"));
    }

    #[test]
    fn narrow_tables_drop_the_least_important_columns_first() {
        assert_eq!(fit(900.), fit(640.));
        assert!(!fit(600.).allocated && fit(600.).share);
        assert!(!fit(450.).share && fit(450.).count);
        assert!(!fit(300.).count);
    }

    #[test]
    fn the_navigation_reaches_every_page_once() {
        let mut pages: Vec<_> = NAV
            .iter()
            .flat_map(|(_, places)| places.iter())
            .filter_map(|(place, _)| match place {
                Place::Page(page) => Some(*page),
                _ => None,
            })
            .collect();
        // Extensions and categories share one view.
        pages.push(EXTENSIONS);
        pages.sort_unstable();
        assert_eq!(pages, (0..analysis::PAGES).collect::<Vec<_>>());
    }
}
