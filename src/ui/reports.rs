mod delta;
mod dupes;
mod table;
mod types;
use super::kit::{chip, empty, figure, percent};
use super::*;
use crate::analysis;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

const BAND_COLORS: [u32; 8] = [
    0x47535F, 0x345570, 0x275E80, 0x226960, 0x516938, 0x80622F, 0x92502E, 0x86445D,
];
/// Pages of [`analysis::Report`] by meaning.
const FILES: usize = 0;
const FOLDERS: usize = 1;
const EXTENSIONS: usize = 2;
const SIZES: usize = 3;
const EMPTY: usize = 5;
const CROWDED: usize = 6;
const LENGTHS: usize = 7;
const CATEGORIES: usize = 8;
const AGES: usize = 9;
const LINKS: usize = 11;

/// What the navigation on the left can open.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Place {
    Page(usize),
    Identical,
    SameNames,
    Preset(usize),
}

const NAV: [(&str, &[(Place, &str)]); 3] = [
    (
        "Largest",
        &[
            (Place::Page(FILES), "Files"),
            (Place::Page(FOLDERS), "Folders"),
            (Place::Page(CROWDED), "Folders with many files"),
            (Place::Page(LENGTHS), "Longest paths"),
        ],
    ),
    (
        "Breakdown of space",
        &[
            (Place::Page(CATEGORIES), "File types"),
            (Place::Page(SIZES), "Sizes"),
            (Place::Page(AGES), "Age"),
            (Place::Page(4), "Attributes"),
        ],
    ),
    (
        "Cleanup",
        &[
            (Place::Page(10), "To review"),
            (Place::Identical, "Duplicates"),
            (Place::SameNames, "Same names"),
            (Place::Page(EMPTY), "Empty folders"),
            (Place::Page(LINKS), "Links"),
        ],
    ),
];

/// Ready searches: name, extensions, smallest and largest size.
type Preset = (&'static str, &'static str, Option<u64>, Option<u64>);
const PRESETS: [Preset; 11] = [
    ("From 1 GiB", "", Some(1 << 30), None),
    ("Empty files", "", None, Some(0)),
    ("Temporary", "tmp,temp,part,crdownload", None, None),
    ("Logs", "log,etl,evtx,trace", None, None),
    ("Memory dumps", "dmp,mdmp,hdmp", None, None),
    ("Backups", "bak,bkp,backup,wbcat,tib,tibx", None, None),
    ("Installers", "msi,msp,msix,appx,cab", None, None),
    ("Disk images", "iso,img,vhd,vhdx,vdi,vmdk,qcow2", None, None),
    ("Archives", "zip,7z,rar,tar,gz,bz2,xz,zst", None, None),
    ("Video", "mp4,mkv,mov,avi,webm,m4v,mts", None, None),
    ("Small files up to 4 KiB", "", Some(1), Some(4096)),
];

/// Title and one-line explanation of a page.
fn describe(page: usize) -> (&'static str, &'static str) {
    match page {
        FILES => (
            tr!("Largest files"),
            tr!("The 250 largest files in this folder and its subfolders"),
        ),
        FOLDERS => (
            tr!("Largest folders"),
            tr!("The 250 largest folders with their contents"),
        ),
        EXTENSIONS | CATEGORIES => (
            tr!("File types"),
            tr!("How much space each type takes. Click a type to see its files"),
        ),
        SIZES => (
            tr!("Sizes of files"),
            tr!("How many files fall into each size range"),
        ),
        4 => (
            tr!("Attributes"),
            tr!("A file can have several attributes, so the shares do not add up to 100%"),
        ),
        EMPTY => (
            tr!("Empty folders"),
            tr!("Folders without files or subfolders, at most 250"),
        ),
        CROWDED => (
            tr!("Folders with many files"),
            tr!("The 250 folders with the most files"),
        ),
        LENGTHS => (
            tr!("Longest paths"),
            tr!("Older programs cannot open paths longer than 260 characters"),
        ),
        AGES => (tr!("Age of files"), tr!("By the date of the last change")),
        10 => (
            tr!("To review"),
            tr!("Suggestions to look through, not a list of junk. Each file belongs to one group"),
        ),
        _ => (
            tr!("Links"),
            tr!("Symlinks, junctions and other reparse points. The scanner does not follow them"),
        ),
    }
}

pub(super) struct Panel {
    pub(super) key: (ScanId, NodeId),
    token: Arc<AtomicBool>,
    delta: Option<delta::State>,
    dupes: Option<dupes::State>,
    copies: Option<u64>,
    preset: Option<usize>,
    parent: Option<Box<Panel>>,
    title: String,
    result: Option<analysis::Report>,
    page: usize,
    picked: std::collections::BTreeSet<NodeId>,
    by_count: bool,
    copied_path: bool,
    copied: bool,
    sort: [Option<(usize, bool)>; analysis::PAGES],
    types: types::State,
}
impl Panel {
    /// The general report of a folder, not a search or a tool.
    fn general(&self) -> bool {
        self.title.is_empty()
            && self.copies.is_none()
            && self.dupes.is_none()
            && self.delta.is_none()
    }

    /// Finds the panel a background job works for, also under a drill-down.
    fn find(&mut self, token: &Arc<AtomicBool>) -> Option<&mut Self> {
        if Arc::ptr_eq(&self.token, token) {
            return Some(self);
        }
        self.parent.as_mut()?.find(token)
    }

    fn new(key: (ScanId, NodeId), token: Arc<AtomicBool>, title: String) -> Self {
        Self {
            key,
            token,
            delta: None,
            dupes: None,
            copies: None,
            preset: None,
            parent: None,
            title,
            result: None,
            page: 0,
            picked: Default::default(),
            by_count: false,
            copied_path: false,
            copied: false,
            sort: [None; analysis::PAGES],
            types: types::State::default(),
        }
    }

    /// Entries ticked in the shown report.
    pub(super) fn ticked(&self) -> Vec<NodeId> {
        match &self.dupes {
            Some(state) => state.ticked(),
            None => self.picked.iter().copied().collect(),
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
impl AppView {
    /// The navigation as a menu, for windows too narrow to show it.
    pub(super) fn open_report_menu(&mut self, at: gpui::Point<Pixels>, cx: &mut Context<Self>) {
        let current = self.current_place();
        let mut entries = Vec::new();
        for (_, places) in NAV {
            for (i, &(place, label)) in places.iter().enumerate() {
                entries.push((
                    crate::lang::get(label),
                    place,
                    current == Some(place),
                    i == 0,
                ));
            }
        }
        for (i, preset) in PRESETS.iter().enumerate() {
            let place = Place::Preset(i);
            entries.push((
                crate::lang::get(preset.0),
                place,
                current == Some(place),
                i == 0,
            ));
        }
        self.open_places(at, entries, cx);
    }
    /// Whether an open report is still being computed.
    #[cfg(all(test, feature = "gui-test"))]
    pub(super) fn report_loading(&self) -> bool {
        self.report.as_ref().is_some_and(|p| {
            p.result.is_none() && p.dupes.is_none() && !p.delta.as_ref().is_some_and(|d| d.loaded())
        })
    }
    /// Whether the file types fill the window.
    pub(super) fn shows_types(&self) -> bool {
        self.report
            .as_ref()
            .is_some_and(|p| p.general() && matches!(p.page, EXTENSIONS | CATEGORIES))
    }
    pub(super) fn shows_changes(&self) -> bool {
        self.report.as_ref().is_some_and(|p| p.delta.is_some())
    }
    pub(super) fn show_types(&mut self, cx: &mut Context<Self>) {
        if self.shows_types() {
            self.report = None;
            cx.notify();
        } else {
            self.open_place(Place::Page(CATEGORIES), cx);
        }
    }

    /// Opens one item of the navigation, whatever is shown now.
    pub(super) fn open_place(&mut self, place: Place, cx: &mut Context<Self>) {
        match place {
            Place::Identical => self.find_identical(1 << 20, cx),
            Place::SameNames => self.find_copies(1 << 20, cx),
            Place::Page(page) => {
                self.general_report(cx);
                self.report_page(page, cx);
            }
            Place::Preset(index) => {
                let (name, extensions, min_bytes, max_bytes) = PRESETS[index];
                self.general_report(cx);
                let filter = crate::filter::Filter {
                    min_bytes,
                    max_bytes,
                    extension: (!extensions.is_empty()).then(|| extensions.to_owned()),
                    ..Default::default()
                };
                self.start_report(
                    Some(analysis::Group::Search(filter)),
                    crate::lang::get(name).to_owned(),
                    cx,
                );
                if let Some(p) = &mut self.report {
                    p.preset = Some(index);
                }
            }
        }
    }

    /// Leaves drill-downs and tools and makes the general report current.
    fn general_report(&mut self, cx: &mut Context<Self>) {
        while let Some(parent) = self.report.as_mut().and_then(|p| p.parent.take()) {
            self.report = Some(*parent);
        }
        if !self.report.as_ref().is_some_and(Panel::general) {
            self.report = None;
            self.start_report(None, String::new(), cx);
        }
    }

    fn current_place(&self) -> Option<Place> {
        let p = self.report.as_ref()?;
        if p.delta.is_some() {
            return None;
        }
        if p.dupes.is_some() {
            return Some(Place::Identical);
        }
        if let Some(index) = p.preset {
            return Some(Place::Preset(index));
        }
        let mut p = p;
        while let Some(parent) = &p.parent {
            p = parent;
        }
        if p.copies.is_some() {
            Some(Place::SameNames)
        } else if p.general() {
            Some(Place::Page(if p.page == EXTENSIONS {
                CATEGORIES
            } else {
                p.page
            }))
        } else {
            None
        }
    }
    pub(super) fn search_files(&mut self, cx: &mut Context<Self>) {
        if self.model.filter_error().is_some()
            || !self.model.filter_active()
            || self.report.is_some()
        {
            return;
        }
        let d = self.model.filter_draft();
        let size = d.min_bytes.trim();
        let size = if size.is_empty() || size.contains("..") || size.starts_with('=') {
            size.to_owned()
        } else {
            tr!("from {0}", size)
        };
        let age = if d.age == 0 {
            String::new()
        } else {
            crate::lang::inside_sentence(&crate::settings::age_label(d.age))
        };
        let terms: Vec<_> = [d.name.trim(), d.extension.trim(), &size, &age]
            .into_iter()
            .filter(|s| !s.is_empty())
            .collect();
        let title = tr!("Search: {0}", terms.join(", "));
        self.start_report(
            Some(analysis::Group::Search(self.model.filter().clone())),
            title,
            cx,
        );
    }
    pub(super) fn toggle_report(&mut self, cx: &mut Context<Self>) {
        if self.shows_types() {
            self.open_place(Place::Page(FILES), cx);
            return;
        }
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
        self.open_panel(None, tr!("Same names").into(), false, Some(minimum), cx);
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
                if let Some(panel) = v.report.as_mut().and_then(|p| p.find(&token)) {
                    if let Some(result) = result {
                        panel.types.arrange(&result);
                        panel.result = Some(result);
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
            && table::pickable(p.page)
            && let Some(r) = &p.result
        {
            p.picked.clear();
            if all {
                p.picked.extend(
                    r.pages[p.page]
                        .iter()
                        .filter_map(|row| row.target.map(|t| t.0)),
                );
            }
            p.copied = false;
            p.copied_path = false;
            cx.notify();
        }
    }
    /// Reports describe entries by id, so removed files must not stay listed.
    /// A summary is built again, and a search has to be repeated by the user.
    pub(super) fn prune_report(&mut self, cx: &mut Context<Self>) {
        let Some((data, _)) = self.model.metadata_source() else {
            return;
        };
        let current = self.model.scan_generation().zip(self.model.folder());
        let place = self.current_place();
        let Some(panel) = &mut self.report else {
            return;
        };
        match &mut panel.dupes {
            Some(state) if Some(panel.key) == current && !state.running() => {
                let data = data.read().unwrap_or_else(|e| e.into_inner());
                state.prune(|id| data.tree.attached(id));
            }
            _ => {
                let shown = panel.dupes.is_none() && Some(panel.key) == current;
                self.report = None;
                if let Some(place) = place.filter(|_| shown) {
                    self.open_place(place, cx);
                }
            }
        }
    }

    pub(super) fn recycle_from_report(&mut self, cx: &mut Context<Self>) {
        let Some(panel) = &self.report else {
            return;
        };
        if panel.dupes.is_some() {
            self.recycle_dupes(cx);
        } else if table::pickable(panel.page) && !panel.picked.is_empty() {
            let ids = panel.picked.iter().copied().collect();
            self.ask_recycle(ids);
            cx.notify();
        }
    }

    fn pick_largest(&mut self, limit: usize, cx: &mut Context<Self>) {
        if let Some(p) = &mut self.report
            && table::pickable(p.page)
            && p.copies.is_none()
            && let Some(r) = &p.result
        {
            p.picked.clear();
            p.picked.extend(analysis::largest(&r.pages[p.page], limit));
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
            let lines = r.pages[p.page]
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
        let types = self.shows_types();
        if let Some(p) = &mut self.report
            && let Some(r) = &p.result
        {
            let text = if types {
                analysis::csv(false, p.types.rows(r))
            } else {
                analysis::csv(
                    p.page == 7,
                    r.pages[p.page].iter().filter(|row| {
                        p.picked.is_empty() || row.target.is_some_and(|t| p.picked.contains(&t.0))
                    }),
                )
            };
            cx.write_to_clipboard(gpui::ClipboardItem::new_string(text));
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
}
