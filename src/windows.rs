use std::ffi::OsString;
use std::io;
use std::mem::{offset_of, size_of};
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
#[cfg(feature = "gui")]
use std::os::windows::process::CommandExt;
use std::path::{Component, Path, Prefix};
use std::ptr;

use windows_sys::Wdk::Foundation::OBJECT_ATTRIBUTES;
use windows_sys::Wdk::Storage::FileSystem::{
    FILE_DIRECTORY_INFORMATION, FILE_OPEN, FILE_OPEN_REPARSE_POINT, FILE_SYNCHRONOUS_IO_NONALERT,
    FileDirectoryInformation, NtCreateFile, NtQueryDirectoryFile,
};
use windows_sys::Win32::Foundation::{RtlNtStatusToDosError, UNICODE_STRING};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT, FILE_ATTRIBUTE_TAG_INFO,
    FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_LIST_DIRECTORY,
    FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    FileAttributeTagInfo, GetDriveTypeW, GetFileInformationByHandleEx, GetLogicalDrives,
    SYNCHRONIZE,
};
use windows_sys::Win32::System::IO::IO_STATUS_BLOCK;
use windows_sys::Win32::System::Threading::{
    GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_ABOVE_NORMAL,
};
use windows_sys::Win32::System::WindowsProgramming::{DRIVE_FIXED, DRIVE_REMOVABLE};
use windows_sys::Win32::UI::Shell::ShellExecuteW;
use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

const ACCESS: u32 = FILE_LIST_DIRECTORY | FILE_READ_ATTRIBUTES | SYNCHRONIZE;
const SHARE: u32 = FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE;
const BUFFER_WORDS: usize = 8192;
const NAME_OFFSET: usize = offset_of!(FILE_DIRECTORY_INFORMATION, FileName);
const ATTR_OFFSET: usize = offset_of!(FILE_DIRECTORY_INFORMATION, FileAttributes);
const SIZE_OFFSET: usize = offset_of!(FILE_DIRECTORY_INFORMATION, EndOfFile);
const WRITE_OFFSET: usize = offset_of!(FILE_DIRECTORY_INFORMATION, LastWriteTime);
const ALLOC_OFFSET: usize = offset_of!(FILE_DIRECTORY_INFORMATION, AllocationSize);
const STATUS_NO_MORE_FILES: i32 = 0x8000_0006_u32 as i32;
const STATUS_NO_SUCH_FILE: i32 = 0xC000_000F_u32 as i32;
const STATUS_BUFFER_OVERFLOW: i32 = 0x8000_0005_u32 as i32;

/// Puts this thread ahead of the scan workers, which keep most cores busy.
/// Meant for the interface and for threads whose short locks it may wait for.
pub(crate) fn hurry_this_thread() {
    // SAFETY: the pseudo handle always refers to the calling thread. A failure
    // only leaves the priority as it was.
    unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_ABOVE_NORMAL) };
}

/// Whether nothing exists at `path`. Any other failure counts as present.
#[cfg_attr(not(feature = "gui"), allow(dead_code))]
pub(crate) fn is_gone(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_err_and(|error| error.kind() == io::ErrorKind::NotFound)
}

/// Local fixed/removable drive roots, e.g. ["C:\\", "D:\\"], in drive-letter order.
#[cfg_attr(not(feature = "gui"), allow(dead_code))]
pub fn local_drives() -> Vec<String> {
    // GetLogicalDrives returns a 26-bit mask without touching pointers.
    let mask = unsafe { GetLogicalDrives() };
    if mask == 0 {
        return Vec::new();
    }
    let mut drives = Vec::new();
    for bit in 0..26_u32 {
        if mask & (1 << bit) == 0 {
            continue;
        }
        let letter = char::from(b'A' + bit as u8);
        // The drive root is a NUL-terminated UTF-16 literal owned here.
        let root = [letter as u16, u16::from(b':'), u16::from(b'\\'), 0];
        // GetDriveTypeW only reads the NUL-terminated buffer passed above.
        let kind = unsafe { GetDriveTypeW(root.as_ptr()) };
        if matches!(kind, DRIVE_FIXED | DRIVE_REMOVABLE) {
            drives.push(format!("{letter}:\\"));
        }
    }
    drives
}

/// Opens `path` with the default system application for its file type.
#[cfg_attr(not(feature = "gui"), allow(dead_code))]
pub fn open_with_default_app(path: &Path) -> io::Result<()> {
    if path.as_os_str().is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "empty path cannot be opened",
        ));
    }
    if path.as_os_str().encode_wide().any(|unit| unit == 0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "path contains a NUL character",
        ));
    }
    let operation: Vec<u16> = "open\0".encode_utf16().collect();
    let mut file: Vec<u16> = path.as_os_str().encode_wide().collect();
    file.push(0);
    // The operation and file buffers are UTF-16, NUL-terminated and live
    // until the call returns. All optional parameters are null.
    let result = unsafe {
        ShellExecuteW(
            ptr::null_mut(),
            operation.as_ptr(),
            file.as_ptr(),
            ptr::null(),
            ptr::null(),
            SW_SHOWNORMAL,
        )
    };
    shell_open_result(result as isize)
}

#[cfg(feature = "gui")]
fn wide_path(path: &Path) -> io::Result<Vec<u16>> {
    let mut units: Vec<u16> = path.as_os_str().encode_wide().collect();
    if units.is_empty() || units.contains(&0) || !path.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected an absolute path",
        ));
    }
    units.push(0);
    Ok(units)
}

/// Opens the parent folder in Explorer with `path` selected. Passing a file
/// path alone would start the file instead of showing it.
#[cfg(feature = "gui")]
pub fn select_in_explorer(path: &Path) -> io::Result<()> {
    std::process::Command::new("explorer.exe")
        .raw_arg(explorer_select(path)?)
        .spawn()
        .map(|_| ())
}

#[cfg(feature = "gui")]
fn explorer_select(path: &Path) -> io::Result<OsString> {
    wide_path(path)?;
    // Explorer parses its own command line. Windows names cannot hold quotes.
    let mut argument = OsString::from("/select,\"");
    argument.push(path);
    argument.push("\"");
    Ok(argument)
}

/// Shows the system property sheet. Call from a thread with a message loop.
#[cfg(feature = "gui")]
pub fn show_properties(path: &Path) -> io::Result<()> {
    use windows_sys::Win32::UI::Shell::{
        SEE_MASK_INVOKEIDLIST, SHELLEXECUTEINFOW, ShellExecuteExW,
    };
    let file = wide_path(path)?;
    let verb: Vec<u16> = "properties\0".encode_utf16().collect();
    let mut info = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_INVOKEIDLIST,
        lpVerb: verb.as_ptr(),
        lpFile: file.as_ptr(),
        nShow: SW_SHOWNORMAL,
        ..Default::default()
    };
    // SAFETY: the structure and both NUL-terminated strings outlive the call.
    if unsafe { ShellExecuteExW(&mut info) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Why Windows would not accept `name` as a file name, if so.
#[cfg(feature = "gui")]
pub fn name_problem(name: &str) -> Option<&'static str> {
    let stem = name
        .split('.')
        .next()
        .unwrap_or("")
        .trim_end()
        .to_uppercase();
    let device = matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) || ["COM", "LPT"].iter().any(|port| {
        stem.strip_prefix(port).is_some_and(|n| {
            matches!(
                n,
                "0" | "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        })
    });
    if name.trim().is_empty() {
        Some(tr!("The name cannot be empty."))
    } else if name.contains(['\\', '/', ':', '*', '?', '"', '<', '>', '|'])
        || name.contains(|c: char| (c as u32) < 32)
    {
        Some(tr!(
            "The name cannot contain the characters \\ / : * ? \" < > |"
        ))
    } else if name.ends_with(['.', ' ']) {
        Some(tr!("The name cannot end with a dot or a space."))
    } else if name.encode_utf16().count() > 255 {
        Some(tr!("The name is too long."))
    } else if device {
        Some(tr!("Windows reserves this name."))
    } else {
        None
    }
}

/// Renames an entry in its folder and never replaces another one.
#[cfg(feature = "gui")]
pub fn rename(path: &Path, name: &str) -> io::Result<()> {
    use windows_sys::Win32::Storage::FileSystem::MoveFileExW;
    if let Some(problem) = name_problem(name) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, problem));
    }
    let folder = path.parent().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            tr!("this is the root of a drive"),
        )
    })?;
    let from = wide_path(&crate::dedup::verbatim(path))?;
    let to = wide_path(&crate::dedup::verbatim(&folder.join(name)))?;
    // SAFETY: both strings are NUL-terminated and outlive the call. Without
    // flags the call fails when the new name is taken.
    if unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), 0) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Opens a console window in `folder`. The path is only its working
/// directory, never a part of a command line.
#[cfg(feature = "gui")]
pub fn open_terminal(folder: &Path) -> io::Result<()> {
    const NEW_CONSOLE: u32 = 0x10;
    let system = std::env::var_os("SystemRoot").ok_or(io::ErrorKind::NotFound)?;
    std::process::Command::new(
        Path::new(&system).join(r"System32\WindowsPowerShell\v1.0\powershell.exe"),
    )
    .arg("-NoLogo")
    .current_dir(folder)
    .creation_flags(NEW_CONSOLE)
    .spawn()
    .map(|_| ())
}

/// Whether `path` is a folder without a single file at any depth. Links and
/// anything unreadable count as content.
#[cfg(feature = "gui")]
pub fn is_hollow(path: &Path) -> bool {
    let mut open = vec![crate::dedup::verbatim(path)];
    if !std::fs::symlink_metadata(&open[0]).is_ok_and(|m| m.file_type().is_dir()) {
        return false;
    }
    while let Some(folder) = open.pop() {
        let Ok(entries) = std::fs::read_dir(&folder) else {
            return false;
        };
        for entry in entries {
            let Ok(entry) = entry else { return false };
            if !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                return false;
            }
            open.push(entry.path());
        }
    }
    true
}

/// Double-NUL terminated list for the shell. Refuses drive roots and paths
/// the shell cannot recycle, so nothing falls back to permanent deletion.
#[cfg(feature = "gui")]
fn recycle_list(paths: &[std::path::PathBuf]) -> io::Result<Vec<u16>> {
    let refuse = |text: String| io::Error::new(io::ErrorKind::InvalidInput, text);
    let mut list = Vec::new();
    for path in paths {
        if path.parent().is_none() || path.file_name().is_none() {
            return Err(refuse(tr!(
                "the root of a drive cannot be deleted: {0}",
                path.display()
            )));
        }
        // The shell expands wildcards and trims trailing dots and spaces, so
        // such names (possible on NTFS, visible in an MFT scan) would hit other
        // files.
        let text = path.to_string_lossy();
        if text.contains(['*', '?', '"', '<', '>', '|'])
            || text
                .split(['\\', '/'])
                .any(|part| part.ends_with(['.', ' ']))
        {
            return Err(refuse(tr!(
                "the Windows shell cannot handle this name safely: {0}",
                path.display()
            )));
        }
        let units = wide_path(path)?;
        if units.len() > 260 {
            return Err(refuse(tr!(
                "the path is too long for the Recycle Bin: {0}",
                path.display()
            )));
        }
        list.extend(units);
    }
    if list.is_empty() {
        return Err(refuse(tr!("no files to move").into()));
    }
    list.push(0);
    Ok(list)
}

/// Moves files and folders to the Recycle Bin. The shell still asks before
/// destroying anything that does not fit there.
#[cfg(feature = "gui")]
pub fn recycle(paths: &[std::path::PathBuf]) -> io::Result<()> {
    use windows_sys::Win32::System::Com::{
        COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoInitializeEx, CoUninitialize,
    };
    use windows_sys::Win32::UI::Shell::{
        FO_DELETE, FOF_ALLOWUNDO, FOF_NOCONFIRMATION, FOF_WANTNUKEWARNING, SHFILEOPSTRUCTW,
        SHFileOperationW,
    };
    let list = recycle_list(paths)?;
    // SAFETY: balanced below when initialization succeeded on this thread.
    let com = unsafe {
        CoInitializeEx(
            ptr::null(),
            (COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) as u32,
        )
    };
    let mut operation = SHFILEOPSTRUCTW {
        wFunc: FO_DELETE,
        pFrom: list.as_ptr(),
        fFlags: (FOF_ALLOWUNDO | FOF_NOCONFIRMATION | FOF_WANTNUKEWARNING) as u16,
        ..Default::default()
    };
    // SAFETY: the double-NUL list and the structure outlive the call.
    let code = unsafe { SHFileOperationW(&mut operation) };
    if com >= 0 {
        // SAFETY: matches the successful call above.
        unsafe { CoUninitialize() };
    }
    if code != 0 {
        return Err(io::Error::other(tr!(
            "shell code {0}",
            format_args!("{code:#X}")
        )));
    }
    if operation.fAnyOperationsAborted != 0 {
        return Err(io::Error::other(tr!("part of the operation was aborted")));
    }
    Ok(())
}

/// Kind and target of a link, read without following it.
#[cfg(feature = "gui")]
pub fn describe_link(path: &Path) -> String {
    let mut tags = FILE_ATTRIBUTE_TAG_INFO::default();
    let known = metadata_handle(path).is_ok_and(|handle| {
        // SAFETY: live handle and a matching fixed-size output structure.
        unsafe {
            GetFileInformationByHandleEx(
                handle.as_raw_handle(),
                FileAttributeTagInfo,
                (&raw mut tags).cast(),
                size_of::<FILE_ATTRIBUTE_TAG_INFO>() as u32,
            ) != 0
        }
    });
    if !known {
        return tr!("access denied").into();
    }
    let kind = match tags.ReparseTag {
        0xA000_0003 => "junction",
        0xA000_000C => "symlink",
        0x8000_001B => tr!("app alias"),
        0x8000_0013 => tr!("deduplication"),
        tag if tag & 0xFFFF_0FFF == 0x9000_001A => tr!("cloud file"),
        tag => return format!("tag {tag:#010X}"),
    };
    match std::fs::read_link(path) {
        Ok(target) => format!("{kind} → {}", target.display()),
        Err(_) => kind.into(),
    }
}

/// Codes of the display languages in the order the user prefers them.
pub fn preferred_languages() -> Vec<String> {
    use windows_sys::Win32::Globalization::{GetUserPreferredUILanguages, MUI_LANGUAGE_NAME};
    let mut count = 0;
    let mut names = [0u16; 512];
    let mut len = names.len() as u32;
    // SAFETY: `len` holds the size of the writable buffer in UTF-16 units.
    let ok = unsafe {
        GetUserPreferredUILanguages(MUI_LANGUAGE_NAME, &mut count, names.as_mut_ptr(), &mut len)
    };
    if ok == 0 {
        return Vec::new();
    }
    names
        .split(|&unit| unit == 0)
        .take(count as usize)
        .map(String::from_utf16_lossy)
        .collect()
}

fn shell_open_result(code: isize) -> io::Result<()> {
    if code > 32 {
        Ok(())
    } else {
        Err(io::Error::other(tr!(
            "ShellExecuteW returned code {0}",
            code
        )))
    }
}

pub struct Directory(OwnedHandle);

pub enum OpenDirectory {
    Ready(Directory),
    Reparse,
}

#[cfg(feature = "gui")]
pub(crate) fn metadata_handle(path: &Path) -> io::Result<OwnedHandle> {
    let path = std::path::absolute(path)?;
    match (path.parent(), path.file_name()) {
        (Some(parent), Some(name)) => Directory::root_absolute(parent)?.open_relative(
            &name.encode_wide().collect::<Vec<_>>(),
            FILE_READ_ATTRIBUTES | SYNCHRONIZE,
        ),
        _ => Ok(Directory::root_absolute(&path)?.0),
    }
}

impl Directory {
    pub fn root(path: &Path) -> io::Result<Self> {
        let path = std::path::absolute(path)?;
        Self::root_absolute(&path)
    }

    fn root_absolute(path: &Path) -> io::Result<Self> {
        let mut components = path.components();
        let drive = match components.next() {
            Some(Component::Prefix(prefix)) => match prefix.kind() {
                Prefix::Disk(letter) | Prefix::VerbatimDisk(letter) => letter,
                _ => return Err(io::Error::other("expected a local drive-letter path")),
            },
            _ => return Err(io::Error::other("expected an absolute Windows path")),
        };
        let drive_root = [u16::from(drive), b':' as u16, b'\\' as u16, 0];
        // The root string is valid UTF-16 and NUL-terminated.
        if !matches!(
            unsafe { GetDriveTypeW(drive_root.as_ptr()) },
            DRIVE_FIXED | DRIVE_REMOVABLE
        ) {
            return Err(io::Error::other(
                "expected a fixed or removable local drive",
            ));
        }
        let volume_root = OsString::from_wide(&drive_root[..3]);
        let file = std::fs::OpenOptions::new()
            .access_mode(ACCESS)
            .share_mode(SHARE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(Path::new(&volume_root))?;
        let mut current = Self::require_root_directory(Self::verify(file.into())?)?;
        if components.next() != Some(Component::RootDir) {
            return Err(io::Error::other("expected an absolute Windows path"));
        }
        for component in components {
            let Component::Normal(name) = component else {
                return Err(io::Error::other("expected a normalized scan root"));
            };
            let name: Vec<_> = name.encode_wide().collect();
            current = Self::require_root_directory(current.child(&name)?)?;
        }
        Ok(current)
    }

    fn require_root_directory(opened: OpenDirectory) -> io::Result<Self> {
        match opened {
            OpenDirectory::Ready(directory) => Ok(directory),
            OpenDirectory::Reparse => Err(io::Error::other("scan root crosses a reparse point")),
        }
    }

    pub fn child(&self, name: &[u16]) -> io::Result<OpenDirectory> {
        Self::verify(self.open_relative(name, ACCESS)?)
    }

    fn open_relative(&self, name: &[u16], access: u32) -> io::Result<OwnedHandle> {
        if name.is_empty() || name.iter().any(|&unit| matches!(unit, 0 | 47 | 58 | 92)) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid child name",
            ));
        }
        let length = u16::try_from(size_of_val(name))
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "child name is too long"))?;
        let name = UNICODE_STRING {
            Length: length,
            MaximumLength: length,
            Buffer: name.as_ptr().cast_mut(),
        };
        let attrs = OBJECT_ATTRIBUTES {
            Length: size_of::<OBJECT_ATTRIBUTES>() as u32,
            RootDirectory: self.0.as_raw_handle(),
            ObjectName: &name,
            ..Default::default()
        };
        let mut handle = ptr::null_mut();
        let mut status_block = IO_STATUS_BLOCK::default();
        // This is a synchronous, existing-object open. The root handle and name
        // stay valid throughout the call. The input name is one path component.
        let status = unsafe {
            NtCreateFile(
                &mut handle,
                access,
                &attrs,
                &mut status_block,
                ptr::null(),
                0,
                SHARE,
                FILE_OPEN,
                FILE_OPEN_REPARSE_POINT | FILE_SYNCHRONOUS_IO_NONALERT,
                ptr::null(),
                0,
            )
        };
        if status < 0 {
            // Conversion of the returned NTSTATUS uses no pointers.
            return Err(io::Error::from_raw_os_error(
                unsafe { RtlNtStatusToDosError(status) } as i32,
            ));
        }
        if handle.is_null() {
            return Err(io::Error::other("directory open returned no handle"));
        }
        // A successful NtCreateFile transfers ownership of the new handle.
        Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
    }

    fn verify(handle: OwnedHandle) -> io::Result<OpenDirectory> {
        let mut tags = FILE_ATTRIBUTE_TAG_INFO::default();
        // The buffer has the type and size required by FileAttributeTagInfo.
        // Its FileAttributes already carries both the reparse and directory bits.
        let ok = unsafe {
            GetFileInformationByHandleEx(
                handle.as_raw_handle(),
                FileAttributeTagInfo,
                ptr::from_mut(&mut tags).cast(),
                size_of::<FILE_ATTRIBUTE_TAG_INFO>() as u32,
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        match classify_attributes(tags.FileAttributes) {
            Verified::Reparse => Ok(OpenDirectory::Reparse),
            Verified::Directory => Ok(OpenDirectory::Ready(Self(handle))),
            Verified::NotDirectory => Err(io::Error::other("not a directory")),
        }
    }
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
enum Verified {
    Reparse,
    Directory,
    NotDirectory,
}

fn classify_attributes(attributes: u32) -> Verified {
    if attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        Verified::Reparse
    } else if attributes & FILE_ATTRIBUTE_DIRECTORY != 0 {
        Verified::Directory
    } else {
        Verified::NotDirectory
    }
}

pub struct Cursor {
    buffer: Box<[u64]>,
    restart: bool,
}

pub struct Entry<'a> {
    pub name: &'a [u16],
    pub directory: bool,
    pub reparse: bool,
    pub len: i64,
    /// Last write as a FILETIME.
    pub written: i64,
    pub allocated: i64,
    pub attributes: u32,
}

impl Cursor {
    pub fn new() -> Self {
        Self {
            buffer: vec![0; BUFFER_WORDS].into_boxed_slice(),
            restart: true,
        }
    }

    /// Restarts enumeration so the next call starts a new directory query.
    pub fn reset(&mut self) {
        self.restart = true;
    }

    /// Returns the next block of entries, or `None` at the end.
    pub fn fill(&mut self, dir: &Directory, queries: &mut u64) -> io::Result<Option<Listing<'_>>> {
        let byte_count = size_of_val(&*self.buffer);
        *queries += 1;
        let mut status_block = IO_STATUS_BLOCK::default();
        // The allocation is writable, aligned and retained by this cursor. No
        // other worker enumerates this handle, and the handle was opened for
        // synchronous I/O.
        let status = unsafe {
            NtQueryDirectoryFile(
                dir.0.as_raw_handle(),
                ptr::null_mut(),
                None,
                ptr::null(),
                &mut status_block,
                self.buffer.as_mut_ptr().cast(),
                byte_count as u32,
                FileDirectoryInformation,
                false,
                ptr::null(),
                self.restart,
            )
        };
        let Some(filled) = query_outcome(status, status_block.Information, byte_count)? else {
            self.restart = false;
            return Ok(None);
        };
        self.restart = false;
        // Viewing the initialized u64 allocation as bytes is valid.
        let bytes = unsafe { std::slice::from_raw_parts(self.buffer.as_ptr().cast(), filled) };
        Ok(Some(Listing::new(bytes)))
    }
}

/// One checked block of directory entries without `.` and `..`.
///
/// The totals are known up front, so a consumer can reserve room for the whole
/// block before it reads the entries.
#[derive(Clone)]
pub struct Listing<'a> {
    bytes: &'a [u8],
    next: Option<usize>,
    left: usize,
    /// UTF-16 units of all names.
    pub units: usize,
    /// Set when a malformed record cut the block short.
    pub damaged: bool,
}

impl<'a> Listing<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        let mut listing = Self {
            bytes,
            next: Some(0),
            left: 0,
            units: 0,
            damaged: false,
        };
        let mut next = Some(0);
        while let Some(offset) = next {
            let Ok((entry, step)) = parse_entry(bytes, offset) else {
                listing.damaged = true;
                break;
            };
            if !is_dots(entry.name) {
                listing.left += 1;
                listing.units += entry.name.len();
            }
            next = step;
        }
        listing
    }
}

fn is_dots(name: &[u16]) -> bool {
    matches!(name, [46] | [46, 46])
}

impl<'a> Iterator for Listing<'a> {
    type Item = Entry<'a>;

    fn next(&mut self) -> Option<Entry<'a>> {
        while self.left > 0 {
            let (entry, next) = parse_entry(self.bytes, self.next?).ok()?;
            self.next = next;
            if !is_dots(entry.name) {
                self.left -= 1;
                return Some(entry);
            }
        }
        None
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        (self.left, Some(self.left))
    }
}

impl ExactSizeIterator for Listing<'_> {}

/// Maps a `NtQueryDirectoryFile` result to either end of directory or the
/// clamped number of returned bytes. A success status with zero returned bytes
/// is never treated as the end of the directory: only the explicit NTSTATUS
/// end codes are.
fn query_outcome(status: i32, information: usize, byte_count: usize) -> io::Result<Option<usize>> {
    match status {
        STATUS_NO_MORE_FILES | STATUS_NO_SUCH_FILE => return Ok(None),
        STATUS_BUFFER_OVERFLOW => {}
        _ if status < 0 => {
            // Conversion of the returned NTSTATUS uses no pointers.
            let code = unsafe { RtlNtStatusToDosError(status) };
            return Err(io::Error::from_raw_os_error(code as i32));
        }
        _ => {}
    }
    let filled = information.min(byte_count);
    if filled == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "directory query returned no data",
        ));
    }
    Ok(Some(filled))
}

fn parse_entry(bytes: &[u8], offset: usize) -> io::Result<(Entry<'_>, Option<usize>)> {
    let bad_record = || io::Error::new(io::ErrorKind::InvalidData, "invalid directory record");
    let row = bytes.get(offset..).ok_or_else(bad_record)?;
    if row.len() < NAME_OFFSET || !offset.is_multiple_of(align_of::<FILE_DIRECTORY_INFORMATION>()) {
        return Err(bad_record());
    }
    let field = |index: usize| u32::from_ne_bytes(row[index..index + 4].try_into().unwrap());
    let step = field(offset_of!(FILE_DIRECTORY_INFORMATION, NextEntryOffset)) as usize;
    let attributes = field(ATTR_OFFSET);
    let name_bytes = field(offset_of!(FILE_DIRECTORY_INFORMATION, FileNameLength)) as usize;
    let end = NAME_OFFSET.checked_add(name_bytes).ok_or_else(bad_record)?;
    if name_bytes == 0 || !name_bytes.is_multiple_of(2) || end > row.len() {
        return Err(bad_record());
    }
    let next = if step == 0 {
        None
    } else {
        if step < end
            || step > row.len() - NAME_OFFSET
            || !step.is_multiple_of(align_of::<FILE_DIRECTORY_INFORMATION>())
        {
            return Err(bad_record());
        }
        Some(offset + step)
    };
    let name = &row[NAME_OFFSET..end];
    if name.as_ptr().align_offset(align_of::<u16>()) != 0 {
        return Err(bad_record());
    }
    // The UTF-16 slice can contain isolated surrogates. Its bounds, length
    // and alignment were checked above, and all u16 values are valid.
    let name = unsafe { std::slice::from_raw_parts(name.as_ptr().cast(), name_bytes / 2) };
    let wide = |index: usize| i64::from_ne_bytes(row[index..index + 8].try_into().unwrap());
    let entry = Entry {
        attributes,
        name,
        directory: attributes & FILE_ATTRIBUTE_DIRECTORY != 0,
        reparse: attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0,
        len: wide(SIZE_OFFSET),
        written: wide(WRITE_OFFSET),
        allocated: wide(ALLOC_OFFSET),
    };
    Ok((entry, next))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "gui")]
    #[test]
    fn renaming_checks_the_name_and_never_replaces() {
        for bad in [
            "", " ", "a/b", "a\\b", "a:b", "a*", "kropka.", "spacja ", "con", "NUL.txt",
            "Lpt1.log", "a\nb",
        ] {
            assert!(name_problem(bad).is_some(), "{bad:?}");
        }
        for good in ["a.txt", ".git", "zażółć", "console", "com10", "a..b", " a"] {
            assert_eq!(name_problem(good), None, "{good:?}");
        }
        let dir = std::env::temp_dir().join(format!("disk-rename-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("pełny/głęboki")).unwrap();
        std::fs::create_dir_all(dir.join("pusty/też pusty")).unwrap();
        std::fs::write(dir.join("a.txt"), "a").unwrap();
        std::fs::write(dir.join("b.txt"), "b").unwrap();
        std::fs::write(dir.join("pełny/głęboki/plik"), "").unwrap();
        let taken = rename(&dir.join("a.txt"), "b.txt").unwrap_err();
        assert_eq!(taken.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read(dir.join("b.txt")).unwrap(), b"b");
        assert!(rename(&dir.join("a.txt"), "..\\c.txt").is_err());
        rename(&dir.join("a.txt"), "A.txt").unwrap();
        rename(&dir.join("pusty"), "nowy").unwrap();
        assert!(is_hollow(&dir.join("nowy")));
        assert!(!is_hollow(&dir.join("pełny")));
        assert!(!is_hollow(&dir.join("A.txt")) && !is_hollow(&dir.join("brak")));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(feature = "gui")]
    #[test]
    fn shell_paths_are_quoted_and_roots_are_never_recycled() {
        use std::path::PathBuf;
        assert_eq!(
            explorer_select(Path::new(r"D:\a b, c\x.txt")).unwrap(),
            r#"/select,"D:\a b, c\x.txt""#
        );
        assert!(explorer_select(Path::new("x.txt")).is_err());
        let list = recycle_list(&[PathBuf::from(r"D:\a"), PathBuf::from(r"D:\b")]).unwrap();
        let expected: Vec<u16> = "D:\\a\0D:\\b\0\0".encode_utf16().collect();
        assert_eq!(list, expected);
        for bad in [
            r"D:\",
            r"D:",
            "name",
            "",
            r"D:\..",
            r"\x",
            r"D:\a\*",
            r"D:\a\b?.txt",
            r"D:\a\b.",
            r"D:\a \b",
            r"D:\a\..\b",
            r"\\?\D:\a",
        ] {
            assert!(recycle_list(&[PathBuf::from(bad)]).is_err(), "{bad}");
        }
        assert!(recycle_list(&[]).is_err());
        let long = PathBuf::from(format!(r"D:\{}", "x".repeat(300)));
        assert!(recycle_list(&[long]).is_err());
    }

    #[test]
    fn parses_records_and_rejects_bad_offsets() {
        assert_eq!(
            NAME_OFFSET, 64,
            "FILE_DIRECTORY_INFORMATION has a 64-byte header"
        );
        let mut words = [0_u64; 32];
        // The aligned backing storage mirrors the Windows query buffer.
        let bytes = unsafe {
            std::slice::from_raw_parts_mut(words.as_mut_ptr().cast::<u8>(), size_of_val(&words))
        };
        let name_len = offset_of!(FILE_DIRECTORY_INFORMATION, FileNameLength);
        let next_offset = offset_of!(FILE_DIRECTORY_INFORMATION, NextEntryOffset);
        let step = (NAME_OFFSET + 2).next_multiple_of(align_of::<FILE_DIRECTORY_INFORMATION>());
        for offset in [0, step] {
            bytes[offset + name_len..offset + name_len + 4].copy_from_slice(&2_u32.to_ne_bytes());
            bytes[offset + ATTR_OFFSET..offset + ATTR_OFFSET + 4].copy_from_slice(
                &(FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT).to_ne_bytes(),
            );
            bytes[offset + SIZE_OFFSET..offset + SIZE_OFFSET + 8]
                .copy_from_slice(&1234_i64.to_ne_bytes());
            bytes[offset + NAME_OFFSET..offset + NAME_OFFSET + 2]
                .copy_from_slice(&0x017c_u16.to_ne_bytes());
        }
        bytes[next_offset..next_offset + 4].copy_from_slice(&(step as u32).to_ne_bytes());
        let (entry, next) = parse_entry(bytes, 0).unwrap();
        assert_eq!(entry.name, &[0x017c]);
        assert!(entry.directory);
        assert!(entry.reparse);
        assert_eq!(entry.len, 1234);
        assert_eq!(next, Some(step));
        let (last, next) = parse_entry(bytes, step).unwrap();
        assert_eq!(last.name, &[0x017c]);
        assert_eq!(next, None);
        let listing = Listing::new(bytes);
        assert_eq!(
            (listing.len(), listing.units, listing.damaged),
            (2, 2, false)
        );
        // A damaged second record keeps the first one and is reported.
        bytes[step + name_len..step + name_len + 4].copy_from_slice(&0_u32.to_ne_bytes());
        let listing = Listing::new(bytes);
        assert_eq!(
            (listing.len(), listing.units, listing.damaged),
            (1, 1, true)
        );
        assert_eq!(listing.map(|entry| entry.len).collect::<Vec<_>>(), [1234]);

        // A step smaller than the record, a misaligned step, a zero-length name
        // and a name overflowing the buffer are all rejected.
        bytes[next_offset..next_offset + 4].copy_from_slice(&2_u32.to_ne_bytes());
        assert!(parse_entry(bytes, 0).is_err());
        bytes[next_offset..next_offset + 4].copy_from_slice(&12_u32.to_ne_bytes());
        assert!(parse_entry(bytes, 0).is_err());
        bytes[next_offset..next_offset + 4].copy_from_slice(&0_u32.to_ne_bytes());
        bytes[name_len..name_len + 4].copy_from_slice(&201_u32.to_ne_bytes());
        assert!(parse_entry(bytes, 0).is_err());
        bytes[name_len..name_len + 4].copy_from_slice(&0_u32.to_ne_bytes());
        assert!(parse_entry(bytes, 0).is_err());
        // An unaligned record offset is rejected before reading fields.
        assert!(parse_entry(bytes, 4).is_err());
    }

    #[test]
    fn classify_attributes_prefers_reparse_then_directory() {
        assert_eq!(
            classify_attributes(FILE_ATTRIBUTE_DIRECTORY),
            Verified::Directory
        );
        assert_eq!(
            classify_attributes(FILE_ATTRIBUTE_DIRECTORY | 0x20),
            Verified::Directory
        );
        assert_eq!(classify_attributes(0), Verified::NotDirectory);
        assert_eq!(classify_attributes(0x80), Verified::NotDirectory);
        assert_eq!(
            classify_attributes(FILE_ATTRIBUTE_REPARSE_POINT),
            Verified::Reparse
        );
        // A reparse directory is reported as a reparse point, never as Ready.
        assert_eq!(
            classify_attributes(FILE_ATTRIBUTE_REPARSE_POINT | FILE_ATTRIBUTE_DIRECTORY),
            Verified::Reparse
        );
    }

    #[cfg(feature = "gui")]
    #[test]
    fn child_classification_uses_single_handle_attributes() {
        let root = std::env::temp_dir().join(format!("diskacre-windows-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::write(root.join("file.txt"), b"data").unwrap();
        let dir = Directory::root(&root).unwrap();
        let sub = dir
            .child(&"sub".encode_utf16().collect::<Vec<_>>())
            .unwrap();
        assert!(matches!(sub, OpenDirectory::Ready(_)));
        let error = dir
            .child(&"file.txt".encode_utf16().collect::<Vec<_>>())
            .err()
            .expect("files are not directories");
        assert!(error.to_string().contains("not a directory"));
        assert!(Directory::root(&root.join("file.txt")).is_err());
        drop(dir);
        drop(sub);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(feature = "gui")]
    #[test]
    fn metadata_handle_opens_files_and_directories() {
        let root = std::env::temp_dir().join(format!("diskacre-handle-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::write(root.join("file.txt"), b"data").unwrap();
        assert!(metadata_handle(&root).is_ok());
        assert!(metadata_handle(&root.join("sub")).is_ok());
        assert!(metadata_handle(&root.join("file.txt")).is_ok());
        assert!(metadata_handle(Path::new("")).is_err());
        let _ = std::fs::remove_dir_all(&root);
    }

    fn temp_root(tag: &str) -> std::path::PathBuf {
        let root = std::env::temp_dir().join(format!("diskacre-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    /// Name, directory and reparse flags, size and attributes.
    type Seen = (String, bool, bool, i64, u32);

    fn collect(cursor: &mut Cursor, dir: &Directory, queries: &mut u64) -> Vec<Seen> {
        let mut seen = Vec::new();
        while let Some(listing) = cursor.fill(dir, queries).unwrap() {
            assert!(!listing.damaged);
            let (count, units) = (listing.len(), listing.units);
            let first = seen.len();
            seen.extend(listing.map(|entry| {
                (
                    String::from_utf16(entry.name).unwrap(),
                    entry.directory,
                    entry.reparse,
                    entry.len,
                    entry.attributes,
                )
            }));
            assert_eq!(seen.len() - first, count);
            let names = seen[first..].iter().map(|e| e.0.encode_utf16().count());
            assert_eq!(names.sum::<usize>(), units);
        }
        seen
    }

    #[test]
    fn cursor_enumerates_names_attributes_and_sizes() {
        let root = temp_root("cursor-basic");
        std::fs::create_dir(root.join("sub")).unwrap();
        std::fs::write(root.join("file.txt"), b"hello").unwrap();
        let dir = Directory::root(&root).unwrap();
        let mut cursor = Cursor::new();
        let mut queries = 0;
        let entries = collect(&mut cursor, &dir, &mut queries);
        assert!(queries >= 2, "expected a data query and a terminal query");
        assert_eq!(entries.len(), 2, "dot entries are not reported");
        let file = entries
            .iter()
            .find(|entry| entry.0 == "file.txt")
            .expect("file entry");
        assert!(!file.1);
        assert!(!file.2);
        assert_eq!(file.3, 5);
        assert_eq!(file.4 & FILE_ATTRIBUTE_DIRECTORY, 0);
        let sub = entries
            .iter()
            .find(|entry| entry.0 == "sub")
            .expect("directory entry");
        assert!(sub.1);
        assert!(!sub.2);
        assert_ne!(sub.4 & FILE_ATTRIBUTE_DIRECTORY, 0);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn query_outcome_only_treats_end_status_codes_as_end_of_directory() {
        const LEN: usize = 8192;
        assert_eq!(query_outcome(0, 128, LEN).unwrap(), Some(128));
        assert_eq!(query_outcome(0, LEN + 1, LEN).unwrap(), Some(LEN));
        assert_eq!(
            query_outcome(STATUS_BUFFER_OVERFLOW, 128, LEN).unwrap(),
            Some(128)
        );
        assert!(query_outcome(STATUS_BUFFER_OVERFLOW, 0, LEN).is_err());
        assert!(query_outcome(0, 0, LEN).is_err());
        assert_eq!(query_outcome(STATUS_NO_MORE_FILES, 0, LEN).unwrap(), None);
        assert_eq!(query_outcome(STATUS_NO_SUCH_FILE, 0, LEN).unwrap(), None);
        let denied = query_outcome(0xC000_0022_u32 as i32, 0, LEN).unwrap_err();
        assert!(denied.raw_os_error().is_some());
    }

    #[test]
    fn cursor_reports_a_too_small_buffer_as_an_error() {
        let root = temp_root("cursor-tiny");
        std::fs::write(root.join("file.txt"), b"data").unwrap();
        let dir = Directory::root(&root).unwrap();
        let mut cursor = Cursor::new();
        cursor.buffer = vec![0_u64; 1].into_boxed_slice();
        let mut queries = 0;
        let error = match cursor.fill(&dir, &mut queries) {
            Err(error) => error,
            Ok(_) => panic!("a tiny buffer must not look like the end of a directory"),
        };
        assert!(
            !error.to_string().is_empty(),
            "expected a structured directory query error"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn cursor_reports_an_empty_directory_without_entries() {
        let root = temp_root("cursor-empty");
        let dir = Directory::root(&root).unwrap();
        let mut cursor = Cursor::new();
        let mut queries = 0;
        assert!(collect(&mut cursor, &dir, &mut queries).is_empty());
        assert!(queries >= 2);
        assert!(cursor.fill(&dir, &mut queries).unwrap().is_none());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn cursor_enumerates_more_entries_than_one_buffer() {
        const COUNT: usize = 700;
        let root = temp_root("cursor-many");
        let long = "x".repeat(80);
        for index in 0..COUNT {
            let name = format!("f{index:04}-{long}");
            std::fs::write(root.join(name), b"abc").unwrap();
        }
        let dir = Directory::root(&root).unwrap();
        let mut cursor = Cursor::new();
        let mut queries = 0;
        let mut seen = std::collections::HashSet::new();
        for (name, directory, _, len, _) in collect(&mut cursor, &dir, &mut queries) {
            assert_eq!(len, 3);
            assert!(!directory);
            assert!(seen.insert(name), "duplicate entry");
        }
        assert_eq!(seen.len(), COUNT);
        assert!(
            queries >= 3,
            "expected multiple buffer fills, got {queries} queries"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn cursor_reset_restarts_the_enumeration() {
        let root = temp_root("cursor-reset");
        std::fs::write(root.join("a.txt"), b"a").unwrap();
        let dir = Directory::root(&root).unwrap();
        let mut cursor = Cursor::new();
        let mut queries = 0;
        let mut first = collect(&mut cursor, &dir, &mut queries);
        first.sort();
        cursor.reset();
        let mut second = collect(&mut cursor, &dir, &mut queries);
        second.sort();
        assert_eq!(first, second);
        assert!(first.iter().any(|entry| entry.0 == "a.txt"));
    }

    #[test]
    fn cursor_marks_reparse_points_from_entry_attributes() {
        let root = temp_root("cursor-reparse");
        let target = root.join("target");
        let link = root.join("link");
        std::fs::create_dir(&target).unwrap();
        // Junctions are created without extra privileges on Windows.
        let created = matches!(
            std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(&link)
                .arg(&target)
                .status(),
            Ok(status) if status.success()
        );
        if !created {
            let _ = std::fs::remove_dir_all(&root);
            return;
        }
        let dir = Directory::root(&root).unwrap();
        let mut cursor = Cursor::new();
        let mut queries = 0;
        let entries = collect(&mut cursor, &dir, &mut queries);
        let link_entry = entries.into_iter().find(|entry| entry.0 == "link");
        let (_, directory, reparse, _, attributes) = link_entry.expect("link entry");
        assert!(directory);
        assert!(reparse);
        assert_ne!(attributes & FILE_ATTRIBUTE_REPARSE_POINT, 0);
        let _ = std::fs::remove_dir(&link);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn open_with_default_app_rejects_empty_path() {
        let error = open_with_default_app(Path::new("")).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn open_with_default_app_rejects_nul_in_path() {
        let error = open_with_default_app(Path::new("a\0b")).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn shell_open_result_accepts_values_above_32_and_reports_code() {
        assert!(shell_open_result(33).is_ok());
        let error = shell_open_result(2).unwrap_err();
        assert!(error.to_string().contains("kod 2"), "unexpected: {error}");
    }

    #[test]
    fn local_drives_lists_sorted_unique_drive_roots() {
        let drives = local_drives();
        assert!(!drives.is_empty(), "expected at least one local drive");
        let mut previous: Option<u8> = None;
        for drive in &drives {
            let units: Vec<u16> = drive.encode_utf16().collect();
            assert_eq!(units.len(), 3, "drive root must have three units: {drive}");
            assert_eq!(units[1], u16::from(b':'));
            assert_eq!(units[2], u16::from(b'\\'));
            let letter = u8::try_from(units[0]).expect("drive letter is ASCII");
            assert!(letter.is_ascii_uppercase());
            if let Some(previous) = previous {
                assert!(letter > previous, "drives must be sorted and unique");
            }
            previous = Some(letter);
        }
    }
}
