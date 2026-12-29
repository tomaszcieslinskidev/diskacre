mod delta;
mod dupes;
use super::*;
use crate::analysis;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

const BAND_COLORS: [u32; 8] = [
    0x47535F, 0x345570, 0x275E80, 0x226960, 0x516938, 0x80622F, 0x92502E, 0x86445D,
];
const TABS: [&str; analysis::PAGES] = [
    "Pliki",
    "Foldery",
    "Rozszerzenia",
    "Rozmiary",
    "Atrybuty",
    "Puste foldery",
    "Najwięcej plików",
    "Ścieżki",
    "Kategorie",
    "Wiek",
    "Do sprawdzenia",
    "Dowiązania",
];
pub(super) struct Panel {
    pub(super) key: (ScanId, NodeId),
    token: Arc<AtomicBool>,
    delta: Option<delta::State>,
    dupes: Option<dupes::State>,
    copies: Option<u64>,
    parent: Option<Box<Panel>>,
    title: String,
    result: Option<analysis::Report>,
    page: usize,
    picked: std::collections::BTreeSet<NodeId>,
    by_count: bool,
    copied_path: bool,
    copied: bool,
    sort: [Option<(usize, bool)>; TABS.len()],
}
impl Panel {
    fn new(key: (ScanId, NodeId), token: Arc<AtomicBool>, title: String) -> Self {
        Self {
            key,
            token,
            delta: None,
            dupes: None,
            copies: None,
            parent: None,
            title,
            result: None,
            page: 0,
            picked: Default::default(),
            by_count: false,
            copied_path: false,
            copied: false,
            sort: [None; TABS.len()],
        }
    }

    /// Whether a long search still reports its progress.
    pub(super) fn searching(&self) -> bool {
        self.dupes.as_ref().is_some_and(dupes::State::running)
    }
}
impl Drop for Panel {
    fn drop(&mut self) {
        self.token.store(true, Ordering::Relaxed);
    }
}
fn button(id: impl Into<ElementId>, label: impl Into<SharedString>, active: bool) -> Stateful<Div> {
    div()
        .id(id)
        .role(Role::Button)
        .cursor_pointer()
        .px(px(9.))
        .py(px(4.))
        .text_size(px(13.))
        .font_weight(if active {
            FontWeight::SEMIBOLD
        } else {
            FontWeight::MEDIUM
        })
        .rounded(px(4.))
        .border_1()
        .border_color(color(if active { LINK } else { LINE }))
        .bg(color(if active { ROW_ACTIVE } else { PANEL }))
        .text_color(color(if active { LINK } else { INK_SOFT }))
        .hover(|s| s.bg(color(BUTTON_HOVER)))
        .child(label.into())
}
impl AppView {
    pub(super) fn report_toggle(&self, cx: &mut Context<Self>) -> Stateful<Div> {
        button(
            "analysis",
            "Analiza",
            self.report.as_ref().is_some_and(|p| p.delta.is_none()),
        )
        .on_click(cx.listener(|v, _, _, cx| v.toggle_report(cx)))
    }
    pub(super) fn search_files(&mut self, cx: &mut Context<Self>) {
        if self.model.filter_error().is_some()
            || !self.model.filter_active()
            || self.report.is_some()
        {
            return;
        }
        let d = self.model.filter_draft();
        let terms = [d.name, d.extension]
            .into_iter()
            .filter(|s| !s.trim().is_empty())
            .collect::<Vec<_>>()
            .join("  ·  ");
        let title = format!(
            "W podfolderach  ·  {terms} {}",
            if d.min_bytes.is_empty() {
                String::new()
            } else if d.min_bytes.contains("..") || d.min_bytes.trim().starts_with('=') {
                format!(" · {}", d.min_bytes)
            } else {
                format!(" ≥ {}", d.min_bytes)
            }
        );
        self.start_report(
            Some(analysis::Group::Search(self.model.filter().clone())),
            title,
            cx,
        );
    }
    pub(super) fn toggle_report(&mut self, cx: &mut Context<Self>) {
        if self.report.take().is_some_and(|p| p.delta.is_none()) {
            cx.notify();
            return;
        }
        self.start_report(None, String::new(), cx);
    }
    pub(super) fn start_report(
        &mut self,
        group: Option<analysis::Group>,
        title: String,
        cx: &mut Context<Self>,
    ) {
        self.open_panel(group, title, false, None, cx)
    }
    pub(super) fn find_copies(&mut self, minimum: u64, cx: &mut Context<Self>) {
        if self.model.is_scanning() || self.model.folder().is_none() {
            return;
        }
        self.report = None;
        self.open_panel(None, "Możliwe duplikaty".into(), false, Some(minimum), cx);
    }
    fn open_panel(
        &mut self,
        group: Option<analysis::Group>,
        title: String,
        changes: bool,
        copies: Option<u64>,
        cx: &mut Context<Self>,
    ) {
        if self.model.is_scanning() {
            return;
        }
        let (Some(key), Some((data, base))) = (
            self.model.scan_generation().zip(self.model.folder()),
            self.model.metadata_source(),
        ) else {
            return;
        };
        self.clear_map_hover();
        self.hover_row = None;
        self.model.set_focus(Focus::Results);
        let token = Arc::new(AtomicBool::new(false));
        let mut panel = Panel::new(key, token.clone(), title);
        panel.delta = changes.then(delta::State::default);
        panel.copies = copies;
        panel.parent = self.report.take().map(Box::new);
        self.report = Some(panel);
        if changes {
            self.load_delta(data, base, key.1, token, cx);
            return;
        }
        let cancel = token.clone();
        let job = cx.background_executor().spawn(async move {
            if let Some(min) = copies {
                analysis::copies::collect(&data, key.1, min, &cancel)
            } else {
                analysis::collect(&data, &base, key.1, &cancel, group.as_ref())
            }
        });
        cx.spawn(async move |entity, cx| {
            let result = job.await;
            let _ = entity.update(cx, |v, cx| {
                if let Some(panel) = v.report.as_mut()
                    && Arc::ptr_eq(&panel.token, &token)
                {
                    if result.is_some() {
                        panel.result = result;
                    } else {
                        v.report = None;
                    }
                    cx.notify();
                }
            });
        })
        .detach();
        cx.notify();
    }
    pub(super) fn report_page(&mut self, page: usize, cx: &mut Context<Self>) {
        if let Some(p) = &mut self.report
            && !p.title.is_empty()
            && p.copies.is_none()
            && p.delta.is_none()
            && matches!(page, 0 | 1 | 6)
        {
            if p.page != page {
                p.page = page;
                p.picked.clear();
                p.copied = false;
                p.copied_path = false;
                cx.notify();
            }
            return;
        }
        self.restore_report(page, cx);
    }
    fn restore_report(&mut self, page: usize, cx: &mut Context<Self>) {
        if self
            .report
            .as_ref()
            .is_some_and(|p| p.parent.is_none() && !p.title.is_empty())
        {
            return;
        }
        if let Some(parent) = self.report.as_mut().and_then(|p| p.parent.take()) {
            self.report = Some(*parent);
        }
        if let Some(p) = &mut self.report {
            if p.page != page {
                p.picked.clear();
            }
            p.page = page;
            p.copied_path = false;
            p.copied = false;
            cx.notify();
        }
    }
    pub(super) fn pick_report_files(&mut self, all: bool, cx: &mut Context<Self>) {
        if let Some(p) = &mut self.report
            && p.page == 0
            && let Some(r) = &p.result
        {
            p.picked.clear();
            if all {
                p.picked
                    .extend(r.pages[0].iter().filter_map(|row| row.target.map(|t| t.0)));
            }
            p.copied = false;
            p.copied_path = false;
            cx.notify();
        }
    }
    /// Reports describe entries by id, so removed files must not stay listed.
    pub(super) fn prune_report(&mut self) {
        let Some((data, _)) = self.model.metadata_source() else {
            return;
        };
        let current = self.model.scan_generation().zip(self.model.folder());
        let Some(panel) = &mut self.report else {
            return;
        };
        match &mut panel.dupes {
            Some(state) if Some(panel.key) == current && !state.running() => {
                let data = data.read().unwrap_or_else(|e| e.into_inner());
                state.prune(|id| data.tree.attached(id));
            }
            _ => self.report = None,
        }
    }

    pub(super) fn recycle_from_report(&mut self, cx: &mut Context<Self>) {
        let Some(panel) = &self.report else {
            return;
        };
        if panel.dupes.is_some() {
            self.recycle_dupes(cx);
        } else if panel.page == 0 && !panel.picked.is_empty() {
            let ids = panel.picked.iter().copied().collect();
            self.ask_recycle(ids);
            cx.notify();
        }
    }

    fn pick_largest(&mut self, limit: usize, cx: &mut Context<Self>) {
        if let Some(p) = &mut self.report
            && p.page == 0
            && p.copies.is_none()
            && let Some(r) = &p.result
        {
            p.picked.clear();
            p.picked.extend(analysis::largest(&r.pages[0], limit));
            p.copied = false;
            p.copied_path = false;
            cx.notify();
        }
    }
    fn copy_picked_paths(&mut self, cx: &mut Context<Self>) {
        if let Some(p) = &mut self.report
            && let Some(r) = &p.result
            && !p.picked.is_empty()
        {
            let lines = r.pages[0]
                .iter()
                .filter(|row| row.target.is_some_and(|t| p.picked.contains(&t.0)))
                .map(|row| row.label.as_str())
                .collect::<Vec<_>>()
                .join("\r\n");
            cx.write_to_clipboard(gpui::ClipboardItem::new_string(lines));
            p.copied_path = true;
            p.copied = false;
            cx.notify();
        }
    }
    pub(super) fn copy_report(&mut self, cx: &mut Context<Self>) {
        if self.report.as_ref().is_some_and(|p| p.delta.is_some()) {
            self.copy_delta(cx);
            return;
        }
        if self.report.as_ref().is_some_and(|p| p.dupes.is_some()) {
            self.copy_dupes(cx);
            return;
        }
        if let Some(p) = &mut self.report
            && let Some(r) = &p.result
        {
            cx.write_to_clipboard(gpui::ClipboardItem::new_string(analysis::csv(
                p.page == 7,
                r.pages[p.page].iter().filter(|row| {
                    p.picked.is_empty() || row.target.is_some_and(|t| p.picked.contains(&t.0))
                }),
            )));
            p.copied_path = false;
            p.copied = true;
            cx.notify();
        }
    }
    fn sort_report(&mut self, column: usize, cx: &mut Context<Self>) {
        if let Some(p) = &mut self.report
            && let Some(r) = &mut p.result
        {
            let sort = &mut p.sort[p.page];
            let descending = match *sort {
                Some((old, d)) if old == column => !d,
                _ => column != 0,
            };
            *sort = Some((column, descending));
            r.pages[p.page].sort_by(|a, b| {
                let order = match column {
                    0 if a.target.is_some() => std::path::Path::new(&a.label)
                        .file_name()
                        .cmp(&std::path::Path::new(&b.label).file_name())
                        .then_with(|| a.label.cmp(&b.label)),
                    0 => a.label.cmp(&b.label),
                    1 => a.count.cmp(&b.count),
                    _ => a.bytes.cmp(&b.bytes),
                };
                if descending { order.reverse() } else { order }
            });
            p.copied_path = false;
            p.copied = false;
            cx.notify();
        }
    }
    fn file_presets(&self, cx: &mut Context<Self>) -> Stateful<Div> {
        let mut bar = div()
            .id("report-presets")
            .flex()
            .flex_none()
            .items_center()
            .overflow_x_scroll()
            .w_full()
            .h(px(34.))
            .px(px(10.))
            .gap(px(4.))
            .bg(color(SURFACE))
            .text_size(px(12.))
            .text_color(color(INK_DIM))
            .child("Szukaj w gałęzi");
        for (i, (label, min_bytes, max_bytes)) in [
            ("Puste pliki", None, Some(0)),
            ("1 B – 4 KiB", Some(1), Some(4096)),
            ("≥ 1 GiB", Some(1 << 30), None),
            ("≥ 10 GiB", Some(10 << 30), None),
        ]
        .into_iter()
        .enumerate()
        {
            bar = bar.child(
                button(("size-preset", i), label, false)
                    .flex_none()
                    .on_click(cx.listener(move |v, _, _, cx| {
                        if !v
                            .report
                            .as_ref()
                            .is_some_and(|p| p.title.is_empty() && p.result.is_some())
                        {
                            return;
                        }
                        let filter = crate::filter::Filter {
                            min_bytes,
                            max_bytes,
                            ..Default::default()
                        };
                        v.start_report(Some(analysis::Group::Search(filter)), label.to_owned(), cx);
                    })),
            );
        }
        for (i, (name, extensions)) in [
            ("Tymczasowe", "tmp,temp,part,crdownload"),
            ("Logi", "log,etl,evtx,trace"),
            ("Zrzuty pamięci", "dmp,mdmp,hdmp"),
            ("Kopie zapasowe", "bak,bkp,backup,wbcat,tib,tibx"),
            ("Instalatory", "msi,msp,msix,appx,cab"),
            ("Obrazy dysków", "iso,img,vhd,vhdx,vdi,vmdk,qcow2"),
            ("Archiwa", "zip,7z,rar,tar,gz,bz2,xz,zst"),
            ("Wideo", "mp4,mkv,mov,avi,webm,m4v,mts"),
        ]
        .into_iter()
        .enumerate()
        {
            bar = bar.child(
                button(("preset", i), name, false)
                    .flex_none()
                    .on_click(cx.listener(move |v, _, _, cx| {
                        if !v
                            .report
                            .as_ref()
                            .is_some_and(|p| p.title.is_empty() && p.result.is_some())
                        {
                            return;
                        }
                        let filter = crate::filter::Filter {
                            extension: Some(extensions.to_owned()),
                            ..Default::default()
                        };
                        v.start_report(
                            Some(analysis::Group::Search(filter)),
                            format!("{name}  ·  {extensions}"),
                            cx,
                        );
                    })),
            );
        }
        bar
    }
    fn distribution(
        &self,
        page: usize,
        r: &analysis::Report,
        by_count: bool,
        cx: &mut Context<Self>,
    ) -> Div {
        let bar = div()
            .flex()
            .flex_col()
            .gap(px(6.))
            .px(px(12.))
            .py(px(8.))
            .bg(color(SURFACE));
        let mut controls = div()
            .flex()
            .items_center()
            .gap(px(4.))
            .text_size(px(12.))
            .text_color(color(INK_DIM))
            .child(div().flex_1().child(if page == 8 {
                "Kategorie plików w całej gałęzi"
            } else {
                "Rozkład plików według przedziałów rozmiaru"
            }));
        for (i, title) in ["Bajty", "Liczba plików"].iter().enumerate() {
            controls = controls.child(
                button(("distribution-unit", i), *title, by_count == (i == 1)).on_click(
                    cx.listener(move |v, _, _, cx| {
                        if let Some(p) = &mut v.report {
                            p.by_count = i == 1;
                            cx.notify();
                        }
                    }),
                ),
            );
        }
        let mut strip = div()
            .flex()
            .w_full()
            .h(px(26.))
            .overflow_hidden()
            .bg(color(PANEL));
        let total = if by_count {
            u128::from(r.files)
        } else {
            r.bytes
        };
        if total == 0 {
            return bar.child(controls).child("Brak wartości w tej jednostce");
        }
        for (i, row) in r.pages[page].iter().enumerate() {
            let amount = if by_count {
                u128::from(row.count)
            } else {
                row.bytes
            };
            if amount == 0 {
                continue;
            }
            let Some(group) = analysis::Group::from_row(page, row) else {
                continue;
            };
            let label = row.label.clone();
            let ratio = (amount as f64 / total as f64) as f32;
            let tint = match &group {
                analysis::Group::Size(band) => BAND_COLORS[*band],
                analysis::Group::Category(kind) => kind_fill(*kind),
                _ => continue,
            };
            let text = if ratio > 0.22 {
                format!("{label}  {:.0}%", ratio * 100.)
            } else if ratio > 0.065 {
                format!("{:.0}%", ratio * 100.)
            } else {
                String::new()
            };
            strip = strip.child(
                div()
                    .id(("band", i))
                    .role(Role::Button)
                    .aria_label(label.clone())
                    .cursor_pointer()
                    .flex_none()
                    .w(gpui::relative(ratio))
                    .h_full()
                    .bg(color(tint))
                    .overflow_hidden()
                    .flex()
                    .justify_center()
                    .items_center()
                    .text_size(px(12.))
                    .text_color(color(INK))
                    .hover(|s| s.bg(color(HOVER)))
                    .child(div().truncate().child(text))
                    .on_click(cx.listener(move |v, _, _, cx| {
                        if v.report
                            .as_ref()
                            .is_some_and(|p| p.page == page && p.parent.is_none())
                        {
                            v.start_report(Some(group.clone()), label.clone(), cx);
                        }
                    })),
            );
        }
        bar.child(controls).child(strip)
    }

    pub(super) fn render_report(&self, cx: &mut Context<Self>) -> AnyElement {
        let p = self.report.as_ref().unwrap();
        if let Some(state) = &p.delta {
            return self.render_delta(state, cx);
        }
        if let Some(state) = &p.dupes {
            return self.render_dupes(state, cx);
        }
        let page = p.page;
        let mut tabs = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(3.))
            .p(px(6.))
            .bg(color(SURFACE));
        if let Some(parent) = &p.parent {
            let back = parent.page;
            tabs = tabs
                .child(
                    button("report-back", "← Wróć", false)
                        .on_click(cx.listener(move |v, _, _, cx| v.restore_report(back, cx))),
                )
                .child(
                    div()
                        .max_w(px(360.))
                        .truncate()
                        .text_color(color(LINK))
                        .child(p.title.clone()),
                );
        } else {
            if let Some(min) = p.copies {
                tabs = tabs
                    .child(
                        button("exit-copies", "← Analiza", false).on_click(cx.listener(
                            |v, _, _, cx| {
                                v.report = None;
                                v.toggle_report(cx);
                            },
                        )),
                    )
                    .child(
                        div()
                            .px(px(6.))
                            .text_color(color(INK_SOFT))
                            .child("Możliwe duplikaty"),
                    )
                    .child(
                        button("compare-contents", "Porównaj zawartość", true)
                            .on_click(cx.listener(move |v, _, _, cx| v.find_identical(min, cx))),
                    );
                for (i, (value, label)) in [
                    (1, "Od 1 B"),
                    (1 << 20, "≥ 1 MiB"),
                    (100 << 20, "≥ 100 MiB"),
                    (1 << 30, "≥ 1 GiB"),
                ]
                .into_iter()
                .enumerate()
                {
                    tabs = tabs.child(button(("min-copy", i), label, min == value).on_click(
                        cx.listener(move |v, _, _, cx| {
                            if min != value {
                                v.find_copies(value, cx);
                            }
                        }),
                    ));
                }
            } else if !p.title.is_empty() {
                tabs = tabs
                    .child(
                        button("edit-search", "Zmień filtry", false).on_click(cx.listener(
                            |v, _, _, cx| {
                                v.report = None;
                                v.model.set_focus(Focus::FilterName);
                                cx.notify();
                            },
                        )),
                    )
                    .child(
                        div()
                            .max_w(px(430.))
                            .truncate()
                            .text_color(color(LINK))
                            .child(p.title.clone()),
                    );
            } else {
                for (i, title) in TABS.iter().enumerate() {
                    tabs = tabs.child(
                        button(
                            ("analysis-tab", i),
                            if i < 9 {
                                format!("{}  {title}", i + 1)
                            } else {
                                (*title).to_owned()
                            },
                            page == i,
                        )
                        .on_click(cx.listener(move |v, _, _, cx| v.report_page(i, cx))),
                    );
                }
            }
        }
        if p.title.is_empty() {
            tabs = tabs
                .child(
                    button("find-identical", "Duplikaty  Ctrl+J", false)
                        .on_click(cx.listener(|v, _, _, cx| v.find_identical(1 << 20, cx))),
                )
                .child(
                    button("find-copies", "Zgodne nazwy", false)
                        .tooltip(panels::tip(
                            "Pliki o tej samej nazwie i rozmiarze, bez odczytu zawartości",
                        ))
                        .on_click(cx.listener(|v, _, _, cx| v.find_copies(1 << 20, cx))),
                );
        }
        let mut panel = div()
            .flex()
            .flex_col()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .bg(color(CANVAS))
            .child(
                tabs.child(div().flex_1())
                    .when(p.result.is_some(), |bar| {
                        bar.child(
                            button(
                                "report-copy",
                                if p.copied {
                                    "Skopiowano"
                                } else if !p.picked.is_empty() {
                                    "CSV zaznaczenia"
                                } else {
                                    "Kopiuj CSV"
                                },
                                false,
                            )
                            .on_click(cx.listener(|v, _, _, cx| v.copy_report(cx))),
                        )
                    })
                    .child(
                        button("report-close", "Zamknij  Esc", false)
                            .on_click(cx.listener(|v, _, _, cx| v.toggle_report(cx))),
                    ),
            );
        let Some(r) = &p.result else {
            return panel
                .child(
                    div()
                        .p(px(20.))
                        .text_color(color(LINK))
                        .child(if p.copies.is_some() {
                            "Grupowanie nazw i rozmiarów w pamięci…  Esc anuluje"
                        } else {
                            "Obliczanie statystyk folderu…"
                        }),
                )
                .into_any_element();
        };
        let grouped = !p.title.is_empty() && p.copies.is_none();
        if grouped {
            let mut views = div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap(px(5.))
                .px(px(12.))
                .py(px(6.))
                .bg(color(SURFACE));
            for (id, label) in [
                (0usize, "1  Pliki"),
                (1, "2  Foldery wg rozmiaru"),
                (6, "7  Foldery wg liczby plików"),
            ] {
                views = views.child(
                    button(("group-view", id), label, page == id)
                        .on_click(cx.listener(move |v, _, _, cx| v.report_page(id, cx))),
                );
            }
            views = views.child(
                div()
                    .px(px(8.))
                    .text_size(px(12.))
                    .text_color(color(INK_DIM))
                    .child(format!("Foldery z wynikami  {}", format_count(r.locations))),
            );
            panel = panel.child(views);
        }
        if p.title.is_empty() && matches!(page, 0 | 2) {
            panel = panel.child(self.file_presets(cx));
        }
        if matches!(page, 3 | 8) {
            panel = panel.child(self.distribution(page, r, p.by_count, cx));
        }
        let count = r.pages[page].len();
        let note = match page {
            _ if p.copies.is_some() => {
                "Do 250 grup · kliknij nazwę, aby zobaczyć ścieżki · rozmiar obejmuje wszystkie wpisy"
            }
            _ if p.copied_path => "Skopiowano ścieżki do schowka",
            0 => {
                "Do 250 największych plików · Ctrl + klik zaznacza · Ctrl+A zaznacza listę · Shift + klik kopiuje ścieżkę"
            }
            1 | 6 if grouped => {
                "Do 250 folderów · tylko pasujące pliki bezpośrednio w folderze · kliknij, aby otworzyć · Shift + klik kopiuje ścieżkę"
            }
            1 => "Do 250 największych folderów z podfolderami · Shift + klik kopiuje ścieżkę",
            8 => {
                "Kliknij kategorię lub segment wykresu, aby zobaczyć największe pliki · kolory jak na mapie"
            }
            9 => "Według ostatniej modyfikacji · kliknij przedział, aby zobaczyć pliki",
            10 => {
                "Propozycje do przejrzenia, nie lista śmieci · każdy plik należy do jednej grupy · kliknij, aby zobaczyć pliki"
            }
            11 => {
                "Symlinki, junctiony i inne punkty ponownej analizy · skaner nie wchodzi do ich celów · do 250 pozycji"
            }
            2 => "Kliknij rozszerzenie, aby zobaczyć największe pliki",
            3 => "Kliknij przedział rozmiaru logicznego, aby zobaczyć pliki",
            6 => {
                "Do 250 folderów z największą liczbą plików w całej gałęzi · kliknij, aby otworzyć"
            }
            7 => {
                "250 najdłuższych ścieżek plików · długość w jednostkach UTF-16 · kliknij, aby wskazać plik"
            }
            4 => "Kliknij atrybut, aby zobaczyć pliki · plik może mieć kilka atrybutów",
            _ => "Do 250 pustych folderów · kliknij, aby otworzyć · Shift + klik kopiuje ścieżkę",
        };
        let mut summary = format!(
            "{}{} plików o znanym rozmiarze   ·   {}",
            if r.partial {
                "Wynik częściowy   ·   "
            } else {
                ""
            },
            format_count(r.files),
            format_bytes(r.bytes)
        );
        if let Some(allocated) = r.allocated {
            let _ = write!(summary, "   ·   na dysku {}", format_bytes(allocated));
        }
        if page == 11 {
            let _ = write!(summary, "   ·   {} dowiązań", format_count(r.links));
        }
        if let Some(groups) = r.copy_groups {
            summary = format!(
                "{}{} grup   ·   {} wpisów   ·   {} łącznie   ·   pominięto {} bez rozmiaru",
                if r.partial {
                    "Wynik częściowy   ·   "
                } else {
                    ""
                },
                format_count(groups),
                format_count(r.files),
                format_bytes(r.bytes),
                format_count(r.unknown)
            );
        }
        if p.copies.is_some()
            || p.parent
                .as_ref()
                .is_some_and(|parent| parent.copies.is_some())
        {
            panel=panel.child(div().bg(color(SURFACE)).px(px(12.)).py(px(6.)).text_color(color(WARNING)).child("Zgodne nazwy i rozmiary nie potwierdzają identycznej treści. Suma może obejmować dowiązania twarde."));
        }
        if p.title.is_empty() {
            let _ = write!(
                summary,
                "   ·   {} pustych folderów   ·   {} bez rozmiaru",
                format_count(r.empty),
                format_count(r.unknown)
            );
        }
        panel = panel
            .child(
                div()
                    .px(px(12.))
                    .py(px(7.))
                    .text_color(color(if r.partial || r.unknown > 0 {
                        WARNING
                    } else {
                        INK_SOFT
                    }))
                    .child(summary),
            )
            .child(
                div()
                    .px(px(12.))
                    .pb(px(7.))
                    .text_color(color(INK_DIM))
                    .child(note),
            )
            .when(self.model.filter_active(), |el| {
                el.child(div().px(px(12.)).text_color(color(WARNING)).child(
                    if !p.title.is_empty() && p.parent.is_none() && p.copies.is_none() {
                        "Przejście do pliku wyczyści filtry listy."
                    } else {
                        "Analiza obejmuje cały folder. Przejście do wyniku wyczyści filtry."
                    },
                ))
            });
        if page == 0 && p.copies.is_none() && count > 0 {
            let mut quick = div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap(px(5.))
                .px(px(12.))
                .py(px(4.))
                .text_size(px(12.))
                .text_color(color(INK_DIM))
                .child("Zaznacz największe");
            for limit in [10usize, 50, 100].into_iter().filter(|&n| n < count) {
                quick = quick.child(
                    button(("pick-largest", limit), limit.to_string(), false)
                        .on_click(cx.listener(move |v, _, _, cx| v.pick_largest(limit, cx))),
                );
            }
            quick = quick.child(
                button(
                    "pick-every",
                    format!("Wszystkie na liście ({count})"),
                    false,
                )
                .on_click(cx.listener(|v, _, _, cx| v.pick_report_files(true, cx))),
            );
            panel = panel.child(quick);
        }
        if page == 0 && !p.picked.is_empty() {
            let sum: u128 = r.pages[0]
                .iter()
                .filter(|row| row.target.is_some_and(|t| p.picked.contains(&t.0)))
                .map(|row| row.bytes)
                .sum();
            panel = panel.child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(5.))
                    .px(px(10.))
                    .py(px(4.))
                    .bg(color(ROW_ACTIVE))
                    .child(div().flex_1().text_color(color(INK)).child(format!(
                        "Zaznaczono {} z {}   ·   {}{}",
                        p.picked.len(),
                        count,
                        format_bytes(sum),
                        if r.bytes > 0 {
                            format!("   ·   {:.1}% wyniku", sum as f64 * 100. / r.bytes as f64)
                                .replace(".", ",")
                        } else {
                            String::new()
                        }
                    )))
                    .child(
                        button("pick-copy", "Kopiuj ścieżki", false)
                            .on_click(cx.listener(|v, _, _, cx| v.copy_picked_paths(cx))),
                    )
                    .child(
                        button("pick-recycle", "Przenieś do Kosza…", false)
                            .on_click(cx.listener(|v, _, _, cx| v.recycle_from_report(cx))),
                    )
                    .child(
                        button("pick-none", "Odznacz", false)
                            .on_click(cx.listener(|v, _, _, cx| v.pick_report_files(false, cx))),
                    ),
            );
        }
        let mut header = div().flex().bg(color(PANEL)).px(px(12.));
        for (i, name) in [
            if grouped && matches!(page, 1 | 6) {
                "Folder"
            } else {
                "Nazwa"
            },
            if page == 7 { "Długość" } else { "Pliki" },
            "Rozmiar",
        ]
        .iter()
        .enumerate()
        {
            let arrow = match p.sort[page] {
                Some((c, d)) if c == i => {
                    if d {
                        " ↓"
                    } else {
                        " ↑"
                    }
                }
                _ => "",
            };
            header = header.child(
                button(
                    ("report-sort", i),
                    format!("{name}{arrow}"),
                    !arrow.is_empty(),
                )
                .when(i == 0, |el| el.flex_1())
                .when(i > 0, |el| el.w(px(120.)).text_right())
                .on_click(cx.listener(move |v, _, _, cx| v.sort_report(i, cx))),
            );
        }
        header = header.child(div().w(px(110.)).py(px(5.)).text_right().child("Na dysku"));
        panel = panel.child(
            header.child(div().w(px(150.)).py(px(5.)).text_right().child(
                if (matches!(page, 3 | 8) && p.by_count) || (grouped && page == 6) {
                    "Udział w liczbie"
                } else if p.copies.is_some() {
                    "Udział w sumie"
                } else if !p.title.is_empty() {
                    "Udział w grupie"
                } else {
                    "Udział w folderze"
                },
            )),
        );
        if count == 0 {
            return panel
                .child(div().p(px(20.)).child("Brak wyników w tym folderze"))
                .into_any_element();
        }
        let list = uniform_list(
            (
                "report-list",
                if !p.title.is_empty() {
                    TABS.len() + page
                } else {
                    page
                },
            ),
            count,
            cx.processor(move |this, range: Range<usize>, _, cx| {
                range
                    .filter_map(|index| {
                        let panel = this.report.as_ref()?;
                        if panel.page != page {
                            return None;
                        }
                        let report = panel.result.as_ref()?;
                        let row = report.pages[page].get(index)?;
                        let ratio = if (matches!(page, 3 | 8) && panel.by_count)
                            || (grouped && page == 6)
                        {
                            row.count as f32 / report.files.max(1) as f32
                        } else {
                            (row.bytes as f64 / report.bytes.max(1) as f64).min(1.) as f32
                        };
                        let group = analysis::Group::from_row(page, row);
                        let band_color = match &group {
                            Some(analysis::Group::Size(band)) => Some(BAND_COLORS[*band]),
                            Some(analysis::Group::Category(kind)) => Some(kind_fill(*kind)),
                            _ => None,
                        };
                        let picked = row.target.is_some_and(|t| panel.picked.contains(&t.0));
                        let mut el = div()
                            .id(("report-row", index))
                            .flex()
                            .items_center()
                            .h(px(LIST_ROW_HEIGHT))
                            .px(px(12.))
                            .bg(color(if picked {
                                ROW_ACTIVE
                            } else if index.is_multiple_of(2) {
                                CANVAS
                            } else {
                                SURFACE
                            }))
                            .when_some(band_color, |el, tint| {
                                el.child(div().size(px(10.)).mr(px(8.)).bg(color(tint)))
                            })
                            .when(page == 0 && panel.copies.is_none(), |el| {
                                el.child(
                                    div().w(px(20.)).text_color(color(LINK)).child(if picked {
                                        "✓"
                                    } else {
                                        " "
                                    }),
                                )
                            })
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .text_color(color(if row.target.is_some() || group.is_some() {
                                        LINK
                                    } else {
                                        INK
                                    }))
                                    .child(if row.target.is_some() {
                                        let path = std::path::Path::new(&row.label);
                                        match (path.file_name(), path.parent()) {
                                            (Some(name), Some(parent)) => format!(
                                                "{}    ·    {}",
                                                name.to_string_lossy(),
                                                parent.display()
                                            ),
                                            _ => row.label.clone(),
                                        }
                                    } else {
                                        row.label.clone()
                                    }),
                            )
                            .when_some(row.note.clone(), |el, note| {
                                el.child(
                                    div()
                                        .flex_none()
                                        .max_w(px(360.))
                                        .truncate()
                                        .px(px(8.))
                                        .text_color(color(INK_MUTED))
                                        .child(note),
                                )
                            })
                            .child(
                                div()
                                    .w(px(120.))
                                    .pr(px(9.))
                                    .text_right()
                                    .child(format_count(row.count)),
                            )
                            .child(div().w(px(120.)).pr(px(9.)).text_right().child(format!(
                                "{}{}",
                                if row.partial { "≥ " } else { "" },
                                format_bytes(row.bytes)
                            )))
                            .child(
                                div()
                                    .w(px(110.))
                                    .pr(px(9.))
                                    .text_right()
                                    .text_color(color(INK_MUTED))
                                    .child(row.allocated.map_or("—".into(), format_bytes)),
                            )
                            .child(
                                div().w(px(84.)).h(px(6.)).bg(color(LINE_STRONG)).child(
                                    div().h_full().w(gpui::relative(ratio)).bg(color(
                                        if matches!(page, 1 | 6) { WARNING } else { LINK },
                                    )),
                                ),
                            )
                            .child(
                                div()
                                    .w(px(66.))
                                    .text_right()
                                    .child(format!("{:.1}%", ratio * 100.)),
                            );
                        if let Some((id, _)) = row.target {
                            let key = panel.key;
                            let path = row.label.clone();
                            el = el
                                .cursor_pointer()
                                .hover(|s| s.bg(color(HOVER)))
                                .on_click(cx.listener(move |v, _, window, cx| {
                                    if page == 0 && window.modifiers().control {
                                        if let Some(p) = &mut v.report
                                            && p.key == key
                                            && p.page == 0
                                        {
                                            if !p.picked.remove(&id) {
                                                p.picked.insert(id);
                                            }
                                            p.copied = false;
                                            p.copied_path = false;
                                            cx.notify();
                                        }
                                        return;
                                    }
                                    if window.modifiers().shift {
                                        cx.write_to_clipboard(gpui::ClipboardItem::new_string(
                                            path.clone(),
                                        ));
                                        if let Some(p) = &mut v.report {
                                            p.copied_path = true;
                                            p.copied = false;
                                        }
                                        cx.notify();
                                        return;
                                    }
                                    if v.model.scan_generation().zip(v.model.folder()) != Some(key)
                                    {
                                        return;
                                    }
                                    v.report = None;
                                    if v.model.filter_active() {
                                        v.model.clear_filter();
                                    }
                                    if matches!(page, 0 | 7 | 11) {
                                        v.show_entry(id);
                                    } else {
                                        v.model.open_folder(id);
                                    }
                                    cx.notify();
                                }))
                                .on_mouse_down(
                                    MouseButton::Right,
                                    cx.listener(move |v, event: &MouseDownEvent, _, cx| {
                                        v.open_entry_menu(vec![id], event.position, cx);
                                    }),
                                );
                        } else if let Some(group) = group {
                            let token = panel.token.clone();
                            let title = row.label.clone();
                            el = el.cursor_pointer().hover(|s| s.bg(color(HOVER))).on_click(
                                cx.listener(move |v, _, _, cx| {
                                    if v.report.as_ref().is_some_and(|p| {
                                        Arc::ptr_eq(&token, &p.token)
                                            && p.parent.is_none()
                                            && p.page == page
                                            && Some(p.key)
                                                == v.model.scan_generation().zip(v.model.folder())
                                    }) {
                                        v.start_report(Some(group.clone()), title.clone(), cx);
                                    }
                                }),
                            );
                        }
                        Some(el.into_any_element())
                    })
                    .collect::<Vec<_>>()
            }),
        )
        .flex_1()
        .min_h_0()
        .w_full();
        panel.child(list).into_any_element()
    }
}
