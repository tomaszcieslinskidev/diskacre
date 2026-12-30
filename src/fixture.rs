use serde_json::{Value, json};
use std::fs;
use std::io;
use std::os::windows::fs::MetadataExt;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;

pub const GOLDEN_KNOWN_BYTES: u64 = 9 * 1024;

const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum FixtureVariant {
    /// Full golden: `tree/a.bin` 4096 B, `tree/a-link.bin` (hardlink to a.bin), `tree/b.bin` 1024 B.
    Complete,
    /// Golden with a gap: as above plus junction `tree/skipped` -> `outside/` (with `outside/secret.bin` 137 B).
    WithGap,
    /// `base/tree/inner.bin` 4096 B and junction `base/root-link` -> `base/tree`.
    /// The root to scan is `base/root-link` (a reparse point).
    ReparseRoot,
}

impl FixtureVariant {
    fn as_str(self) -> &'static str {
        match self {
            Self::Complete => "complete",
            Self::WithGap => "with_gap",
            Self::ReparseRoot => "reparse_root",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum EntryClass {
    File,
    Hardlink,
    ReparsePoint,
}

impl EntryClass {
    fn as_str(self) -> &'static str {
        match self {
            Self::File => "file",
            Self::Hardlink => "hardlink",
            Self::ReparsePoint => "reparse_point",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExpectedEntry {
    pub path: String,
    pub class: EntryClass,
    pub known_bytes: Option<u64>,
    pub case: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Manifest {
    pub seed: u64,
    pub variant: FixtureVariant,
    pub root: String,
    pub entries: Vec<ExpectedEntry>,
    pub expected_known_bytes: Option<u64>,
    pub expected_files: u64,
    pub expected_status: &'static str,
}

impl Manifest {
    pub fn to_json(&self) -> String {
        let entries: Vec<Value> = self
            .entries
            .iter()
            .map(|entry| {
                json!({
                    "path": entry.path.as_str(),
                    "class": entry.class.as_str(),
                    "known_bytes": entry.known_bytes,
                    "case": entry.case.as_str(),
                })
            })
            .collect();
        json!({
            "seed": self.seed,
            "variant": self.variant.as_str(),
            "root": self.root.as_str(),
            "entries": entries,
            "expected_known_bytes": self.expected_known_bytes,
            "expected_files": self.expected_files,
            "expected_status": self.expected_status,
        })
        .to_string()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FixtureSpec {
    pub seed: u64,
    pub variant: FixtureVariant,
}

pub struct GoldenFixture {
    pub base: PathBuf,
    pub scan_root: PathBuf,
    pub manifest: Manifest,
}

/// Creates the fixture in `base` (which must not exist or be empty; parents are created).
/// Also writes `manifest.json` in `base` (via `Manifest::to_json` plus a newline).
pub fn create_golden(base: &Path, spec: &FixtureSpec) -> io::Result<GoldenFixture> {
    let base = absolute_base(base)?;
    let existed = match fs::metadata(&base) {
        Ok(metadata) => {
            if !metadata.is_dir() {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "base path exists and is not a directory",
                ));
            }
            if fs::read_dir(&base)?.next().is_some() {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "base directory is not empty",
                ));
            }
            true
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            fs::create_dir_all(&base)?;
            false
        }
        Err(error) => return Err(error),
    };

    let outcome = populate(&base, spec).and_then(|()| {
        let manifest = manifest_for(spec);
        fs::write(
            base.join("manifest.json"),
            format!("{}\n", manifest.to_json()),
        )?;
        Ok(manifest)
    });
    let manifest = match outcome {
        Ok(manifest) => manifest,
        Err(error) => {
            let _ = remove_golden(&base);
            if existed {
                let _ = fs::create_dir_all(&base);
            }
            return Err(error);
        }
    };
    let scan_root = base.join(&manifest.root);
    Ok(GoldenFixture {
        base,
        scan_root,
        manifest,
    })
}

/// Removes the fixture safely: junctions first (without entering their targets), then the rest.
pub fn remove_golden(base: &Path) -> io::Result<()> {
    let junctions = [base.join("tree").join("skipped"), base.join("root-link")];
    for link in &junctions {
        match fs::remove_dir(link) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    match fs::remove_dir_all(base) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

fn absolute_base(base: &Path) -> io::Result<PathBuf> {
    if base.as_os_str().is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "base path is empty",
        ));
    }
    if base.is_absolute() {
        Ok(base.to_path_buf())
    } else {
        std::path::absolute(base)
    }
}

fn manifest_for(spec: &FixtureSpec) -> Manifest {
    if spec.variant == FixtureVariant::ReparseRoot {
        return Manifest {
            seed: spec.seed,
            variant: spec.variant,
            root: "root-link".into(),
            entries: Vec::new(),
            expected_known_bytes: None,
            expected_files: 0,
            expected_status: "failed",
        };
    }
    let mut entries = vec![
        ExpectedEntry {
            path: "a.bin".into(),
            class: EntryClass::File,
            known_bytes: Some(4096),
            case: "file-4k".into(),
        },
        ExpectedEntry {
            path: "a-link.bin".into(),
            class: EntryClass::Hardlink,
            known_bytes: Some(4096),
            case: "hardlink".into(),
        },
        ExpectedEntry {
            path: "b.bin".into(),
            class: EntryClass::File,
            known_bytes: Some(1024),
            case: "file-1k".into(),
        },
    ];
    let expected_status = if spec.variant == FixtureVariant::WithGap {
        entries.push(ExpectedEntry {
            path: "skipped".into(),
            class: EntryClass::ReparsePoint,
            known_bytes: None,
            case: "reparse-skipped".into(),
        });
        "partial"
    } else {
        "complete"
    };
    Manifest {
        seed: spec.seed,
        variant: spec.variant,
        root: "tree".into(),
        entries,
        expected_known_bytes: Some(GOLDEN_KNOWN_BYTES),
        expected_files: 3,
        expected_status,
    }
}

fn populate(base: &Path, spec: &FixtureSpec) -> io::Result<()> {
    let tree = base.join("tree");
    match spec.variant {
        FixtureVariant::Complete => {
            fs::create_dir_all(&tree)?;
            write_common_tree(&tree, spec.seed)?;
        }
        FixtureVariant::WithGap => {
            fs::create_dir_all(&tree)?;
            write_common_tree(&tree, spec.seed)?;
            let outside = base.join("outside");
            fs::create_dir_all(&outside)?;
            write_generated(&outside.join("secret.bin"), spec.seed, 137)?;
            create_junction(&tree.join("skipped"), &outside)?;
        }
        FixtureVariant::ReparseRoot => {
            fs::create_dir_all(&tree)?;
            write_generated(&tree.join("inner.bin"), spec.seed, 4096)?;
            create_junction(&base.join("root-link"), &tree)?;
        }
    }
    Ok(())
}

fn write_common_tree(tree: &Path, seed: u64) -> io::Result<()> {
    write_generated(&tree.join("a.bin"), seed, 4096)?;
    fs::hard_link(tree.join("a.bin"), tree.join("a-link.bin"))?;
    write_generated(&tree.join("b.bin"), seed, 1024)
}

fn write_generated(path: &Path, seed: u64, len: usize) -> io::Result<()> {
    let mut state = seed;
    let mut content = Vec::with_capacity(len);
    for _ in 0..len {
        state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        content.push((state >> 33) as u8);
    }
    fs::write(path, content)
}

fn create_junction(link: &Path, target: &Path) -> io::Result<()> {
    let link_text = command_path(link)?;
    let target_text = command_path(target)?;
    let command = format!("mklink /J \"{link_text}\" \"{target_text}\"");
    let output = Command::new("cmd.exe")
        .arg("/C")
        .raw_arg(&command)
        .output()?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(io::Error::other(format!(
            "mklink /J failed with status {}: {}",
            output.status,
            stderr.trim()
        )));
    }
    let attributes = fs::symlink_metadata(link)?.file_attributes();
    if attributes & FILE_ATTRIBUTE_REPARSE_POINT == 0 {
        return Err(io::Error::other(format!(
            "created link is not a reparse point: {}",
            link.display()
        )));
    }
    Ok(())
}

fn command_path(path: &Path) -> io::Result<String> {
    let text = path.to_str().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "fixture path is not valid UTF-8",
        )
    })?;
    if text.contains('"') || text.contains('\n') || text.contains('\r') || text.contains('\0') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "fixture path contains an unsupported character",
        ));
    }
    Ok(text.to_owned())
}

const SCALE_FILES_PER_DIR: u64 = 256;
const SCALE_DIRS_PER_PARENT: u64 = 256;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScaleSpec {
    pub seed: u64,
    pub entries: u64,
}

pub struct ScaleFixture {
    pub root: PathBuf,
    pub entries: u64,
    pub files: u64,
    pub directories: u64,
    pub known_bytes: u64,
}

/// Creates a deterministic fixture of `spec.entries` files under `base/tree`
/// (`base` must not exist or be empty). Also writes `scale-manifest.json` in
/// `base` (outside the scanned tree). Returns the root to scan (`base/tree`).
pub fn create_scale(base: &Path, spec: &ScaleSpec) -> io::Result<ScaleFixture> {
    let base = absolute_base(base)?;
    let existed = match fs::metadata(&base) {
        Ok(metadata) => {
            if !metadata.is_dir() {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "base path exists and is not a directory",
                ));
            }
            if fs::read_dir(&base)?.next().is_some() {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "base directory is not empty",
                ));
            }
            true
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            fs::create_dir_all(&base)?;
            false
        }
        Err(error) => return Err(error),
    };

    let result = populate_scale(&base, spec).and_then(|(files, directories, known_bytes)| {
        let manifest = scale_manifest_json(spec, files, directories, known_bytes);
        fs::write(base.join("scale-manifest.json"), manifest)?;
        Ok(ScaleFixture {
            root: base.join("tree"),
            entries: spec.entries,
            files,
            directories,
            known_bytes,
        })
    });
    match result {
        Ok(fixture) => Ok(fixture),
        Err(error) => {
            let _ = remove_scale(&base);
            if existed {
                let _ = fs::create_dir_all(&base);
            }
            Err(error)
        }
    }
}

/// Removes a scale fixture; a missing directory is not an error.
pub fn remove_scale(base: &Path) -> io::Result<()> {
    match fs::remove_dir_all(base) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

fn populate_scale(base: &Path, spec: &ScaleSpec) -> io::Result<(u64, u64, u64)> {
    let root = base.join("tree");
    fs::create_dir(&root)?;
    let leaf_count = spec.entries.div_ceil(SCALE_FILES_PER_DIR);
    let mid_count = leaf_count.div_ceil(SCALE_DIRS_PER_PARENT);
    let mut directories = 1_u64; // tree root
    let mut known_bytes = 0_u64;
    let mut created = 0_u64;
    for mid in 0..mid_count {
        let mid_dir = root.join(format!("d{mid:03}"));
        fs::create_dir(&mid_dir)?;
        directories += 1;
        let leaves_in_mid = (leaf_count - mid * SCALE_DIRS_PER_PARENT).min(SCALE_DIRS_PER_PARENT);
        for leaf in 0..leaves_in_mid {
            let leaf_dir = mid_dir.join(format!("d{leaf:03}"));
            fs::create_dir(&leaf_dir)?;
            directories += 1;
            let files_in_leaf = (spec.entries - created).min(SCALE_FILES_PER_DIR);
            for file in 0..files_in_leaf {
                let size = scale_file_size(spec.seed, created);
                fs::write(leaf_dir.join(format!("f{file:04}.bin")), vec![0_u8; size])?;
                known_bytes += size as u64;
                created += 1;
            }
        }
    }
    Ok((created, directories, known_bytes))
}

fn scale_file_size(seed: u64, index: u64) -> usize {
    let mut state = seed ^ index.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    state = (state ^ (state >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    state = (state ^ (state >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    state ^= state >> 31;
    (state & 0xff) as usize
}

fn scale_manifest_json(spec: &ScaleSpec, files: u64, directories: u64, known_bytes: u64) -> String {
    format!(
        "{}\n",
        json!({
            "seed": spec.seed,
            "entries": spec.entries,
            "files": files,
            "directories": directories,
            "known_bytes": known_bytes,
        })
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

    struct TempBase {
        path: PathBuf,
    }

    impl TempBase {
        fn new() -> Self {
            let id = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
            let path =
                std::env::temp_dir().join(format!("diskacre-fixture-{}-{id}", std::process::id()));
            let _ = remove_golden(&path);
            let _ = fs::remove_dir_all(&path);
            let _ = fs::remove_file(&path);
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TempBase {
        fn drop(&mut self) {
            let _ = remove_golden(&self.path);
            if self.path.is_dir() {
                let _ = fs::remove_dir_all(&self.path);
            } else {
                let _ = fs::remove_file(&self.path);
            }
        }
    }

    fn complete_spec(seed: u64) -> FixtureSpec {
        FixtureSpec {
            seed,
            variant: FixtureVariant::Complete,
        }
    }

    #[test]
    fn complete_golden_has_expected_files_and_manifest() {
        let temp = TempBase::new();
        let base = temp.path();
        let fixture = create_golden(base, &complete_spec(7)).unwrap();
        let tree = base.join("tree");
        assert_eq!(fs::metadata(tree.join("a.bin")).unwrap().len(), 4096);
        assert_eq!(fs::metadata(tree.join("b.bin")).unwrap().len(), 1024);
        assert_eq!(fs::metadata(tree.join("a-link.bin")).unwrap().len(), 4096);
        assert_eq!(fixture.manifest.expected_known_bytes, Some(9216));
        assert_eq!(fixture.manifest.expected_files, 3);
        assert_eq!(fixture.manifest.expected_status, "complete");
        assert_eq!(fixture.scan_root, base.join("tree"));
        assert_eq!(fixture.manifest.entries.len(), 3);
        assert_eq!(fixture.manifest.entries[1].class, EntryClass::Hardlink);

        let manifest_path = base.join("manifest.json");
        assert!(manifest_path.exists());
        let text = fs::read_to_string(&manifest_path).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(parsed["seed"], json!(7));
        assert_eq!(parsed["expected_status"], json!("complete"));
        assert_eq!(parsed["expected_known_bytes"], json!(9216));
    }

    #[test]
    fn same_seed_same_manifest() {
        let first_temp = TempBase::new();
        let second_temp = TempBase::new();
        let spec = FixtureSpec {
            seed: 42,
            variant: FixtureVariant::Complete,
        };
        let first = create_golden(first_temp.path(), &spec).unwrap();
        let second = create_golden(second_temp.path(), &spec).unwrap();
        assert_eq!(first.manifest, second.manifest);
        let first_json = first.manifest.to_json();
        assert_eq!(first_json, second.manifest.to_json());
        assert_eq!(first_json, first.manifest.to_json());
        assert_eq!(
            fs::read(first.base.join("tree").join("a.bin")).unwrap(),
            fs::read(second.base.join("tree").join("a.bin")).unwrap()
        );
    }

    #[test]
    fn with_gap_has_junction_and_partial_manifest() {
        let temp = TempBase::new();
        let base = temp.path();
        let fixture = create_golden(
            base,
            &FixtureSpec {
                seed: 9,
                variant: FixtureVariant::WithGap,
            },
        )
        .unwrap();
        let link = base.join("tree").join("skipped");
        let attributes = fs::symlink_metadata(&link).unwrap().file_attributes();
        assert_ne!(attributes & FILE_ATTRIBUTE_REPARSE_POINT, 0);
        assert_eq!(
            fs::metadata(base.join("outside").join("secret.bin"))
                .unwrap()
                .len(),
            137
        );
        assert_eq!(fixture.manifest.expected_known_bytes, Some(9216));
        assert_eq!(fixture.manifest.expected_status, "partial");
        let skipped: Vec<_> = fixture
            .manifest
            .entries
            .iter()
            .filter(|entry| entry.path == "skipped")
            .collect();
        assert_eq!(skipped.len(), 1);
        assert_eq!(skipped[0].class, EntryClass::ReparsePoint);
        assert_eq!(skipped[0].known_bytes, None);

        remove_golden(&fixture.base).unwrap();
        assert!(!base.exists());
        assert!(!base.join("outside").exists());
    }

    #[test]
    fn reparse_root_manifest() {
        let temp = TempBase::new();
        let base = temp.path();
        let fixture = create_golden(
            base,
            &FixtureSpec {
                seed: 11,
                variant: FixtureVariant::ReparseRoot,
            },
        )
        .unwrap();
        let link = base.join("root-link");
        let attributes = fs::symlink_metadata(&link).unwrap().file_attributes();
        assert_ne!(attributes & FILE_ATTRIBUTE_REPARSE_POINT, 0);
        assert_eq!(
            fs::metadata(base.join("tree").join("inner.bin"))
                .unwrap()
                .len(),
            4096
        );
        assert_eq!(fixture.manifest.root, "root-link");
        assert_eq!(fixture.manifest.expected_status, "failed");
        assert_eq!(fixture.manifest.expected_known_bytes, None);
        assert_eq!(fixture.manifest.expected_files, 0);
        assert_eq!(fixture.scan_root, base.join("root-link"));
        assert!(fixture.manifest.entries.is_empty());

        remove_golden(&fixture.base).unwrap();
        assert!(!base.exists());
    }

    #[test]
    fn rejects_non_empty_base() {
        let temp = TempBase::new();
        let base = temp.path();
        fs::create_dir_all(base).unwrap();
        fs::write(base.join("keep.txt"), b"keep").unwrap();
        let result = create_golden(base, &complete_spec(1));
        assert!(result.is_err());
        assert_eq!(fs::read(base.join("keep.txt")).unwrap(), b"keep");
        assert!(!base.join("tree").exists());
        assert!(!base.join("manifest.json").exists());
    }

    #[test]
    fn remove_golden_does_not_follow_junction() {
        let temp = TempBase::new();
        let base = temp.path();
        let fixture = create_golden(
            base,
            &FixtureSpec {
                seed: 3,
                variant: FixtureVariant::WithGap,
            },
        )
        .unwrap();
        let secret = base.join("outside").join("secret.bin");
        fs::write(&secret, b"marker").unwrap();
        remove_golden(&fixture.base).unwrap();
        assert!(!base.exists());
    }

    #[test]
    fn accepts_existing_empty_base() {
        let temp = TempBase::new();
        let base = temp.path();
        fs::create_dir_all(base).unwrap();
        let fixture = create_golden(base, &complete_spec(5)).unwrap();
        assert_eq!(fixture.scan_root, base.join("tree"));
        assert!(base.join("manifest.json").exists());
    }

    #[test]
    fn rejects_file_base() {
        let temp = TempBase::new();
        let base = temp.path();
        fs::write(base, b"not a directory").unwrap();
        let error = create_golden(base, &complete_spec(5))
            .err()
            .expect("file base should be rejected");
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read(base).unwrap(), b"not a directory");
    }

    #[test]
    fn rejects_empty_base_path() {
        let error = create_golden(Path::new(""), &complete_spec(5))
            .err()
            .expect("empty base path should be rejected");
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn junction_rejects_quotes_and_newlines() {
        let target = Path::new("target");
        for bad in [
            Path::new("bad\"link"),
            Path::new("bad\nlink"),
            Path::new("bad\rlink"),
        ] {
            let error = create_junction(bad, target).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
            let error = create_junction(target, bad).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        }
    }

    fn collect_scale_files(root: &Path) -> Vec<(String, u64)> {
        let mut files = Vec::new();
        let mut stack = vec![root.to_path_buf()];
        while let Some(dir) = stack.pop() {
            for entry in fs::read_dir(&dir).unwrap() {
                let entry = entry.unwrap();
                let path = entry.path();
                if path.is_dir() {
                    stack.push(path);
                } else {
                    let relative = path
                        .strip_prefix(root)
                        .unwrap()
                        .to_string_lossy()
                        .replace('\\', "/");
                    files.push((relative, entry.metadata().unwrap().len()));
                }
            }
        }
        files.sort();
        files
    }

    #[test]
    fn scale_fixture_is_deterministic_and_counts_entries() {
        let first_temp = TempBase::new();
        let second_temp = TempBase::new();
        let third_temp = TempBase::new();
        let spec = ScaleSpec {
            seed: 5,
            entries: 300,
        };
        let first = create_scale(first_temp.path(), &spec).unwrap();
        assert_eq!(first.entries, 300);
        assert_eq!(first.files, 300);
        assert_eq!(first.directories, 1 + 1 + 2);
        assert_eq!(first.root, first_temp.path().join("tree"));
        let first_files = collect_scale_files(&first.root);
        assert_eq!(first_files.len(), 300);
        let walked_bytes: u64 = first_files.iter().map(|(_, len)| len).sum();
        assert_eq!(first.known_bytes, walked_bytes);
        assert!(
            first_files
                .iter()
                .any(|(path, _)| path == "d000/d000/f0000.bin")
        );
        assert!(
            first_files
                .iter()
                .any(|(path, _)| path == "d000/d001/f0043.bin")
        );

        let manifest_path = first_temp.path().join("scale-manifest.json");
        let text = fs::read_to_string(&manifest_path).unwrap();
        assert!(text.ends_with('\n'));
        let parsed: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(parsed["seed"], json!(5));
        assert_eq!(parsed["entries"], json!(300));
        assert_eq!(parsed["files"], json!(300));
        assert_eq!(parsed["directories"], json!(4));
        assert_eq!(parsed["known_bytes"], json!(first.known_bytes));

        let second = create_scale(second_temp.path(), &spec).unwrap();
        assert_eq!(second.known_bytes, first.known_bytes);
        assert_eq!(collect_scale_files(&second.root), first_files);

        let third = create_scale(
            third_temp.path(),
            &ScaleSpec {
                seed: 6,
                entries: 300,
            },
        )
        .unwrap();
        let third_files = collect_scale_files(&third.root);
        assert_eq!(
            third_files
                .iter()
                .map(|(path, _)| path.as_str())
                .collect::<Vec<_>>(),
            first_files
                .iter()
                .map(|(path, _)| path.as_str())
                .collect::<Vec<_>>()
        );
        assert_ne!(third.known_bytes, first.known_bytes);

        remove_scale(&first.root).unwrap();
        assert!(!first.root.exists());
        remove_scale(&second.root).unwrap();
        remove_scale(&third.root).unwrap();
    }

    #[test]
    fn scale_fixture_with_zero_entries() {
        let temp = TempBase::new();
        let fixture = create_scale(
            temp.path(),
            &ScaleSpec {
                seed: 7,
                entries: 0,
            },
        )
        .unwrap();
        assert_eq!(fixture.entries, 0);
        assert_eq!(fixture.files, 0);
        assert_eq!(fixture.directories, 1);
        assert_eq!(fixture.known_bytes, 0);
        let base = fixture.root.parent().unwrap();
        let mut entries: Vec<_> = fs::read_dir(base)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        entries.sort();
        assert_eq!(
            entries,
            vec![
                std::ffi::OsString::from("scale-manifest.json"),
                std::ffi::OsString::from("tree"),
            ]
        );
        assert_eq!(fs::read_dir(&fixture.root).unwrap().count(), 0);
        let parsed: Value =
            serde_json::from_str(&fs::read_to_string(base.join("scale-manifest.json")).unwrap())
                .unwrap();
        assert_eq!(parsed["entries"], json!(0));
        assert_eq!(parsed["directories"], json!(1));
        remove_scale(&fixture.root).unwrap();
        assert!(!fixture.root.exists());
    }

    #[test]
    fn scale_fixture_rejects_non_empty_base() {
        let temp = TempBase::new();
        let base = temp.path();
        fs::create_dir_all(base).unwrap();
        fs::write(base.join("keep.txt"), b"keep").unwrap();
        let result = create_scale(
            base,
            &ScaleSpec {
                seed: 1,
                entries: 10,
            },
        );
        assert!(result.is_err());
        assert_eq!(fs::read(base.join("keep.txt")).unwrap(), b"keep");
        assert!(!base.join("scale-manifest.json").exists());
        assert!(!base.join("d000").exists());
    }
}
