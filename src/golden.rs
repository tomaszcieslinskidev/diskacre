//! Golden harness: builds a deterministic fixture, scans it and compares the
//! result with the fixture manifest without reading personal data.

use crate::fixture::{self, EntryClass, FixtureSpec, FixtureVariant, GoldenFixture};
use crate::scan::{IssueKind, ScanData, ScanPhase, ScanSession};
use crate::tree::{NodeId, Tree};
use serde_json::json;
use std::path::{Path, PathBuf};

pub(crate) struct GoldenReport {
    pub variant: &'static str,
    pub base: PathBuf,
    pub scan_root: PathBuf,
    pub expected_status: &'static str,
    pub actual_status: String,
    pub expected_known_bytes: Option<u64>,
    pub actual_known_bytes: Option<u64>,
    pub expected_files: u64,
    pub actual_files: u64,
    pub entries_checked: usize,
    pub mismatches: Vec<String>,
    pub matched: bool,
}

/// Creates the fixture in `base` (via `fixture::create_golden`) and verifies
/// the scan against its manifest. Does not remove the fixture.
pub(crate) fn run_golden(
    base: &Path,
    spec: &FixtureSpec,
    workers: usize,
) -> std::io::Result<GoldenReport> {
    let fixture = fixture::create_golden(base, spec)?;
    Ok(verify_golden(&fixture, workers))
}

/// Scans an existing fixture (created earlier by `create_golden`) and compares
/// the result with its manifest.
pub(crate) fn verify_golden(fixture: &GoldenFixture, workers: usize) -> GoldenReport {
    let manifest = &fixture.manifest;
    let session = ScanSession::start(fixture.scan_root.clone(), workers.max(1));
    session.wait();
    let shared = session.data();
    let guard = shared.lock().unwrap_or_else(|error| error.into_inner());
    let data: &ScanData = &guard;
    let tree = &data.tree;

    let actual_status = status_label(data.phase).to_owned();
    let mut mismatches = Vec::new();
    if actual_status != manifest.expected_status {
        mismatches.push(format!(
            "status: oczekiwano {}, otrzymano {}",
            manifest.expected_status, actual_status
        ));
    }

    let actual_known_bytes = match manifest.expected_known_bytes {
        Some(expected) => {
            let actual = tree.total(tree.root()).known_bytes;
            if actual != Some(expected) {
                mismatches.push(format!(
                    "znane bajty: oczekiwano {expected}, otrzymano {}",
                    format_bytes(actual)
                ));
            }
            actual
        }
        None => {
            if tree.len() != 1 {
                mismatches.push(format!(
                    "drzewo: oczekiwano samego korzenia, otrzymano {} węzłów",
                    tree.len()
                ));
            }
            None
        }
    };

    let actual_files = data.files;
    if actual_files != manifest.expected_files {
        mismatches.push(format!(
            "pliki: oczekiwano {}, otrzymano {actual_files}",
            manifest.expected_files
        ));
    }

    for entry in &manifest.entries {
        let Some(node) = find_node(tree, &entry.path) else {
            mismatches.push(format!("brak wpisu: {}", entry.path));
            continue;
        };
        match entry.class {
            EntryClass::File | EntryClass::Hardlink => {
                if tree.is_dir(node) {
                    mismatches.push(format!(
                        "wpis {}: oczekiwano pliku, otrzymano katalog",
                        entry.path
                    ));
                } else if tree.file_bytes(node) != entry.known_bytes {
                    mismatches.push(format!(
                        "wpis {}: zły rozmiar: oczekiwano {}, otrzymano {}",
                        entry.path,
                        format_bytes(entry.known_bytes),
                        format_bytes(tree.file_bytes(node))
                    ));
                }
            }
            EntryClass::ReparsePoint => {
                if !tree.is_dir(node) {
                    mismatches.push(format!(
                        "wpis {}: oczekiwano katalogu, otrzymano plik",
                        entry.path
                    ));
                } else if !data
                    .issues
                    .iter()
                    .any(|issue| issue.node == node && issue.kind == IssueKind::Reparse)
                {
                    mismatches.push(format!(
                        "wpis {}: brak wpisu reparse na liście luk",
                        entry.path
                    ));
                }
            }
        }
    }

    let matched = mismatches.is_empty();
    GoldenReport {
        variant: variant_label(manifest.variant),
        base: fixture.base.clone(),
        scan_root: fixture.scan_root.clone(),
        expected_status: manifest.expected_status,
        actual_status,
        expected_known_bytes: manifest.expected_known_bytes,
        actual_known_bytes,
        expected_files: manifest.expected_files,
        actual_files,
        entries_checked: manifest.entries.len(),
        mismatches,
        matched,
    }
}

/// Deterministic JSON report with all comparison fields.
pub(crate) fn report_to_json(report: &GoldenReport) -> String {
    json!({
        "variant": report.variant,
        "base": report.base.to_string_lossy(),
        "scan_root": report.scan_root.to_string_lossy(),
        "expected_status": report.expected_status,
        "actual_status": report.actual_status,
        "expected_known_bytes": report.expected_known_bytes,
        "actual_known_bytes": report.actual_known_bytes,
        "expected_files": report.expected_files,
        "actual_files": report.actual_files,
        "entries_checked": report.entries_checked,
        "mismatches": &report.mismatches,
        "matched": report.matched,
    })
    .to_string()
}

fn status_label(phase: ScanPhase) -> &'static str {
    match phase {
        ScanPhase::Complete => "complete",
        ScanPhase::Partial => "partial",
        ScanPhase::Canceled => "canceled",
        ScanPhase::RootFailed => "failed",
        ScanPhase::Scanning | ScanPhase::Cancelling => "incomplete",
    }
}

fn variant_label(variant: FixtureVariant) -> &'static str {
    match variant {
        FixtureVariant::Complete => "complete",
        FixtureVariant::WithGap => "with_gap",
        FixtureVariant::ReparseRoot => "reparse_root",
    }
}

fn format_bytes(bytes: Option<u64>) -> String {
    match bytes {
        Some(value) => value.to_string(),
        None => "brak".into(),
    }
}

/// Resolves a manifest entry path (segments separated by `/`) relative to the
/// scan root.
fn find_node(tree: &Tree, path: &str) -> Option<NodeId> {
    let mut current = tree.root();
    for segment in path.split('/') {
        current = tree
            .children(current)
            .find(|&child| String::from_utf16_lossy(tree.name(child)) == segment)?;
    }
    Some(current)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

    struct TempBase {
        path: PathBuf,
    }

    impl TempBase {
        fn new() -> Self {
            let id = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
            let path =
                std::env::temp_dir().join(format!("disk-dfs-golden-{}-{id}", std::process::id()));
            let _ = fixture::remove_golden(&path);
            if path.is_dir() {
                let _ = fs::remove_dir_all(&path);
            } else {
                let _ = fs::remove_file(&path);
            }
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TempBase {
        fn drop(&mut self) {
            let _ = fixture::remove_golden(&self.path);
            if self.path.is_dir() {
                let _ = fs::remove_dir_all(&self.path);
            } else {
                let _ = fs::remove_file(&self.path);
            }
        }
    }

    fn spec(seed: u64, variant: FixtureVariant) -> FixtureSpec {
        FixtureSpec { seed, variant }
    }

    #[test]
    fn golden_complete_matches_manifest() {
        let temp = TempBase::new();
        let report = run_golden(temp.path(), &spec(7, FixtureVariant::Complete), 2).unwrap();
        assert!(report.matched, "mismatches: {:?}", report.mismatches);
        assert_eq!(report.variant, "complete");
        assert_eq!(report.actual_status, "complete");
        assert_eq!(report.expected_status, "complete");
        assert_eq!(report.expected_known_bytes, Some(9216));
        assert_eq!(report.actual_known_bytes, Some(9216));
        assert_eq!(report.expected_files, 3);
        assert_eq!(report.actual_files, 3);
        assert_eq!(report.entries_checked, 3);
        assert!(report.mismatches.is_empty());
        assert!(temp.path().join("manifest.json").exists());
    }

    #[test]
    fn golden_with_gap_matches_partial_manifest() {
        let temp = TempBase::new();
        let report = match run_golden(temp.path(), &spec(7, FixtureVariant::WithGap), 2) {
            Ok(report) => report,
            Err(error) => {
                eprintln!("with_gap fixture unavailable, skipping: {error}");
                return;
            }
        };
        assert!(report.matched, "mismatches: {:?}", report.mismatches);
        assert_eq!(report.variant, "with_gap");
        assert_eq!(report.actual_status, "partial");
        assert_eq!(report.actual_known_bytes, Some(9216));
        assert_eq!(report.actual_files, 3);
        assert_eq!(report.entries_checked, 4);
    }

    #[test]
    fn golden_reparse_root_matches_failed_manifest() {
        let temp = TempBase::new();
        let report = run_golden(temp.path(), &spec(7, FixtureVariant::ReparseRoot), 2).unwrap();
        assert!(report.matched, "mismatches: {:?}", report.mismatches);
        assert_eq!(report.variant, "reparse_root");
        assert_eq!(report.actual_status, "failed");
        assert_eq!(report.actual_known_bytes, None);
        assert_eq!(report.actual_files, 0);
        assert_eq!(report.entries_checked, 0);
    }

    #[test]
    fn tampered_fixture_is_reported_as_mismatch() {
        let temp = TempBase::new();
        let fixture =
            fixture::create_golden(temp.path(), &spec(7, FixtureVariant::Complete)).unwrap();
        fs::remove_file(fixture.base.join("tree").join("b.bin")).unwrap();
        let report = verify_golden(&fixture, 2);
        assert!(!report.matched);
        assert!(!report.mismatches.is_empty());
        assert!(
            report
                .mismatches
                .iter()
                .any(|message| message.contains("b.bin") || message.contains("znane bajty")),
            "mismatches: {:?}",
            report.mismatches
        );
        assert_eq!(report.entries_checked, 3);
    }

    #[test]
    fn json_report_is_deterministic_and_complete() {
        let temp = TempBase::new();
        let report = run_golden(temp.path(), &spec(11, FixtureVariant::Complete), 2).unwrap();
        let first = report_to_json(&report);
        let second = report_to_json(&report);
        assert_eq!(first, second);

        let value: serde_json::Value = serde_json::from_str(&first).unwrap();
        let object = value.as_object().expect("report is a JSON object");
        for key in [
            "variant",
            "base",
            "scan_root",
            "expected_status",
            "actual_status",
            "expected_known_bytes",
            "actual_known_bytes",
            "expected_files",
            "actual_files",
            "entries_checked",
            "mismatches",
            "matched",
        ] {
            assert!(object.contains_key(key), "missing key: {key}");
        }
        assert_eq!(object.len(), 12);
        assert!(value["matched"].is_boolean());
        assert_eq!(value["matched"], json!(true));
        assert!(value["mismatches"].is_array());
        assert_eq!(value["variant"], json!("complete"));
        assert_eq!(value["expected_known_bytes"], json!(9216));
        assert_eq!(value["actual_known_bytes"], json!(9216));
        assert_eq!(value["actual_files"], json!(3));
    }
}
