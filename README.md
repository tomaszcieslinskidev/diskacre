<div align="center">

<img src="assets/icon/diskacre.svg" width="72" alt="">

# DiskAcre

**See what takes up the space on your Windows disk.**

A free, open source disk space analyzer for Windows 11. One EXE file, nothing to install. Written in Rust.

**[Download](https://github.com/tomaszcieslinskidev/diskacre/releases/latest)** · **[Try it in your browser](https://www.diskacre.com)**

![Windows 11 x64](https://img.shields.io/badge/Windows%2011-x64-2f6690)
![Rust](https://img.shields.io/badge/Rust-2024%20edition-b7603b)
[![License: MIT or Apache 2.0](https://img.shields.io/badge/license-MIT%20or%20Apache%202.0-5e8f55)](#license)

[Download](#download) · [Features](#features) · [Speed](#speed) · [Your files are safe](#your-files-are-safe) · [Build](#build) · [Contributing](#contributing)

</div>

[![The DiskAcre window: folder tree, list, map of files and details of the folder](docs/window.png)](https://www.diskacre.com)

<sub>All pictures show made-up files. You can click through a working copy of this window at
[diskacre.com](https://www.diskacre.com) before you download anything.</sub>

## Features

**A map and a list, side by side.** The map is a treemap: the bigger the tile, the more space it takes. Tiles nest up to 8
levels deep and are coloured by file type. Everything fills in while the scan is still running.

![The map alone: every tile is a file or a folder](docs/map.png)

**File types.** How much space each type takes, and which files are the largest.

![The file types report](docs/types.png)

**Real duplicates.** Files are compared by content: sizes first, then samples, then SHA-256 of the whole file. Hard links to
one file are not counted as space to recover.

![The duplicates report](docs/duplicates.png)

**And also:**

- Scan a folder, a drive or all drives at once.
- Search the whole scan by name, mask, extension, size and date.
- Reports: largest files and folders, age of files, empty folders, longest paths, links, and files worth a look, such as
  temporary files and old installers.
- Save a scan and open it later, or take a snapshot and see what has grown since.
- Export to CSV, JSON, HTML and SVG.
- Favourites, scan history and a keyboard shortcut for nearly everything.
- English, French, German, Italian, Polish, Russian and Simplified Chinese. The language follows Windows.

## Speed

Time from the start of the program to the end of the scan, reading the NTFS file table (MFT) of a drive that was already in
the cache.

| Drive | DiskAcre 0.1.0 | WizTree 4.35 | WinDirStat 2.9.3 |
|---|--:|--:|--:|
| 20 million files, NVMe | **7.8 s** | 18.8 s | 20.9 s |
| 1.3 million files, NVMe | 9.2 s | **8.7 s** | 9.8 s |
| 1.5 million files, SATA | **5.1 s** | 5.4 s | 5.8 s |
| *Memory for the 20 million files* | **1.0 GiB** | 9.9 GiB | 5.7 GiB |

<sub>Median of five rounds on an Intel Core i5-13600KF with 64 GB of memory and Windows 11. All programs ran as administrator with
their default settings. The drive with 20 million files is synthetic. These are the author's own measurements.</sub>

The MFT scan is optional, still experimental, and needs administrator rights. The regular scan works without them.

## Your files are safe

- A scan reads only names, sizes and dates. Contents are read only when you search for duplicates.
- Deleting always means the Recycle Bin, after you confirm the list. Windows and other system folders are refused.
- A folder that cannot be read is shown as a gap, never as zero bytes.
- Nothing is sent over the internet. Settings, history and snapshots stay in `%APPDATA%\DiskAcre`.

## Download

Get `DiskAcre.exe` from the [latest release](https://github.com/tomaszcieslinskidev/diskacre/releases/latest) and run it. There is nothing to
install. You need Windows 11 on a 64-bit Intel or AMD processor.

The file has no digital signature yet, so Windows may show "Windows protected your PC". Choose **More info > Run anyway**
if you downloaded it from this page. You can compare the file with `SHA256SUMS.txt` from the same release:

```powershell
Get-FileHash .\DiskAcre.exe
```

The ZIP holds the same program with a short manual in English and Polish and all licences. You can also
[build it yourself](#build).

## Keyboard shortcuts

| Keys | Action |
|---|---|
| `Ctrl+O` | Choose a folder to scan |
| `F5` / `Ctrl+F5` | Refresh this folder / scan everything again |
| `Ctrl+1` `2` `3` `4` | List, both, map, file types |
| `Ctrl+F`, then `Ctrl+Enter` | Filter the list, then search in subfolders |
| `Ctrl+I` / `Ctrl+J` / `Ctrl+G` | Reports / duplicates / changes since the snapshot |
| `Alt+←` `Alt+→` `Alt+↑` | Back, forward, parent folder |
| `Delete` | Move to the Recycle Bin after confirmation |
| `F1` | All shortcuts |

## Known limits

- OneDrive folders are skipped, because Windows marks them as reparse points.
- A hard-linked file counts once for every link in the "on disk" total.
- The translations have not been checked by native speakers yet.
- The program is not digitally signed, so Windows may warn you the first time you run a copy from the internet.

## Build

You need stable [Rust](https://rustup.rs) with the MSVC toolchain, and the Windows SDK.

```powershell
git clone https://github.com/tomaszcieslinskidev/diskacre
cd diskacre
cargo build --release --locked --features gui
.\target\release\diskacre-gui.exe
```

The same build makes `diskacre.exe`, which also works from the command line: `diskacre --help`. Without `--features gui`
you get only the command line scanner.

## Contributing

[Bug reports](https://github.com/tomaszcieslinskidev/diskacre/issues), corrections of translations and changes are welcome. In a bug
report, please give the version from **⋯ → Diagnostics**.

Run these before you send a change:

```powershell
cargo fmt --all -- --check
cargo clippy --locked --all-targets --features gui-test -- -D warnings
cargo test --locked --features gui-test
```

- **Translations** are in [`src/lang`](src/lang), one `English = translation` line for each text. A test checks that no
  language misses a text.
- **How it works inside**: modules, measurements and design notes are in [docs/README.pl.md](docs/README.pl.md), in Polish.
- **Release files** are made by `package.ps1`, which runs all the checks first.

The window is built with [GPUI](https://www.gpui.rs), the interface library of the Zed editor.

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or [MIT license](LICENSE-MIT), at your option.

Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion in the work by you, as defined
in the Apache-2.0 license, shall be dual licensed as above, without any additional terms or conditions.

The embedded fonts, IBM Plex Sans and JetBrains Mono, are under the [SIL Open Font License 1.1](assets/fonts/README.md).
