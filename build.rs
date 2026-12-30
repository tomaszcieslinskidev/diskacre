//! Puts the icon and the file details shown by Windows into the programs.

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    #[cfg(feature = "gui")]
    embed_details();
}

#[cfg(feature = "gui")]
fn embed_details() {
    use std::{env, fs, path::PathBuf};

    let root = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").expect("set by cargo"));
    let icon = root.join("assets/icon/diskacre.ico");
    println!("cargo:rerun-if-changed={}", icon.display());
    let version = env::var("CARGO_PKG_VERSION").expect("set by cargo");
    let part = |name: &str| env::var(name).expect("set by cargo");
    let numbers = format!(
        "{},{},{},0",
        part("CARGO_PKG_VERSION_MAJOR"),
        part("CARGO_PKG_VERSION_MINOR"),
        part("CARGO_PKG_VERSION_PATCH")
    );
    // GPUI loads the window icon from resource 1.
    let text = format!(
        r#"1 ICON "{icon}"
1 VERSIONINFO
FILEVERSION {numbers}
PRODUCTVERSION {numbers}
FILEOS 0x40004
FILETYPE 0x1
BEGIN
  BLOCK "StringFileInfo"
  BEGIN
    BLOCK "040904B0"
    BEGIN
      VALUE "FileDescription", "DiskAcre"
      VALUE "FileVersion", "{version}"
      VALUE "InternalName", "diskacre"
      VALUE "LegalCopyright", "Copyright (c) 2026 DiskAcre contributors, MIT OR Apache-2.0"
      VALUE "OriginalFilename", "DiskAcre.exe"
      VALUE "ProductName", "DiskAcre"
      VALUE "ProductVersion", "{version}"
      VALUE "Comments", "Disk space analyzer for Windows"
    END
  END
  BLOCK "VarFileInfo"
  BEGIN
    VALUE "Translation", 0x409, 1200
  END
END
"#,
        icon = icon.display().to_string().replace('\\', "/"),
    );
    let file = PathBuf::from(env::var_os("OUT_DIR").expect("set by cargo")).join("diskacre.rc");
    fs::write(&file, text).expect("write the resource script");
    embed_resource::compile(&file, embed_resource::NONE)
        .manifest_optional()
        .expect("compile the icon and the file details");
}
