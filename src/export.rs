//! Reports written to a file chosen by the user.
//!
//! Full listings are streamed: a block of rows is formatted under a short
//! lock and written without it. The target appears only after a complete
//! write, so a cancelled export never leaves a truncated file behind.
use crate::{
    analysis::{Report, Row},
    app::{format_bytes, format_count},
    metadata::stamp,
    scan::SharedData,
    tree::{NodeId, Tree},
};
use std::{
    fmt::Write as _,
    fs::File,
    io::{self, BufWriter, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
};

const CHUNK: usize = 2048;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    Csv,
    Json,
    Html,
}

impl Format {
    pub fn extension(self) -> &'static str {
        match self {
            Self::Csv => "csv",
            Self::Json => "json",
            Self::Html => "html",
        }
    }
}

/// Quotes a CSV field and disarms text a spreadsheet would run as a formula.
pub fn csv_field(out: &mut String, text: &str) {
    out.push('"');
    if text.trim_start().starts_with(['=', '+', '-', '@']) {
        out.push('\'');
    }
    for ch in text.chars() {
        if ch == '"' {
            out.push('"');
        }
        out.push(ch);
    }
    out.push('"');
}

fn json_text(out: &mut String, text: &str) {
    out.push_str(&serde_json::Value::from(text).to_string());
}

fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            _ => out.push(ch),
        }
    }
    out
}

/// A file that appears under its name only when it is complete.
pub(crate) struct Output {
    file: Option<BufWriter<File>>,
    part: PathBuf,
}

impl Output {
    pub(crate) fn create(target: &Path) -> io::Result<Self> {
        let mut name = target.file_name().unwrap_or_default().to_os_string();
        name.push(format!(".{}.part", std::process::id()));
        let part = target.with_file_name(name);
        let file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&part)?;
        Ok(Self {
            file: Some(BufWriter::with_capacity(1 << 20, file)),
            part,
        })
    }
    fn write(&mut self, text: &str) -> io::Result<()> {
        self.write_bytes(text.as_bytes())
    }
    pub(crate) fn write_bytes(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.file.as_mut().unwrap().write_all(bytes)
    }
    pub(crate) fn finish(mut self, target: &Path) -> io::Result<()> {
        let file = self.file.take().unwrap().into_inner()?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&self.part, target)
    }
}

impl Drop for Output {
    fn drop(&mut self) {
        // After a successful rename there is nothing left to remove.
        drop(self.file.take());
        let _ = std::fs::remove_file(&self.part);
    }
}

fn entry(out: &mut String, format: Format, tree: &Tree, id: NodeId, folder: &str, first: bool) {
    let name = String::from_utf16_lossy(tree.name(id));
    let separator = if folder.is_empty() || folder.ends_with('\\') {
        ""
    } else {
        "\\"
    };
    let path = format!("{folder}{separator}{name}");
    let stats = tree.dir_stats(id);
    let bytes = match stats {
        Some(_) => tree.total(id).known_bytes,
        None => tree.file_bytes(id),
    };
    let allocated = match stats {
        Some(s) => (s.unallocated == 0).then_some(s.allocated),
        None => tree.allocated(id),
    };
    let modified = stats
        .map_or_else(|| tree.modified(id), |s| Some(s.newest))
        .filter(|&t| t != 0);
    let (files, folders) = stats.map_or((1, 0), |s| (s.files, s.folders));
    let partial = tree.total(id).incomplete;
    if format == Format::Csv {
        let optional = |n: Option<u64>| n.map_or(String::new(), |n| n.to_string());
        csv_field(out, &path);
        let _ = write!(
            out,
            ";{};{};{};{files};{folders};{};0x{:X};{}\r\n",
            if stats.is_some() { "folder" } else { "plik" },
            optional(bytes),
            optional(allocated),
            modified.map_or(String::new(), stamp),
            tree.attributes(id),
            if partial { "tak" } else { "nie" },
        );
        return;
    }
    let optional = |n: Option<u64>| n.map_or("null".into(), |n| n.to_string());
    out.push_str(if first {
        "\n{\"path\":"
    } else {
        ",\n{\"path\":"
    });
    json_text(out, &path);
    let _ = write!(
        out,
        ",\"directory\":{},\"bytes\":{},\"allocated\":{},\"files\":{files},\"folders\":{folders},\"modified_unix\":{},\"attributes\":{},\"partial\":{partial}}}",
        stats.is_some(),
        optional(bytes),
        optional(allocated),
        optional(modified.map(u64::from)),
        tree.attributes(id),
    );
}

/// Writes every entry below `root` as CSV or JSON.
pub fn listing(
    shared: &SharedData,
    base: &Path,
    root: NodeId,
    format: Format,
    target: &Path,
    done: &AtomicU64,
    cancel: &AtomicBool,
) -> io::Result<()> {
    let lock = || shared.read().unwrap_or_else(|e| e.into_inner());
    let gone = || io::Error::other("folder nie należy już do wyniku skanu");
    let mut out = Output::create(target)?;
    let mut folder = {
        let data = lock();
        if !data.tree.attached(root) {
            return Err(gone());
        }
        data.tree.path(root, base).display().to_string()
    };
    let mut text = String::with_capacity(CHUNK * 160);
    if format == Format::Csv {
        // The mark makes spreadsheets read Polish letters as UTF-8.
        text.push_str(
            "\u{feff}Ścieżka;Typ;Bajty;Na dysku;Pliki;Foldery;Zmodyfikowano;Atrybuty;Niepełne\r\n",
        );
    } else {
        text.push_str("{\"root\":");
        json_text(&mut text, &folder);
        text.push_str(",\"entries\":[");
    }
    let mut current = root;
    let mut owner = root;
    let mut first = true;
    let mut finished = false;
    while !finished {
        if cancel.load(Ordering::Relaxed) {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let mut count = 0;
        {
            let data = lock();
            let tree = &data.tree;
            if !tree.attached(current) {
                return Err(gone());
            }
            for _ in 0..CHUNK {
                let Some(id) = tree.next_in(root, current) else {
                    finished = true;
                    break;
                };
                current = id;
                let parent = tree.parent(id).ok_or_else(gone)?;
                if parent != owner {
                    owner = parent;
                    folder = tree.path(owner, base).display().to_string();
                }
                entry(&mut text, format, tree, id, &folder, first);
                first = false;
                count += 1;
            }
        }
        out.write(&text)?;
        text.clear();
        done.fetch_add(count, Ordering::Relaxed);
    }
    if format == Format::Json {
        out.write("\n]}\n")?;
    }
    out.finish(target)
}

fn table(out: &mut String, title: &str, first: &str, count: &str, rows: &[Row], total: u128) {
    let rows: Vec<_> = rows.iter().filter(|r| r.count > 0).take(50).collect();
    if rows.is_empty() {
        return;
    }
    let _ = write!(
        out,
        "<section><h2>{title}</h2><table><tr><th>{first}</th><th>{count}</th><th>Rozmiar</th><th>Na dysku</th><th>Udział</th></tr>"
    );
    for row in rows {
        let share = if total == 0 {
            0.
        } else {
            row.bytes as f64 * 100. / total as f64
        };
        let _ = write!(
            out,
            "<tr><td>{}</td><td>{}</td><td>{}{}</td><td>{}</td><td><i style=\"width:{:.1}%\"></i>{}%</td></tr>",
            escape(&row.label),
            format_count(row.count),
            if row.partial { "≥ " } else { "" },
            format_bytes(row.bytes),
            row.allocated.map_or("—".into(), format_bytes),
            share.min(100.),
            format!("{share:.1}").replace('.', ","),
        );
    }
    out.push_str("</table></section>");
}

/// A self-contained page with the summaries of one folder.
pub fn html(report: &Report, folder: &str, when: u32) -> String {
    let mut out = String::from(
        "<!doctype html><html lang=\"pl\"><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width\">",
    );
    let folder = escape(folder);
    let _ = write!(
        out,
        "<title>Zajętość dysku: {folder}</title><style>\
body{{font:14px/1.45 'Segoe UI',sans-serif;margin:24px auto;max-width:1100px;padding:0 16px;color:#1c2329;background:#fff}}\
h1{{font-size:20px;margin:0 0 4px;overflow-wrap:anywhere}}h2{{font-size:15px;margin:28px 0 6px}}p{{margin:0 0 4px;color:#4c5963}}\
table{{border-collapse:collapse;width:100%}}th,td{{padding:3px 8px;text-align:right;border-bottom:1px solid #dfe4e8;white-space:nowrap}}\
th{{font-weight:600;background:#f2f4f6}}td:first-child,th:first-child{{text-align:left;white-space:normal;overflow-wrap:anywhere}}\
td:last-child{{position:relative;min-width:110px}}i{{position:absolute;left:0;top:3px;bottom:3px;background:#b9d8f2;z-index:-1}}\
@media(prefers-color-scheme:dark){{body{{color:#edf1f5;background:#13171b}}p{{color:#b1bcc7}}th{{background:#262b31}}th,td{{border-color:#394550}}i{{background:#254967}}}}\
</style><h1>{folder}</h1><p>{} · {} plików · {} pustych folderów</p><p>Raport z {}{}</p>",
        format_bytes(report.bytes),
        format_count(report.files),
        format_count(report.empty),
        stamp(when),
        if report.partial {
            " · skan niepełny, sumy obejmują tylko odczytane dane"
        } else {
            ""
        },
    );
    for (page, title, first, count) in [
        (8, "Kategorie", "Kategoria", "Pliki"),
        (1, "Największe foldery", "Folder", "Pliki"),
        (0, "Największe pliki", "Plik", "Pliki"),
        (2, "Rozszerzenia", "Rozszerzenie", "Pliki"),
        (9, "Wiek plików", "Ostatnia zmiana", "Pliki"),
        (3, "Przedziały rozmiaru", "Rozmiar", "Pliki"),
        (10, "Do sprawdzenia", "Grupa", "Pliki"),
    ] {
        table(
            &mut out,
            title,
            first,
            count,
            &report.pages[page],
            report.bytes,
        );
    }
    out.push_str("</html>\n");
    out
}

/// Writes prepared text through the same temporary file as the listings.
pub fn text(target: &Path, contents: &str) -> io::Result<()> {
    let mut out = Output::create(target)?;
    out.write(contents)?;
    out.finish(target)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scan::ScanData;
    use crate::scan::{ScanId, ScanPhase};
    use crate::tree::{FileMeta, Space};

    fn units(text: &str) -> Vec<u16> {
        text.encode_utf16().collect()
    }

    fn sample() -> (SharedData, NodeId) {
        let mut data = ScanData::new(ScanId::next());
        let t = &mut data.tree;
        let root = t.root();
        let dir = t.add_dir(root, &units("=a;\"b\""));
        let meta = FileMeta {
            attributes: 0x20,
            modified: 1_700_000_000,
            space: Space::new(Some(4096)),
        };
        t.add_file_with(dir, &units("zażółć <x>.txt"), Some(12), meta);
        t.add_file(root, &units("unknown"), None);
        t.seal_dir(dir);
        t.seal_dir(root);
        t.finalize();
        data.phase = ScanPhase::Partial;
        (SharedData::new(data), root)
    }

    fn target(name: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!("disk-export-{}-{name}", std::process::id()));
        let _ = std::fs::remove_file(&path);
        path
    }

    #[test]
    fn listings_escape_names_and_replace_the_target() {
        let (data, root) = sample();
        let done = AtomicU64::new(0);
        let run = |format, target: &Path, stop: bool| {
            listing(
                &data,
                Path::new("D:\\"),
                root,
                format,
                target,
                &done,
                &AtomicBool::new(stop),
            )
        };
        let csv = target("a.csv");
        std::fs::write(&csv, "old").unwrap();
        run(Format::Csv, &csv, false).unwrap();
        let text = std::fs::read_to_string(&csv).unwrap();
        let lines: Vec<_> = text.lines().collect();
        assert_eq!(lines.len(), 4);
        assert!(lines[1].starts_with("\"D:\\=a;\"\"b\"\"\";folder;12;4096;1;0;"));
        assert!(lines[2].contains("zażółć <x>.txt\";plik;12;4096;1;0;20"));
        assert!(lines[3].starts_with("\"D:\\unknown\";plik;;;1;0;;0x0;tak"));
        assert_eq!(done.load(Ordering::Relaxed), 3);

        let json = target("a.json");
        run(Format::Json, &json, false).unwrap();
        let value: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&json).unwrap()).unwrap();
        assert_eq!(value["root"], "D:\\");
        assert_eq!(value["entries"][1]["bytes"], 12);
        assert_eq!(value["entries"][1]["modified_unix"], 1_700_000_000);
        assert_eq!(value["entries"][2]["bytes"], serde_json::Value::Null);

        // Cancelling keeps the earlier file and leaves no partial output.
        assert!(run(Format::Csv, &csv, true).is_err());
        assert_eq!(std::fs::read_to_string(&csv).unwrap(), text);
        let part = csv.with_file_name(format!(
            "{}.{}.part",
            csv.file_name().unwrap().to_str().unwrap(),
            std::process::id()
        ));
        assert!(!part.exists());
        std::fs::remove_file(csv).unwrap();
        std::fs::remove_file(json).unwrap();
    }

    #[test]
    fn html_report_is_escaped_and_complete() {
        let (data, root) = sample();
        let report = crate::analysis::collect(
            &data,
            Path::new("D:\\"),
            root,
            &AtomicBool::new(false),
            None,
        )
        .unwrap();
        let page = html(&report, "D:\\<script>", 1_700_000_000);
        assert!(!page.contains("<script>") && page.contains("&lt;script&gt;"));
        assert!(page.contains("zażółć &lt;x&gt;.txt") && page.contains("Wiek plików"));
        assert!(page.contains("skan niepełny") && page.ends_with("</html>\n"));
        let mut field = String::new();
        csv_field(&mut field, " =1+1");
        assert_eq!(field, "\"' =1+1\"");
    }
}
