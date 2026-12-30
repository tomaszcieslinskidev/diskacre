//! Preferences, favourites and scan history kept between runs.
//!
//! Every field is validated on load, so an old, edited or damaged file can
//! only lose its own entries, never break the start of the program.
use crate::app::{RowOrder, SortColumn, ViewMode};
use crate::filter::FilterDraft;
use crate::lang::Lang;
use serde_json::{Value, json};
use std::{
    io,
    path::{Path, PathBuf},
};

pub const APP_NAME: &str = "DiskAcre";
/// Settings folder of the versions from before the program got its name.
const OLD_FOLDER: &str = "AnalizatorDysku";
pub const HISTORY_LIMIT: usize = 200;
const FAVORITES_LIMIT: usize = 64;
const FILTERS_LIMIT: usize = 32;

/// Optional list columns. Name and size are always visible.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Columns {
    pub kind: bool,
    pub files: bool,
    pub share: bool,
    pub allocated: bool,
    pub modified: bool,
}

impl Default for Columns {
    fn default() -> Self {
        Self {
            kind: true,
            files: true,
            share: true,
            allocated: false,
            modified: true,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct SavedFilter {
    pub label: String,
    pub draft: FilterDraft,
}

/// Totals of one finished scan.
#[derive(Clone, Debug, PartialEq)]
pub struct ScanRecord {
    pub path: String,
    pub when: u32,
    pub files: u64,
    pub directories: u64,
    pub bytes: u64,
    pub elapsed_ms: f64,
    pub mft: bool,
    pub partial: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Settings {
    /// Nothing means the language of Windows.
    pub language: Option<Lang>,
    pub window: Option<[f32; 4]>,
    pub maximized: bool,
    pub tree_open: bool,
    pub details_open: bool,
    pub legend_open: bool,
    pub tree_width: f32,
    pub details_width: f32,
    /// Part of the split view taken by the list.
    pub list_share: f32,
    pub view: ViewMode,
    pub levels: u8,
    pub by_allocation: bool,
    pub tile_counts: bool,
    pub order: RowOrder,
    pub columns: Columns,
    pub colors: [Option<u32>; 9],
    pub favorites: Vec<String>,
    pub filters: Vec<SavedFilter>,
    pub history: Vec<ScanRecord>,
}

/// Levels of folders drawn on the map at first.
const DEFAULT_LEVELS: u8 = 5;
pub const TREE_WIDTH: (f32, f32) = (160., 620.);
pub const DETAILS_WIDTH: (f32, f32) = (220., 560.);
pub const LIST_SHARE: (f32, f32) = (0.15, 0.85);

impl Default for Settings {
    fn default() -> Self {
        Self {
            language: None,
            window: None,
            maximized: false,
            tree_open: true,
            details_open: false,
            legend_open: true,
            tree_width: 260.,
            details_width: 296.,
            list_share: 0.36,
            view: ViewMode::Split,
            levels: DEFAULT_LEVELS,
            by_allocation: false,
            tile_counts: false,
            order: RowOrder::default(),
            columns: Columns::default(),
            colors: [None; 9],
            favorites: Vec::new(),
            filters: Vec::new(),
            history: Vec::new(),
        }
    }
}

const VIEWS: [(ViewMode, &str); 3] = [
    (ViewMode::List, "list"),
    (ViewMode::Map, "map"),
    (ViewMode::Split, "split"),
];
const SORTS: [(SortColumn, &str); 5] = [
    (SortColumn::Size, "size"),
    (SortColumn::Name, "name"),
    (SortColumn::Files, "files"),
    (SortColumn::Allocated, "allocated"),
    (SortColumn::Modified, "modified"),
];

fn named<T: Copy>(table: &[(T, &str)], value: &Value) -> Option<T> {
    let name = value.as_str()?;
    table.iter().find(|(_, n)| *n == name).map(|(v, _)| *v)
}

fn name_of<T: PartialEq>(table: &[(T, &'static str)], value: &T) -> &'static str {
    table.iter().find(|(v, _)| v == value).map_or("", |v| v.1)
}

fn float(value: &Value, range: (f32, f32), fallback: f32) -> f32 {
    value
        .as_f64()
        .map(|v| v as f32)
        .filter(|v| v.is_finite())
        .map_or(fallback, |v| v.clamp(range.0, range.1))
}

impl Settings {
    /// `%APPDATA%\DiskAcre`, or the folder named in `DISK_SETTINGS_DIR`. The
    /// settings of older versions move there on the first start.
    pub fn open_directory() -> Option<PathBuf> {
        if let Some(dir) = std::env::var_os("DISK_SETTINGS_DIR").filter(|d| !d.is_empty()) {
            return Some(PathBuf::from(dir));
        }
        let base = std::env::var_os("APPDATA").filter(|d| !d.is_empty())?;
        Some(Self::take_over(Path::new(&base)))
    }

    /// Renames the old folder, unless the new one already exists. When Windows
    /// refuses, the old folder stays in use, so nothing gets lost.
    fn take_over(base: &Path) -> PathBuf {
        let (new, old) = (base.join(APP_NAME), base.join(OLD_FOLDER));
        if !new.exists() && old.is_dir() && std::fs::rename(&old, &new).is_err() && !new.exists() {
            return old;
        }
        new
    }

    pub fn load(directory: &Path) -> Self {
        let path = directory.join("settings.json");
        let Ok(text) = std::fs::read_to_string(&path) else {
            return Self::default();
        };
        match serde_json::from_str::<Value>(&text) {
            Ok(value) => Self::from_json(&value),
            Err(_) => {
                // Keep the damaged file for the user instead of overwriting it.
                let _ = std::fs::rename(&path, directory.join("settings.damaged.json"));
                Self::default()
            }
        }
    }

    pub fn save(&self, directory: &Path) -> io::Result<()> {
        std::fs::create_dir_all(directory)?;
        write_atomic(
            &directory.join("settings.json"),
            serde_json::to_string_pretty(&self.to_json())?.as_bytes(),
        )
    }

    pub fn toggle_favorite(&mut self, path: &str) -> bool {
        if let Some(i) = self
            .favorites
            .iter()
            .position(|f| f.eq_ignore_ascii_case(path))
        {
            self.favorites.remove(i);
            return false;
        }
        if self.favorites.len() == FAVORITES_LIMIT {
            self.favorites.remove(0);
        }
        self.favorites.push(path.to_owned());
        true
    }

    pub fn is_favorite(&self, path: &str) -> bool {
        self.favorites.iter().any(|f| f.eq_ignore_ascii_case(path))
    }

    /// Stores the filter under a label made of its own fields.
    pub fn save_filter(&mut self, draft: &FilterDraft) -> bool {
        let age = crate::lang::inside_sentence(&age_label(draft.age));
        let age = if draft.age == 0 { String::new() } else { age };
        let label = [&draft.name, &draft.extension, &draft.min_bytes, &age]
            .into_iter()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(", ");
        if label.is_empty() || self.filters.iter().any(|f| f.draft == *draft) {
            return false;
        }
        if self.filters.len() == FILTERS_LIMIT {
            self.filters.remove(0);
        }
        self.filters.push(SavedFilter {
            label,
            draft: draft.clone(),
        });
        true
    }

    pub fn record(&mut self, record: ScanRecord) {
        self.history.push(record);
        let extra = self.history.len().saturating_sub(HISTORY_LIMIT);
        self.history.drain(..extra);
    }

    /// Change in size since the previous full scan of the same source.
    pub fn growth(&self, index: usize) -> Option<i128> {
        let now = self.history.get(index)?;
        let before = self.history[..index]
            .iter()
            .rev()
            .find(|r| r.path.eq_ignore_ascii_case(&now.path))?;
        (!now.partial && !before.partial).then(|| i128::from(now.bytes) - i128::from(before.bytes))
    }

    fn to_json(&self) -> Value {
        json!({
            "version": 2,
            "language": self.language.map(Lang::code),
            "window": self.window,
            "maximized": self.maximized,
            "panels": {
                "tree": self.tree_open,
                "details": self.details_open,
                "legend": self.legend_open,
                "tree_width": self.tree_width,
                "details_width": self.details_width,
                "list_share": self.list_share,
            },
            "view": name_of(&VIEWS, &self.view),
            "levels": self.levels,
            "by_allocation": self.by_allocation,
            "tile_counts": self.tile_counts,
            "sort": name_of(&SORTS, &self.order.column),
            "ascending": self.order.ascending,
            "columns": {
                "kind": self.columns.kind,
                "files": self.columns.files,
                "share": self.columns.share,
                "allocated": self.columns.allocated,
                "modified": self.columns.modified,
            },
            "colors": self.colors,
            "favorites": self.favorites,
            "filters": self.filters.iter().map(|f| json!({
                "label": f.label,
                "name": f.draft.name,
                "extension": f.draft.extension,
                "size": f.draft.min_bytes,
                "age": f.draft.age,
            })).collect::<Vec<_>>(),
            "history": self.history.iter().map(|r| json!({
                "path": r.path,
                "when": r.when,
                "files": r.files,
                "directories": r.directories,
                "bytes": r.bytes,
                "elapsed_ms": r.elapsed_ms,
                "mft": r.mft,
                "partial": r.partial,
            })).collect::<Vec<_>>(),
        })
    }

    fn from_json(v: &Value) -> Self {
        let d = Self::default();
        let flag = |v: &Value, fallback: bool| v.as_bool().unwrap_or(fallback);
        let text = |v: &Value| v.as_str().unwrap_or_default().to_owned();
        let list = |v: &Value| v.as_array().cloned().unwrap_or_default();
        let window = v["window"].as_array().and_then(|a| {
            let mut out = [0f32; 4];
            if a.len() != 4 {
                return None;
            }
            for (slot, value) in out.iter_mut().zip(a) {
                *slot = value.as_f64().filter(|v| v.abs() < 100_000.)? as f32;
            }
            (out[2] >= 400. && out[3] >= 300.).then_some(out)
        });
        let mut colors = [None; 9];
        for (slot, value) in colors.iter_mut().zip(list(&v["colors"])) {
            *slot = value.as_u64().filter(|&c| c <= 0xFF_FFFF).map(|c| c as u32);
        }
        let panels = &v["panels"];
        let columns = &v["columns"];
        let mut history: Vec<_> = list(&v["history"])
            .iter()
            .filter_map(|r| {
                Some(ScanRecord {
                    path: r["path"].as_str().filter(|p| !p.is_empty())?.to_owned(),
                    when: u32::try_from(r["when"].as_u64()?).ok()?,
                    files: r["files"].as_u64()?,
                    directories: r["directories"].as_u64()?,
                    bytes: r["bytes"].as_u64()?,
                    elapsed_ms: r["elapsed_ms"].as_f64()?,
                    mft: flag(&r["mft"], false),
                    partial: flag(&r["partial"], false),
                })
            })
            .collect();
        let extra = history.len().saturating_sub(HISTORY_LIMIT);
        history.drain(..extra);
        Self {
            language: v["language"].as_str().and_then(Lang::from_code),
            window,
            maximized: flag(&v["maximized"], d.maximized),
            tree_open: flag(&panels["tree"], d.tree_open),
            details_open: flag(&panels["details"], d.details_open),
            legend_open: flag(&panels["legend"], d.legend_open),
            tree_width: float(&panels["tree_width"], TREE_WIDTH, d.tree_width),
            details_width: float(&panels["details_width"], DETAILS_WIDTH, d.details_width),
            list_share: float(&panels["list_share"], LIST_SHARE, d.list_share),
            view: named(&VIEWS, &v["view"]).unwrap_or(d.view),
            levels: v["levels"]
                .as_u64()
                // The first version drew two levels, which left large maps empty.
                .filter(|&n| !(n == 2 && v["version"] == 1))
                .map_or(d.levels, |n| {
                    n.clamp(1, crate::app::MAX_MAP_LEVELS.into()) as u8
                }),
            by_allocation: flag(&v["by_allocation"], d.by_allocation),
            tile_counts: flag(&v["tile_counts"], d.tile_counts),
            order: RowOrder {
                column: named(&SORTS, &v["sort"]).unwrap_or_default(),
                ascending: flag(&v["ascending"], false),
            },
            columns: Columns {
                kind: flag(&columns["kind"], d.columns.kind),
                files: flag(&columns["files"], d.columns.files),
                share: flag(&columns["share"], d.columns.share),
                allocated: flag(&columns["allocated"], d.columns.allocated),
                modified: flag(&columns["modified"], d.columns.modified),
            },
            colors,
            favorites: list(&v["favorites"])
                .iter()
                .filter_map(|f| f.as_str().filter(|s| !s.is_empty()).map(str::to_owned))
                .take(FAVORITES_LIMIT)
                .collect(),
            filters: list(&v["filters"])
                .iter()
                .map(|f| SavedFilter {
                    label: text(&f["label"]),
                    draft: FilterDraft {
                        name: text(&f["name"]),
                        extension: text(&f["extension"]),
                        min_bytes: text(&f["size"]),
                        age: f["age"]
                            .as_i64()
                            .map_or(0, |n| n.clamp(-36_500, 36_500) as i32),
                    },
                })
                .filter(|f| !f.label.is_empty())
                .take(FILTERS_LIMIT)
                .collect(),
            history,
        }
    }
}

/// Choices of the date filter in days, see [`crate::filter::Filter::age`].
pub const AGES: [(i32, &str); 10] = [
    (0, "Any date"),
    (1, "Last day"),
    (7, "Last 7 days"),
    (30, "Last 30 days"),
    (365, "Last year"),
    (-90, "Older than 3 months"),
    (-182, "Older than half a year"),
    (-365, "Older than a year"),
    (-730, "Older than 2 years"),
    (-1826, "Older than 5 years"),
];

pub fn age_label(days: i32) -> String {
    match AGES.iter().find(|(d, _)| *d == days) {
        Some((_, label)) => crate::lang::get(label).to_owned(),
        None if days > 0 => tr!("Last {0} days", days),
        None => tr!("Older than {0} days", days.unsigned_abs()),
    }
}

/// Replaces `path` only after the new contents reached the disk.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    use std::io::Write;
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".{}.tmp", std::process::id()));
    let temporary = path.with_file_name(name);
    let result = std::fs::File::create(&temporary)
        .and_then(|mut file| {
            file.write_all(bytes)?;
            file.sync_all()
        })
        .and_then(|()| std::fs::rename(&temporary, path));
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    result
}

pub fn unix_now() -> u32 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs().min(u64::from(u32::MAX)) as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folder(label: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "disk-settings-{}-{label}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&path);
        path
    }

    fn record(path: &str, bytes: u64, partial: bool) -> ScanRecord {
        ScanRecord {
            path: path.into(),
            when: 5,
            files: 1,
            directories: 2,
            bytes,
            elapsed_ms: 3.5,
            mft: false,
            partial,
        }
    }

    #[test]
    fn round_trip_keeps_every_field() {
        let dir = folder("round");
        let mut s = Settings {
            window: Some([10., 20., 1300., 800.]),
            maximized: true,
            tree_open: false,
            details_open: true,
            legend_open: false,
            tree_width: 333.,
            details_width: 400.,
            list_share: 0.5,
            view: ViewMode::Map,
            levels: 4,
            by_allocation: true,
            tile_counts: true,
            order: RowOrder {
                column: SortColumn::Modified,
                ascending: true,
            },
            columns: Columns {
                kind: false,
                files: false,
                share: false,
                allocated: true,
                modified: false,
            },
            ..Settings::default()
        };
        s.language = Some(Lang::Russian);
        s.colors[3] = Some(0x12_34_56);
        assert!(s.toggle_favorite("D:\\Żółw"));
        assert!(s.save_filter(&FilterDraft {
            name: "*.tmp".into(),
            extension: String::new(),
            min_bytes: "1 MiB".into(),
            age: -365,
        }));
        s.record(record("D:\\", u64::MAX, false));
        s.save(&dir).unwrap();
        assert_eq!(Settings::load(&dir), s);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn an_unknown_language_follows_windows() {
        let language =
            |text: &str| Settings::from_json(&serde_json::from_str(text).unwrap()).language;
        assert_eq!(language(r#"{"language":"de"}"#), Some(Lang::German));
        assert_eq!(language(r#"{"language":"zh-CN"}"#), Some(Lang::Chinese));
        assert_eq!(language(r#"{"language":"xx"}"#), None);
        assert_eq!(language(r#"{"language":null}"#), None);
        assert_eq!(language("{}"), None);
    }

    #[test]
    fn settings_of_older_versions_move_to_the_new_folder_once() {
        let base = folder("move");
        let (new, old) = (base.join(APP_NAME), base.join(OLD_FOLDER));
        std::fs::create_dir_all(&base).unwrap();
        assert_eq!(Settings::take_over(&base), new);
        assert!(!new.exists());

        let mut saved = Settings::default();
        saved.toggle_favorite("C:\\A");
        saved.save(&old).unwrap();
        std::fs::write(old.join("other.txt"), "x").unwrap();
        assert_eq!(Settings::take_over(&base), new);
        assert_eq!(Settings::load(&new), saved);
        assert!(new.join("other.txt").exists() && !old.exists());

        // An old copy started later must not replace the newer settings.
        Settings::default().save(&old).unwrap();
        assert_eq!(Settings::take_over(&base), new);
        assert_eq!(Settings::load(&new), saved);
        assert!(old.exists());
        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn a_folder_that_cannot_move_stays_in_use() {
        let base = folder("locked");
        let old = base.join(OLD_FOLDER);
        Settings::default().save(&old).unwrap();
        let open = std::fs::File::open(old.join("settings.json")).unwrap();
        assert_eq!(Settings::take_over(&base), old);
        drop(open);
        assert_eq!(Settings::take_over(&base), base.join(APP_NAME));
        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn only_the_old_default_of_map_levels_is_replaced() {
        let levels = |text: &str| Settings::from_json(&serde_json::from_str(text).unwrap()).levels;
        assert_eq!(levels(r#"{"version":1,"levels":2}"#), DEFAULT_LEVELS);
        assert_eq!(levels(r#"{"version":1,"levels":3}"#), 3);
        assert_eq!(levels(r#"{"version":2,"levels":2}"#), 2);
    }

    #[test]
    fn damaged_or_hostile_files_fall_back_to_safe_values() {
        let dir = folder("bad");
        assert_eq!(Settings::load(&dir), Settings::default());
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("settings.json"), "{ nope").unwrap();
        assert_eq!(Settings::load(&dir), Settings::default());
        assert!(dir.join("settings.damaged.json").exists());
        std::fs::write(
            dir.join("settings.json"),
            r#"{"window":[0,0,1,1],"levels":99,"view":"cube","favorites":[1,"","C:\\"],
            "colors":[99999999,5],"history":[{"path":"C:\\"}],
            "panels":{"tree_width":-4,"list_share":9,"details_width":"x"}}"#,
        )
        .unwrap();
        let s = Settings::load(&dir);
        assert_eq!((s.window, s.levels, s.view), (None, 8, ViewMode::Split));
        assert_eq!((s.tree_width, s.list_share), (TREE_WIDTH.0, LIST_SHARE.1));
        assert_eq!(s.details_width, Settings::default().details_width);
        assert_eq!(s.favorites, ["C:\\"]);
        assert_eq!(&s.colors[..2], [None, Some(5)]);
        assert!(s.history.is_empty());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn history_is_bounded_and_growth_skips_partial_scans() {
        let mut s = Settings::default();
        for i in 0..HISTORY_LIMIT + 3 {
            s.record(record("D:\\", i as u64 * 10, false));
        }
        assert_eq!(s.history.len(), HISTORY_LIMIT);
        assert_eq!(s.growth(0), None);
        assert_eq!(s.growth(5), Some(10));
        s.record(record("d:\\", 1, true));
        assert_eq!(s.growth(HISTORY_LIMIT - 1), None);
        assert!(s.toggle_favorite("C:\\A") && s.is_favorite("c:\\a"));
        assert!(!s.toggle_favorite("c:\\A") && s.favorites.is_empty());
        let draft = FilterDraft {
            name: "x".into(),
            ..FilterDraft::default()
        };
        assert!(s.save_filter(&draft) && !s.save_filter(&draft));
        assert!(!s.save_filter(&FilterDraft::default()));
    }
}
