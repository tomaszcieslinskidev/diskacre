//! Context menus, dialogs, exports and the actions they share with keys.
use super::panels::pane_header;
use super::*;
use crate::export::Format;
use crate::lang::{LANGUAGES, Lang};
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
    CopySizes,
    Rename,
    Terminal,
    Refresh,
    /// The open folder, whatever is selected in it.
    RefreshFolder,
    FavoriteFolder,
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
    Age(i32),
    Export(Format),
    ExportMap,
    PickFolder,
    SaveScan,
    OpenScan,
    WindowsCleanup,
    WindowsApps,
    Report(super::reports::Place),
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
    Rename(Renaming),
    Settings,
    Diagnostics,
    History,
    Shortcuts,
}

pub(super) struct Removal {
    ids: Vec<NodeId>,
    paths: Vec<PathBuf>,
    /// Folders shown as empty, which are checked again before they go.
    hollow: Vec<bool>,
    bytes: u128,
    files: u64,
    warning: Option<String>,
}

/// An entry that gets a new name.
pub(super) struct Renaming {
    id: NodeId,
    path: PathBuf,
    pub name: String,
    error: Option<String>,
}

pub(super) struct ExportJob {
    /// Shown while the work runs.
    what: &'static str,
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

const SHORTCUTS: [(&str, &str); 29] = [
    ("Ctrl+1 / 2 / 3", "List, both, map"),
    ("Ctrl+4", "File types"),
    ("Ctrl+B", "Tree panel"),
    ("Ctrl+P", "Details panel"),
    ("Enter", "Open a folder or file"),
    ("Alt+↑, Backspace", "Parent folder"),
    ("Alt+← / Alt+→", "Back, forward"),
    ("↑ ↓ PgUp PgDn Home End", "Move through the list"),
    ("Shift+↑ / ↓", "Extend the selection"),
    ("Ctrl + click, Shift + click", "Select several items"),
    ("Ctrl+A", "Select everything in the list"),
    ("Ctrl+C", "Copy paths"),
    ("F2", "Rename"),
    ("Delete", "Move to the Recycle Bin after confirmation"),
    ("Alt+Enter", "System properties"),
    ("Ctrl+E", "Show in File Explorer"),
    ("Ctrl+O", "Choose a folder to scan"),
    ("Ctrl+S", "Save the scan to a file"),
    ("F5", "Refresh the current folder"),
    ("Ctrl+F5", "Scan everything again"),
    ("Ctrl+F", "Filters"),
    ("Ctrl+Enter", "Search in subfolders"),
    ("Ctrl+D", "Add or remove a favorite folder"),
    ("Alt+1 – 9", "Open a favorite folder"),
    ("Ctrl+I", "Folder analysis"),
    ("Ctrl+J", "Duplicates"),
    ("Ctrl+G", "Changes since the snapshot"),
    ("Ctrl+− / Ctrl++", "Number of map levels"),
    ("F1", "List of shortcuts"),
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

/// Whether to refuse changing `path`, whatever the user confirmed. Drives made
/// with SUBST and links lead to the same folders under other names, so the real
/// place counts as well.
fn protected(path: &Path, vital: &[PathBuf]) -> bool {
    let real = path
        .parent()
        .zip(path.file_name())
        .and_then(|(folder, name)| Some(std::fs::canonicalize(folder).ok()?.join(name)));
    protected_name(path, vital) || real.is_some_and(|path| protected_name(&path, vital))
}

fn protected_name(path: &Path, vital: &[PathBuf]) -> bool {
    let lower = |p: &Path| {
        let text = p.to_string_lossy().to_lowercase();
        text.strip_prefix(r"\\?\")
            .map_or(text.clone(), str::to_owned)
    };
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
                    tr!("Open folder")
                } else {
                    tr!("Open file")
                },
                "Enter",
                Command::Open,
            )
            .enabled(!many),
            item(tr!("Show in File Explorer"), "Ctrl+E", Command::Show).enabled(!many),
            item(
                if many {
                    tr!("Copy paths")
                } else {
                    tr!("Copy path")
                },
                "Ctrl+C",
                Command::CopyPath,
            )
            .divided(),
            item(
                if many {
                    tr!("Copy names")
                } else {
                    tr!("Copy name#one")
                },
                "",
                Command::CopyName,
            ),
            item(tr!("Copy with sizes"), "", Command::CopySizes),
        ];
        if !many {
            items.push(item(tr!("Open terminal here"), "", Command::Terminal).divided());
        }
        if dir && !many {
            let favorite = self
                .model
                .path_of(id)
                .is_some_and(|p| self.settings.is_favorite(&p.display().to_string()));
            items.push(
                item(tr!("Refresh this folder"), "", Command::Refresh)
                    .enabled(idle && self.model.refreshing().is_none())
                    .divided(),
            );
            items.push(item(tr!("Favorite folder"), "", Command::Favorite).checked(favorite));
        }
        if let Some(extension) = extension.filter(|_| !many) {
            let active =
                matches!(&self.spotlight, Some(Spotlight::Extension(e)) if *e == extension);
            items.push(
                item(
                    tr!("Highlight .{0} files", extension.to_lowercase()),
                    "",
                    Command::HighlightExtension,
                )
                .checked(active)
                .divided(),
            );
            items.push(item(
                tr!("Filter by .{0}", extension.to_lowercase()),
                "",
                Command::FilterExtension,
            ));
        }
        items.push(
            item(tr!("Rename…"), "F2", Command::Rename)
                .enabled(!many && idle && !root && self.model.refreshing().is_none())
                .divided(),
        );
        items.push(
            item(tr!("Move to Recycle Bin…"), "Delete", Command::Recycle)
                .enabled(idle && !root && self.model.refreshing().is_none()),
        );
        items.push(item(tr!("Properties"), "Alt+Enter", Command::Properties).enabled(!many));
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
            .map(|&(t, label)| {
                item(crate::lang::get(label), "", Command::Toggle(t)).checked(self.is_on(t))
            })
            .collect()
    }

    pub(super) fn open_places(
        &mut self,
        at: gpui::Point<Pixels>,
        entries: Vec<(&'static str, super::reports::Place, bool, bool)>,
        cx: &mut Context<Self>,
    ) {
        let items = entries
            .into_iter()
            .map(|(label, place, on, divided)| {
                let entry = item(label, "", Command::Report(place)).checked(on);
                if divided { entry.divided() } else { entry }
            })
            .collect();
        self.open_menu(at, items, cx);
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
            item(tr!("Save the current filter"), "", Command::SaveFilter)
                .enabled(self.model.filter_active() && self.model.filter_error().is_none()),
        ];
        let saved = &self.settings.filters;
        for (i, filter) in saved.iter().enumerate().take(12) {
            let entry = item(filter.label.clone(), "", Command::ApplyFilter(i));
            items.push(if i == 0 { entry.divided() } else { entry });
        }
        let current = self.model.filter_draft();
        if let Some(i) = saved.iter().position(|f| f.draft == current) {
            items.push(
                item(
                    tr!("Remove this filter from the saved ones"),
                    "",
                    Command::DropFilter(i),
                )
                .divided(),
            );
        }
        self.open_menu(at, items, cx);
    }

    pub(super) fn open_age_menu(&mut self, at: gpui::Point<Pixels>, cx: &mut Context<Self>) {
        let now = self.model.filter_draft().age;
        let items = crate::settings::AGES
            .into_iter()
            .enumerate()
            .map(|(i, (days, label))| {
                let entry =
                    item(crate::lang::get(label), "", Command::Age(days)).checked(days == now);
                if i == 1 || i == 5 {
                    entry.divided()
                } else {
                    entry
                }
            })
            .collect();
        self.open_menu(at, items, cx);
    }

    pub(super) fn open_main_menu(&mut self, at: gpui::Point<Pixels>, cx: &mut Context<Self>) {
        let ready = !self.model.is_scanning() && self.model.folder().is_some();
        let export = ready && self.export.is_none();
        let recording = self.model.ram.is_some();
        // The common root of all drives has no path of its own.
        let virtual_root = self
            .model
            .folder()
            .is_none_or(|id| self.model.path_of(id).is_none());
        let mut items = vec![
            item(tr!("Choose folder…"), "Ctrl+O", Command::PickFolder)
                .enabled(!self.model.is_scanning()),
            item(tr!("Open saved scan…"), "", Command::OpenScan).enabled(!self.model.is_scanning()),
            item(tr!("Save scan…"), "Ctrl+S", Command::SaveScan).enabled(export),
            item(
                tr!("Export the list to CSV…"),
                "",
                Command::Export(Format::Csv),
            )
            .enabled(export)
            .divided(),
            item(
                tr!("Export the list to JSON…"),
                "",
                Command::Export(Format::Json),
            )
            .enabled(export),
            item(
                tr!("Folder report in HTML…"),
                "",
                Command::Export(Format::Html),
            )
            .enabled(export),
            item(tr!("Map as an SVG image…"), "", Command::ExportMap)
                .enabled(export && self.report.is_none() && self.map_cache.is_some()),
            item(
                tr!("Refresh the current folder"),
                "F5",
                Command::RefreshFolder,
            )
            .enabled(ready && self.model.refreshing().is_none())
            .divided(),
            item(tr!("Scan everything again"), "Ctrl+F5", Command::Rescan).enabled(ready),
            item(tr!("Favorite folder"), "Ctrl+D", Command::FavoriteFolder)
                .enabled(ready && !virtual_root)
                .checked(self.settings.is_favorite(&self.model.path_text())),
            item(tr!("Scan history"), "", Command::History)
                .enabled(!self.settings.history.is_empty()),
            item(tr!("Windows Disk Cleanup"), "", Command::WindowsCleanup).divided(),
            item(tr!("Installed apps"), "", Command::WindowsApps),
            item(tr!("Settings"), "", Command::Settings).divided(),
            item(tr!("Diagnostics"), "", Command::Diagnostics),
            item(tr!("Memory log"), "", Command::RamLog).checked(recording),
        ];
        if self.model.ram_path.is_some() {
            items.push(item(tr!("Show the log file"), "", Command::RamFile));
        }
        items.push(item(tr!("Keyboard shortcuts"), "F1", Command::Shortcuts).divided());
        // Below the button, so the toolbar stays readable.
        self.open_menu(at + gpui::point(px(0.), px(16.)), items, cx);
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
        // A skipped place is shown in the details without being chosen.
        let target = first.or(self.model.issue_node()).or(folder);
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
            Command::Show => self.shell(target, tr!("Could not open File Explorer: {0}"), |path| {
                if path.parent().is_some() {
                    crate::windows::select_in_explorer(path)
                } else {
                    crate::windows::open_with_default_app(path)
                }
            }),
            Command::Properties => self.shell(
                target,
                tr!("Could not open the properties: {0}"),
                crate::windows::show_properties,
            ),
            Command::Terminal => {
                let folder = target.map(|id| match self.model.node_is_dir(id) {
                    Some(true) => id,
                    _ => self.model.parent_of(id).unwrap_or(id),
                });
                self.shell(
                    folder,
                    tr!("Could not open the terminal: {0}"),
                    crate::windows::open_terminal,
                );
            }
            Command::Rename => {
                if let [id] = targets[..] {
                    self.ask_rename(id);
                }
            }
            Command::CopyPath | Command::CopyName | Command::CopySizes => {
                let ids = if targets.is_empty() {
                    target.into_iter().collect()
                } else {
                    targets
                };
                let lines: Vec<_> = ids
                    .iter()
                    .filter_map(|&id| {
                        if command == Command::CopyName {
                            return self.model.node_name(id);
                        }
                        let path = self.model.path_of(id)?.display().to_string();
                        Some(if command == Command::CopySizes {
                            format!("{path}\t{}", self.model.node_size_text(id))
                        } else {
                            path
                        })
                    })
                    .collect();
                if !lines.is_empty() {
                    self.notice = Some(
                        match lines.len() {
                            1 => tr!("Copied: {0}", lines[0]),
                            n => trn!(
                                n as u64,
                                "Copied {0} item|Copied {0} items",
                                format_count(n as u64)
                            ),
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
            Command::RefreshFolder => {
                if let Some(id) = folder {
                    self.model.refresh_branch(id);
                }
            }
            Command::FavoriteFolder => self.toggle_pin(cx),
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
            Command::Age(days) => self.model.set_filter_age(days),
            Command::Export(format) => self.start_export(format, cx),
            Command::ExportMap => self.export_map(cx),
            Command::PickFolder => self.pick_folder(cx),
            Command::SaveScan => self.save_scan(cx),
            Command::OpenScan => self.pick_scan(cx),
            Command::WindowsCleanup => self.open_windows_page("ms-settings:storagesense"),
            Command::WindowsApps => self.open_windows_page("ms-settings:appsfeatures"),
            Command::Report(place) => self.open_place(place, cx),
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

    fn open_windows_page(&mut self, page: &str) {
        if let Err(error) = crate::windows::open_with_default_app(Path::new(page)) {
            self.model
                .set_message(tr!("Could not open Windows Settings: {0}", error));
        }
    }

    fn shell(
        &mut self,
        id: Option<NodeId>,
        failure: &str,
        action: impl FnOnce(&Path) -> std::io::Result<()>,
    ) {
        let Some(path) = id.and_then(|id| self.model.path_of(id)) else {
            return;
        };
        if let Err(error) = action(&path) {
            self.model
                .set_message(crate::lang::fill(failure, &[&error]));
        }
    }

    // --- renaming

    fn ask_rename(&mut self, id: NodeId) {
        let (Some(path), Some(name)) = (self.model.path_of(id), self.model.node_name(id)) else {
            return;
        };
        if self.model.is_scanning()
            || self.model.refreshing().is_some()
            || self.model.parent_of(id).is_none()
        {
            return;
        }
        if protected(&path, &vital_paths()) || !self.model.addressable(id) {
            self.model.set_message(tr!(
                "The app does not rename this item, because it is protected: {0}",
                path.display()
            ));
            return;
        }
        self.dialog = Some(Dialog::Rename(Renaming {
            id,
            path,
            name,
            error: None,
        }));
    }

    /// Typing in the rename dialog. Returns whether the key belonged to it.
    pub(super) fn rename_key(&mut self, event: &KeyDownEvent, cx: &mut Context<Self>) -> bool {
        let Some(Dialog::Rename(renaming)) = &mut self.dialog else {
            return false;
        };
        let keystroke = &event.keystroke;
        let m = &keystroke.modifiers;
        match keystroke.key.as_str() {
            "enter" => {
                self.confirm_rename(cx);
                return true;
            }
            "backspace" if m.control => {
                // Drops the last word, or the extension with its dot.
                let kept = renaming
                    .name
                    .trim_end_matches(|c: char| !c.is_alphanumeric())
                    .trim_end_matches(char::is_alphanumeric)
                    .len();
                renaming.name.truncate(kept);
            }
            "backspace" => {
                renaming.name.pop();
            }
            "v" if m.control && !m.alt => {
                if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
                    renaming.name.push_str(text.lines().next().unwrap_or(""));
                }
            }
            _ => match &keystroke.key_char {
                Some(text) if event.prefer_character_input || (!m.control && !m.alt) => {
                    renaming
                        .name
                        .extend(text.chars().filter(|c| !c.is_control()));
                }
                _ => return false,
            },
        }
        renaming.error = None;
        cx.notify();
        true
    }

    fn confirm_rename(&mut self, cx: &mut Context<Self>) {
        let Some(Dialog::Rename(renaming)) = &mut self.dialog else {
            return;
        };
        if self.model.node_name(renaming.id).as_ref() == Some(&renaming.name) {
            self.dialog = None;
            cx.notify();
            return;
        }
        // A rename touches one folder entry, so the window can wait for it.
        let result =
            match crate::windows::name_problem(&renaming.name) {
                Some(problem) => Err(problem.to_owned()),
                None => crate::windows::rename(&renaming.path, &renaming.name).map_err(|error| {
                    match error.kind() {
                        std::io::ErrorKind::AlreadyExists => {
                            tr!("This folder already has an item with that name.").into()
                        }
                        std::io::ErrorKind::NotFound => {
                            tr!("This item is no longer on the disk.").into()
                        }
                        std::io::ErrorKind::PermissionDenied => {
                            tr!("No permission, or the item is in use right now.").into()
                        }
                        _ => error.to_string(),
                    }
                }),
            };
        match result {
            Err(error) => renaming.error = Some(error),
            Ok(()) => {
                let (id, name) = (renaming.id, renaming.name.clone());
                self.dialog = None;
                self.model.renamed(id, &name);
                self.notice = Some(tr!("Renamed to {0}", name).into());
            }
        }
        cx.notify();
    }

    // --- Recycle Bin

    pub(super) fn ask_recycle(&mut self, ids: Vec<NodeId>) {
        if ids.is_empty() || self.model.is_scanning() || self.model.refreshing().is_some() {
            return;
        }
        // A folder takes everything inside with it.
        let whole: std::collections::HashSet<_> = ids.iter().copied().collect();
        let ids: Vec<_> = ids
            .into_iter()
            .filter(|&id| {
                std::iter::successors(self.model.parent_of(id), |&up| self.model.parent_of(up))
                    .all(|up| !whole.contains(&up))
            })
            .collect();
        let vital = vital_paths();
        let mut removal = Removal {
            ids: Vec::new(),
            paths: Vec::new(),
            hollow: Vec::new(),
            bytes: 0,
            files: 0,
            warning: None,
        };
        for id in ids {
            let Some(path) = self.model.path_of(id) else {
                continue;
            };
            if protected(&path, &vital) || !self.model.addressable(id) {
                self.model.set_message(tr!(
                    "The app does not delete this item, because it is protected: {0}",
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
        let (mut system, mut unknown) = (false, false);
        {
            let data = data.read().unwrap_or_else(|e| e.into_inner());
            for &id in &removal.ids {
                let stats = data.tree.dir_stats(id);
                removal.files += stats.map_or(1, |s| s.files);
                // Links and unread folders only look empty.
                removal.hollow.push(
                    stats.is_some_and(|s| s.files == 0)
                        && !data.tree.total(id).incomplete
                        && data.tree.attributes(id) & 0x400 == 0,
                );
                removal.bytes +=
                    stats.map_or_else(|| data.tree.file_bytes(id).unwrap_or(0).into(), |s| s.bytes);
                system |= data.tree.attributes(id) & 4 != 0;
                unknown |= match stats {
                    Some(_) => data.tree.total(id).incomplete,
                    None => data.tree.file_bytes(id).is_none(),
                };
            }
        }
        system |= removal.paths.iter().any(|path| {
            vital.iter().take(4).any(|v| {
                path.to_string_lossy()
                    .to_lowercase()
                    .starts_with(&v.to_string_lossy().to_lowercase())
            })
        });
        let mut warnings = Vec::new();
        if system {
            warnings.push(
                tr!("The selection includes files of the system or of installed programs.").into(),
            );
        }
        if unknown {
            warnings.push(
                tr!("The size of some files is unknown, so the total may be too low.").into(),
            );
        }
        warnings.extend(self.lost_groups(&removal.ids));
        if let Some(when) = self.model.saved_time() {
            warnings.push(tr!("This is a saved scan from {0}. The contents of the disk may have changed since then.", crate::metadata::stamp(when)));
        }
        removal.warning = (!warnings.is_empty()).then(|| warnings.join(" "));
        if !removal.ids.is_empty() {
            self.dialog = Some(Dialog::Recycle(removal));
        }
    }

    fn confirm_recycle(&mut self, cx: &mut Context<Self>) {
        let Some(Dialog::Recycle(removal)) = self.dialog.take() else {
            return;
        };
        let Removal {
            ids, paths, hollow, ..
        } = removal;
        self.notice = Some(tr!("Moving to the Recycle Bin…").into());
        let generation = self.model.scan_generation();
        // The shell needs its own thread with a single-threaded apartment.
        let job = cx.background_executor().spawn(async move {
            // Something may have been put into an empty folder since the scan.
            let ready: Vec<_> = paths
                .iter()
                .zip(hollow)
                .filter(|(path, hollow)| !hollow || crate::windows::is_hollow(path))
                .map(|(path, _)| path.clone())
                .collect();
            let kept = paths.len() - ready.len();
            let result = if ready.is_empty() {
                Ok(())
            } else {
                std::thread::spawn(move || crate::windows::recycle(&ready))
                    .join()
                    .unwrap_or_else(|_| {
                        Err(std::io::Error::other(tr!("the thread was interrupted")))
                    })
            };
            // The disk decides what is gone, whatever the shell reported.
            let entries = ids.into_iter().zip(&paths);
            let gone: Vec<_> = entries
                .filter(|(_, path)| crate::windows::is_gone(path))
                .map(|(id, _)| id)
                .collect();
            (result, gone, kept)
        });
        cx.spawn(async move |entity, cx| {
            let (result, gone, kept) = job.await;
            let _ = entity.update(cx, |v, cx| {
                let gone = if v.model.scan_generation() == generation {
                    v.model.forget(&gone)
                } else {
                    0
                };
                v.notice = (gone > 0).then(|| {
                    tr!("Moved to the Recycle Bin: {0}", format_count(gone as u64)).into()
                });
                if let Err(error) = result {
                    v.model.set_message(tr!("Recycle Bin: {0}", error));
                } else if kept > 0 {
                    v.model.set_message(tr!(
                        "Skipped folders that are no longer empty or no longer exist: {0}",
                        kept
                    ));
                }
                v.load_drives(cx);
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
        let folder = self.model.path_text();
        let name = file_name(tr!("report#file"), &folder, format.extension());
        self.save_as(tr!("Export"), name, cx, move |path, done, cancel| {
            if format != Format::Html {
                return crate::export::listing(&data, &base, root, format, path, done, cancel);
            }
            let report = crate::analysis::collect(&data, &base, root, cancel, None)
                .ok_or(std::io::ErrorKind::Interrupted)?;
            let page = crate::export::html(&report, &folder, unix_now());
            crate::export::text(path, &page)
        });
    }

    fn save_scan(&mut self, cx: &mut Context<Self>) {
        let Some((data, base)) = self.model.metadata_source() else {
            return;
        };
        let name = file_name(
            tr!("scan#file"),
            &base.display().to_string(),
            crate::archive::EXTENSION,
        );
        if !self.model.status_view().has_result {
            self.model
                .set_message(tr!("There is no finished scan to save."));
            cx.notify();
            return;
        }
        let when = self.scanned_at.unwrap_or_else(unix_now);
        self.save_as(
            tr!("Saving the scan"),
            name,
            cx,
            move |path, done, cancel| crate::archive::save(&data, &base, when, path, done, cancel),
        );
    }

    fn export_map(&mut self, cx: &mut Context<Self>) {
        let Some(cache) = self.map_cache.as_ref().filter(|_| self.report.is_none()) else {
            return;
        };
        let title = self.model.path_text();
        let picture = map_picture(&cache.base, &title);
        let name = file_name(tr!("map#file"), &title, "svg");
        self.save_as(tr!("Export"), name, cx, move |path, _, _| {
            crate::export::text(path, &picture)
        });
    }

    /// Asks where to put a file and writes it in the background.
    fn save_as(
        &mut self,
        what: &'static str,
        name: String,
        cx: &mut Context<Self>,
        write: impl FnOnce(&Path, &AtomicU64, &AtomicBool) -> std::io::Result<()> + Send + 'static,
    ) {
        if self.export.is_some() || self.model.is_scanning() {
            return;
        }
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
                        v.model.set_message(tr!("Choosing a file: {0}", error));
                        cx.notify();
                    });
                    return;
                }
            };
            let job = ExportJob {
                what,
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
                .spawn(async move { write(&path, &done, &cancel) })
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
                    Ok(()) => v.notice = Some(tr!("Saved {0}", target.display()).into()),
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {
                        v.notice = Some(tr!("{0}: canceled", what).into());
                    }
                    Err(e) => v.model.set_message(format!("{what}: {e}")),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn pick_scan(&mut self, cx: &mut Context<Self>) {
        if self.model.is_scanning() {
            return;
        }
        let chosen = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some(tr!("Open").into()),
        });
        cx.spawn(async move |entity, cx| {
            let result = chosen.await;
            let _ = entity.update(cx, |v, cx| {
                match result {
                    Ok(Ok(Some(paths))) => {
                        if let Some(path) = paths.into_iter().next() {
                            v.open_scan(path);
                        }
                    }
                    Ok(Err(error)) => v.model.set_message(tr!("Choosing a file: {0}", error)),
                    _ => return,
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn open_scan(&mut self, path: PathBuf) {
        self.report = None;
        if let Err(error) = self.model.open_saved(path) {
            self.model
                .set_message(tr!("Could not open the scan: {0}", error));
        }
    }

    /// Running background work and its cancel button for the status bar.
    pub(super) fn background_work(&self, cx: &mut Context<Self>) -> Option<Div> {
        let export = self
            .export
            .as_ref()
            .map(|job| (job.what, job.done.load(Ordering::Relaxed)));
        let refresh = self.model.refreshing();
        let text = match (export, refresh) {
            (Some((what, 0)), _) => format!("{what}…"),
            (Some((what, n)), _) => {
                trn!(n, "{0}: {1} entry|{0}: {1} entries", what, format_count(n))
            }
            (None, Some(n)) => trn!(
                n,
                "Refreshing the folder: {0} file|Refreshing the folder: {0} files",
                format_count(n)
            ),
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
                        .child(tr!("Cancel"))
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
            // A long menu scrolls in a low window.
            .max_h(size.height)
            .overflow_y_scroll()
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
                            .child(crate::lang::keys(entry.hint)),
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
                    tr!("Move to the Recycle Bin?"),
                    620.,
                    removal_body(removal).into_any_element(),
                    Some(
                        action_button(
                            cx,
                            "confirm-recycle",
                            tr!("Move to Recycle Bin"),
                            tr!("Move the listed items to the Recycle Bin"),
                            ButtonState::new(ButtonKind::Primary),
                            |_| {},
                        )
                        .on_click(cx.listener(|v, _, _, cx| v.confirm_recycle(cx)))
                        .into_any_element(),
                    ),
                ),
                Dialog::Rename(renaming) => (
                    tr!("Rename"),
                    520.,
                    rename_body(renaming).into_any_element(),
                    Some(
                        action_button(
                            cx,
                            "confirm-rename",
                            tr!("Rename"),
                            tr!("Rename on the disk (Enter)"),
                            ButtonState::new(ButtonKind::Primary),
                            |_| {},
                        )
                        .on_click(cx.listener(|v, _, _, cx| v.confirm_rename(cx)))
                        .into_any_element(),
                    ),
                ),
                Dialog::Settings => (tr!("Settings"), 560., self.settings_body(cx), None),
                Dialog::Diagnostics => (tr!("Diagnostics"), 520., self.diagnostics_body(), None),
                Dialog::History => (
                    tr!("Scan history"),
                    880.,
                    div()
                        .id("history-list")
                        .max_h(px(420.))
                        .overflow_y_scroll()
                        .child(self.history_rows(usize::MAX, cx))
                        .into_any_element(),
                    None,
                ),
                Dialog::Shortcuts => (tr!("Keyboard shortcuts"), 520., shortcuts_body(), None),
            };
        let cancel = if action.is_some() {
            tr!("Cancel")
        } else {
            tr!("Close")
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
                                        tr!("Close the window (Esc)"),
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
            (tr!("Panels"), &PANEL_TOGGLES[..]),
            (tr!("List columns"), &COLUMN_TOGGLES[..]),
            (tr!("Map"), &MAP_TOGGLES[..]),
        ] {
            let mut rows = div().flex().flex_none().flex_wrap().px(px(10.)).py(px(4.));
            for &(toggle, label) in toggles {
                rows = rows.child(self.check_row(toggle, crate::lang::get(label), cx));
            }
            body = body.child(pane_header(title)).child(rows);
        }
        body = body
            .child(pane_header(tr!("Language")))
            .child(self.language_row(cx));
        let mut colors = div().flex().flex_none().flex_col().px(px(10.)).py(px(4.));
        let kinds = std::iter::once((TileKind::Folder, tr!("Folders")))
            .chain(FILE_KINDS.map(|(kind, label)| (kind, crate::lang::get(label))));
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
                        .aria_label(tr!("{0}: color {1}", label, i + 1))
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
            pane_header(tr!("Category colors")).child(
                action_button(
                    cx,
                    "reset-colors",
                    tr!("Reset"),
                    tr!("Restore the default colors"),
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

    /// Every language under its own name, and the choice made by Windows.
    fn language_row(&self, cx: &mut Context<Self>) -> Div {
        let choices = std::iter::once((None, tr!("Same as Windows")))
            .chain(LANGUAGES.map(|(lang, _, name)| (Some(lang), name)));
        let mut row = div().flex().flex_none().flex_wrap().gap(px(6.)).p(px(10.));
        for (i, (choice, name)) in choices.enumerate() {
            row = row.child(
                super::kit::chip(("language", i), name, self.settings.language == choice)
                    .on_click(cx.listener(move |v, _, _, cx| v.set_language(choice, cx))),
            );
        }
        row
    }

    pub(super) fn set_language(&mut self, choice: Option<Lang>, cx: &mut Context<Self>) {
        self.settings.language = choice;
        let lang = choice.unwrap_or_else(Lang::system);
        if lang != crate::lang::current() {
            crate::lang::set(lang);
            self.forget_texts();
        }
        cx.notify();
    }

    /// Drops every text built in the previous language. The report goes too,
    /// because its rows hold names of groups.
    pub(super) fn forget_texts(&mut self) {
        self.report = None;
        self.notice = None;
        self.model.forget_texts();
        self.map_cache = None;
        *self.crumb_cache.borrow_mut() = None;
        *self.issue_label_cache.borrow_mut() = None;
        *self.filter_summary_cache.borrow_mut() = None;
        *self.filter_bar_cache.borrow_mut() = None;
        *self.status_cache.borrow_mut() = None;
        *self.status_line_cache.borrow_mut() = Default::default();
        *self.selection_cache.borrow_mut() = None;
        *self.details_text_cache.borrow_mut() = None;
        *self.row_aria_cache.borrow_mut() = None;
        *self.levels_cache.borrow_mut() = Default::default();
        *self.issues_title_cache.borrow_mut() = None;
        self.metadata = Default::default();
        self.requests = [None, None];
        self.metadata_targets = [None, None];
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
        lines.insert(0, (tr!("Version"), env!("CARGO_PKG_VERSION").into()));
        let (cached, bytes) = self.metadata.memory();
        lines.push((
            tr!("Metadata memory"),
            trn!(
                cached as u64,
                "{0} entry, {1}|{0} entries, {1}",
                cached,
                format_bytes(bytes as u128)
            ),
        ));
        definition_rows(
            lines
                .into_iter()
                .map(|(name, value)| (name.to_owned(), value)),
        )
    }
}

pub(super) const PANEL_TOGGLES: [(Toggle, &str); 3] = [
    (Toggle::Tree, "Folder tree"),
    (Toggle::Details, "Details"),
    (Toggle::Legend, "Map legend"),
];
pub(super) const COLUMN_TOGGLES: [(Toggle, &str); 5] = [
    (Toggle::ColumnKind, "Type"),
    (Toggle::ColumnAllocated, "On disk"),
    (Toggle::ColumnShare, "Share"),
    (Toggle::ColumnFiles, "Files"),
    (Toggle::ColumnModified, "Modified"),
];
pub(super) const MAP_TOGGLES: [(Toggle, &str); 3] = [
    (Toggle::Allocation, "Area by space on disk"),
    (Toggle::TileCounts, "File counts on folder tiles"),
    (Toggle::Legend, "File type legend"),
];

fn definition_rows(rows: impl Iterator<Item = (String, String)>) -> AnyElement {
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
                .child(
                    div()
                        .flex_none()
                        .w(px(210.))
                        .truncate()
                        .text_color(color(INK_DIM))
                        .child(name),
                )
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
    definition_rows(SHORTCUTS.into_iter().map(|(keys, action)| {
        (
            crate::lang::keys(crate::lang::get(keys)),
            crate::lang::get(action).to_owned(),
        )
    }))
}

/// `prefix-D-Kod.extension` for the file dialog.
fn file_name(prefix: &str, folder: &str, extension: &str) -> String {
    let name: String = folder
        .chars()
        .map(|c| if c.is_alphanumeric() { c } else { '-' })
        .collect();
    let name: String = name.trim_matches('-').chars().take(60).collect();
    let name = if name.is_empty() {
        tr!("all-drives#file")
    } else {
        &name
    };
    format!("{prefix}-{name}.{extension}")
}

/// The map as it is drawn now, in vectors.
fn map_picture(map: &MapBase, title: &str) -> String {
    use std::fmt::Write;
    let escape = |text: &str| {
        text.chars()
            .filter(|c| !c.is_control())
            .collect::<String>()
            .replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
    };
    let fill = |c: Hsla| {
        let c = gpui::Rgba::from(c);
        let part = |v: f32| (v * 255.).round() as u8;
        format!("#{:02x}{:02x}{:02x}", part(c.r), part(c.g), part(c.b))
    };
    let (width, height) = map.paints.iter().fold((1f32, 1f32), |(w, h), tile| {
        (
            w.max(tile.rect.x + tile.rect.w),
            h.max(tile.rect.y + tile.rect.h),
        )
    });
    let mut out = format!(
        "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 {width:.1} {height:.1}\" \
         width=\"{width:.0}\" height=\"{height:.0}\" \
         font-family=\"IBM Plex Sans, Segoe UI, sans-serif\">\n<title>{}</title>\n\
         <rect width=\"100%\" height=\"100%\" fill=\"#{CANVAS:06x}\"/>\n",
        escape(title)
    );
    for tile in map.paints.iter().filter(|tile| tile.paint_visible) {
        let r = tile.rect;
        let _ = writeln!(
            out,
            "<rect x=\"{:.2}\" y=\"{:.2}\" width=\"{:.2}\" height=\"{:.2}\" \
             fill=\"{}\" stroke=\"{}\" stroke-width=\"{:.2}\"/>",
            r.x,
            r.y,
            r.w,
            r.h,
            fill(tile.fill),
            fill(tile.border),
            tile.border_width
        );
    }
    for label in &map.labels {
        let r = label.rect;
        let middle = r.x + r.w / 2.;
        let lines = 1. + f32::from(u8::from(label.second_line.is_some()));
        let top = if label.centered {
            r.y + (r.h - lines * label.line_px) / 2.
        } else {
            r.y + 2.
        };
        let texts = std::iter::once(&label.text).chain(&label.second_line);
        for (line, text) in texts.enumerate() {
            let _ = writeln!(
                out,
                "<text x=\"{middle:.1}\" y=\"{:.1}\" font-size=\"{:.1}\" \
                 text-anchor=\"middle\" fill=\"#{:06x}\">{}</text>",
                top + (line as f32 + 0.78) * label.line_px,
                label.font_px,
                label.color,
                escape(text)
            );
        }
    }
    out.push_str("</svg>\n");
    out
}

fn rename_body(renaming: &Renaming) -> Div {
    div()
        .flex()
        .flex_col()
        .gap(px(8.))
        .p(px(12.))
        .child(
            div()
                .truncate()
                .text_ellipsis_start()
                .font_family(MONO)
                .text_size(px(12.))
                .text_color(color(INK_DIM))
                .child(renaming.path.display().to_string()),
        )
        .child(
            div()
                .flex()
                .items_center()
                .h(px(32.))
                .px(px(8.))
                .bg(color(CANVAS))
                .border_1()
                .border_color(color(LINK))
                .rounded(px(4.))
                .text_size(px(14.))
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .text_ellipsis_start()
                        .child(renaming.name.clone()),
                )
                .child(div().flex_none().w(px(1.5)).h(px(18.)).bg(color(LINK))),
        )
        .child(
            div()
                .min_h(px(18.))
                .text_size(px(12.5))
                .whitespace_normal()
                .text_color(color(if renaming.error.is_some() {
                    ERROR
                } else {
                    INK_DIM
                }))
                .child(
                    renaming
                        .error
                        .clone()
                        .unwrap_or_else(|| tr!("Ctrl+Backspace deletes the last word").into()),
                ),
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
            .child(div().text_color(color(INK)).child(tr!(
                "Items: {0}, files: {1}, {2} in total",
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
                .child(tr!("and {0} more", format_count(count as u64 - 12))),
        );
    }
    body.child(paths)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_map_picture_escapes_names() {
        let tile = Rect {
            x: 0.,
            y: 0.,
            w: 100.,
            h: 50.,
        };
        let map = MapBase {
            version: 1,
            paints: vec![TilePaint {
                category: 0,
                extension: 0,
                id: TileId::Other,
                rect: tile,
                fill: color(0x123456),
                selected_fill: color(0),
                border: color(0),
                border_width: 1.,
                paint_visible: true,
            }],
            labels: vec![LabelCandidate {
                id: TileId::Other,
                centered: false,
                second_line: Some("1 B".into()),
                rect: tile,
                text: "<a> & b".into(),
                font_px: 12.,
                line_px: 15.,
                color: 0xFFFFFF,
                weight: FontWeight::NORMAL,
                selected_color: 0,
                selected_weight: FontWeight::NORMAL,
                area: 1.,
                depth: 0,
            }],
            aria_label: SharedString::default(),
            other_pattern: Hsla::default().into(),
        };
        let picture = map_picture(&map, "D:\\a&b");
        assert!(picture.contains("&lt;a&gt; &amp; b</text>"));
        assert!(picture.contains("<title>D:\\a&amp;b</title>"));
        assert!(picture.contains("fill=\"#123456\""));
        assert_eq!(picture.matches("<text").count(), 2);
        assert_eq!(file_name("mapa", "D:\\", "svg"), "mapa-D.svg");
        assert_eq!(
            file_name("skan", "", "adskan"),
            "skan-wszystkie-dyski.adskan"
        );
    }

    #[test]
    fn vital_folders_and_their_parents_are_protected() {
        let vital = [PathBuf::from(r"C:\Windows"), PathBuf::from(r"C:\Users\Ada")];
        for path in [r"C:\", r"c:\windows", r"C:\Users", r"C:\USERS\ada"] {
            assert!(protected(Path::new(path), &vital), "{path}");
        }
        for path in [r"\\?\C:\Windows", r"\\?\c:\users\ADA"] {
            assert!(protected(Path::new(path), &vital), "{path}");
        }
        for path in [r"C:\Windows\Temp\a", r"C:\Users\Ada\x", r"C:\Win", r"D:\a"] {
            assert!(!protected(Path::new(path), &vital), "{path}");
        }
        let root = PathBuf::from(std::env::var_os("SystemRoot").unwrap());
        assert!(protected(&root.join(r"System32\drivers\etc"), &[]));
        let long = Path::new(r"\\?\").join(&root).join(r"Fonts\x.ttf");
        assert!(protected(&long, &[]), "{}", long.display());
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
