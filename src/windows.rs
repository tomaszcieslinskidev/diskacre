use std::ffi::OsString;
use std::io;
use std::mem::{offset_of, size_of};
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::{Component, Path, Prefix};
use std::ptr;

use windows_sys::Wdk::Foundation::OBJECT_ATTRIBUTES;
use windows_sys::Wdk::Storage::FileSystem::{
    FILE_OPEN, FILE_OPEN_REPARSE_POINT, FILE_SYNCHRONOUS_IO_NONALERT, NtCreateFile,
};
use windows_sys::Win32::Foundation::{ERROR_NO_MORE_FILES, RtlNtStatusToDosError, UNICODE_STRING};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT, FILE_ATTRIBUTE_TAG_INFO,
    FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_FULL_DIR_INFO,
    FILE_LIST_DIRECTORY, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ,
    FILE_SHARE_WRITE, FileAttributeTagInfo, FileFullDirectoryInfo, GetDriveTypeW,
    GetFileInformationByHandleEx, GetLogicalDrives, SYNCHRONIZE,
};
use windows_sys::Win32::System::IO::IO_STATUS_BLOCK;
use windows_sys::Win32::System::WindowsProgramming::{DRIVE_FIXED, DRIVE_REMOVABLE};
use windows_sys::Win32::UI::Shell::ShellExecuteW;
use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

const ACCESS: u32 = FILE_LIST_DIRECTORY | FILE_READ_ATTRIBUTES | SYNCHRONIZE;
const SHARE: u32 = FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE;
const BUFFER_WORDS: usize = 8192;
const NAME_OFFSET: usize = offset_of!(FILE_FULL_DIR_INFO, FileName);
const ATTR_OFFSET: usize = offset_of!(FILE_FULL_DIR_INFO, FileAttributes);
const SIZE_OFFSET: usize = offset_of!(FILE_FULL_DIR_INFO, EndOfFile);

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

fn shell_open_result(code: isize) -> io::Result<()> {
    if code > 32 {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "ShellExecuteW zwróciło kod {code}"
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
    next: Option<usize>,
}

pub struct Entry<'a> {
    pub name: &'a [u16],
    pub directory: bool,
    pub reparse: bool,
    pub len: i64,
    pub attributes: u32,
}

impl Cursor {
    pub fn new() -> Self {
        Self {
            buffer: vec![0; BUFFER_WORDS].into_boxed_slice(),
            next: None,
        }
    }

    /// Restarts enumeration so the next call starts a new directory query.
    pub fn reset(&mut self) {
        self.next = None;
    }

    pub fn next(&mut self, dir: &Directory, queries: &mut u64) -> io::Result<Option<Entry<'_>>> {
        let byte_count = size_of_val(&*self.buffer);
        let offset = match self.next {
            Some(offset) => offset,
            None => {
                *queries += 1;
                // The allocation is writable, aligned and retained by this
                // cursor. No other worker enumerates this handle.
                let ok = unsafe {
                    GetFileInformationByHandleEx(
                        dir.0.as_raw_handle(),
                        FileFullDirectoryInfo,
                        self.buffer.as_mut_ptr().cast(),
                        byte_count as u32,
                    )
                };
                if ok == 0 {
                    let error = io::Error::last_os_error();
                    return if error.raw_os_error() == Some(ERROR_NO_MORE_FILES as i32) {
                        Ok(None)
                    } else {
                        Err(error)
                    };
                }
                0
            }
        };
        // Viewing the initialized u64 allocation as bytes is valid.
        let bytes = unsafe { std::slice::from_raw_parts(self.buffer.as_ptr().cast(), byte_count) };
        let (entry, next) = parse_entry(bytes, offset)?;
        self.next = next;
        Ok(Some(entry))
    }
}

fn parse_entry(bytes: &[u8], offset: usize) -> io::Result<(Entry<'_>, Option<usize>)> {
    let bad_record = || io::Error::new(io::ErrorKind::InvalidData, "invalid directory record");
    let row = bytes.get(offset..).ok_or_else(bad_record)?;
    if row.len() < NAME_OFFSET || !offset.is_multiple_of(align_of::<FILE_FULL_DIR_INFO>()) {
        return Err(bad_record());
    }
    let field = |index: usize| u32::from_ne_bytes(row[index..index + 4].try_into().unwrap());
    let step = field(offset_of!(FILE_FULL_DIR_INFO, NextEntryOffset)) as usize;
    let attributes = field(ATTR_OFFSET);
    let name_bytes = field(offset_of!(FILE_FULL_DIR_INFO, FileNameLength)) as usize;
    let end = NAME_OFFSET.checked_add(name_bytes).ok_or_else(bad_record)?;
    if name_bytes == 0 || !name_bytes.is_multiple_of(2) || end > row.len() {
        return Err(bad_record());
    }
    let next = if step == 0 {
        None
    } else {
        if step < end
            || step > row.len() - NAME_OFFSET
            || !step.is_multiple_of(align_of::<FILE_FULL_DIR_INFO>())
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
    let len = i64::from_ne_bytes(row[SIZE_OFFSET..SIZE_OFFSET + 8].try_into().unwrap());
    let entry = Entry {
        attributes,
        name,
        directory: attributes & FILE_ATTRIBUTE_DIRECTORY != 0,
        reparse: attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0,
        len,
    };
    Ok((entry, next))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_records_and_rejects_bad_offsets() {
        assert_eq!(NAME_OFFSET, 68, "FILE_FULL_DIR_INFO has a 68-byte header");
        let mut words = [0_u64; 32];
        // The aligned backing storage mirrors the Windows query buffer.
        let bytes = unsafe {
            std::slice::from_raw_parts_mut(words.as_mut_ptr().cast::<u8>(), size_of_val(&words))
        };
        let name_len = offset_of!(FILE_FULL_DIR_INFO, FileNameLength);
        let next_offset = offset_of!(FILE_FULL_DIR_INFO, NextEntryOffset);
        let step = (NAME_OFFSET + 2).next_multiple_of(align_of::<FILE_FULL_DIR_INFO>());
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
        let root =
            std::env::temp_dir().join(format!("analizator-dysku-windows-{}", std::process::id()));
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
        let root =
            std::env::temp_dir().join(format!("analizator-dysku-handle-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::write(root.join("file.txt"), b"data").unwrap();
        assert!(metadata_handle(&root).is_ok());
        assert!(metadata_handle(&root.join("sub")).is_ok());
        assert!(metadata_handle(&root.join("file.txt")).is_ok());
        assert!(metadata_handle(Path::new("")).is_err());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn reset_clears_the_pending_entry_offset() {
        let mut cursor = Cursor::new();
        cursor.next = Some(8);
        cursor.reset();
        assert!(cursor.next.is_none());
        cursor.next = Some(16);
        cursor.reset();
        assert!(cursor.next.is_none());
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
