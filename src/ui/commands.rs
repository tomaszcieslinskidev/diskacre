//! Context menus, dialogs, exports and the actions they share with keys.
use super::panels::pane_header;
use super::*;
use crate::export::Format;
use crate::settings::{Columns, Settings, unix_now};
use std::path::Path;
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicU64, Ordering},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Toggle {
    Tree,
    Details,
    Legend,
    Allocation,
    TileCounts,
    ColumnKind,
    ColumnFiles,
    ColumnShare,
    ColumnAllocated,
    ColumnModified,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Command {
    Open,
    Show,
    Properties,
    CopyPath,
    CopyName,
    Refresh,
    Rescan,
    Favorite,
    Recycle,
    FilterExtension,
    HighlightExtension,
    Toggle(Toggle),
    View(ViewMode),
    ApplyFilter(usize),
    DropFilter(usize),
    SaveFilter,
    Export(Format),
    Settings,
    Diagnostics,
    History,
    Shortcuts,
    RamLog,
    RamFile,
}

pub(super) struct MenuItem {
    label: SharedString,
    hint: &'static str,
    enabled: bool,
    checked: Option<bool>,
    divided: bool,
    command: Command,
}

fn item(label: impl Into<SharedString>, hint: &'static str, command: Command) -> MenuItem {
    MenuItem {
        label: label.into(),
        hint,
        enabled: true,
        checked: None,
        divided: false,
        command,
    }
}

impl MenuItem {
    fn enabled(mut self, enabled: bool) -> Self {
        self.enabled = enabled;
        self
    }
    fn checked(mut self, checked: bool) -> Self {
        self.checked = Some(checked);
        self
    }
    fn divided(mut self) -> Self {
        self.divided = true;
        self
    }
}

pub(super) struct Menu {
    at: (f32, f32),
    items: Vec<MenuItem>,
}

const MENU_WIDTH: f32 = 290.;
const MENU_ROW: f32 = 24.;

pub(super) enum Dialog {
    Recycle(Removal),
    Settings,
    Diagnostics,
    History,
    Shortcuts,
}

pub(super) struct Removal {
    ids: Vec<NodeId>,
    paths: Vec<PathBuf>,
    bytes: u128,
    files: u64,
    warning: Option<String>,
}

pub(super) struct ExportJob {
    done: Arc<AtomicU64>,
    cancel: Arc<AtomicBool>,
}

impl Drop for ExportJob {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

const SWATCHES: [u32; 12] = [
    0x805B39, 0x75518B, 0x32648B, 0x246C65, 0x92475C, 0x526498, 0x46683E, 0x8B503E, 0x45596B,
    0x7A6A2C, 0x2F6F8F, 0x5F4B7A,
];

const SHORTCUTS: [(&str, &str); 25] = [
    ("Ctrl+1 / 2 / 3", "Lista, widok łączony, mapa"),
    ("Ctrl+B", "Panel drzewa"),
    ("Ctrl+P", "Panel szczegółów"),
    ("Enter", "Otwórz folder lub plik"),
    ("Alt+↑, Backspace", "Folder nadrzędny"),
    ("Alt+← / Alt+→", "Wstecz, dalej"),
    ("↑ ↓ PgUp PgDn Home End", "Ruch po liście"),
    ("Shift+↑ / ↓", "Rozszerz zaznaczenie"),
    ("Ctrl + klik, Shift + klik", "Zaznacz wiele pozycji"),
    ("Ctrl+A", "Zaznacz wszystko na liście"),
    ("Ctrl+C", "Kopiuj ścieżki"),
    ("Delete", "Przenieś do Kosza po potwierdzeniu"),
    ("Alt+Enter", "Właściwości systemowe"),
    ("Ctrl+E", "Pokaż w Eksploratorze"),
    ("F5", "Odśwież bieżący folder"),
    ("Ctrl+F5", "Skanuj wszystko ponownie"),
    ("Ctrl+F", "Filtry"),
    ("Ctrl+Enter", "Szukaj w podfolderach"),
    ("Ctrl+D", "Dodaj lub usuń ulubiony folder"),
    ("Alt+1 – 9", "Otwórz ulubiony folder"),
    ("Ctrl+I", "Analiza folderu"),
    ("Ctrl+J", "Duplikaty"),
    ("Ctrl+G", "Zmiany od migawki"),
    ("Ctrl+− / Ctrl++", "Liczba poziomów mapy"),
    ("F1", "Lista skrótów"),
];

pub(super) fn switch(settings: &mut Settings, toggle: Toggle) -> Option<&mut bool> {
    let Columns {
        kind,
        files,
        share,
        allocated,
        modified,
    } = &mut settings.columns;
    Some(match toggle {
        Toggle::Tree => &mut settings.tree_open,
        Toggle::Legend => &mut settings.legend_open,
        Toggle::TileCounts => &mut settings.tile_counts,
        Toggle::ColumnKind => kind,
        Toggle::ColumnFiles => files,
        Toggle::ColumnShare => share,
        Toggle::ColumnAllocated => allocated,
        Toggle::ColumnModified => modified,
        // Owned by the model, which the settings are synchronized with.
        Toggle::Details | Toggle::Allocation => return None,
    })
}

/// Reason to refuse removing `path`, whatever the user confirmed.
/// Folders the system cannot start or be serviced without, with their content.
const SEALED: [&str; 7] = [
    "system32",
    "syswow64",
    "winsxs",
    "servicing",
    "boot",
    "fonts",
    "assembly",
];

fn protected(path: &Path, vital: &[PathBuf]) -> bool {
    let lower = |p: &Path| p.to_string_lossy().to_lowercase();
    let own = PathBuf::from(lower(path));
    let sealed = std::env::var_os("SystemRoot").is_some_and(|root| {
        let root = PathBuf::from(lower(Path::new(&root)));
        SEALED.iter().any(|name| own.starts_with(root.join(name)))
    });
    path.parent().is_none()
        || sealed
        || vital
            .iter()
            .any(|v| PathBuf::from(lower(v)).starts_with(&own))
}

fn vital_paths() -> Vec<PathBuf> {
    [
        "SystemRoot",
        "ProgramFiles",
        "ProgramFiles(x86)",
        "ProgramData",
        "USERPROFILE",
    ]
    .into_iter()
    .filter_map(std::env::var_os)
    .map(PathBuf::from)
    .chain(std::env::current_exe().ok())
    .collect()
}

impl AppView {
    fn open_menu(&mut self, at: gpui::Point<Pixels>, items: Vec<MenuItem>, cx: &mut Context<Self>) {
        self.clear_map_hover();
        self.menu = Some(Menu {
            at: (f32::from(at.x), f32::from(at.y)),
            items,
        });
        cx.notify();
    }

    /// Menu of one or more entries. Marked rows stay marked when the click
    /// lands on one of them.
    pub(super) fn open_entry_menu(
        &mut self,
        ids: Vec<NodeId>,
        at: gpui::Point<Pixels>,
        cx: &mut Context<Self>,
    ) {
        let Some(&id) = ids.first() else {
            return;
        };
        let root = self.model.path_of(id).is_none_or(|p| p.parent().is_none());
        let many = ids.len() > 1;
        let dir = self.model.node_is_dir(id).unwrap_or(false);
        let idle = !self.model.is_scanning();
        let extension = (!dir)
            .then(|| self.model.node_name(id))
            .flatten()
            .and_then(|name| normalized_extension(&name));
        let mut items = vec![
            item(
                if dir {
                    "Otwórz folder"
                } else {
                    "Otwórz plik"
                },
                "Enter",
                Command::Open,
            )
            .enabled(!many),
            item("Pokaż w Eksploratorze", "Ctrl+E", Command::Show).enabled(!many),
            item(
                if many {
                    "Kopiuj ścieżki"
                } else {
                    "Kopiuj ścieżkę"
                },
                "Ctrl+C",
                Command::CopyPath,
            )
            .divided(),
            item(
                if many {
                    "Kopiuj nazwy"
                } else {
                    "Kopiuj nazwę"
                },
                "",
                Command::CopyName,
            ),
        ];
        if dir && !many {
            let favorite = self
                .model
                .path_of(id)
                .is_some_and(|p| self.settings.is_favorite(&p.display().to_string()));
            items.push(
                item("Odśwież ten folder", "", Command::Refresh)
                    .enabled(idle && self.model.refreshing().is_none())
                    .divided(),
            );
            items.push(item("Ulubiony folder", "", Command::Favorite).checked(favorite));
        }
        if let Some(extension) = extension.filter(|_| !many) {
            let active =
                matches!(&self.spotlight, Some(Spotlight::Extension(e)) if *e == extension);
            items.push(
                item(
                    format!("Wyróżnij pliki .{}", extension.to_lowercase()),
                    "",
                    Command::HighlightExtension,
                )
                .checked(active)
                .divided(),
            );
            items.push(item(
                format!("Filtruj po .{}", extension.to_lowercase()),
                "",
                Command::FilterExtension,
            ));
        }
        items.push(
            item("Przenieś do Kosza…", "Delete", Command::Recycle)
                .enabled(idle && !root && self.model.refreshing().is_none())
                .divided(),
        );
        items.push(item("Właściwości", "Alt+Enter", Command::Properties).enabled(!many));
        self.targets = ids;
        self.open_menu(at, items, cx);
    }

    /// Selects the clicked entry first, unless it belongs to the marks.
    pub(super) fn open_menu_for(
        &mut self,
        id: NodeId,
        at: gpui::Point<Pixels>,
        cx: &mut Context<Self>,
    ) {
        if !self.model.is_marked(id) {
            self.model.select_node(id);
        }
        self.open_entry_menu(self.model.chosen(), at, cx);
    }

    fn toggle_items(&self, toggles: &[(Toggle, &'static str)]) -> Vec<MenuItem> {
        toggles
            .iter()
            .map(|&(t, label)| item(label, "", Command::Toggle(t)).checked(self.is_on(t)))
            .collect()
    }

    pub(super) fn open_column_menu(&mut self, at: gpui::Point<Pixels>, cx: &mut Context<Self>) {
        let items = self.toggle_items(&COLUMN_TOGGLES);
        self.open_menu(at, items, cx);
    }

    pub(super) fn open_map_menu(&mut self, at: gpui::Point<Pixels>, cx: &mut Context<Self>) {
        let items = self.toggle_items(&MAP_TOGGLES);
        self.open_menu(at, items, cx);
    }

    pub(super) fn open_filter_menu(&mut self, at: gpui::Point<Pixels>, cx: &mut Context<Self>) {
        let mut items = vec![
            item("Zapisz bieżący filtr", "", Command::SaveFilter)
                .enabled(self.model.filter_active() && self.model.filter_error().is_none()),
        ];
        let saved = &self.settings.filters;
        for (i, filter) in saved.iter().enumerate().take(12) {
            let entry = item(filter.label.clone(), "", Command::ApplyFilter(i));
            items.push(if i == 0 { entry.divided() } else { entry });
        }
        let current = self.model.filter_draft();
        if let Some(i) = saved.iter().position(|f| f.draft == current) {
            items.push(item("Usuń ten filtr z zapisanych", "", Command::DropFilter(i)).divided());
        }
        self.open_menu(at, items, cx);
    }

    pub(super) fn open_main_menu(&mut self, at: gpui::Point<Pixels>, cx: &mut Context<Self>) {
        let ready = !self.model.is_scanning() && self.model.folder().is_some();
        let export = ready && self.export.is_none();
        let recording = self.model.ram.is_some();
        let mut items = vec![
            item("Eksport listy do CSV…", "", Command::Export(Format::Csv)).enabled(export),
            item("Eksport listy do JSON…", "", Command::Export(Format::Json)).enabled(export),
            item("Raport folderu w HTML…", "", Command::Export(Format::Html)).enabled(export),
            item("Skanuj wszystko ponownie", "Ctrl+F5", Command::Rescan)
                .enabled(ready)
                .divided(),
            item("Historia skanów", "", Command::History)
                .enabled(!self.settings.history.is_empty()),
            item("Ustawienia", "", Command::Settings).divided(),
            item("Diagnostyka", "", Command::Diagnostics),
            item("Dziennik pamięci", "", Command::RamLog).checked(recording),
        ];
        if self.model.ram_path.is_some() {
            items.push(item("Pokaż plik dziennika", "", Command::RamFile));
        }
        items.push(item("Skróty klawiaturowe", "F1", Command::Shortcuts).divided());
        self.open_menu(at, items, cx);
    }

    pub(super) fn is_on(&self, toggle: Toggle) -> bool {
        match toggle {
            Toggle::Details => self.model.details_open(),
            Toggle::Allocation => self.model.by_allocation(),
            _ => switch(&mut self.settings.clone(), toggle).is_some_and(|on| *on),
        }
    }

    /// Entries the next command works on: the open menu's, or the selection.
    fn command_targets(&mut self) -> Vec<NodeId> {
        let targets = std::mem::take(&mut self.targets);
        if targets.is_empty() {
            self.model.chosen()
        } else {
            targets
        }
    }

    pub(super) fn run(&mut self, command: Command, cx: &mut Context<Self>) {
        self.menu = None;
        let targets = self.command_targets();
        let first = targets.first().copied();
        let folder = self.model.folder();
        let target = first.or(folder);
        match command {
            Command::Open => {
                if let Some(id) = first {
                    if self.model.node_is_dir(id) == Some(true) {
                        self.model.open_folder(id);
                    } else {
                        self.model.open_file(id);
                    }
                }
            }
            Command::Show => self.shell(target, "Eksploratora", |path| {
                if path.parent().is_some() {
                    crate::windows::select_in_explorer(path)
                } else {
                    crate::windows::open_with_default_app(path)
                }
            }),
            Command::Properties => {
                self.shell(target, "właściwości", crate::windows::show_properties)
            }
            Command::CopyPath | Command::CopyName => {
                let ids = if targets.is_empty() {
                    target.into_iter().collect()
                } else {
                    targets
                };
                let lines: Vec<_> = ids
                    .iter()
                    .filter_map(|&id| {
                        if command == Command::CopyName {
                            self.model.node_name(id)
                        } else {
                            self.model.path_of(id).map(|p| p.display().to_string())
                        }
                    })
                    .collect();
                if !lines.is_empty() {
                    self.notice = Some(
                        match lines.len() {
                            1 => format!("Skopiowano: {}", lines[0]),
                            n => format!("Skopiowano {} pozycji", format_count(n as u64)),
                        }
                        .into(),
                    );
                    cx.write_to_clipboard(gpui::ClipboardItem::new_string(lines.join("\r\n")));
                }
            }
            Command::Refresh => {
                if let Some(id) = target {
                    self.model.refresh_branch(id);
                }
            }
            Command::Rescan => {
                self.model.rescan();
            }
            Command::Favorite => {
                if let Some(path) = target.and_then(|id| self.model.path_of(id)) {
                    self.settings.toggle_favorite(&path.display().to_string());
                }
            }
            Command::Recycle => self.ask_recycle(targets),
            Command::FilterExtension | Command::HighlightExtension => {
                if let Some(extension) = first
                    .and_then(|id| self.model.node_name(id))
                    .and_then(|name| normalized_extension(&name))
                {
                    if command == Command::FilterExtension {
                        self.model.set_filter_field(
                            crate::app::FilterField::Extension,
                            &extension.to_lowercase(),
                        );
                    } else {
                        let next = Spotlight::Extension(extension);
                        self.spotlight = (self.spotlight.as_ref() != Some(&next)).then_some(next);
                    }
                }
            }
            Command::Toggle(toggle) => self.flip(toggle),
            Command::View(mode) => {
                self.report = None;
                self.model.set_view_mode(mode);
            }
            Command::ApplyFilter(i) => {
                if let Some(filter) = self.settings.filters.get(i) {
                    self.model.set_filter_draft(&filter.draft);
                }
            }
            Command::DropFilter(i) => {
                if i < self.settings.filters.len() {
                    self.settings.filters.remove(i);
                }
            }
            Command::SaveFilter => {
                self.settings.save_filter(&self.model.filter_draft());
            }
            Command::Export(format) => self.start_export(format, cx),
            Command::Settings => self.dialog = Some(Dialog::Settings),
            Command::Diagnostics => self.dialog = Some(Dialog::Diagnostics),
            Command::History => self.dialog = Some(Dialog::History),
            Command::Shortcuts => self.dialog = Some(Dialog::Shortcuts),
            Command::RamLog => self.model.toggle_ram(),
            Command::RamFile => self.model.show_ram_file(),
        }
        cx.notify();
    }

    fn flip(&mut self, toggle: Toggle) {
        match toggle {
            Toggle::Details => self.model.toggle_details(),
            Toggle::Allocation => {
                let on = !self.model.by_allocation();
                self.model.set_by_allocation(on);
            }
            _ => {
                if let Some(value) = switch(&mut self.settings, toggle) {
                    *value = !*value;
                }
            }
        }
        if matches!(toggle, Toggle::Allocation | Toggle::TileCounts) {
            self.map_cache = None;
        }
        if toggle == Toggle::Tree {
            self.tree_folder = None;
        }
    }

    fn shell(
        &mut self,
        id: Option<NodeId>,
        what: &str,
        action: impl FnOnce(&Path) -> std::io::Result<()>,
    ) {
        let Some(path) = id.and_then(|id| self.model.path_of(id)) else {
            return;
        };
        if let Err(error) = action(&path) {
            self.model
                .set_message(format!("Nie udało się otworzyć {what}: {error}"));
        }
    }

    // --- Recycle Bin

    pub(super) fn ask_recycle(&mut self, ids: Vec<NodeId>) {
        if ids.is_empty() || self.model.is_scanning() || self.model.refreshing().is_some() {
            return;
        }
        let vital = vital_paths();
        let mut removal = Removal {
            ids: Vec::new(),
            paths: Vec::new(),
            bytes: 0,
            files: 0,
            warning: None,
        };
        for id in ids {
            let Some(path) = self.model.path_of(id) else {
                continue;
            };
            if protected(&path, &vital) {
                self.model.set_message(format!(
                    "Program nie usuwa tej pozycji, bo jest chroniona: {}",
                    path.display()
                ));
                return;
            }
            removal.ids.push(id);
            removal.paths.push(path);
        }
        let Some((data, _)) = self.model.metadata_source() else {
            return;
        };
        let mut system = false;
        {
            let data = data.read().unwrap_or_else(|e| e.into_inner());
            for &id in &removal.ids {
                let stats = data.tree.dir_stats(id);
                removal.files += stats.map_or(1, |s| s.files);
                removal.bytes +=
                    stats.map_or_else(|| data.tree.file_bytes(id).unwrap_or(0).into(), |s| s.bytes);
                system |= data.tree.attributes(id) & 4 != 0;
            }
        }
        system |= removal.paths.iter().any(|path| {
            vital.iter().take(4).any(|v| {
                path.to_string_lossy()
                    .to_lowercase()
                    .starts_with(&v.to_string_lossy().to_lowercase())
            })
        });
        if system {
            removal.warning =
                Some("Zaznaczenie obejmuje pliki systemu lub zainstalowanych programów.".into());
        } else if let Some(warning) = self.lost_groups(&removal.ids) {
            removal.warning = Some(warning);
        }
        if !removal.ids.is_empty() {
            self.dialog = Some(Dialog::Recycle(removal));
        }
    }

    fn confirm_recycle(&mut self, cx: &mut Context<Self>) {
        let Some(Dialog::Recycle(removal)) = self.dialog.take() else {
            return;
        };
        let Removal { ids, paths, .. } = removal;
        self.notice = Some("Przenoszenie do Kosza…".into());
        let generation = self.model.scan_generation();
        // The shell needs its own thread with a single-threaded apartment.
        let job = cx.background_executor().spawn(async move {
            let shell = {
                let paths = paths.clone();
                std::thread::spawn(move || crate::windows::recycle(&paths))
            };
            let result = shell
                .join()
                .unwrap_or_else(|_| Err(std::io::Error::other("przerwany wątek")));
            // The disk decides what is gone, whatever the shell reported.
            let entries = ids.into_iter().zip(&paths);
            let gone: Vec<_> = entries
                .filter(|(_, path)| crate::windows::is_gone(path))
                .map(|(id, _)| id)
                .collect();
            (result, gone)
        });
        cx.spawn(async move |entity, cx| {
            let (result, gone) = job.await;
            let _ = entity.update(cx, |v, cx| {
                let gone = if v.model.scan_generation() == generation {
                    v.model.forget(&gone)
                } else {
                    0
                };
                v.notice = (gone > 0).then(|| {
                    format!("Przeniesiono do Kosza: {}", format_count(gone as u64)).into()
                });
                if let Err(error) = result {
                    v.model.set_message(format!("Kosz: {error}"));
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    // --- exports

    fn start_export(&mut self, format: Format, cx: &mut Context<Self>) {
        let (Some(root), Some((data, base))) = (self.model.folder(), self.model.metadata_source())
        else {
            return;
        };
        if self.export.is_some() || self.model.is_scanning() {
            return;
        }
        let folder = self.model.path_text();
        let name: String = folder
            .chars()
            .map(|c| if c.is_alphanumeric() { c } else { '-' })
            .collect();
        let name = format!(
            "analiza-{}.{}",
            name.trim_matches('-').chars().take(60).collect::<String>(),
            format.extension()
        );
        let home = std::env::var_os("USERPROFILE").map_or_else(std::env::temp_dir, PathBuf::from);
        let documents = home.join("Documents");
        let start = if documents.is_dir() { documents } else { home };
        let chosen = cx.prompt_for_new_path(&start, Some(&name));
        cx.spawn(async move |entity, cx| {
            let target = match chosen.await {
                Ok(Ok(Some(target))) => target,
                Ok(Ok(None)) | Err(_) => return,
                Ok(Err(error)) => {
                    let _ = entity.update(cx, |v, cx| {
                        v.model.set_message(format!("Wybór pliku: {error}"));
                        cx.notify();
                    });
                    return;
                }
            };
            let job = ExportJob {
                done: Default::default(),
                cancel: Default::default(),
            };
            let (done, cancel) = (job.done.clone(), job.cancel.clone());
            let stop = cancel.clone();
            if entity
                .update(cx, |v, cx| {
                    v.export = Some(job);
                    cx.notify();
                })
                .is_err()
            {
                return;
            }
            let path = target.clone();
            let result = cx
                .background_executor()
                .spawn(async move {
                    if format != Format::Html {
                        return crate::export::listing(
                            &data, &base, root, format, &path, &done, &cancel,
                        );
                    }
                    let report = crate::analysis::collect(&data, &base, root, &cancel, None)
                        .ok_or(std::io::ErrorKind::Interrupted)?;
                    let page = crate::export::html(&report, &folder, unix_now());
                    crate::export::text(&path, &page)
                })
                .await;
            let _ = entity.update(cx, |v, cx| {
                // A newer export may already own the slot.
                if v.export
                    .as_ref()
                    .is_some_and(|job| Arc::ptr_eq(&job.cancel, &stop))
                {
                    v.export = None;
                }
                match result {
                    Ok(()) => v.notice = Some(format!("Zapisano {}", target.display()).into()),
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {
                        v.notice = Some("Eksport anulowano".into());
                    }
                    Err(e) => v.model.set_message(format!("Eksport: {e}")),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Running background work and its cancel button for the status bar.
    pub(super) fn background_work(&self, cx: &mut Context<Self>) -> Option<Div> {
        let export = self
            .export
            .as_ref()
            .map(|job| job.done.load(Ordering::Relaxed));
        let refresh = self.model.refreshing();
        let text = match (export, refresh) {
            (Some(0), _) => "Eksport…".to_owned(),
            (Some(n), _) => format!("Eksport: {} wpisów", format_count(n)),
            (None, Some(n)) => format!("Odświeżanie folderu: {} plików", format_count(n)),
            (None, None) => return None,
        };
        Some(
            div()
                .flex()
                .flex_none()
                .items_center()
                .gap(px(6.))
                .text_color(color(LINK))
                .child(text)
                .child(
                    div()
                        .id("cancel-work")
                        .role(Role::Button)
                        .cursor_pointer()
                        .px(px(4.))
                        .text_color(color(INK))
                        .hover(|el| el.bg(color(HOVER)))
                        .child("Anuluj")
                        .on_click(cx.listener(|v, _, _, cx| {
                            if let Some(job) = &v.export {
                                job.cancel.store(true, Ordering::Relaxed);
                            } else {
                                v.model.cancel_refresh();
                            }
                            cx.notify();
                        })),
                ),
        )
    }

    // --- overlays

    pub(super) fn close_overlay(&mut self) -> bool {
        self.targets.clear();
        self.menu.take().is_some() || self.dialog.take().is_some()
    }

    pub(super) fn render_menu(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let menu = self.menu.as_ref()?;
        let size = window.viewport_size();
        let divided = menu.items.iter().filter(|i| i.divided).count() as f32;
        let height = menu.items.len() as f32 * MENU_ROW + divided * 7. + 10.;
        let x = menu
            .at
            .0
            .min(f32::from(size.width) - MENU_WIDTH - 4.)
            .max(0.);
        let y = menu.at.1.min(f32::from(size.height) - height - 4.).max(0.);
        let mut list = div()
            .id("menu")
            .role(Role::Menu)
            .absolute()
            .left(px(x))
            .top(px(y))
            .w(px(MENU_WIDTH))
            .py(px(4.))
            .occlude()
            .bg(color(PANEL))
            .border_1()
            .border_color(color(LINE_STRONG))
            .rounded(px(4.))
            .shadow_md()
            .text_size(px(12.5));
        for (index, entry) in menu.items.iter().enumerate() {
            if entry.divided {
                list = list.child(div().my(px(3.)).h(px(1.)).bg(color(LINE)));
            }
            let command = entry.command;
            list = list.child(
                div()
                    .id(("menu-item", index))
                    .role(Role::MenuItem)
                    .aria_label(entry.label.clone())
                    .flex()
                    .items_center()
                    .h(px(MENU_ROW))
                    .px(px(8.))
                    .gap(px(6.))
                    .text_color(color(INK))
                    .when(!entry.enabled, |el| el.opacity(0.45))
                    .when(entry.enabled, |el| {
                        el.cursor_pointer()
                            .hover(|s| s.bg(color(ROW_ACTIVE)))
                            .on_click(cx.listener(move |v, _, _, cx| v.run(command, cx)))
                    })
                    .child(div().flex_none().w(px(14.)).text_color(color(LINK)).child(
                        if entry.checked == Some(true) {
                            "✓"
                        } else {
                            ""
                        },
                    ))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .child(entry.label.clone()),
                    )
                    .child(
                        div()
                            .flex_none()
                            .text_size(px(11.5))
                            .text_color(color(INK_DIM))
                            .child(entry.hint),
                    ),
            );
        }
        Some(
            div()
                .id("menu-backdrop")
                .absolute()
                .top_0()
                .left_0()
                .size_full()
                .occlude()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|v, _, _, cx| {
                        v.close_overlay();
                        cx.notify();
                    }),
                )
                .on_mouse_down(
                    MouseButton::Right,
                    cx.listener(|v, _, _, cx| {
                        v.close_overlay();
                        cx.notify();
                    }),
                )
                .child(list.on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation()))
                .into_any_element(),
        )
    }

    pub(super) fn render_dialog(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let dialog = self.dialog.as_ref()?;
        let (title, width, body, action): (&'static str, f32, AnyElement, Option<AnyElement>) =
            match dialog {
                Dialog::Recycle(removal) => (
                    "Przenieść do Kosza?",
                    620.,
                    removal_body(removal).into_any_element(),
                    Some(
                        action_button(
                            cx,
                            "confirm-recycle",
                            "Przenieś do Kosza",
                            "Przenieś wymienione pozycje do Kosza",
                            ButtonState::new(ButtonKind::Primary),
                            |_| {},
                        )
                        .on_click(cx.listener(|v, _, _, cx| v.confirm_recycle(cx)))
                        .into_any_element(),
                    ),
                ),
                Dialog::Settings => ("Ustawienia", 560., self.settings_body(cx), None),
                Dialog::Diagnostics => ("Diagnostyka", 520., self.diagnostics_body(), None),
                Dialog::History => (
                    "Historia skanów",
                    880.,
                    div()
                        .id("history-list")
                        .max_h(px(420.))
                        .overflow_y_scroll()
                        .child(self.history_rows(usize::MAX, cx))
                        .into_any_element(),
                    None,
                ),
                Dialog::Shortcuts => ("Skróty klawiaturowe", 520., shortcuts_body(), None),
            };
        let cancel = if action.is_some() {
            "Anuluj"
        } else {
            "Zamknij"
        };
        Some(
            div()
                .id("dialog-backdrop")
                .absolute()
                .top_0()
                .left_0()
                .size_full()
                .occlude()
                .flex()
                .items_center()
                .justify_center()
                .bg(gpui::black().opacity(0.45))
                .child(
                    div()
                        .id("dialog")
                        .role(Role::Dialog)
                        .aria_label(title)
                        .flex()
                        .flex_col()
                        .w(px(width))
                        .max_w(gpui::relative(0.94))
                        .max_h(gpui::relative(0.9))
                        .bg(color(SURFACE))
                        .border_1()
                        .border_color(color(LINE_STRONG))
                        .rounded(px(4.))
                        .shadow_lg()
                        .child(
                            pane_header(title)
                                .h(px(32.))
                                .text_size(px(13.))
                                .text_color(color(INK)),
                        )
                        .child(body)
                        .child(
                            div()
                                .flex()
                                .flex_none()
                                .items_center()
                                .justify_end()
                                .gap(px(6.))
                                .p(px(8.))
                                .border_t_1()
                                .border_color(color(LINE))
                                .children(action)
                                .child(
                                    action_button(
                                        cx,
                                        "close-dialog",
                                        cancel,
                                        "Zamknij okno (Esc)",
                                        ButtonState::new(ButtonKind::Secondary),
                                        |_| {},
                                    )
                                    .on_click(cx.listener(
                                        |v, _, _, cx| {
                                            v.close_overlay();
                                            cx.notify();
                                        },
                                    )),
                                ),
                        ),
                )
                .into_any_element(),
        )
    }

    fn check_row(&self, toggle: Toggle, label: &'static str, cx: &mut Context<Self>) -> AnyElement {
        let on = self.is_on(toggle);
        div()
            .id(label)
            .role(Role::CheckBox)
            .aria_label(label)
            .aria_selected(on)
            .flex()
            .items_center()
            .w(gpui::relative(0.5))
            .h(px(24.))
            .gap(px(6.))
            .cursor_pointer()
            .hover(|el| el.text_color(color(LINK)))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_center()
                    .size(px(14.))
                    .border_1()
                    .border_color(color(if on { LINK } else { LINE_STRONG }))
                    .bg(color(if on { ROW_ACTIVE } else { CANVAS }))
                    .text_size(px(11.))
                    .text_color(color(INK))
                    .child(if on { "✓" } else { "" }),
            )
            .child(label)
            .on_click(cx.listener(move |v, _, _, cx| {
                v.flip(toggle);
                cx.notify();
            }))
            .into_any_element()
    }

    fn settings_body(&self, cx: &mut Context<Self>) -> AnyElement {
        let mut body = div()
            .id("settings-body")
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .overflow_y_scroll();
        for (title, toggles) in [
            ("Panele", &PANEL_TOGGLES[..]),
            ("Kolumny listy", &COLUMN_TOGGLES[..]),
            ("Mapa", &MAP_TOGGLES[..]),
        ] {
            let mut rows = div().flex().flex_none().flex_wrap().px(px(10.)).py(px(4.));
            for &(toggle, label) in toggles {
                rows = rows.child(self.check_row(toggle, label, cx));
            }
            body = body.child(pane_header(title)).child(rows);
        }
        let mut colors = div().flex().flex_none().flex_col().px(px(10.)).py(px(4.));
        let kinds = std::iter::once((TileKind::Folder, "Foldery")).chain(FILE_KINDS);
        for (row, (kind, label)) in kinds.enumerate() {
            let slot = kind as usize;
            let current = kind_fill(kind);
            let mut line = div()
                .flex()
                .items_center()
                .h(px(24.))
                .gap(px(4.))
                .child(div().w(px(110.)).child(label));
            for (i, swatch) in SWATCHES.into_iter().enumerate() {
                line = line.child(
                    div()
                        .id(("swatch", row * SWATCHES.len() + i))
                        .role(Role::Button)
                        .aria_label(format!("{label}: kolor {}", i + 1))
                        .cursor_pointer()
                        .size(px(18.))
                        .bg(color(swatch))
                        .border_2()
                        .border_color(color(if swatch == current { EDGE } else { swatch }))
                        .hover(|el| el.border_color(color(INK_DIM)))
                        .on_click(cx.listener(move |v, _, _, cx| {
                            v.settings.colors[slot] =
                                (DEFAULT_FILLS[slot] != swatch).then_some(swatch);
                            v.apply_palette();
                            cx.notify();
                        })),
                );
            }
            colors = colors.child(line);
        }
        body.child(
            pane_header("Kolory kategorii").child(
                action_button(
                    cx,
                    "reset-colors",
                    "Przywróć",
                    "Przywróć domyślne kolory",
                    ButtonState::new(ButtonKind::GhostSmall)
                        .enabled(self.settings.colors.iter().any(Option::is_some)),
                    |_| {},
                )
                .on_click(cx.listener(|v, _, _, cx| {
                    v.settings.colors = [None; 9];
                    v.apply_palette();
                    cx.notify();
                })),
            ),
        )
        .child(colors)
        .into_any_element()
    }

    pub(super) fn apply_palette(&mut self) {
        // Highlighting is keyed by colour, so it cannot outlive a change.
        if matches!(self.spotlight, Some(Spotlight::Category(_))) {
            self.spotlight = None;
        }
        set_palette(&self.settings.colors);
        self.map_cache = None;
        *self.details_text_cache.borrow_mut() = None;
    }

    fn diagnostics_body(&self) -> AnyElement {
        let mut lines = self.model.diagnostics();
        let (cached, bytes) = self.metadata.memory();
        lines.push((
            "Pamięć metadanych",
            format!("{cached} wpisów, {}", format_bytes(bytes as u128)),
        ));
        definition_rows(lines.into_iter())
    }
}

pub(super) const PANEL_TOGGLES: [(Toggle, &str); 3] = [
    (Toggle::Tree, "Drzewo folderów"),
    (Toggle::Details, "Szczegóły"),
    (Toggle::Legend, "Legenda mapy"),
];
pub(super) const COLUMN_TOGGLES: [(Toggle, &str); 5] = [
    (Toggle::ColumnKind, "Typ"),
    (Toggle::ColumnAllocated, "Na dysku"),
    (Toggle::ColumnShare, "Udział"),
    (Toggle::ColumnFiles, "Pliki"),
    (Toggle::ColumnModified, "Zmodyfikowano"),
];
pub(super) const MAP_TOGGLES: [(Toggle, &str); 3] = [
    (Toggle::Allocation, "Powierzchnia według miejsca na dysku"),
    (Toggle::TileCounts, "Liczba plików na kaflach folderów"),
    (Toggle::Legend, "Legenda typów plików"),
];

fn definition_rows(rows: impl Iterator<Item = (&'static str, String)>) -> AnyElement {
    div()
        .id("definitions")
        .flex()
        .flex_col()
        .min_h_0()
        .overflow_y_scroll()
        .py(px(4.))
        .children(rows.map(|(name, value)| {
            div()
                .flex()
                .flex_none()
                .items_center()
                .h(px(21.))
                .px(px(10.))
                .gap(px(10.))
                .child(div().w(px(210.)).text_color(color(INK_DIM)).child(name))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_color(color(INK))
                        .child(value),
                )
        }))
        .into_any_element()
}

fn shortcuts_body() -> AnyElement {
    definition_rows(
        SHORTCUTS
            .into_iter()
            .map(|(keys, action)| (keys, action.to_owned())),
    )
}

fn removal_body(removal: &Removal) -> Div {
    let count = removal.paths.len();
    let mut body =
        div()
            .flex()
            .flex_col()
            .gap(px(6.))
            .p(px(10.))
            .child(div().text_color(color(INK)).child(format!(
                "Pozycje: {}   ·   pliki: {}   ·   {}",
                format_count(count as u64),
                format_count(removal.files),
                format_bytes(removal.bytes)
            )));
    if let Some(warning) = &removal.warning {
        body = body.child(
            div()
                .text_color(color(WARNING))
                .whitespace_normal()
                .child(warning.clone()),
        );
    }
    let mut paths = div()
        .flex()
        .flex_col()
        .p(px(6.))
        .bg(color(CANVAS))
        .font_family(MONO)
        .text_size(px(12.))
        .text_color(color(INK_SOFT));
    for path in removal.paths.iter().take(12) {
        paths = paths.child(div().truncate().child(path.display().to_string()));
    }
    if count > 12 {
        paths = paths.child(
            div()
                .text_color(color(INK_DIM))
                .child(format!("i {} innych", format_count(count as u64 - 12))),
        );
    }
    body.child(paths)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vital_folders_and_their_parents_are_protected() {
        let vital = [PathBuf::from(r"C:\Windows"), PathBuf::from(r"C:\Users\Ada")];
        for path in [r"C:\", r"c:\windows", r"C:\Users", r"C:\USERS\ada"] {
            assert!(protected(Path::new(path), &vital), "{path}");
        }
        for path in [r"C:\Windows\Temp\a", r"C:\Users\Ada\x", r"C:\Win", r"D:\a"] {
            assert!(!protected(Path::new(path), &vital), "{path}");
        }
        let root = PathBuf::from(std::env::var_os("SystemRoot").unwrap());
        assert!(protected(&root.join(r"System32\drivers\etc"), &[]));
        assert!(!protected(&root.join(r"Temp\a.tmp"), &[]));
        assert!(!vital_paths().is_empty());
    }

    #[test]
    fn every_settings_toggle_reaches_its_own_field() {
        let mut settings = Settings::default();
        for (toggle, _) in PANEL_TOGGLES
            .into_iter()
            .chain(COLUMN_TOGGLES)
            .chain(MAP_TOGGLES)
        {
            let before = settings.clone();
            let Some(value) = switch(&mut settings, toggle) else {
                assert!(matches!(toggle, Toggle::Details | Toggle::Allocation));
                continue;
            };
            *value = !*value;
            assert_ne!(settings, before, "{toggle:?}");
            settings = before;
        }
    }
}
