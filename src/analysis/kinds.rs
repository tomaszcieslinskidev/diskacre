//! File kinds shared by the treemap, its legend and the subtree report.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TileKind {
    Folder,
    Archive,
    Video,
    Image,
    Audio,
    Document,
    Code,
    Application,
    Other,
}

pub const FILE_KINDS: [(TileKind, &str); 8] = [
    (TileKind::Video, "Video"),
    (TileKind::Image, "Images"),
    (TileKind::Audio, "Audio"),
    (TileKind::Archive, "Archives"),
    (TileKind::Document, "Documents"),
    (TileKind::Code, "Code"),
    (TileKind::Application, "Applications"),
    (TileKind::Other, "Other files"),
];
fn extension_in(ext: &str, candidates: &[&str]) -> bool {
    candidates
        .iter()
        .any(|candidate| ext.eq_ignore_ascii_case(candidate))
}

pub fn classify(ext: &str) -> TileKind {
    if extension_in(
        ext,
        &[
            "zip", "rar", "7z", "tar", "gz", "xz", "bz2", "tgz", "iso", "cab",
        ],
    ) {
        TileKind::Archive
    } else if extension_in(
        ext,
        &[
            "mp4", "mkv", "avi", "mov", "wmv", "webm", "flv", "m4v", "mpg", "mpeg", "ts", "m2ts",
        ],
    ) {
        TileKind::Video
    } else if extension_in(
        ext,
        &[
            "jpg", "jpeg", "png", "gif", "bmp", "webp", "tif", "tiff", "svg", "ico", "psd", "raw",
            "heic", "avif",
        ],
    ) {
        TileKind::Image
    } else if extension_in(
        ext,
        &[
            "mp3", "wav", "flac", "aac", "ogg", "wma", "m4a", "opus", "mid",
        ],
    ) {
        TileKind::Audio
    } else if extension_in(
        ext,
        &[
            "pdf", "doc", "docx", "xls", "xlsx", "ppt", "pptx", "txt", "md", "rtf", "odt", "ods",
            "odp", "csv",
        ],
    ) {
        TileKind::Document
    } else if extension_in(
        ext,
        &[
            "rs", "py", "js", "ts", "tsx", "jsx", "c", "h", "cpp", "hpp", "cs", "java", "go", "rb",
            "php", "json", "toml", "yaml", "yml", "xml", "html", "css", "scss", "sh", "ps1", "bat",
            "cmd", "sql", "lock", "ini", "cfg",
        ],
    ) {
        TileKind::Code
    } else if extension_in(
        ext,
        &[
            "exe", "dll", "msi", "sys", "bin", "so", "dylib", "com", "scr", "appx", "msix",
        ],
    ) {
        TileKind::Application
    } else {
        TileKind::Other
    }
}
