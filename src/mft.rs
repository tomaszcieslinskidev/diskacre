//! Opt-in NTFS MFT backend.
//!
//! Reads the `$MFT` record stream directly from a local NTFS volume and builds
//! the same [`Tree`] shape as the Win32 scanner. The module is split into
//! testable layers: raw record parsing (with USA fixup), runlist/extent
//! mapping, an aligned volume reader, and tree construction over a record
//! source. Only the volume reader touches Windows I/O.

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::ffi::OsStr;
use std::io;
use std::mem::size_of;
use std::ops::Range;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::ptr;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{
    ERROR_ACCESS_DENIED, ERROR_IO_PENDING, GENERIC_READ, INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Security::{
    GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ATTRIBUTE_REPARSE_POINT, FILE_BEGIN, FILE_FLAG_NO_BUFFERING,
    FILE_FLAG_OVERLAPPED, FILE_SHARE_READ, FILE_SHARE_WRITE, GetDriveTypeW, GetVolumeInformationW,
    OPEN_EXISTING, ReadFile, SetFilePointerEx,
};
use windows_sys::Win32::System::IO::{
    CancelIoEx, CreateIoCompletionPort, DeviceIoControl, GetOverlappedResult,
    GetQueuedCompletionStatus, OVERLAPPED,
};
use windows_sys::Win32::System::Ioctl::{FSCTL_GET_NTFS_VOLUME_DATA, NTFS_VOLUME_DATA_BUFFER};
use windows_sys::Win32::System::Threading::{CreateEventW, GetCurrentProcess, OpenProcessToken};
use windows_sys::Win32::System::WindowsProgramming::{DRIVE_FIXED, DRIVE_REMOVABLE};

use crate::tree::{FileMeta, NodeId, Space, Tree, unix_seconds};

/// NTFS attribute type codes.
pub const ATTR_STANDARD_INFORMATION: u32 = 0x10;
pub const ATTR_ATTRIBUTE_LIST: u32 = 0x20;
pub const ATTR_FILE_NAME: u32 = 0x30;
pub const ATTR_DATA: u32 = 0x80;
pub const ATTR_REPARSE_POINT: u32 = 0xC0;

/// Non-resident attribute flags.
#[cfg_attr(not(test), allow(dead_code))]
pub const ATTR_FLAG_COMPRESSED: u16 = 0x0001;
#[cfg_attr(not(test), allow(dead_code))]
pub const ATTR_FLAG_ENCRYPTED: u16 = 0x4000;
#[cfg_attr(not(test), allow(dead_code))]
pub const ATTR_FLAG_SPARSE: u16 = 0x8000;

/// Record header flags.
pub const FILE_RECORD_IN_USE: u16 = 0x01;
pub const FILE_RECORD_DIRECTORY: u16 = 0x02;

/// Low 48 bits of a file reference hold the record number.
const RECORD_NUMBER_MASK: u64 = 0x0000_FFFF_FFFF_FFFF;
/// Fixed header size up to and including the record number field.
const RECORD_HEADER_MIN: usize = 0x30;
/// An attribute header is at least this large (type, length, non-resident,
/// name length/offset, flags, id).
const ATTR_HEADER_MIN: usize = 16;
const ATTR_END_MARKER: u32 = 0xFFFF_FFFF;

/// Cache block size for sequential MFT reads. A multiple of both record sizes.
const STREAM_BLOCK: u64 = 1 << 20;

/// Upper bound for a non-resident `$ATTRIBUTE_LIST` value read into memory.
const MAX_ATTRIBUTE_LIST_BYTES: u64 = 64 * 1024 * 1024;

// Win32 error codes used locally (avoid pulling more feature-gated names).
const WIN32_ERROR_INVALID_FUNCTION: i32 = 1;
const WIN32_ERROR_NOT_SUPPORTED: i32 = 50;

fn read_u16(bytes: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes([bytes[offset], bytes[offset + 1]])
}

fn read_u32(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes([
        bytes[offset],
        bytes[offset + 1],
        bytes[offset + 2],
        bytes[offset + 3],
    ])
}

fn read_u64(bytes: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes([
        bytes[offset],
        bytes[offset + 1],
        bytes[offset + 2],
        bytes[offset + 3],
        bytes[offset + 4],
        bytes[offset + 5],
        bytes[offset + 6],
        bytes[offset + 7],
    ])
}

fn decode_utf16(bytes: &[u8]) -> Vec<u16> {
    bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| u16::from_le_bytes(*pair))
        .collect()
}

/// Why a record slot does not produce a tree node.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordDefect {
    /// Header magic was neither `FILE` nor a recognised allocation marker
    /// (including all-zero regions and `BAAD`).
    BadMagic,
    /// Record is shorter than a valid header.
    Truncated,
    /// Record is marked as not in use.
    Free,
    /// Update sequence array offset/count is inconsistent with the record.
    BadUsa,
    /// A sector trailer did not contain the update sequence number.
    FixupMismatch,
    /// Attribute headers or values are malformed or out of bounds.
    BadAttribute,
}

/// Contiguous cluster run of a non-resident attribute.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Extent {
    /// First virtual cluster number covered by this run.
    pub vcn: u64,
    /// First logical cluster on the volume, or `None` for a sparse run.
    pub lcn: Option<u64>,
    /// Number of clusters covered.
    pub clusters: u64,
}

/// A parsed NTFS attribute record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attribute {
    pub kind: u32,
    pub flags: u16,
    /// Attribute name (empty for unnamed attributes); UTF-16 code units.
    pub name: Vec<u16>,
    pub resident: bool,
    /// Resident attribute value bytes (empty for non-resident attributes).
    pub value: Vec<u8>,
    pub lowest_vcn: u64,
    pub highest_vcn: u64,
    pub real_size: u64,
    pub allocated_size: u64,
    pub compressed_size: u64,
    /// Data runs of a non-resident attribute.
    pub runs: Vec<Extent>,
}

/// A fixed-up, parsed `FILE` record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileRecord {
    pub sequence: u16,
    pub link_count: u16,
    pub flags: u16,
    pub used: u32,
    pub allocated: u32,
    pub base_ref: u64,
    pub record_number: u32,
    pub attributes: Vec<Attribute>,
}

impl FileRecord {
    pub fn is_dir(&self) -> bool {
        self.flags & FILE_RECORD_DIRECTORY != 0
    }

    /// Whether this is an extension record belonging to a base record.
    pub fn is_extension(&self) -> bool {
        self.base_ref != 0
    }

    /// Splits `base_ref` into `(record number, sequence number)`.
    pub fn base_reference(&self) -> Option<(u64, u16)> {
        if self.base_ref == 0 {
            None
        } else {
            Some((
                self.base_ref & RECORD_NUMBER_MASK,
                (self.base_ref >> 48) as u16,
            ))
        }
    }
}

/// Parses a raw `FILE` record of any supported size, applying the USA fixup.
///
/// `bytes` is the full record (typically 1024 or 4096 bytes) and `sector_size`
/// comes from the NTFS volume data. The input is never modified.
pub fn parse_record(bytes: &[u8], sector_size: u32) -> Result<FileRecord, RecordDefect> {
    let mut copy = bytes.to_vec();
    let range = fixup(&mut copy, sector_size)?;
    parse_fixed(&copy, range)
}

fn fixup(bytes: &mut [u8], sector_size: u32) -> Result<Range<usize>, RecordDefect> {
    if bytes.len() < RECORD_HEADER_MIN {
        return Err(RecordDefect::Truncated);
    }
    if &bytes[0..4] != b"FILE" {
        return Err(RecordDefect::BadMagic);
    }
    let flags = read_u16(bytes, 0x16);
    if flags & FILE_RECORD_IN_USE == 0 {
        return Err(RecordDefect::Free);
    }
    let usa_offset = read_u16(bytes, 0x04) as usize;
    let usa_count = read_u16(bytes, 0x06) as usize;
    let first_attr = read_u16(bytes, 0x14) as usize;
    let used = read_u32(bytes, 0x18);
    let allocated = read_u32(bytes, 0x1C);

    let sector = sector_size as usize;
    if sector < 2 || usa_count == 0 || sector < usa_count.saturating_mul(2) {
        return Err(RecordDefect::BadUsa);
    }
    if usa_offset < RECORD_HEADER_MIN || !usa_offset.is_multiple_of(2) {
        return Err(RecordDefect::BadUsa);
    }
    let usa_end = usa_offset
        .checked_add(usa_count.checked_mul(2).ok_or(RecordDefect::BadUsa)?)
        .ok_or(RecordDefect::BadUsa)?;
    if usa_end > bytes.len() {
        return Err(RecordDefect::BadUsa);
    }

    let data = bytes;
    let usn = read_u16(data, usa_offset);
    for k in 1..usa_count {
        let trailer = k
            .checked_mul(sector)
            .and_then(|end| end.checked_sub(2))
            .ok_or(RecordDefect::BadUsa)?;
        let trailer_end = trailer.checked_add(2).ok_or(RecordDefect::BadUsa)?;
        if trailer_end > data.len() {
            return Err(RecordDefect::BadUsa);
        }
        if read_u16(data, trailer) != usn {
            return Err(RecordDefect::FixupMismatch);
        }
        let replacement = read_u16(data, usa_offset + 2 * k);
        data[trailer..trailer_end].copy_from_slice(&replacement.to_le_bytes());
    }

    if first_attr < RECORD_HEADER_MIN || first_attr > data.len() || !first_attr.is_multiple_of(8) {
        return Err(RecordDefect::BadAttribute);
    }
    let used = used as usize;
    let allocated = allocated as usize;
    if allocated < RECORD_HEADER_MIN
        || allocated > data.len()
        || used < first_attr
        || used > allocated
    {
        return Err(RecordDefect::BadAttribute);
    }
    Ok(first_attr..used)
}

fn visit_attrs<'a>(
    data: &'a [u8],
    range: Range<usize>,
    mut visit: impl FnMut(u32, &'a [u8]) -> Result<(), RecordDefect>,
) -> Result<(), RecordDefect> {
    let end = range.end;
    let mut offset = range.start;
    let mut terminated = false;
    while offset + 4 <= end {
        let kind = read_u32(data, offset);
        if kind == ATTR_END_MARKER {
            terminated = true;
            break;
        }
        if offset + ATTR_HEADER_MIN > end {
            return Err(RecordDefect::BadAttribute);
        }
        let length = read_u32(data, offset + 4) as usize;
        if length < ATTR_HEADER_MIN || !length.is_multiple_of(8) {
            return Err(RecordDefect::BadAttribute);
        }
        let attr_end = offset
            .checked_add(length)
            .ok_or(RecordDefect::BadAttribute)?;
        if attr_end > end || attr_end > data.len() {
            return Err(RecordDefect::BadAttribute);
        }
        visit(kind, &data[offset..attr_end])?;
        offset = attr_end;
    }
    if !terminated {
        return Err(RecordDefect::BadAttribute);
    }
    Ok(())
}

fn parse_fixed(data: &[u8], range: Range<usize>) -> Result<FileRecord, RecordDefect> {
    let mut attributes = Vec::new();
    visit_attrs(data, range, |kind, attr| {
        attributes.push(parse_attribute(kind, attr)?);
        Ok(())
    })?;
    Ok(FileRecord {
        sequence: read_u16(data, 0x10),
        link_count: read_u16(data, 0x12),
        flags: read_u16(data, 0x16),
        used: read_u32(data, 0x18),
        allocated: read_u32(data, 0x1c),
        base_ref: read_u64(data, 0x20),
        record_number: read_u32(data, 0x2c),
        attributes,
    })
}

// The quick path needs only a borrowed view. Materialize owned names,
// values and runs exclusively for records using the full parser.
struct AttributeView<'a> {
    name: &'a [u8],
    value: &'a [u8],
    resident: bool,
    lowest_vcn: u64,
    highest_vcn: u64,
    real_size: u64,
    allocated_size: u64,
    compressed_size: u64,
}

fn parse_attribute(kind: u32, attr: &[u8]) -> Result<Attribute, RecordDefect> {
    let mut runs = Vec::new();
    let view = inspect_attribute(attr, |run| runs.push(run))?;
    Ok(Attribute {
        kind,
        flags: read_u16(attr, 0x0c),
        name: decode_utf16(view.name),
        resident: view.resident,
        value: view.value.to_vec(),
        lowest_vcn: view.lowest_vcn,
        highest_vcn: view.highest_vcn,
        real_size: view.real_size,
        allocated_size: view.allocated_size,
        compressed_size: view.compressed_size,
        runs,
    })
}

fn inspect_attribute(
    attr: &[u8],
    emit: impl FnMut(Extent),
) -> Result<AttributeView<'_>, RecordDefect> {
    let len = attr.len();
    if len < ATTR_HEADER_MIN {
        return Err(RecordDefect::BadAttribute);
    }
    let nonresident = attr[0x08] != 0;
    // NTFS counts UTF-16 code units, but offsets and record lengths are bytes.
    let name_len = usize::from(attr[0x09]) * 2;
    let name_off = if name_len == 0 {
        0
    } else {
        read_u16(attr, 0x0A) as usize
    };
    let min_header = if nonresident { 0x40 } else { 0x18 };
    if len < min_header {
        return Err(RecordDefect::BadAttribute);
    }
    if name_len != 0 && (!name_off.is_multiple_of(2) || name_off < min_header) {
        return Err(RecordDefect::BadAttribute);
    }
    let name_end = name_off
        .checked_add(name_len)
        .ok_or(RecordDefect::BadAttribute)?;
    if name_end > len {
        return Err(RecordDefect::BadAttribute);
    }
    let name = &attr[name_off..name_end];

    if !nonresident {
        let value_len = read_u32(attr, 0x10) as usize;
        let value_off = read_u16(attr, 0x14) as usize;
        let value_end = value_off
            .checked_add(value_len)
            .ok_or(RecordDefect::BadAttribute)?;
        if value_end > len || value_off > len {
            return Err(RecordDefect::BadAttribute);
        }
        if value_len > 0 && value_off < min_header.max(name_end) {
            return Err(RecordDefect::BadAttribute);
        }
        return Ok(AttributeView {
            name,
            resident: true,
            value: &attr[value_off..value_end],
            lowest_vcn: 0,
            highest_vcn: 0,
            real_size: 0,
            allocated_size: 0,
            compressed_size: 0,
        });
    }

    if len < 0x40 {
        return Err(RecordDefect::BadAttribute);
    }
    let lowest_vcn = read_u64(attr, 0x10);
    let highest_vcn = read_u64(attr, 0x18);
    let run_off = read_u16(attr, 0x20) as usize;
    let allocated_size = read_u64(attr, 0x28);
    let real_size = read_u64(attr, 0x30);
    let compressed_size = if run_off >= 0x48 && len >= 0x48 {
        read_u64(attr, 0x40)
    } else {
        0
    };
    if highest_vcn < lowest_vcn || run_off < min_header.max(name_end) || run_off >= len {
        return Err(RecordDefect::BadAttribute);
    }
    let next_vcn = walk_runs(&attr[run_off..], lowest_vcn, emit)?;
    // NTFS uses signed -1 as the last VCN of an empty nonresident stream.
    // Accept it only for a zero-length base extent with no mapping pairs.
    let expected_end = match highest_vcn {
        u64::MAX
            if lowest_vcn == 0
                && real_size == 0
                && allocated_size == 0
                && read_u64(attr, 0x38) == 0
                && next_vcn == lowest_vcn =>
        {
            0
        }
        last => last.checked_add(1).ok_or(RecordDefect::BadAttribute)?,
    };
    if next_vcn != expected_end {
        return Err(RecordDefect::BadAttribute);
    }
    Ok(AttributeView {
        name,
        resident: false,
        value: &[],
        lowest_vcn,
        highest_vcn,
        real_size,
        allocated_size,
        compressed_size,
    })
}

/// Decodes a non-resident data runlist starting at `lowest_vcn`.
///
/// Stops at the zero terminator; a missing terminator, truncated run, zero
/// length or negative/overflowing LCN is rejected.
#[cfg(test)]
pub fn parse_runlist(bytes: &[u8], lowest_vcn: u64) -> Result<Vec<Extent>, RecordDefect> {
    let mut extents = Vec::new();
    walk_runs(bytes, lowest_vcn, |run| extents.push(run))?;
    Ok(extents)
}
fn walk_runs(
    bytes: &[u8],
    lowest_vcn: u64,
    mut emit: impl FnMut(Extent),
) -> Result<u64, RecordDefect> {
    let mut pos = 0usize;
    let mut vcn = lowest_vcn;
    let mut previous_lcn = 0i64;
    loop {
        let header = *bytes.get(pos).ok_or(RecordDefect::BadAttribute)?;
        pos += 1;
        if header == 0 {
            break;
        }
        let length_len = (header & 0x0F) as usize;
        let offset_len = (header >> 4) as usize;
        if length_len == 0 || length_len > 8 || offset_len > 8 {
            return Err(RecordDefect::BadAttribute);
        }
        let run_end = pos
            .checked_add(length_len)
            .and_then(|end| end.checked_add(offset_len))
            .ok_or(RecordDefect::BadAttribute)?;
        if run_end > bytes.len() {
            return Err(RecordDefect::BadAttribute);
        }
        let mut length = 0u64;
        for (index, &byte) in bytes[pos..pos + length_len].iter().enumerate() {
            length |= u64::from(byte) << (8 * index);
        }
        pos += length_len;
        if length == 0 {
            return Err(RecordDefect::BadAttribute);
        }
        let lcn = if offset_len == 0 {
            None
        } else {
            let mut raw = 0u64;
            for (index, &byte) in bytes[pos..pos + offset_len].iter().enumerate() {
                raw |= u64::from(byte) << (8 * index);
            }
            pos += offset_len;
            let bits = offset_len * 8;
            let signed = if bits < 64 && (raw & (1u64 << (bits - 1))) != 0 {
                (raw | (!0u64 << bits)) as i64
            } else {
                raw as i64
            };
            let next = previous_lcn
                .checked_add(signed)
                .ok_or(RecordDefect::BadAttribute)?;
            if next < 0 {
                return Err(RecordDefect::BadAttribute);
            }
            previous_lcn = next;
            Some(next as u64)
        };
        let next_vcn = vcn.checked_add(length).ok_or(RecordDefect::BadAttribute)?;
        emit(Extent {
            vcn,
            lcn,
            clusters: length,
        });
        vcn = next_vcn;
    }
    Ok(vcn)
}

/// File attributes stored in the `$STANDARD_INFORMATION` value.
pub fn standard_info_flags(attributes: &[Attribute]) -> Option<u32> {
    attributes
        .iter()
        .find(|attr| {
            attr.kind == ATTR_STANDARD_INFORMATION && attr.name.is_empty() && attr.resident
        })
        .filter(|attr| attr.value.len() >= 0x24)
        .map(|attr| read_u32(&attr.value, 0x20))
}

/// Logical size of the unnamed `$DATA` stream across the given attributes.
///
/// Named data streams (alternate data streams) are ignored. Sparse,
/// compressed and encrypted attributes still report their logical end of file.
pub fn unnamed_data_size(attributes: &[Attribute]) -> Option<u64> {
    let mut resident_size = None;
    let mut nonresident: Vec<(u64, u64)> = Vec::new();
    for attr in attributes {
        if attr.kind != ATTR_DATA || !attr.name.is_empty() {
            continue;
        }
        if attr.resident {
            if resident_size.is_none() {
                resident_size = Some(attr.value.len() as u64);
            }
        } else {
            nonresident.push((attr.lowest_vcn, attr.real_size));
        }
    }
    if !nonresident.is_empty() {
        if let Some((_, size)) = nonresident.iter().find(|(vcn, _)| *vcn == 0) {
            return Some(*size);
        }
        nonresident.sort_by_key(|(vcn, _)| *vcn);
        return Some(nonresident[0].1);
    }
    resident_size
}

/// Modification time and allocation of the unnamed stream, matching what a
/// directory query reports for the same file.
fn file_meta(attributes: &[Attribute]) -> FileMeta {
    let modified = attributes
        .iter()
        .find(|attr| attr.kind == ATTR_STANDARD_INFORMATION && attr.name.is_empty())
        .filter(|attr| attr.value.len() >= 0x10)
        .map_or(0, |attr| unix_seconds(read_u64(&attr.value, 8) as i64));
    let allocated = attributes
        .iter()
        .find(|attr| attr.kind == ATTR_DATA && attr.name.is_empty() && attr.lowest_vcn == 0)
        .and_then(|attr| {
            stream_allocation(
                attr.resident,
                attr.flags,
                attr.value.len(),
                attr.allocated_size,
                attr.compressed_size,
            )
        });
    FileMeta {
        attributes: standard_info_flags(attributes).unwrap_or(0),
        modified,
        space: Space::new(allocated),
    }
}

fn stream_allocation(
    resident: bool,
    flags: u16,
    value_len: usize,
    allocated: u64,
    compressed: u64,
) -> Option<u64> {
    if resident {
        return (value_len as u64).checked_next_multiple_of(8);
    }
    // Sparse and compressed streams keep the real cluster count separately.
    Some(if flags & (ATTR_FLAG_COMPRESSED | ATTR_FLAG_SPARSE) != 0 {
        compressed
    } else {
        allocated
    })
}

/// A parsed `$FILE_NAME` attribute value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileNameValue {
    pub parent_record: u64,
    pub parent_sequence: u16,
    pub real_size: u64,
    pub flags: u32,
    pub namespace: u8,
    pub name: Vec<u16>,
}

/// Parses a `$FILE_NAME` value of at least 0x42 bytes.
pub fn parse_file_name(value: &[u8]) -> Option<FileNameValue> {
    if value.len() < 0x42 {
        return None;
    }
    let parent_ref = read_u64(value, 0x00);
    let real_size = read_u64(value, 0x30);
    let flags = read_u32(value, 0x38);
    let name_len = value[0x40] as usize;
    let namespace = value[0x41];
    if name_len == 0 || name_len > 255 {
        return None;
    }
    let name_bytes = name_len.checked_mul(2)?;
    let end = 0x42usize.checked_add(name_bytes)?;
    if end > value.len() {
        return None;
    }
    Some(FileNameValue {
        parent_record: parent_ref & RECORD_NUMBER_MASK,
        parent_sequence: (parent_ref >> 48) as u16,
        real_size,
        flags,
        namespace,
        name: decode_utf16(&value[0x42..end]),
    })
}

fn valid_name(name: &[u16], namespace: u8) -> bool {
    if name.is_empty() || name.len() > 255 || name.contains(&0) {
        return false;
    }
    let separators = [u16::from(b'\\'), u16::from(b'/'), u16::from(b':')];
    !(namespace == 0 && separators.iter().any(|separator| name.contains(separator)))
}

/// Volume geometry reported by `FSCTL_GET_NTFS_VOLUME_DATA`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VolumeGeometry {
    pub bytes_per_sector: u32,
    pub bytes_per_cluster: u32,
    pub record_size: u32,
    pub mft_start_lcn: u64,
    pub mft_valid_data_length: u64,
    pub volume_bytes: u64,
}

impl VolumeGeometry {
    /// Validates the raw NTFS volume data fields.
    pub fn from_ntfs_data(
        bytes_per_sector: u32,
        bytes_per_cluster: u32,
        record_size: u32,
        mft_start_lcn: i64,
        mft_valid_data_length: i64,
        number_sectors: i64,
    ) -> Result<Self, String> {
        if !bytes_per_sector.is_power_of_two() || !(512..=4096).contains(&bytes_per_sector) {
            return Err(format!("BytesPerSector={bytes_per_sector}"));
        }
        if !bytes_per_cluster.is_power_of_two()
            || bytes_per_cluster < bytes_per_sector
            || bytes_per_cluster > 2 * 1024 * 1024
        {
            return Err(format!("BytesPerCluster={bytes_per_cluster}"));
        }
        if !matches!(record_size, 1024 | 4096) {
            return Err(format!("BytesPerFileRecordSegment={record_size}"));
        }
        if mft_start_lcn < 0 {
            return Err(format!("MftStartLcn={mft_start_lcn}"));
        }
        if mft_valid_data_length <= 0 || mft_valid_data_length % i64::from(record_size) != 0 {
            return Err(format!("MftValidDataLength={mft_valid_data_length}"));
        }
        let valid_length = mft_valid_data_length as u64;
        if number_sectors <= 0 {
            return Err(format!("NumberSectors={number_sectors}"));
        }
        let volume_bytes = (number_sectors as u64)
            .checked_mul(u64::from(bytes_per_sector))
            .ok_or_else(|| "volume size overflow".to_owned())?;
        let start_offset = (mft_start_lcn as u64)
            .checked_mul(u64::from(bytes_per_cluster))
            .ok_or_else(|| "MftStartLcn overflow".to_owned())?;
        if start_offset
            .checked_add(valid_length)
            .is_none_or(|end| end > volume_bytes)
        {
            return Err("$MFT lies outside the volume".into());
        }
        Ok(Self {
            bytes_per_sector,
            bytes_per_cluster,
            record_size,
            mft_start_lcn: mft_start_lcn as u64,
            mft_valid_data_length: valid_length,
            volume_bytes,
        })
    }
}

/// Sector-aligned byte source for the raw volume.
pub trait VolumeIo {
    /// Reads exactly `buf.len()` bytes at `offset`; both are multiples of the
    /// sector size.
    fn read_aligned(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<()>;
    // Implementations may hand the completed transfer directly to the parser.
    fn direct_block(
        &mut self,
        _offset: u64,
        _len: usize,
        _next: Option<(u64, usize)>,
    ) -> io::Result<Option<&mut [u8]>> {
        Ok(None)
    }
    fn prefetch(&mut self, _offset: u64, _len: usize) -> io::Result<()> {
        Ok(())
    }
}

/// Heap buffer aligned for unbuffered volume reads.
struct AlignedBuffer {
    ptr: std::ptr::NonNull<u8>,
    layout: std::alloc::Layout,
}

impl AlignedBuffer {
    fn new(len: usize, align: usize) -> io::Result<Self> {
        let size = len.max(1);
        let align = align.max(1).next_power_of_two();
        let layout = std::alloc::Layout::from_size_align(size, align)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid buffer layout"))?;
        // SAFETY: `layout` has non-zero size and a valid power-of-two align.
        // `alloc_zeroed` initializes the whole buffer so `as_mut_slice` never
        // creates a reference to uninitialized memory. The allocation is owned
        // by this struct and released in `Drop`.
        let raw = unsafe { std::alloc::alloc_zeroed(layout) };
        let ptr = std::ptr::NonNull::new(raw)
            .ok_or_else(|| io::Error::other("aligned buffer allocation failed"))?;
        Ok(Self { ptr, layout })
    }

    fn len(&self) -> usize {
        self.layout.size()
    }

    fn as_mut_slice(&mut self) -> &mut [u8] {
        // SAFETY: the pointer owns `layout.size()` initialized-capable bytes
        // and is valid for the lifetime of `&mut self`.
        unsafe { std::slice::from_raw_parts_mut(self.ptr.as_ptr(), self.len()) }
    }
}

impl Drop for AlignedBuffer {
    fn drop(&mut self) {
        // SAFETY: the pointer came from `alloc` with the same layout.
        unsafe { std::alloc::dealloc(self.ptr.as_ptr(), self.layout) };
    }
}

// One outstanding request per worker. The request and its destination stay
// at stable addresses until completion, including early exits and unwinding.
struct AsyncVolume {
    handle: OwnedHandle,
    event: OwnedHandle,
    request: Box<std::cell::UnsafeCell<OVERLAPPED>>,
    buffer: AlignedBuffer,
    ready: AlignedBuffer,
    pending: Option<(u64, usize)>,
    sector: usize,
}

impl AsyncVolume {
    fn new(handle: OwnedHandle, sector: u32) -> io::Result<Self> {
        // SAFETY: unnamed manual-reset event, no inherited handles.
        let raw = unsafe { CreateEventW(ptr::null(), 1, 0, ptr::null()) };
        if raw.is_null() {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: successful CreateEventW transfers one owned handle.
        let event = unsafe { OwnedHandle::from_raw_handle(raw) };
        Ok(Self {
            handle,
            event,
            request: Box::new(std::cell::UnsafeCell::new(OVERLAPPED::default())),
            buffer: AlignedBuffer::new(STREAM_BLOCK as usize, 4096)?,
            ready: AlignedBuffer::new(STREAM_BLOCK as usize, 4096)?,
            pending: None,
            sector: sector as usize,
        })
    }

    fn submit(&mut self, offset: u64, len: usize) -> io::Result<()> {
        assert!(self.pending.is_none());
        if !offset.is_multiple_of(self.sector as u64)
            || !len.is_multiple_of(self.sector)
            || len > u32::MAX as usize
            || offset > i64::MAX as u64
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid async volume range",
            ));
        }
        if self.buffer.len() < len {
            self.buffer = AlignedBuffer::new(len, 4096)?;
        }
        let op = self.request.get_mut();
        *op = OVERLAPPED {
            hEvent: self.event.as_raw_handle(),
            ..Default::default()
        };
        op.Anonymous.Anonymous.Offset = offset as u32;
        op.Anonymous.Anonymous.OffsetHigh = (offset >> 32) as u32;
        // SAFETY: unique idle request. Windows resets the event on submission.
        // No access to either allocation is allowed until finish() returns.
        let ok = unsafe {
            ReadFile(
                self.handle.as_raw_handle(),
                self.buffer.ptr.as_ptr(),
                len as u32,
                ptr::null_mut(),
                self.request.get(),
            )
        };
        if ok == 0 {
            let error = io::Error::last_os_error();
            if error.raw_os_error() != Some(ERROR_IO_PENDING as i32) {
                return Err(error);
            }
        }
        self.pending = Some((offset, len));
        Ok(())
    }

    fn finish(&mut self) -> io::Result<()> {
        let Some((_, len)) = self.pending else {
            return Ok(());
        };
        let mut read = 0;
        // SAFETY: the handle, event, OVERLAPPED and buffer remain live through
        // this blocking completion, whether the read succeeded or was cancelled.
        let ok = unsafe {
            GetOverlappedResult(
                self.handle.as_raw_handle(),
                self.request.get(),
                &mut read,
                1,
            )
        };
        self.pending = None;
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        if read as usize != len {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "short async MFT read",
            ));
        }
        Ok(())
    }
}

impl Drop for AsyncVolume {
    fn drop(&mut self) {
        if self.pending.is_some() {
            // SAFETY: cancel only our own pending request, then drain even if
            // CancelIoEx lost a race with normal completion.
            unsafe {
                CancelIoEx(self.handle.as_raw_handle(), self.request.get());
            }
            let _ = self.finish();
        }
    }
}

impl AsyncVolume {
    fn complete_range(&mut self, offset: u64, len: usize) -> io::Result<()> {
        if self.pending != Some((offset, len)) {
            self.finish()?;
            self.submit(offset, len)?;
        }
        self.finish()
    }
}

impl VolumeIo for AsyncVolume {
    fn direct_block(
        &mut self,
        offset: u64,
        len: usize,
        next: Option<(u64, usize)>,
    ) -> io::Result<Option<&mut [u8]>> {
        self.complete_range(offset, len)?;
        // Both allocations stay put. Only the idle buffer can be given to
        // Windows while the parser applies fixups to the completed one.
        std::mem::swap(&mut self.buffer, &mut self.ready);
        if let Some((pos, size)) = next {
            self.submit(pos, size)?;
        }
        Ok(Some(&mut self.ready.as_mut_slice()[..len]))
    }
    fn prefetch(&mut self, offset: u64, len: usize) -> io::Result<()> {
        self.submit(offset, len)
    }
    fn read_aligned(&mut self, offset: u64, out: &mut [u8]) -> io::Result<()> {
        if out.is_empty() {
            return Ok(());
        }
        self.complete_range(offset, out.len())?;
        out.copy_from_slice(&self.buffer.as_mut_slice()[..out.len()]);
        Ok(())
    }
}

/// Raw NTFS volume handle with unbuffered aligned reads.
struct NtfsVolume {
    handle: OwnedHandle,
    sector: u32,
    buffer: Option<AlignedBuffer>,
}

impl NtfsVolume {
    fn new(handle: OwnedHandle, sector: u32) -> Self {
        Self {
            handle,
            sector,
            buffer: None,
        }
    }

    fn prepare(&mut self, len: usize) -> io::Result<&mut [u8]> {
        let need = self.buffer.as_ref().is_none_or(|buffer| buffer.len() < len);
        if need {
            let align = (self.sector as usize).max(4096);
            self.buffer = Some(AlignedBuffer::new(len, align)?);
        }
        Ok(self
            .buffer
            .as_mut()
            .expect("buffer allocated")
            .as_mut_slice())
    }
}

impl VolumeIo for NtfsVolume {
    fn read_aligned(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        if buf.is_empty() {
            return Ok(());
        }
        let sector = self.sector as usize;
        if !offset.is_multiple_of(sector as u64) || !buf.len().is_multiple_of(sector) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "unaligned volume read",
            ));
        }
        let offset_i64 = i64::try_from(offset)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "volume offset too large"))?;
        let target_len = buf.len();
        let handle = self.handle.as_raw_handle();
        {
            let target = self.prepare(target_len)?;
            // SAFETY: the handle is a valid owned volume handle; no overlapped
            // I/O is used and the pointer arguments are valid for the call.
            let moved =
                unsafe { SetFilePointerEx(handle, offset_i64, ptr::null_mut(), FILE_BEGIN) };
            if moved == 0 {
                return Err(io::Error::last_os_error());
            }
            let mut total = 0usize;
            while total < target_len {
                let remaining = target_len - total;
                let mut read = 0u32;
                // SAFETY: `target[total..]` is valid writable memory in the
                // aligned buffer; `read` is a valid out pointer.
                let ok = unsafe {
                    ReadFile(
                        handle,
                        target[total..].as_mut_ptr(),
                        remaining as u32,
                        &mut read,
                        ptr::null_mut(),
                    )
                };
                if ok == 0 {
                    return Err(io::Error::last_os_error());
                }
                if read == 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "volume read returned no data",
                    ));
                }
                total += read as usize;
            }
        }
        let target = self.buffer.as_ref().expect("buffer allocated");
        // SAFETY: the buffer was fully initialized by the loop above.
        let filled = unsafe { std::slice::from_raw_parts(target.ptr.as_ptr(), target_len) };
        buf.copy_from_slice(filled);
        Ok(())
    }
}

/// Locates the extent containing `vcn` in a sorted, non-overlapping list.
fn find_extent(extents: &[Extent], vcn: u64) -> Option<&Extent> {
    let index = extents.partition_point(|extent| extent.vcn <= vcn);
    if index == 0 {
        return None;
    }
    let extent = &extents[index - 1];
    let end = extent.vcn.checked_add(extent.clusters)?;
    (vcn < end).then_some(extent)
}

/// Reads `out.len()` physical bytes starting at `offset`, widening the request
/// to sector boundaries because the volume handle uses `FILE_FLAG_NO_BUFFERING`.
fn read_physical_aligned<V: VolumeIo>(
    volume: &mut V,
    sector: u64,
    offset: u64,
    out: &mut [u8],
    scratch: &mut Vec<u8>,
) -> io::Result<()> {
    if out.is_empty() {
        return Ok(());
    }
    if sector < 2 || !sector.is_power_of_two() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid sector size",
        ));
    }
    let mask = sector - 1;
    let aligned_start = offset & !mask;
    let end = offset
        .checked_add(out.len() as u64)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "read offset overflow"))?;
    let aligned_end = end
        .checked_add(mask)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "read offset overflow"))?
        & !mask;
    let aligned_len = usize::try_from(aligned_end - aligned_start)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "read length overflow"))?;
    if aligned_len == out.len() {
        return volume.read_aligned(offset, out);
    }
    scratch.resize(aligned_len, 0);
    volume.read_aligned(aligned_start, scratch)?;
    let delta = (offset - aligned_start) as usize;
    out.copy_from_slice(&scratch[delta..delta + out.len()]);
    Ok(())
}

/// Reads one whole record at `index` from the `$MFT` stream mapped by `extents`.
fn read_mapped_record<V: VolumeIo>(
    volume: &mut V,
    geometry: &VolumeGeometry,
    extents: &[Extent],
    index: u64,
    out: &mut [u8],
    scratch: &mut Vec<u8>,
) -> io::Result<bool> {
    let record_size = u64::from(geometry.record_size);
    if out.len() as u64 != record_size {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "record buffer size mismatch",
        ));
    }
    let start = index
        .checked_mul(record_size)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "record index overflow"))?;
    let end = start
        .checked_add(record_size)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "record index overflow"))?;
    if end > geometry.mft_valid_data_length {
        return Ok(false);
    }
    let cluster = u64::from(geometry.bytes_per_cluster);
    let sector = u64::from(geometry.bytes_per_sector);
    let mut stream_offset = start;
    let mut filled = 0usize;
    while filled < out.len() {
        let vcn = stream_offset / cluster;
        let Some(extent) = find_extent(extents, vcn).copied() else {
            return Ok(false);
        };
        let extent_start = extent
            .vcn
            .checked_mul(cluster)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "VCN overflow"))?;
        let extent_end = extent
            .vcn
            .checked_add(extent.clusters)
            .and_then(|end| end.checked_mul(cluster))
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "VCN overflow"))?;
        let chunk = (out.len() - filled).min((extent_end - stream_offset) as usize);
        let Some(lcn) = extent.lcn else {
            return Ok(false);
        };
        let physical = lcn
            .checked_mul(cluster)
            .and_then(|base| base.checked_add(stream_offset - extent_start))
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "LCN overflow"))?;
        read_physical_aligned(
            volume,
            sector,
            physical,
            &mut out[filled..filled + chunk],
            scratch,
        )?;
        stream_offset += chunk as u64;
        filled += chunk;
    }
    Ok(true)
}

/// Reads the logical value of a non-resident attribute through its own runs.
///
/// Used for `$ATTRIBUTE_LIST`, whose data resides in regular volume clusters
/// (LCNs from the runlist) rather than in the `$MFT` stream. Sparse runs read
/// as zeros. Every run is bounds-checked against `volume_bytes`; the result is
/// capped by [`MAX_ATTRIBUTE_LIST_BYTES`].
fn read_nonresident_value<V: VolumeIo>(
    volume: &mut V,
    sector: u64,
    cluster: u64,
    volume_bytes: u64,
    attr: &Attribute,
) -> io::Result<Vec<u8>> {
    let invalid = |message: &str| io::Error::new(io::ErrorKind::InvalidData, message.to_owned());
    if attr.resident {
        return Err(invalid("attribute is resident"));
    }
    if attr.lowest_vcn != 0 {
        return Err(invalid("non-resident attribute does not start at VCN 0"));
    }
    let size = attr.real_size;
    if size == 0 || size > MAX_ATTRIBUTE_LIST_BYTES {
        return Err(invalid("non-resident attribute size out of range"));
    }
    let len = usize::try_from(size).map_err(|_| invalid("attribute size overflow"))?;
    let mut data = vec![0u8; len];
    let mut scratch = Vec::new();
    let mut covered = 0u64;
    let mut filled = 0usize;
    for extent in &attr.runs {
        let extent_start = extent
            .vcn
            .checked_mul(cluster)
            .ok_or_else(|| invalid("run VCN overflow"))?;
        let extent_end = extent
            .vcn
            .checked_add(extent.clusters)
            .and_then(|end| end.checked_mul(cluster))
            .ok_or_else(|| invalid("run VCN overflow"))?;
        if extent_start != covered {
            return Err(invalid("attribute runs are not contiguous"));
        }
        covered = extent_end;
        if extent_start >= size {
            break;
        }
        let chunk_end = extent_end.min(size);
        let chunk_len = (chunk_end - extent_start) as usize;
        let out_start = extent_start as usize;
        if let Some(lcn) = extent.lcn {
            let physical = lcn
                .checked_mul(cluster)
                .ok_or_else(|| invalid("run LCN overflow"))?;
            let physical_end = extent
                .clusters
                .checked_mul(cluster)
                .and_then(|length| physical.checked_add(length))
                .ok_or_else(|| invalid("run LCN overflow"))?;
            if physical_end > volume_bytes {
                return Err(invalid("attribute run lies outside the volume"));
            }
            read_physical_aligned(
                volume,
                sector,
                physical,
                &mut data[out_start..out_start + chunk_len],
                &mut scratch,
            )?;
        }
        filled = out_start + chunk_len;
        if filled >= len {
            break;
        }
    }
    if filled < len {
        return Err(invalid("attribute runs do not cover its real size"));
    }
    Ok(data)
}

/// Collects and validates the `$MFT` extents from unnamed `$DATA` attributes.
fn collect_extents(
    attributes: &[Attribute],
    geometry: &VolumeGeometry,
) -> Result<Vec<Extent>, String> {
    let cluster = u64::from(geometry.bytes_per_cluster);
    let mut all = Vec::new();
    let mut found = false;
    for attr in attributes {
        if attr.kind != ATTR_DATA || !attr.name.is_empty() {
            continue;
        }
        found = true;
        if attr.resident {
            return Err("$MFT $DATA is resident".into());
        }
        all.extend(attr.runs.iter().copied());
    }
    if !found || all.is_empty() {
        return Err("$MFT has no non-resident $DATA attribute".into());
    }
    all.sort_by_key(|extent| extent.vcn);
    let mut next_vcn = 0u64;
    for extent in &all {
        if extent.vcn != next_vcn || extent.clusters == 0 {
            return Err(format!(
                "$MFT extents are not contiguous at VCN {}",
                extent.vcn
            ));
        }
        next_vcn = next_vcn
            .checked_add(extent.clusters)
            .ok_or_else(|| "$MFT VCN overflow".to_string())?;
        if let Some(lcn) = extent.lcn {
            let start = lcn
                .checked_mul(cluster)
                .ok_or_else(|| "$MFT LCN overflow".to_string())?;
            let length = extent
                .clusters
                .checked_mul(cluster)
                .ok_or_else(|| "$MFT LCN overflow".to_string())?;
            let end = start
                .checked_add(length)
                .ok_or_else(|| "$MFT LCN overflow".to_string())?;
            if end > geometry.volume_bytes {
                return Err(format!("$MFT extent at LCN {lcn} lies outside the volume"));
            }
        }
    }
    Ok(all)
}

fn validate_extent_coverage(extents: &[Extent], geometry: &VolumeGeometry) -> Result<(), String> {
    let cluster = u64::from(geometry.bytes_per_cluster);
    let last = extents.last().ok_or("$MFT has no extents")?;
    let covered = last
        .vcn
        .checked_add(last.clusters)
        .and_then(|clusters| clusters.checked_mul(cluster))
        .ok_or_else(|| "$MFT extent overflow".to_string())?;
    if covered < geometry.mft_valid_data_length {
        return Err(format!(
            "$MFT extents cover {covered} bytes, less than MftValidDataLength {}",
            geometry.mft_valid_data_length
        ));
    }
    Ok(())
}

/// One entry of an `$ATTRIBUTE_LIST` attribute value.
#[derive(Debug, Clone, PartialEq, Eq)]
struct AttrListEntry {
    kind: u32,
    name: Vec<u16>,
    lowest_vcn: u64,
    file_reference: u64,
}

impl AttrListEntry {
    fn record_number(&self) -> u64 {
        self.file_reference & RECORD_NUMBER_MASK
    }

    fn sequence(&self) -> u16 {
        (self.file_reference >> 48) as u16
    }
}

fn parse_attribute_list(value: &[u8]) -> Result<Vec<AttrListEntry>, ()> {
    let mut entries = Vec::new();
    let mut offset = 0usize;
    while offset < value.len() {
        let remaining = &value[offset..];
        if remaining.len() < 0x1A {
            return Err(());
        }
        let kind = read_u32(remaining, 0x00);
        let length = read_u16(remaining, 0x04) as usize;
        let name_len = usize::from(remaining[0x06]) * 2;
        let name_off = if name_len == 0 {
            0
        } else {
            remaining[0x07] as usize
        };
        let lowest_vcn = read_u64(remaining, 0x08);
        let file_reference = read_u64(remaining, 0x10);
        if length < 0x1A || !length.is_multiple_of(8) || offset + length > value.len() {
            return Err(());
        }
        if name_len != 0 && (!name_off.is_multiple_of(2) || name_off < 0x1A) {
            return Err(());
        }
        let name_end = name_off.checked_add(name_len).ok_or(())?;
        if name_end > length {
            return Err(());
        }
        let entry = &value[offset..offset + length];
        entries.push(AttrListEntry {
            kind,
            name: decode_utf16(&entry[name_off..name_end]),
            lowest_vcn,
            file_reference,
        });
        offset += length;
    }
    Ok(entries)
}

fn has_attribute_list(attributes: &[Attribute]) -> bool {
    attributes
        .iter()
        .any(|attr| attr.kind == ATTR_ATTRIBUTE_LIST && attr.name.is_empty())
}

/// Random-access record stream, decoupled from `ReadFile` for tests.
pub trait RecordSource {
    fn bytes_per_sector(&self) -> u32;
    fn record_size(&self) -> usize;
    fn record_count(&self) -> u64;
    /// Fills `out` (length `record_size`) with record `index`.
    ///
    /// Returns `Ok(false)` when the slot is absent, sparse or beyond valid
    /// data; the caller treats it as skipped.
    fn read_record(&mut self, index: u64, out: &mut [u8]) -> io::Result<bool>;
    fn read_extension(&mut self, index: u64, out: &mut [u8]) -> io::Result<bool> {
        self.read_record(index, out)
    }
    /// Returns the resident value or the non-resident stream data of an
    /// attribute (used for `$ATTRIBUTE_LIST`, which may live anywhere on the
    /// volume through its own runlist).
    fn read_attribute_data(&mut self, attr: &Attribute) -> io::Result<Vec<u8>>;
}

/// `$MFT` stream backed by a raw volume and the extent map from record 0.
pub(crate) struct MftStream<V: VolumeIo> {
    volume: V,
    geometry: VolumeGeometry,
    extents: Vec<Extent>,
    cache: Vec<u8>,
    cache_start: u64,
    cache_valid: bool,
    scratch: Vec<u8>,
}

impl<V: VolumeIo> MftStream<V> {
    /// Reads record 0 from `MftStartLcn`, resolves its `$DATA` runlist
    /// (including `$ATTRIBUTE_LIST` extension records) and prepares the stream.
    pub(crate) fn open(mut volume: V, geometry: VolumeGeometry) -> Result<Self, MftError> {
        let cluster = u64::from(geometry.bytes_per_cluster);
        let sector = u64::from(geometry.bytes_per_sector);
        let record_size = geometry.record_size as usize;
        let start_offset = geometry
            .mft_start_lcn
            .checked_mul(cluster)
            .ok_or_else(|| MftError::Corrupt("MftStartLcn overflow".into()))?;
        let raw_len = u64::try_from(record_size.max(sector as usize))
            .ok()
            .and_then(|len| len.checked_add(sector - 1))
            .map(|len| (len & !(sector - 1)) as usize)
            .ok_or_else(|| MftError::Corrupt("record size overflow".into()))?;
        let raw_end = start_offset
            .checked_add(raw_len as u64)
            .ok_or_else(|| MftError::Corrupt("$MFT start overflow".into()))?;
        if raw_end > geometry.volume_bytes {
            return Err(MftError::Corrupt(
                "$MFT record 0 lies outside the volume".into(),
            ));
        }
        let mut raw = vec![0u8; raw_len];
        volume
            .read_aligned(start_offset, &mut raw)
            .map_err(|error| MftError::Io(format!("reading record 0 of $MFT: {error}")))?;
        let record0 = parse_record(&raw[..record_size], geometry.bytes_per_sector)
            .map_err(|defect| MftError::Corrupt(format!("record 0 of $MFT: {defect:?}")))?;
        if record0.is_extension() {
            return Err(MftError::Corrupt(
                tr!("$MFT record 0 is an extension record").into(),
            ));
        }

        let mut attributes = record0.attributes.clone();
        let mut extents = collect_extents(&attributes, &geometry).map_err(MftError::Corrupt)?;
        if has_attribute_list(&attributes) {
            let list_attr = attributes
                .iter()
                .find(|attr| attr.kind == ATTR_ATTRIBUTE_LIST && attr.name.is_empty())
                .ok_or_else(|| MftError::Corrupt("$MFT has no $ATTRIBUTE_LIST attribute".into()))?;
            let list_value = if list_attr.resident {
                list_attr.value.clone()
            } else {
                read_nonresident_value(
                    &mut volume,
                    sector,
                    cluster,
                    geometry.volume_bytes,
                    list_attr,
                )
                .map_err(|error| match error.kind() {
                    io::ErrorKind::InvalidData
                    | io::ErrorKind::InvalidInput
                    | io::ErrorKind::UnexpectedEof => {
                        MftError::Corrupt(format!("$ATTRIBUTE_LIST of the $MFT record: {error}"))
                    }
                    _ => MftError::Io(format!(
                        "reading $ATTRIBUTE_LIST of the $MFT record: {error}"
                    )),
                })?
            };
            let entries = parse_attribute_list(&list_value).map_err(|()| {
                MftError::Corrupt("damaged $ATTRIBUTE_LIST of the $MFT record".into())
            })?;
            let mut extensions: Vec<(u64, u16)> = Vec::new();
            for entry in &entries {
                if entry.record_number() == 0 {
                    if entry.sequence() != record0.sequence {
                        return Err(MftError::Corrupt(
                            "outdated $ATTRIBUTE_LIST entry of $MFT".into(),
                        ));
                    }
                    continue;
                }
                match extensions
                    .iter()
                    .find(|(number, _)| *number == entry.record_number())
                {
                    Some((_, sequence)) if *sequence != entry.sequence() => {
                        return Err(MftError::Corrupt(
                            tr!("inconsistent sequences in $ATTRIBUTE_LIST of $MFT").into(),
                        ));
                    }
                    Some(_) => {}
                    None => extensions.push((entry.record_number(), entry.sequence())),
                }
            }
            let mut buffer = vec![0u8; record_size];
            let mut scratch = Vec::new();
            for (extension_number, extension_sequence) in extensions {
                let ok = read_mapped_record(
                    &mut volume,
                    &geometry,
                    &extents,
                    extension_number,
                    &mut buffer,
                    &mut scratch,
                )
                .map_err(|error| {
                    MftError::Io(tr!(
                        "reading $MFT extension record {0}: {1}",
                        extension_number,
                        error
                    ))
                })?;
                if !ok {
                    return Err(MftError::Corrupt(tr!(
                        "cannot read $MFT extension record {0}",
                        extension_number
                    )));
                }
                let extension =
                    parse_record(&buffer, geometry.bytes_per_sector).map_err(|defect| {
                        MftError::Corrupt(tr!(
                            "$MFT extension record {0}: {1}",
                            extension_number,
                            format_args!("{defect:?}")
                        ))
                    })?;
                match extension.base_reference() {
                    Some((base, sequence)) if base == 0 && sequence == record0.sequence => {}
                    _ => {
                        return Err(MftError::Corrupt(tr!(
                            "$MFT extension record {0} points to a different base record",
                            extension_number
                        )));
                    }
                }
                if extension.sequence != extension_sequence {
                    return Err(MftError::Corrupt(tr!(
                        "outdated $MFT extension record {0}",
                        extension_number
                    )));
                }
                for attribute in extension.attributes {
                    if attribute.kind == ATTR_ATTRIBUTE_LIST {
                        continue;
                    }
                    let listed = entries.iter().any(|entry| {
                        entry.record_number() == extension_number
                            && entry.kind == attribute.kind
                            && entry.lowest_vcn == attribute.lowest_vcn
                            && entry.name == attribute.name
                    });
                    if listed {
                        attributes.push(attribute);
                    }
                }
            }
            extents = collect_extents(&attributes, &geometry).map_err(MftError::Corrupt)?;
        }
        validate_extent_coverage(&extents, &geometry).map_err(MftError::Corrupt)?;

        Ok(Self {
            volume,
            geometry,
            extents,
            cache: Vec::new(),
            cache_start: 0,
            cache_valid: false,
            scratch: Vec::new(),
        })
    }

    fn range_mapped(&self, offset: u64, len: u64) -> bool {
        Self::mapped(
            &self.extents,
            u64::from(self.geometry.bytes_per_cluster),
            offset,
            len,
        )
    }
    fn mapped(extents: &[Extent], cluster: u64, mut offset: u64, mut len: u64) -> bool {
        while len > 0 {
            let vcn = offset / cluster;
            let Some(extent) = find_extent(extents, vcn) else {
                return false;
            };
            if extent.lcn.is_none() {
                return false;
            }
            let Some(extent_end) = extent
                .vcn
                .checked_add(extent.clusters)
                .and_then(|end| end.checked_mul(cluster))
            else {
                return false;
            };
            let chunk = len.min(extent_end - offset);
            offset += chunk;
            len -= chunk;
        }
        true
    }

    fn load_block(&mut self, stream_offset: u64) -> io::Result<()> {
        let block_start = stream_offset / STREAM_BLOCK * STREAM_BLOCK;
        if self.cache_valid && self.cache_start == block_start {
            return Ok(());
        }
        let available = self.geometry.mft_valid_data_length - block_start;
        let len = available.min(STREAM_BLOCK) as usize;
        if len == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "record beyond MFT valid data",
            ));
        }
        // Invalidate the previous block before touching the buffer so a failed
        // read can never leave stale valid flags pointing at partial data.
        self.cache_valid = false;
        self.cache_start = block_start;
        self.cache.resize(len, 0);
        let cluster = u64::from(self.geometry.bytes_per_cluster);
        let sector = u64::from(self.geometry.bytes_per_sector);
        let mut offset = block_start;
        let mut filled = 0usize;
        while filled < len {
            let vcn = offset / cluster;
            let Some(extent) = find_extent(&self.extents, vcn).copied() else {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "MFT stream gap"));
            };
            let extent_start = extent
                .vcn
                .checked_mul(cluster)
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "VCN overflow"))?;
            let extent_end = extent
                .vcn
                .checked_add(extent.clusters)
                .and_then(|end| end.checked_mul(cluster))
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "VCN overflow"))?;
            let chunk = (len - filled).min((extent_end - offset) as usize);
            match extent.lcn {
                None => self.cache[filled..filled + chunk].fill(0),
                Some(lcn) => {
                    let physical = lcn
                        .checked_mul(cluster)
                        .and_then(|base| base.checked_add(offset - extent_start))
                        .ok_or_else(|| {
                            io::Error::new(io::ErrorKind::InvalidData, "LCN overflow")
                        })?;
                    read_physical_aligned(
                        &mut self.volume,
                        sector,
                        physical,
                        &mut self.cache[filled..filled + chunk],
                        &mut self.scratch,
                    )?;
                }
            }
            offset += chunk as u64;
            filled += chunk;
        }
        self.cache_valid = true;
        Ok(())
    }
}

impl<V: VolumeIo> RecordSource for MftStream<V> {
    fn bytes_per_sector(&self) -> u32 {
        self.geometry.bytes_per_sector
    }

    fn record_size(&self) -> usize {
        self.geometry.record_size as usize
    }

    fn record_count(&self) -> u64 {
        self.geometry.mft_valid_data_length / u64::from(self.geometry.record_size)
    }

    fn read_record(&mut self, index: u64, out: &mut [u8]) -> io::Result<bool> {
        let record_size = u64::from(self.geometry.record_size);
        if out.len() as u64 != record_size {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "record buffer size mismatch",
            ));
        }
        let offset = index
            .checked_mul(record_size)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "record index overflow"))?;
        let end = offset
            .checked_add(record_size)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "record index overflow"))?;
        if end > self.geometry.mft_valid_data_length {
            return Ok(false);
        }
        if !self.range_mapped(offset, record_size) {
            return Ok(false);
        }
        let mut filled = 0usize;
        while filled < out.len() {
            let current = offset + filled as u64;
            self.load_block(current)?;
            let start = (current - self.cache_start) as usize;
            if start >= self.cache.len() {
                return Ok(false);
            }
            let chunk = (self.cache.len() - start).min(out.len() - filled);
            out[filled..filled + chunk].copy_from_slice(&self.cache[start..start + chunk]);
            filled += chunk;
        }
        Ok(true)
    }

    // Random extension lookups must not fetch a whole sequential block.
    fn read_extension(&mut self, index: u64, out: &mut [u8]) -> io::Result<bool> {
        read_mapped_record(
            &mut self.volume,
            &self.geometry,
            &self.extents,
            index,
            out,
            &mut self.scratch,
        )
    }

    fn read_attribute_data(&mut self, attr: &Attribute) -> io::Result<Vec<u8>> {
        if attr.resident {
            return Ok(attr.value.clone());
        }
        let sector = u64::from(self.geometry.bytes_per_sector);
        let cluster = u64::from(self.geometry.bytes_per_cluster);
        read_nonresident_value(
            &mut self.volume,
            sector,
            cluster,
            self.geometry.volume_bytes,
            attr,
        )
    }
}

/// Whether a scan report is complete: no gaps in the tree and no corrupt
/// records (free and zero-filled slots are normal and do not affect this).
pub(crate) fn is_complete(tree: &Tree, stats: &BuildStats) -> bool {
    !tree.total(tree.root()).incomplete && stats.invalid == 0
}

/// Outcome counters of one MFT tree build.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BuildStats {
    pub records_total: u64,
    pub in_use: u64,
    pub free: u64,
    pub extensions: u64,
    pub attr_list: u64,
    pub orphans: u64,
    pub invalid: u64,
    pub issues: u64,
    pub reparse_skipped: u64,
    pub cancelled: bool,
    pub limited: bool,
}

#[derive(Debug, Clone, Copy)]
struct DirRef {
    node: NodeId,
    seq: u16,
    reparse: bool,
}

#[derive(Debug, Clone)]
struct NodeInfo {
    record: u64,
    sequence: u16,
    is_dir: bool,
    is_reparse: bool,
    size: Option<u64>,
    meta: FileMeta,
}

#[derive(Debug, Clone)]
struct PendingLink {
    record: u64,
    attr_index: usize,
    parent_seq: u16,
    name: Vec<u16>,
    info: NodeInfo,
}

#[derive(Debug, Clone)]
struct Link {
    parent_record: u64,
    parent_sequence: u16,
    name: Vec<u16>,
    attr_index: usize,
}

struct Extracted {
    info: NodeInfo,
    links: Vec<Link>,
    issues: u64,
}

fn extract_record(record_number: u64, record: &FileRecord, attributes: &[Attribute]) -> Extracted {
    let meta = file_meta(attributes);
    let is_reparse = meta.attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
        || attributes
            .iter()
            .any(|attr| attr.kind == ATTR_REPARSE_POINT);
    let is_dir = record.is_dir();
    let size = unnamed_data_size(attributes);

    let mut parsed: Vec<(usize, FileNameValue)> = Vec::new();
    let mut issues = 0u64;
    for (index, attr) in attributes.iter().enumerate() {
        if attr.kind != ATTR_FILE_NAME || !attr.name.is_empty() || !attr.resident {
            continue;
        }
        match parse_file_name(&attr.value) {
            Some(value) => parsed.push((index, value)),
            None => issues += 1,
        }
    }
    let mut links = Vec::new();
    for (attr_index, value) in parsed {
        // Hard links made by a program are POSIX names, also next to a Win32
        // name. Only the DOS name repeats a link that is already listed.
        if value.namespace == 2 {
            continue;
        }
        if value.name == [u16::from(b'.')] || value.name == [u16::from(b'.'), u16::from(b'.')] {
            continue;
        }
        if !valid_name(&value.name, value.namespace) {
            issues += 1;
            continue;
        }
        links.push(Link {
            parent_record: value.parent_record,
            parent_sequence: value.parent_sequence,
            name: value.name,
            attr_index,
        });
    }
    Extracted {
        info: NodeInfo {
            record: record_number,
            sequence: record.sequence,
            is_dir,
            is_reparse,
            size,
            meta,
        },
        links,
        issues,
    }
}

enum AttrListError {
    Malformed,
    Io,
    Missing,
    Mismatch,
}

fn resolve_attributes<S: RecordSource + ?Sized>(
    record_number: u64,
    record: &FileRecord,
    source: &mut S,
    scratch: &mut [u8],
    mut cached: impl FnMut(u64) -> Option<FileRecord>,
) -> Result<Vec<Attribute>, AttrListError> {
    let Some(list_attr) = record
        .attributes
        .iter()
        .find(|attr| attr.kind == ATTR_ATTRIBUTE_LIST && attr.name.is_empty())
    else {
        return Ok(record.attributes.clone());
    };
    let list_value = source
        .read_attribute_data(list_attr)
        .map_err(|_| AttrListError::Io)?;
    let entries = parse_attribute_list(&list_value).map_err(|()| AttrListError::Malformed)?;
    let mut merged = record.attributes.clone();
    let mut extension_order: Vec<(u64, u16)> = Vec::new();
    for entry in &entries {
        if entry.record_number() == record_number {
            if entry.sequence() != record.sequence {
                return Err(AttrListError::Mismatch);
            }
            continue;
        }
        match extension_order
            .iter()
            .find(|(number, _)| *number == entry.record_number())
        {
            Some((_, sequence)) if *sequence != entry.sequence() => {
                return Err(AttrListError::Mismatch);
            }
            Some(_) => {}
            None => extension_order.push((entry.record_number(), entry.sequence())),
        }
    }
    let sector = source.bytes_per_sector();
    for (extension_number, extension_sequence) in extension_order {
        let fits = |extension: &FileRecord| {
            extension.base_reference() == Some((record_number, record.sequence))
                && extension.sequence == extension_sequence
        };
        // A remembered record may have been reused since, so ask the disk then.
        let extension = match cached(extension_number).filter(fits) {
            Some(record) => record,
            None => {
                let ok = source
                    .read_extension(extension_number, scratch)
                    .map_err(|_| AttrListError::Io)?;
                if !ok {
                    return Err(AttrListError::Missing);
                }
                parse_record(scratch, sector)
                    .ok()
                    .filter(fits)
                    .ok_or(AttrListError::Mismatch)?
            }
        };
        for attribute in extension.attributes {
            if attribute.kind == ATTR_ATTRIBUTE_LIST {
                continue;
            }
            let listed = entries.iter().any(|entry| {
                entry.record_number() == extension_number
                    && entry.kind == attribute.kind
                    && entry.lowest_vcn == attribute.lowest_vcn
                    && entry.name == attribute.name
            });
            if listed {
                merged.push(attribute);
            }
        }
    }
    Ok(merged)
}

struct Builder {
    tree: Tree,
    root: NodeId,
    dirs: HashMap<u64, DirRef>,
    // Positive entries only. Directory references never change after insertion.
    recent: Vec<Option<(u64, DirRef)>>,
    pending: HashMap<u64, Vec<PendingLink>>,
    seal_list: Vec<NodeId>,
    stats: BuildStats,
    gap_root: bool,
    stopped: bool,
    node_limit: Option<usize>,
}

impl Builder {
    fn new(tree: Tree, node_limit: Option<usize>) -> Self {
        let root = tree.root();
        Self {
            tree,
            root,
            dirs: HashMap::new(),
            recent: vec![None; 4096],
            pending: HashMap::new(),
            seal_list: Vec::new(),
            stats: BuildStats::default(),
            gap_root: false,
            stopped: false,
            node_limit,
        }
    }

    fn directory(&mut self, record: u64) -> Option<DirRef> {
        let slot = record as usize & (self.recent.len() - 1);
        if let Some((key, dir)) = self.recent[slot]
            && key == record
        {
            return Some(dir);
        }
        let dir = self.dirs.get(&record).copied()?;
        self.recent[slot] = Some((record, dir));
        Some(dir)
    }

    fn at_limit(&self) -> bool {
        self.tree.full()
            || self
                .node_limit
                .is_some_and(|limit| self.tree.len() >= limit)
    }

    fn stop_with_limit(&mut self) {
        if !self.stopped {
            self.stopped = true;
            self.stats.limited = true;
            self.stats.issues += 1;
            self.gap_root = true;
        }
    }

    fn count_orphan(&mut self) {
        self.stats.orphans += 1;
        self.stats.issues += 1;
        self.gap_root = true;
    }

    fn add_child(
        &mut self,
        parent: NodeId,
        info: &NodeInfo,
        name: &[u16],
        created_dirs: &mut Vec<u64>,
    ) {
        if self.stopped {
            return;
        }
        if self.at_limit() {
            self.stop_with_limit();
            return;
        }
        if info.is_dir {
            let node = self.tree.add_dir(parent, name);
            self.tree.set_attributes(node, info.meta.attributes);
            if info.is_reparse {
                self.tree.mark_gap(node);
                self.stats.reparse_skipped += 1;
                self.stats.issues += 1;
                self.dirs.entry(info.record).or_insert(DirRef {
                    node,
                    seq: info.sequence,
                    reparse: true,
                });
                // Links below a reparse directory are ignored silently.
                self.pending.remove(&info.record);
            } else {
                match self.dirs.entry(info.record) {
                    Entry::Vacant(entry) => {
                        entry.insert(DirRef {
                            node,
                            seq: info.sequence,
                            reparse: false,
                        });
                        self.seal_list.push(node);
                        created_dirs.push(info.record);
                    }
                    Entry::Occupied(_) => {
                        // Another link of the same directory record already
                        // owns the children; this alias cannot be verified as
                        // complete, so leave it gapped instead of sealing an
                        // empty directory.
                        self.tree.mark_gap(node);
                        self.stats.issues += 1;
                    }
                }
            }
        } else {
            self.tree.add_file_with(parent, name, info.size, info.meta);
        }
    }

    fn drain_records(&mut self, mut work: Vec<u64>) {
        while let Some(record) = work.pop() {
            if self.stopped {
                break;
            }
            let Some(dir) = self.dirs.get(&record).copied() else {
                continue;
            };
            if dir.reparse {
                self.pending.remove(&record);
                continue;
            }
            let Some(mut links) = self.pending.remove(&record) else {
                continue;
            };
            links.sort_by_key(|link| (link.record, link.attr_index));
            for link in links {
                if self.stopped {
                    break;
                }
                if link.parent_seq != dir.seq {
                    self.count_orphan();
                    continue;
                }
                let mut created = Vec::new();
                self.add_child(dir.node, &link.info, &link.name, &mut created);
                if !created.is_empty() {
                    work.extend(created);
                }
            }
        }
    }

    fn add_link(
        &mut self,
        parent: u64,
        parent_sequence: u16,
        attr_index: usize,
        name: &[u16],
        info: &NodeInfo,
    ) {
        if self.stopped {
            return;
        }

        // Metadata records 0..=15 are never tree nodes; their children (such
        // as the $Extend metadata files) are not part of the user tree.
        if parent < 16 && parent != 5 {
            return;
        }
        if let Some(dir) = self.directory(parent) {
            if parent_sequence != dir.seq {
                self.count_orphan();
                return;
            }
            if dir.reparse {
                return;
            }
            if self.at_limit() {
                self.stop_with_limit();
                return;
            }
            let mut created = Vec::new();
            self.add_child(dir.node, info, name, &mut created);
            if !created.is_empty() {
                self.drain_records(created);
            }
        } else {
            if self.at_limit() {
                self.stop_with_limit();
                return;
            }
            self.pending.entry(parent).or_default().push(PendingLink {
                record: info.record,
                attr_index,
                parent_seq: parent_sequence,
                name: name.to_vec(),
                info: info.clone(),
            });
        }
    }

    fn finish(mut self) -> (Tree, BuildStats) {
        if !self.stats.cancelled && !self.stopped {
            let leftover: u64 = self.pending.values().map(|links| links.len() as u64).sum();
            if leftover > 0 {
                self.stats.orphans += leftover;
                self.stats.issues += leftover;
                self.gap_root = true;
            }
        }
        self.pending.clear();
        if self.gap_root {
            self.tree.mark_gap(self.root);
        }
        for node in std::mem::take(&mut self.seal_list) {
            self.tree.seal_dir(node);
        }
        self.tree.finalize();
        (self.tree, self.stats)
    }
}

struct FullRecord {
    record: FileRecord,
    list_failed: bool,
}

impl FullRecord {
    fn resolve(
        &mut self,
        index: u64,
        source: &mut (impl RecordSource + ?Sized),
        scratch: &mut [u8],
        cached: impl FnMut(u64) -> Option<FileRecord>,
    ) {
        if index >= 16 && !self.record.is_extension() && has_attribute_list(&self.record.attributes)
        {
            match resolve_attributes(index, &self.record, source, scratch, cached) {
                Ok(attrs) => self.record.attributes = attrs,
                Err(_) => self.list_failed = true,
            }
        }
    }
}

fn apply_full(builder: &mut Builder, index: u64, full: FullRecord) {
    let FullRecord {
        record,
        list_failed,
    } = full;
    builder.stats.in_use += 1;
    if record.is_extension() {
        builder.stats.extensions += 1;
        return;
    }
    if index == 5 {
        if record.is_dir() {
            let si_flags = standard_info_flags(&record.attributes).unwrap_or(0);
            builder.tree.set_attributes(builder.root, si_flags);
            if builder
                .dirs
                .insert(
                    5,
                    DirRef {
                        node: builder.root,
                        seq: record.sequence,
                        reparse: false,
                    },
                )
                .is_none()
            {
                builder.seal_list.push(builder.root);
                builder.drain_records(vec![5]);
            }
        } else {
            builder.stats.issues += 1;
            builder.gap_root = true;
        }
        return;
    }
    if index < 16 {
        return;
    }

    if has_attribute_list(&record.attributes) {
        builder.stats.attr_list += 1;
    }
    if list_failed {
        builder.stats.issues += 1;
        builder.gap_root = true;
    }
    let extracted = extract_record(index, &record, &record.attributes);
    builder.stats.issues += extracted.issues;
    for link in &extracted.links {
        builder.add_link(
            link.parent_record,
            link.parent_sequence,
            link.attr_index,
            &link.name,
            &extracted.info,
        );
    }
}

#[cfg(test)]
/// Builds a tree from a record source, scanning records in ascending order.
///
/// `node_limit` is a test hook; production passes `None` to rely on
/// [`Tree::full`].
pub(crate) fn build_tree<S: RecordSource + ?Sized>(
    source: &mut S,
    cancelled: &dyn Fn() -> bool,
    node_limit: Option<usize>,
) -> io::Result<(Tree, BuildStats)> {
    let record_size = source.record_size();
    if !(RECORD_HEADER_MIN..=65536).contains(&record_size) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid MFT record size",
        ));
    }
    let sector = source.bytes_per_sector();
    let total = source.record_count();
    let mut builder = Builder::new(Tree::new(), node_limit);
    builder.stats.records_total = total;
    let mut raw = vec![0u8; record_size];
    let mut extension_buffer = vec![0u8; record_size];

    for index in 0..total {
        if cancelled() {
            builder.stats.cancelled = true;
            builder.gap_root = true;
            break;
        }
        if builder.stopped {
            break;
        }
        if !source.read_record(index, &mut raw)? {
            // A missing/sparse slot inside MftValidDataLength is a coverage
            // hole, not an unused record.
            builder.stats.invalid += 1;
            builder.stats.issues += 1;
            builder.gap_root = true;
            continue;
        }
        let record = match parse_record(&raw, sector) {
            Ok(record) => record,
            Err(RecordDefect::Free) => {
                builder.stats.free += 1;
                continue;
            }
            Err(RecordDefect::BadMagic) if raw.iter().all(|&byte| byte == 0) => {
                // Zero-filled slots are normal free space, like IN_USE=0.
                builder.stats.free += 1;
                continue;
            }
            Err(_) => {
                builder.stats.invalid += 1;
                builder.stats.issues += 1;
                builder.gap_root = true;
                continue;
            }
        };
        let mut full = FullRecord {
            record,
            list_failed: false,
        };
        full.resolve(index, source, &mut extension_buffer, |_| None);
        apply_full(&mut builder, index, full);
    }
    Ok(builder.finish())
}

/// Errors surfaced by the MFT CLI mode.
#[derive(Debug)]
pub enum MftError {
    /// Volume is not a local NTFS volume or geometry is unsupported (exit 2).
    Unsupported(String),
    /// The raw volume handle needs administrator rights (exit 5).
    AccessDenied,
    /// I/O failure while reading the volume (exit 1).
    Io(String),
    /// Corrupt or unsupported MFT structures (exit 1).
    Corrupt(String),
}

impl MftError {
    pub fn exit_code(&self) -> u8 {
        match self {
            Self::Unsupported(_) => 2,
            Self::AccessDenied => 5,
            Self::Io(_) | Self::Corrupt(_) => 1,
        }
    }

    pub fn message(&self) -> String {
        match self {
            Self::Unsupported(message) | Self::Io(message) | Self::Corrupt(message) => {
                message.clone()
            }
            Self::AccessDenied => {
                tr!("An MFT scan needs administrator rights — run as administrator").into()
            }
        }
    }
}

impl std::fmt::Display for MftError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message())
    }
}

impl std::error::Error for MftError {}

/// Drive letter extracted from the `--mft <DRIVE>` argument.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DriveLetter {
    letter: u8,
}

impl DriveLetter {
    /// Drive root like `E:\`.
    pub fn volume_name(&self) -> String {
        format!("{}:\\", self.letter as char)
    }

    fn root_wide(&self) -> [u16; 4] {
        [u16::from(self.letter), u16::from(b':'), u16::from(b'\\'), 0]
    }

    fn device_wide(&self) -> Vec<u16> {
        format!("\\\\.\\{}:", self.letter as char)
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect()
    }
}

/// Parses `E:`, `E:\` or a path on a local drive letter and returns the drive.
pub fn parse_drive_argument(argument: &OsStr) -> Result<DriveLetter, String> {
    let units: Vec<u16> = argument.encode_wide().collect();
    if units.len() < 2 {
        return Err(format!(
            "wrong volume for --mft: {} (expected E: or E:\\)",
            argument.to_string_lossy()
        ));
    }
    let first = units[0];
    let letter = if (b'A' as u16..=b'Z' as u16).contains(&first) {
        first as u8
    } else if (b'a' as u16..=b'z' as u16).contains(&first) {
        (first as u8) - b'a' + b'A'
    } else {
        return Err(format!(
            "wrong volume for --mft: {} (expected E: or E:\\)",
            argument.to_string_lossy()
        ));
    };
    if units[1] != u16::from(b':')
        || units.contains(&0)
        || (units.len() > 2 && units[2] != u16::from(b'\\') && units[2] != u16::from(b'/'))
    {
        return Err(format!(
            "wrong volume for --mft: {} (expected E: or E:\\)",
            argument.to_string_lossy()
        ));
    }
    Ok(DriveLetter { letter })
}

/// Whether the current process token is elevated (running as administrator).
pub fn is_elevated() -> bool {
    let mut raw_token = ptr::null_mut();
    // SAFETY: `GetCurrentProcess` returns a pseudo-handle; `raw_token` is a
    // valid out pointer. On success the token handle is owned below.
    let ok = unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut raw_token) };
    if ok == 0 || raw_token.is_null() {
        return false;
    }
    // SAFETY: OpenProcessToken succeeded and transferred ownership.
    let token = unsafe { OwnedHandle::from_raw_handle(raw_token) };
    let mut elevation = TOKEN_ELEVATION { TokenIsElevated: 0 };
    let mut returned = 0u32;
    // SAFETY: the token is valid, the buffer matches TOKEN_ELEVATION and
    // `returned` is a valid out pointer.
    let ok = unsafe {
        GetTokenInformation(
            token.as_raw_handle(),
            TokenElevation,
            (&mut elevation as *mut TOKEN_ELEVATION).cast(),
            size_of::<TOKEN_ELEVATION>() as u32,
            &mut returned,
        )
    };
    ok != 0 && elevation.TokenIsElevated != 0
}

fn open_volume(letter: DriveLetter, overlapped: bool) -> Result<OwnedHandle, MftError> {
    let root = letter.root_wide();
    // SAFETY: `root` is a NUL-terminated UTF-16 string valid for the call.
    let drive_type = unsafe { GetDriveTypeW(root.as_ptr()) };
    if !matches!(drive_type, DRIVE_FIXED | DRIVE_REMOVABLE) {
        return Err(MftError::Unsupported(
            tr!("MFT supports only local NTFS volumes (fixed or removable drives)").into(),
        ));
    }
    let mut filesystem = [0u16; 32];
    let mut serial = 0u32;
    let mut max_component = 0u32;
    let mut flags = 0u32;
    // SAFETY: all buffers are valid for the call and sized accordingly.
    let ok = unsafe {
        GetVolumeInformationW(
            root.as_ptr(),
            ptr::null_mut(),
            0,
            &mut serial,
            &mut max_component,
            &mut flags,
            filesystem.as_mut_ptr(),
            filesystem.len() as u32,
        )
    };
    if ok == 0 {
        let error = io::Error::last_os_error();
        if error.raw_os_error() == Some(ERROR_ACCESS_DENIED as i32) {
            return Err(MftError::AccessDenied);
        }
        return Err(MftError::Io(format!(
            "GetVolumeInformationW {}: {error}",
            letter.volume_name()
        )));
    }
    let end = filesystem
        .iter()
        .position(|&unit| unit == 0)
        .unwrap_or(filesystem.len());
    let filesystem = String::from_utf16_lossy(&filesystem[..end]);
    if !filesystem.eq_ignore_ascii_case("NTFS") {
        return Err(MftError::Unsupported(tr!(
            "MFT supports only NTFS volumes ({0} uses the file system: {1})",
            letter.volume_name(),
            if filesystem.is_empty() {
                "nieznany"
            } else {
                &filesystem
            }
        )));
    }
    if !is_elevated() {
        return Err(MftError::AccessDenied);
    }
    let device = letter.device_wide();
    // SAFETY: `device` is a NUL-terminated device path; all other arguments
    // follow the documented CreateFileW contract for a raw volume open.
    let handle = unsafe {
        CreateFileW(
            device.as_ptr(),
            GENERIC_READ,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_NO_BUFFERING | if overlapped { FILE_FLAG_OVERLAPPED } else { 0 },
            ptr::null_mut(),
        )
    };
    if handle.is_null() || handle == INVALID_HANDLE_VALUE {
        let error = io::Error::last_os_error();
        if error.raw_os_error() == Some(ERROR_ACCESS_DENIED as i32) {
            return Err(MftError::AccessDenied);
        }
        return Err(MftError::Io(format!(
            "opening volume {}: {error}",
            letter.volume_name()
        )));
    }
    // SAFETY: CreateFileW returned a valid unique handle.
    Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
}

fn query_geometry(handle: &OwnedHandle) -> Result<VolumeGeometry, MftError> {
    let mut data = NTFS_VOLUME_DATA_BUFFER {
        VolumeSerialNumber: 0,
        NumberSectors: 0,
        TotalClusters: 0,
        FreeClusters: 0,
        TotalReserved: 0,
        BytesPerSector: 0,
        BytesPerCluster: 0,
        BytesPerFileRecordSegment: 0,
        ClustersPerFileRecordSegment: 0,
        MftValidDataLength: 0,
        MftStartLcn: 0,
        Mft2StartLcn: 0,
        MftZoneStart: 0,
        MftZoneEnd: 0,
    };
    let mut returned = 0u32;
    // SAFETY: `data` is a correctly sized output buffer for
    // FSCTL_GET_NTFS_VOLUME_DATA and the handle is a valid volume handle.
    let ok = unsafe {
        DeviceIoControl(
            handle.as_raw_handle(),
            FSCTL_GET_NTFS_VOLUME_DATA,
            ptr::null(),
            0,
            (&mut data as *mut NTFS_VOLUME_DATA_BUFFER).cast(),
            size_of::<NTFS_VOLUME_DATA_BUFFER>() as u32,
            &mut returned,
            ptr::null_mut(),
        )
    };
    if ok == 0 {
        let error = io::Error::last_os_error();
        return Err(match error.raw_os_error() {
            Some(code) if code == ERROR_ACCESS_DENIED as i32 => MftError::AccessDenied,
            Some(code)
                if code == WIN32_ERROR_INVALID_FUNCTION || code == WIN32_ERROR_NOT_SUPPORTED =>
            {
                MftError::Unsupported(
                    tr!("the volume does not support FSCTL_GET_NTFS_VOLUME_DATA (it is not NTFS)")
                        .into(),
                )
            }
            _ => MftError::Io(format!("FSCTL_GET_NTFS_VOLUME_DATA: {error}")),
        });
    }
    VolumeGeometry::from_ntfs_data(
        data.BytesPerSector,
        data.BytesPerCluster,
        data.BytesPerFileRecordSegment,
        data.MftStartLcn,
        data.MftValidDataLength,
        data.NumberSectors,
    )
    .map_err(|detail| MftError::Unsupported(tr!("invalid NTFS volume data: {0}", detail)))
}

// A 1 MiB batch holds at most 1024 names of 255 UTF-16 units. Even a
// 4 KiB record cannot contain more than 256 attribute headers.
enum Parsed {
    Simple {
        parent: u64,
        attr_index: u16,
        name: Range<u32>,
        sequence: u16,
        is_dir: bool,
        is_reparse: bool,
        size: Option<u64>,
        meta: FileMeta,
    },
    Full(Box<FullRecord>),
    Free,
    /// A file whose attributes lie in records that come later.
    Later,
    Invalid,
}

// Fast path for a single POSIX or Win32 name. Complex records retain the reference
// parser's namespace, hard link and attribute-list resolution rules.
fn parse_slot(
    index: u64,
    raw: &mut [u8],
    sector: u32,
    names: &mut Vec<u16>,
) -> Result<Parsed, RecordDefect> {
    let range = fixup(raw, sector)?;
    if index >= 16 && read_u64(raw, 0x20) == 0 {
        let mut filename = None;
        let mut flags = None;
        let mut size = None;
        let mut modified = 0;
        let mut allocated = None;
        let mut reparse = false;
        let mut simple = true;
        let mut position = 0;
        visit_attrs(raw, range.clone(), |kind, attr| {
            let meta = inspect_attribute(attr, |_| {})?;
            let value = meta.value;
            match kind {
                ATTR_ATTRIBUTE_LIST => simple = false,
                ATTR_REPARSE_POINT => reparse = true,
                _ if attr[9] != 0 => {}
                ATTR_STANDARD_INFORMATION if meta.resident => {
                    if flags.is_none() {
                        flags = Some(if value.len() >= 0x24 {
                            read_u32(value, 0x20)
                        } else {
                            0
                        });
                        if value.len() >= 0x10 {
                            modified = unix_seconds(read_u64(value, 8) as i64);
                        }
                    }
                }
                ATTR_FILE_NAME if meta.resident => {
                    if filename.replace((position, value)).is_some() {
                        simple = false;
                    }
                }
                ATTR_DATA if size.is_some() => simple = false,
                ATTR_DATA => {
                    size = Some(if meta.resident {
                        value.len() as u64
                    } else {
                        meta.real_size
                    });
                    // A continuation extent carries no allocation of its own.
                    if meta.resident || meta.lowest_vcn == 0 {
                        allocated = stream_allocation(
                            meta.resident,
                            read_u16(attr, 0x0c),
                            value.len(),
                            meta.allocated_size,
                            meta.compressed_size,
                        );
                    }
                }
                _ => {}
            }
            position += 1;
            Ok(())
        })?;
        if simple
            && let Some((attr_index, value)) = filename
            && value.len() >= 0x42
            && matches!(value[0x41], 0 | 1 | 3)
            && let Some(bytes) = value.get(0x42..0x42 + usize::from(value[0x40]) * 2)
        {
            let start = names.len();
            names.extend(
                bytes
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .copied()
                    .map(u16::from_le_bytes),
            );
            let name = &names[start..];
            if valid_name(name, value[0x41]) && name != [46] && name != [46, 46] {
                let si_flags = flags.unwrap_or(0);
                return Ok(Parsed::Simple {
                    parent: read_u64(value, 0),
                    attr_index: attr_index as u16,
                    name: start as u32..names.len() as u32,
                    sequence: read_u16(raw, 0x10),
                    is_dir: read_u16(raw, 0x16) & FILE_RECORD_DIRECTORY != 0,
                    is_reparse: reparse || si_flags & FILE_ATTRIBUTE_REPARSE_POINT != 0,
                    size,
                    meta: FileMeta {
                        attributes: si_flags,
                        modified,
                        space: Space::new(allocated),
                    },
                });
            }
            names.truncate(start);
        }
    }
    parse_fixed(raw, range).map(|record| {
        Parsed::Full(Box::new(FullRecord {
            record,
            list_failed: false,
        }))
    })
}

#[derive(Default)]
struct Batch {
    slots: Vec<Parsed>,
    // Exclusive end of a run of ordinary files sharing the exact same parent reference.
    run_end: Vec<usize>,
    names: Vec<u16>,
    read: Duration,
    parse: Duration,
    lists: Vec<usize>,
    extensions: Vec<usize>,
}

/// Extension records remembered until the end of the scan. Past the limit a
/// record is read from the disk again when needed.
const EXTENSIONS_KEPT: usize = if cfg!(test) { 2 } else { 1 << 18 };
/// Files with an attribute list that join the tree under one lock.
const LATER_CHUNK: usize = if cfg!(test) { 2 } else { 4096 };

impl<V: VolumeIo> MftStream<V> {
    // Prefetch only a single contiguous transfer. Fragmented and sparse
    // ranges continue through the checked chunk mapper in load_block().
    fn contiguous_block(&self, block: u64) -> Option<(u64, usize)> {
        let offset = block * STREAM_BLOCK;
        let cluster = u64::from(self.geometry.bytes_per_cluster);
        let len = (self.geometry.mft_valid_data_length - offset).min(STREAM_BLOCK);
        if let Some(extent) = find_extent(&self.extents, offset / cluster)
            && let Some(lcn) = extent.lcn
            && let Some(start) = extent.vcn.checked_mul(cluster)
            && let Some(span) = extent.clusters.checked_mul(cluster)
            && offset - start + len <= span
            && let Some(physical) = lcn
                .checked_mul(cluster)
                .and_then(|v| v.checked_add(offset - start))
        {
            return Some((physical, len as usize));
        }
        None
    }
    fn parse_block(
        &mut self,
        block: u64,
        mut batch: Batch,
        next: Option<u64>,
    ) -> io::Result<Batch> {
        let offset = block * STREAM_BLOCK;
        let start = Instant::now();
        let size = self.record_size();
        let sector = self.bytes_per_sector();
        let cluster = u64::from(self.geometry.bytes_per_cluster);
        let upcoming = next.and_then(|n| self.contiguous_block(n));
        let current = self.contiguous_block(block);
        let mapped = current.is_some();
        let data = if let Some((physical, len)) = current
            && let Some(data) = self.volume.direct_block(physical, len, upcoming)?
        {
            data
        } else {
            self.load_block(offset)?;
            if let Some((pos, len)) = upcoming {
                self.volume.prefetch(pos, len)?;
            }
            self.cache_valid = false;
            &mut self.cache[..]
        };
        batch.read = start.elapsed();
        let start = Instant::now();
        batch.names.clear();
        batch.slots.clear();
        batch.lists.clear();
        batch.extensions.clear();
        for (i, raw) in data.chunks_exact_mut(size).enumerate() {
            let pos = offset + (i * size) as u64;
            if !mapped && !Self::mapped(&self.extents, cluster, pos, size as u64) {
                batch.slots.push(Parsed::Invalid);
                continue;
            }
            batch.slots.push(
                match parse_slot(pos / size as u64, raw, sector, &mut batch.names) {
                    Ok(Parsed::Full(mut full)) => {
                        // The tree needs sizes, not places on the disk. A
                        // fragmented file would keep thousands of runs in memory.
                        for attr in &mut full.record.attributes {
                            if attr.kind != ATTR_ATTRIBUTE_LIST {
                                attr.runs = Vec::new();
                            }
                        }
                        if full.record.is_extension() {
                            batch.extensions.push(i);
                        } else if has_attribute_list(&full.record.attributes) {
                            batch.lists.push(i);
                        }
                        Parsed::Full(full)
                    }
                    Ok(slot) => slot,
                    Err(RecordDefect::Free) => Parsed::Free,
                    Err(RecordDefect::BadMagic) if raw.iter().all(|&b| b == 0) => Parsed::Free,
                    Err(_) => Parsed::Invalid,
                },
            );
        }
        // Prepare sibling spans in parallel. Keep record order even when
        // directory records, aliases or invalid entries split a group.
        batch.run_end.resize(batch.slots.len(), 0);
        let mut next = None;
        let mut end = batch.slots.len();
        for (i, slot) in batch.slots.iter().enumerate().rev() {
            let parent = slot.file_parent();
            if parent != next {
                end = i + 1;
                next = parent;
            }
            batch.run_end[i] = end;
        }
        batch.parse = start.elapsed();
        Ok(batch)
    }
}

impl Builder {
    fn apply_batch(&mut self, first: u64, batch: &mut Batch) {
        let mut i = 0;
        while i < batch.slots.len() && !self.stopped {
            if let Some(parent) = batch.slots[i].file_parent()
                && let Some(dir) = self.directory(parent & RECORD_NUMBER_MASK)
                && dir.seq == (parent >> 48) as u16
                && !dir.reparse
                && self.tree.len() + batch.slots.len()
                    <= self.node_limit.unwrap_or(u32::MAX as usize)
            {
                let end = batch.run_end[i];
                self.tree.add_mft_files(
                    dir.node,
                    batch.slots[i..end].iter().map(|slot| {
                        let Parsed::Simple {
                            name,
                            size: Some(bytes),
                            meta,
                            ..
                        } = slot
                        else {
                            unreachable!()
                        };
                        (
                            &batch.names[name.start as usize..name.end as usize],
                            *bytes,
                            *meta,
                        )
                    }),
                );
                self.stats.in_use += (end - i) as u64;
                i = end;
                continue;
            }
            let slot = std::mem::replace(&mut batch.slots[i], Parsed::Free);
            match slot {
                Parsed::Simple {
                    parent,
                    attr_index,
                    name,
                    sequence,
                    is_dir,
                    is_reparse,
                    size,
                    meta,
                } => {
                    self.stats.in_use += 1;
                    let info = NodeInfo {
                        record: first + i as u64,
                        sequence,
                        is_dir,
                        is_reparse,
                        size,
                        meta,
                    };
                    self.add_link(
                        parent & RECORD_NUMBER_MASK,
                        (parent >> 48) as u16,
                        usize::from(attr_index),
                        &batch.names[name.start as usize..name.end as usize],
                        &info,
                    );
                }
                Parsed::Full(record) => apply_full(self, first + i as u64, *record),
                Parsed::Free => self.stats.free += 1,
                Parsed::Later => {}
                Parsed::Invalid => {
                    self.stats.invalid += 1;
                    self.stats.issues += 1;
                    self.gap_root = true;
                }
            }
            i += 1;
        }
    }
}

impl Parsed {
    fn file_parent(&self) -> Option<u64> {
        match self {
            Self::Simple {
                parent,
                is_dir: false,
                size: Some(_),
                ..
            } => Some(*parent),
            _ => None,
        }
    }
}

#[derive(Default)]
pub(crate) struct Timings {
    /// Opening the volume and reading the description of the MFT.
    pub open: Duration,
    /// From the start of reading until the first records arrived.
    pub first: Duration,
    pub workers: usize,
    pub read: Duration,
    pub parse: Duration,
    pub resolve: Duration,
    pub extension_hits: u64,
    pub extension_reads: u64,
    pub wait: Duration,
    pub build: Duration,
}

// The producer hands off only completed allocations. No OVERLAPPED or
// volume handle crosses threads and no buffer is shared with the parser.
// SAFETY: sole ownership of a heap allocation, mutable access requires &mut.
unsafe impl Send for AlignedBuffer {}

struct Transfer {
    offset: u64,
    len: usize,
    data: AlignedBuffer,
}

struct PortReader {
    fallback: Option<NtfsVolume>,
    drive: DriveLetter,
    sector: u32,
    input: crossbeam_channel::Receiver<Transfer>,
    recycle: crossbeam_channel::Sender<AlignedBuffer>,
    current: Option<AlignedBuffer>,
}

impl VolumeIo for PortReader {
    fn read_aligned(&mut self, offset: u64, out: &mut [u8]) -> io::Result<()> {
        // Only fragmented blocks need the synchronous reader.
        let reader = match self.fallback.as_mut() {
            Some(v) => v,
            None => self.fallback.insert(NtfsVolume::new(
                open_volume(self.drive, false).map_err(io::Error::other)?,
                self.sector,
            )),
        };
        reader.read_aligned(offset, out)
    }
    fn direct_block(
        &mut self,
        offset: u64,
        len: usize,
        _: Option<(u64, usize)>,
    ) -> io::Result<Option<&mut [u8]>> {
        if let Some(old) = self.current.take() {
            let _ = self.recycle.try_send(old);
        }
        let transfer = self
            .input
            .recv()
            .map_err(|_| io::Error::other("MFT IOCP disconnected"))?;
        if (transfer.offset, transfer.len) != (offset, len) {
            return Err(io::Error::other("MFT IOCP block mismatch"));
        }
        Ok(Some(
            &mut self.current.insert(transfer.data).as_mut_slice()[..len],
        ))
    }
}

struct ReadPort {
    // Drop slots first. AsyncVolume cancels and drains its own event before
    // freeing the request. The private port is discarded after the last slot.
    slots: Vec<AsyncVolume>,
    port: OwnedHandle,
    completed: Vec<bool>,
}

impl ReadPort {
    fn new(handles: Vec<OwnedHandle>, sector: u32) -> io::Result<Self> {
        // SAFETY: create a private completion port with a single consumer.
        let raw = unsafe { CreateIoCompletionPort(INVALID_HANDLE_VALUE, ptr::null_mut(), 0, 1) };
        if raw.is_null() {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: the new port belongs to this instance.
        let port = unsafe { OwnedHandle::from_raw_handle(raw) };
        let mut slots = Vec::new();
        for (i, handle) in handles.into_iter().enumerate() {
            // SAFETY: each file object is fresh. Its key is the slot index.
            if unsafe { CreateIoCompletionPort(handle.as_raw_handle(), raw, i, 0) }.is_null() {
                return Err(io::Error::last_os_error());
            }
            slots.push(AsyncVolume::new(handle, sector)?);
        }
        Ok(Self {
            completed: vec![false; slots.len()],
            slots,
            port,
        })
    }
    fn wait(&mut self, index: usize) -> io::Result<()> {
        while !self.completed[index] {
            let mut key = 0;
            let mut op = ptr::null_mut();
            let mut bytes = 0;
            // SAFETY: all submitted slots and their manual-reset events remain
            // live. Even synchronous success queues exactly one packet.
            let ok = unsafe {
                GetQueuedCompletionStatus(
                    self.port.as_raw_handle(),
                    &mut bytes,
                    &mut key,
                    &mut op,
                    u32::MAX,
                )
            };
            if ok == 0 {
                return Err(io::Error::last_os_error());
            }
            let slot = self
                .slots
                .get_mut(key)
                .ok_or_else(|| io::Error::other("invalid completion key"))?;
            if op != slot.request.get() || slot.pending.is_none() {
                return Err(io::Error::other("unexpected completion"));
            }
            slot.finish()?;
            self.completed[key] = true;
        }
        self.completed[index] = false;
        Ok(())
    }
    fn pump(
        &mut self,
        plan: &[(usize, u64, usize)],
        outputs: Vec<crossbeam_channel::Sender<Transfer>>,
        pool: crossbeam_channel::Receiver<AlignedBuffer>,
    ) -> io::Result<()> {
        let depth = self.slots.len();
        for (slot, &(_, pos, len)) in self.slots.iter_mut().zip(plan) {
            slot.submit(pos, len)?;
        }
        for (i, &(lane, offset, len)) in plan.iter().enumerate() {
            let index = i % depth;
            self.wait(index)?;
            let slot = &mut self.slots[index];
            let spare = match pool.try_recv() {
                Ok(data) => data,
                Err(_) => AlignedBuffer::new(STREAM_BLOCK as usize, 4096)?,
            };
            let data = std::mem::replace(&mut slot.buffer, spare);
            if let Some(&(_, pos, size)) = plan.get(i + depth) {
                slot.submit(pos, size)?;
            }
            if outputs[lane].send(Transfer { offset, len, data }).is_err() {
                break;
            }
        }
        Ok(())
    }
}

fn worker_count(blocks: u64) -> usize {
    std::thread::available_parallelism()
        .map_or(4, usize::from)
        .clamp(2, 6)
        .min(blocks as usize)
}

fn port_pipeline<V: VolumeIo>(
    stream: &mut MftStream<V>,
    drive: DriveLetter,
    cancelled: &dyn Fn() -> bool,
    depth: usize,
    live: Option<&crate::scan::SharedData>,
) -> io::Result<(Tree, BuildStats, Timings)> {
    let geo = stream.geometry;
    let blocks = geo.mft_valid_data_length.div_ceil(STREAM_BLOCK);
    let workers = worker_count(blocks);
    let mut plan = Vec::new();
    for block in 0..blocks {
        if cancelled() {
            return Err(io::Error::other("scan cancelled"));
        }
        if let Some((pos, len)) = stream.contiguous_block(block) {
            plan.push((block as usize % workers, pos, len));
        }
    }
    let (outputs, inputs): (Vec<_>, Vec<_>) = (0..workers)
        .map(|_| {
            let (tx, rx) = crossbeam_channel::bounded(2);
            (tx, std::sync::Mutex::new(Some(rx)))
        })
        .unzip();
    let (recycle, pool) = crossbeam_channel::bounded(depth + workers * 3);
    std::thread::scope(|scope| {
        let producer = std::thread::Builder::new().spawn_scoped(scope, move || {
            let handles = (0..depth)
                .map(|_| open_volume(drive, true).map_err(io::Error::other))
                .collect::<io::Result<Vec<_>>>()?;
            ReadPort::new(handles, geo.bytes_per_sector)?.pump(&plan, outputs, pool)
        })?;
        let result = pipeline_with_workers(stream, cancelled, workers, live, move |lane| {
            let input = inputs[lane].lock().unwrap().take().unwrap();
            Ok(PortReader {
                fallback: None,
                drive,
                sector: geo.bytes_per_sector,
                input,
                recycle: recycle.clone(),
                current: None,
            })
        });
        producer
            .join()
            .map_err(|_| io::Error::other("IOCP producer panicked"))??;
        result
    })
}

// Independent handles keep seek offsets private. Workers read ahead while the
// consumer builds the tree. One bounded queue per lane preserves record order
// without an unbounded reorder buffer, even when one disk request stalls.
fn pipeline<V: VolumeIo, W: VolumeIo>(
    stream: &mut MftStream<V>,
    cancelled: &dyn Fn() -> bool,
    open: impl Fn(usize) -> io::Result<W> + Sync,
) -> io::Result<(Tree, BuildStats, Timings)> {
    let workers = worker_count(stream.geometry.mft_valid_data_length.div_ceil(STREAM_BLOCK));
    pipeline_with_workers(stream, cancelled, workers, None, open)
}

fn pipeline_with_workers<V: VolumeIo, W: VolumeIo>(
    stream: &mut MftStream<V>,
    cancelled: &dyn Fn() -> bool,
    workers: usize,
    live: Option<&crate::scan::SharedData>,
    open: impl Fn(usize) -> io::Result<W> + Sync,
) -> io::Result<(Tree, BuildStats, Timings)> {
    let geometry = stream.geometry;
    let blocks = geometry.mft_valid_data_length.div_ceil(STREAM_BLOCK);
    let mut timings = Timings {
        workers,
        ..Default::default()
    };
    let mut builder = Builder::new(Tree::new(), None);
    builder.stats.records_total = stream.record_count();
    let slots = builder.stats.records_total as usize;
    let dirs = (slots / 384).min(65536);
    builder.tree.reserve_dirs(dirs);
    builder.dirs.reserve(dirs);
    builder.seal_list.reserve(dirs);
    // Keep the growing tree in ScanData during I/O. Borrow it exclusively
    // for a single parsed batch, leaving all node IDs stable across frames.
    if let Some(data) = live {
        let mut data = data.write().unwrap_or_else(|e| e.into_inner());
        std::mem::swap(&mut builder.tree, &mut data.tree);
    }
    let mut published = None::<Instant>;
    let began = Instant::now();

    std::thread::scope(|scope| -> io::Result<()> {
        let mut lanes = Vec::new();
        for lane in 0..workers {
            let (send, recv) = crossbeam_channel::bounded(2);
            let (recycle, pool) = crossbeam_channel::bounded(3);
            let extents = stream.extents.clone();
            let open = &open;
            std::thread::Builder::new().spawn_scoped(scope, move || {
                let volume = match open(lane) {
                    Ok(v) => v,
                    Err(e) => {
                        let _ = send.send(Err(e));
                        return;
                    }
                };
                let mut reader = MftStream {
                    volume,
                    geometry,
                    extents,
                    cache: Vec::new(),
                    cache_start: 0,
                    cache_valid: false,
                    scratch: Vec::new(),
                };

                for block in (lane as u64..blocks).step_by(workers) {
                    let result = reader.parse_block(
                        block,
                        pool.try_recv().unwrap_or_default(),
                        (block + (workers as u64) < blocks).then_some(block + workers as u64),
                    );
                    let failed = result.is_err();
                    if send.send(result).is_err() || failed {
                        break;
                    }
                }
            })?;
            lanes.push((recv, recycle));
        }
        // Keep only parsed batches. Look ahead at most 16 MiB of logical
        // MFT data, and only for blocks containing attribute lists.
        let mut ahead = std::collections::VecDeque::new();
        // The scan passes every extension record anyway, so files wait for
        // theirs until the end instead of one random read each. Directories
        // cannot wait: their children need them.
        let mut kept = HashMap::new();
        let mut later = Vec::new();
        let mut scratch = vec![0; stream.record_size()];
        let per_block = STREAM_BLOCK / u64::from(geometry.record_size);
        let mut received = 0u64;
        let outcome = 'consume: {
            for block in 0..blocks {
                if cancelled() {
                    builder.stats.cancelled = true;
                    builder.gap_root = true;
                    break;
                }
                let mut receive = |number: u64| -> io::Result<Batch> {
                    let start = Instant::now();
                    let batch = lanes[number as usize % workers]
                        .0
                        .recv()
                        .map_err(|_| io::Error::other("MFT worker disconnected"))??;
                    timings.wait += start.elapsed();
                    if timings.first.is_zero() {
                        timings.first = began.elapsed();
                    }
                    timings.read += batch.read;
                    timings.parse += batch.parse;
                    Ok(batch)
                };
                let mut batch = if let Some(batch) = ahead.pop_front() {
                    batch
                } else {
                    received += 1;
                    match receive(block) {
                        Ok(batch) => batch,
                        Err(e) => break 'consume Err(e),
                    }
                };
                let first = block * per_block;
                for &i in &batch.extensions {
                    if let Parsed::Full(full) = &batch.slots[i]
                        && kept.len() < EXTENSIONS_KEPT
                    {
                        kept.insert(first + i as u64, full.record.clone());
                    }
                }
                batch.lists.retain(|&i| {
                    let slot = &mut batch.slots[i];
                    let wait = first + i as u64 >= 16
                        && matches!(slot, Parsed::Full(full) if !full.record.is_dir());
                    if wait && let Parsed::Full(full) = std::mem::replace(slot, Parsed::Later) {
                        later.push((first + i as u64, full));
                    }
                    !wait
                });
                if !batch.lists.is_empty() {
                    while received < blocks && ahead.len() < 16 {
                        if cancelled() {
                            builder.stats.cancelled = true;
                            builder.gap_root = true;
                            break 'consume Ok(());
                        }
                        match receive(received) {
                            Ok(batch) => ahead.push_back(batch),
                            Err(e) => break 'consume Err(e),
                        }
                        received += 1;
                    }
                    let start = Instant::now();
                    for &i in &batch.lists {
                        let Parsed::Full(mut full) =
                            std::mem::replace(&mut batch.slots[i], Parsed::Invalid)
                        else {
                            unreachable!()
                        };
                        full.resolve(first + i as u64, stream, &mut scratch, |index| {
                            let hit = kept.remove(&index).or_else(|| {
                                let relative = index.checked_sub(first)?;
                                let delta = relative / per_block;
                                let window = if delta == 0 {
                                    &batch
                                } else {
                                    ahead.get((delta - 1) as usize)?
                                };
                                match window.slots.get((relative % per_block) as usize)? {
                                    Parsed::Full(record) if record.record.is_extension() => {
                                        Some(record.record.clone())
                                    }
                                    _ => None,
                                }
                            });
                            if hit.is_some() {
                                timings.extension_hits += 1;
                            } else {
                                timings.extension_reads += 1;
                            }
                            hit
                        });
                        batch.slots[i] = Parsed::Full(full);
                    }
                    timings.resolve += start.elapsed();
                }
                let start = Instant::now();
                if let Some(shared) = live {
                    let mut data = shared.write().unwrap_or_else(|e| e.into_inner());
                    data.blocked_ms += start.elapsed().as_secs_f64() * 1000.0;
                    std::mem::swap(&mut builder.tree, &mut data.tree);
                    builder.apply_batch(first, &mut batch);
                    std::mem::swap(&mut builder.tree, &mut data.tree);
                    if published.is_none_or(|t| t.elapsed() >= Duration::from_millis(150)) {
                        data.tree.finalize();
                        data.mft_progress = (((block + 1) * 100 / blocks).min(99)) as u8;
                        data.publish_mft();
                        if data.known_bytes > 0 {
                            published = Some(Instant::now());
                        }
                    }
                } else {
                    builder.apply_batch(first, &mut batch);
                }
                timings.build += start.elapsed();
                let _ = lanes[block as usize % workers].1.try_send(batch);
                if builder.stopped {
                    break;
                }
            }
            Ok(())
        };
        // A cancelled or broken scan still shows the files it has passed, with
        // what their first record says and without another read.
        let mut later = later.into_iter().peekable();
        while later.peek().is_some() && !builder.stopped {
            let start = Instant::now();
            let mut chunk: Vec<_> = later.by_ref().take(LATER_CHUNK).collect();
            for (index, full) in &mut chunk {
                if !builder.stats.cancelled && cancelled() {
                    builder.stats.cancelled = true;
                    builder.gap_root = true;
                }
                if builder.stats.cancelled || outcome.is_err() {
                    full.list_failed = true;
                    continue;
                }
                full.resolve(*index, stream, &mut scratch, |index| {
                    let hit = kept.remove(&index);
                    if hit.is_some() {
                        timings.extension_hits += 1;
                    } else {
                        timings.extension_reads += 1;
                    }
                    hit
                });
            }
            timings.resolve += start.elapsed();
            let start = Instant::now();
            let mut data = live.map(|shared| shared.write().unwrap_or_else(|e| e.into_inner()));
            if let Some(data) = data.as_mut() {
                std::mem::swap(&mut builder.tree, &mut data.tree);
            }
            for (index, full) in chunk {
                if builder.stopped {
                    break;
                }
                apply_full(&mut builder, index, *full);
            }
            if let Some(data) = data.as_mut() {
                std::mem::swap(&mut builder.tree, &mut data.tree);
            }
            timings.build += start.elapsed();
        }
        // Dropping receivers releases blocked producers before scope joins.
        outcome
    })?;
    let start = Instant::now();
    let mut guard = live.map(|shared| shared.write().unwrap_or_else(|e| e.into_inner()));
    if let Some(data) = guard.as_mut() {
        std::mem::swap(&mut builder.tree, &mut data.tree);
    }
    let (mut tree, stats) = builder.finish();
    if let Some(data) = guard.as_mut() {
        std::mem::swap(&mut tree, &mut data.tree);
        data.publish_mft();
    }
    timings.build += start.elapsed();
    Ok((tree, stats, timings))
}

/// Result of a successful MFT scan.
pub(crate) struct MftReport {
    pub volume: String,
    pub tree: Tree,
    pub stats: BuildStats,
    pub timings: Timings,
}

// Benchmark the production record parser on actual MFT bytes. USA fixups
// modify the input, so each pass gets a private copy outside the timed region.
fn ram_pass(data: &mut [u8], first: u64, geo: VolumeGeometry) -> [u64; 4] {
    let mut names = Vec::with_capacity(16384);
    let mut totals = [0; 4];
    let size = geo.record_size as usize;
    for (i, raw) in data.chunks_exact_mut(size).enumerate() {
        if i.is_multiple_of(STREAM_BLOCK as usize / size) {
            names.clear();
        }
        let result = parse_slot(first + i as u64, raw, geo.bytes_per_sector, &mut names);
        let class = match std::hint::black_box(&result) {
            Ok(Parsed::Simple { .. }) => 0,
            Ok(Parsed::Full(_)) => 1,
            Err(RecordDefect::Free) => 2,
            Err(RecordDefect::BadMagic) if raw.iter().all(|&b| b == 0) => 2,
            _ => 3,
        };
        totals[class] += 1;
    }
    std::hint::black_box(names);
    totals
}

pub(crate) fn benchmark_ram(
    drive: DriveLetter,
    cancelled: &dyn Fn() -> bool,
) -> Result<serde_json::Value, MftError> {
    let handle = open_volume(drive, false)?;
    let geo = query_geometry(&handle)?;
    let volume = NtfsVolume::new(handle, geo.bytes_per_sector);
    let mut stream = MftStream::open(volume, geo)?;
    let workers = std::thread::available_parallelism()
        .map_or(4, usize::from)
        .min(6);
    let mut raw = Vec::with_capacity(192 * STREAM_BLOCK as usize);
    let mut work = Vec::with_capacity(raw.capacity());
    let mut serial = Duration::ZERO;
    let mut parallel = Duration::ZERO;
    let mut totals = [0u64; 4];
    let mut offset = 0;
    while offset < geo.mft_valid_data_length {
        let first = offset / u64::from(geo.record_size);
        raw.clear();
        for _ in 0..192 {
            if cancelled() {
                return Err(MftError::Io("benchmark canceled".into()));
            }
            if offset >= geo.mft_valid_data_length {
                break;
            }
            stream
                .load_block(offset)
                .map_err(|e| MftError::Io(e.to_string()))?;
            raw.extend_from_slice(&stream.cache);
            offset += stream.cache.len() as u64;
        }
        work.clear();
        work.extend_from_slice(&raw);
        let start = Instant::now();
        let counts = ram_pass(&mut work, first, geo);
        serial += start.elapsed();
        work.copy_from_slice(&raw);
        let stride = work.len().div_ceil(STREAM_BLOCK as usize * workers) * STREAM_BLOCK as usize;
        let start = Instant::now();
        let other = std::thread::scope(|scope| {
            let mut tasks = Vec::new();
            for (i, chunk) in work.chunks_mut(stride).enumerate() {
                let index = first + (i * stride / geo.record_size as usize) as u64;
                tasks.push(scope.spawn(move || ram_pass(chunk, index, geo)));
            }
            let mut sum = [0u64; 4];
            for task in tasks {
                for (n, v) in sum
                    .iter_mut()
                    .zip(task.join().expect("MFT benchmark worker"))
                {
                    *n += v;
                }
            }
            sum
        });
        parallel += start.elapsed();
        if counts != other {
            return Err(MftError::Io("parser results differ".into()));
        }
        for (n, v) in totals.iter_mut().zip(counts) {
            *n += v;
        }
    }
    Ok(
        serde_json::json!({"mode":"mft-ram","volume":drive.volume_name(),"records":stream.record_count(),
        "bytes":geo.mft_valid_data_length,"workers":workers,"serial_ms":serial.as_secs_f64()*1000.0,
        "parallel_ms":parallel.as_secs_f64()*1000.0,"simple":totals[0],"full":totals[1],"free":totals[2],"invalid":totals[3],
        "peak_working_set_bytes":crate::profile::current_memory().peak_working_set_bytes}),
    )
}

fn read_config(config: &str) -> Option<(u64, usize)> {
    let (k, d) = config.split_once(',')?;
    let kib = k.parse::<u64>().ok()?;
    let depth = d.parse::<usize>().ok()?;
    (kib.is_power_of_two() && (256..=4096).contains(&kib) && (1..=64).contains(&depth))
        .then(|| (kib * 1024, depth))
}

/// Measure the mapped transfers only. Each slot owns one outstanding request.
pub(crate) fn benchmark_read(
    drive: DriveLetter,
    cancelled: &dyn Fn() -> bool,
) -> Result<serde_json::Value, MftError> {
    let handle = open_volume(drive, false)?;
    let geo = query_geometry(&handle)?;
    let stream = MftStream::open(NtfsVolume::new(handle, geo.bytes_per_sector), geo)?;
    let config = std::env::var("DISK_MFT_IO").unwrap_or_else(|_| "1024,4".into());
    let (block, depth) = read_config(&config).ok_or_else(|| {
        MftError::Io("DISK_MFT_IO: expected KiB,depth (256..4096 powers of two, 1..64)".into())
    })?;
    let cluster = u64::from(geo.bytes_per_cluster);
    let mut ranges = Vec::new();
    let mut offset = 0;
    let mut physical_bytes = 0;
    while offset < geo.mft_valid_data_length {
        let extent = find_extent(&stream.extents, offset / cluster)
            .ok_or_else(|| MftError::Io("MFT stream gap".into()))?;
        let overflow = || MftError::Io("MFT range overflow".into());
        let next = extent
            .vcn
            .checked_add(extent.clusters)
            .and_then(|v| v.checked_mul(cluster))
            .ok_or_else(overflow)?
            .min(geo.mft_valid_data_length);
        if next <= offset {
            return Err(overflow());
        }
        if let Some(lcn) = extent.lcn {
            while offset < next {
                let len = (next - offset).min(block);
                let pos = lcn
                    .checked_mul(cluster)
                    .and_then(|v| v.checked_add(offset - extent.vcn * cluster))
                    .ok_or_else(overflow)?;
                ranges.push((pos, len as usize));
                physical_bytes += len;
                offset += len;
            }
        }
        offset = next;
    }
    let mut slots = Vec::new();
    let err = |e: io::Error| MftError::Io(format!("MFT read: {e}"));
    for _ in 0..depth {
        let mut slot =
            AsyncVolume::new(open_volume(drive, true)?, geo.bytes_per_sector).map_err(err)?;
        slot.buffer = AlignedBuffer::new(block as usize, 4096).map_err(err)?;
        slots.push(slot);
    }
    let start = Instant::now();
    for (i, &(pos, len)) in ranges.iter().enumerate() {
        if cancelled() {
            return Err(MftError::Io("benchmark canceled".into()));
        }
        let slot = &mut slots[i % depth];
        slot.finish().map_err(err)?;
        slot.submit(pos, len).map_err(err)?;
    }
    for slot in &mut slots {
        slot.finish().map_err(err)?;
    }
    let seconds = start.elapsed().as_secs_f64();
    Ok(
        serde_json::json!({"mode":"mft-read","volume":drive.volume_name(),"bytes":physical_bytes,
        "requests":ranges.len(),"block_kib":block/1024,"depth":depth,"elapsed_ms":seconds*1000.0,
        "gb_s":physical_bytes as f64/seconds/1e9,"peak_working_set_bytes":crate::profile::current_memory().peak_working_set_bytes}),
    )
}

pub(crate) fn scan_live(
    drive: DriveLetter,
    cancelled: &dyn Fn() -> bool,
    data: &crate::scan::SharedData,
) -> Result<(BuildStats, Timings), MftError> {
    let start = Instant::now();
    let handle = open_volume(drive, false)?;
    let geometry = query_geometry(&handle)?;
    let mut stream = MftStream::open(NtfsVolume::new(handle, geometry.bytes_per_sector), geometry)?;
    let open = start.elapsed();
    port_pipeline(&mut stream, drive, cancelled, 4, Some(data))
        .map(|(_, stats, timings)| (stats, Timings { open, ..timings }))
        .map_err(|e| MftError::Io(format!("MFT: {e}")))
}

/// Runs an MFT scan of the whole volume identified by `drive`.
pub(crate) fn scan(
    drive: DriveLetter,
    cancelled: &dyn Fn() -> bool,
) -> Result<MftReport, MftError> {
    let volume_name = drive.volume_name();
    let handle = open_volume(drive, false)?;
    let geometry = query_geometry(&handle)?;
    let volume = NtfsVolume::new(handle, geometry.bytes_per_sector);
    let mut stream = MftStream::open(volume, geometry)?;
    let depth = std::env::var_os("DISK_MFT_IOCP")
        .unwrap_or_else(|| "4".into())
        .to_str()
        .and_then(|v| v.parse::<usize>().ok())
        .filter(|&d| d <= 64)
        .ok_or_else(|| MftError::Io("DISK_MFT_IOCP: expected 0..64".into()))?;
    let (tree, stats, timings) = if depth > 0 {
        port_pipeline(&mut stream, drive, cancelled, depth, None)
    } else {
        pipeline(&mut stream, cancelled, |_| {
            let handle = open_volume(drive, true).map_err(io::Error::other)?;
            AsyncVolume::new(handle, geometry.bytes_per_sector)
        })
    }
    .map_err(|error| MftError::Io(format!("MFT scan: {error}")))?;
    Ok(MftReport {
        volume: volume_name,
        timings,
        tree,
        stats,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    const SEC: u32 = 512;

    fn put_u16(bytes: &mut [u8], off: usize, value: u16) {
        bytes[off..off + 2].copy_from_slice(&value.to_le_bytes());
    }
    fn put_u32(bytes: &mut [u8], off: usize, value: u32) {
        bytes[off..off + 4].copy_from_slice(&value.to_le_bytes());
    }
    fn put_u64(bytes: &mut [u8], off: usize, value: u64) {
        bytes[off..off + 8].copy_from_slice(&value.to_le_bytes());
    }

    struct RecordBuilder {
        record_size: usize,
        sector_size: u32,
        sequence: u16,
        link_count: u16,
        flags: u16,
        base_ref: u64,
        record_number: u32,
        usn: u16,
        attrs: Vec<Vec<u8>>,
    }

    impl RecordBuilder {
        fn new(record_size: usize, sector_size: u32) -> Self {
            Self {
                record_size,
                sector_size,
                sequence: 1,
                link_count: 1,
                flags: FILE_RECORD_IN_USE,
                base_ref: 0,
                record_number: 0,
                usn: 0xA55A,
                attrs: Vec::new(),
            }
        }
        fn sequence(mut self, sequence: u16) -> Self {
            self.sequence = sequence;
            self
        }
        fn link_count(mut self, count: u16) -> Self {
            self.link_count = count;
            self
        }
        fn directory(mut self) -> Self {
            self.flags |= FILE_RECORD_DIRECTORY;
            self
        }
        fn free(mut self) -> Self {
            self.flags &= !FILE_RECORD_IN_USE;
            self
        }
        fn base_ref(mut self, record: u64, sequence: u16) -> Self {
            self.base_ref = record | (u64::from(sequence) << 48);
            self
        }
        fn record_number(mut self, number: u32) -> Self {
            self.record_number = number;
            self
        }
        fn attr(mut self, attr: Vec<u8>) -> Self {
            self.attrs.push(attr);
            self
        }
        fn build(&self) -> Vec<u8> {
            assert_eq!(self.record_size % self.sector_size as usize, 0);
            let sectors = self.record_size / self.sector_size as usize;
            let usa_offset = 0x30usize;
            let usa_count = sectors + 1;
            let first_attr = (usa_offset + 2 * usa_count + 7) & !7;
            let mut bytes = vec![0u8; self.record_size];
            bytes[0..4].copy_from_slice(b"FILE");
            put_u16(&mut bytes, 0x04, usa_offset as u16);
            put_u16(&mut bytes, 0x06, usa_count as u16);
            put_u16(&mut bytes, 0x10, self.sequence);
            put_u16(&mut bytes, 0x12, self.link_count);
            put_u16(&mut bytes, 0x14, first_attr as u16);
            put_u16(&mut bytes, 0x16, self.flags);
            put_u64(&mut bytes, 0x20, self.base_ref);
            put_u32(&mut bytes, 0x2C, self.record_number);
            let mut off = first_attr;
            for attr in &self.attrs {
                assert!(off + attr.len() <= self.record_size);
                bytes[off..off + attr.len()].copy_from_slice(attr);
                off += attr.len();
            }
            put_u32(&mut bytes, off, ATTR_END_MARKER);
            off += 8;
            put_u32(&mut bytes, 0x18, off as u32);
            put_u32(&mut bytes, 0x1C, self.record_size as u32);
            put_u16(&mut bytes, usa_offset, self.usn);
            for k in 1..=sectors {
                let trailer = k * self.sector_size as usize - 2;
                let original = u16::from_le_bytes([bytes[trailer], bytes[trailer + 1]]);
                put_u16(&mut bytes, usa_offset + 2 * k, original);
                put_u16(&mut bytes, trailer, self.usn);
            }
            bytes
        }
    }

    fn attr_resident(kind: u32, flags: u16, name: &[u16], value: &[u8]) -> Vec<u8> {
        let name_bytes: Vec<u8> = name.iter().flat_map(|unit| unit.to_le_bytes()).collect();
        assert!(name_bytes.len() <= 510);
        let name_off = 0x18usize;
        let value_off = (name_off + name_bytes.len() + 7) & !7;
        let len = (value_off + value.len() + 7) & !7;
        let mut attr = vec![0u8; len];
        put_u32(&mut attr, 0x00, kind);
        put_u32(&mut attr, 0x04, len as u32);
        attr[0x08] = 0;
        attr[0x09] = name.len() as u8;
        put_u16(&mut attr, 0x0A, name_off as u16);
        put_u16(&mut attr, 0x0C, flags);
        put_u16(&mut attr, 0x0E, 0);
        put_u32(&mut attr, 0x10, value.len() as u32);
        put_u16(&mut attr, 0x14, value_off as u16);
        attr[name_off..name_off + name_bytes.len()].copy_from_slice(&name_bytes);
        attr[value_off..value_off + value.len()].copy_from_slice(value);
        attr
    }

    #[allow(clippy::too_many_arguments)]
    fn attr_nonresident(
        kind: u32,
        flags: u16,
        name: &[u16],
        lowest_vcn: u64,
        highest_vcn: u64,
        real_size: u64,
        allocated_size: u64,
        runs: &[u8],
    ) -> Vec<u8> {
        let name_bytes: Vec<u8> = name.iter().flat_map(|unit| unit.to_le_bytes()).collect();
        assert!(name_bytes.len() <= 510);
        let name_off = 0x48usize;
        let run_off = (name_off + name_bytes.len() + 7) & !7;
        let len = (run_off + runs.len() + 7) & !7;
        let mut attr = vec![0u8; len];
        put_u32(&mut attr, 0x00, kind);
        put_u32(&mut attr, 0x04, len as u32);
        attr[0x08] = 1;
        attr[0x09] = name.len() as u8;
        put_u16(&mut attr, 0x0A, name_off as u16);
        put_u16(&mut attr, 0x0C, flags);
        put_u16(&mut attr, 0x0E, 0);
        put_u64(&mut attr, 0x10, lowest_vcn);
        put_u64(&mut attr, 0x18, highest_vcn);
        put_u16(&mut attr, 0x20, run_off as u16);
        put_u64(&mut attr, 0x28, allocated_size);
        put_u64(&mut attr, 0x30, real_size);
        put_u64(&mut attr, 0x38, real_size);
        put_u64(&mut attr, 0x40, 0);
        attr[name_off..name_off + name_bytes.len()].copy_from_slice(&name_bytes);
        attr[run_off..run_off + runs.len()].copy_from_slice(runs);
        attr
    }

    fn encode_runlist(runs: &[(u64, Option<i64>)]) -> Vec<u8> {
        let mut out = Vec::new();
        for &(clusters, lcn) in runs {
            let mut len_bytes = Vec::new();
            let mut value = clusters;
            loop {
                len_bytes.push((value & 0xFF) as u8);
                value >>= 8;
                if value == 0 {
                    break;
                }
            }
            match lcn {
                None => {
                    out.push(len_bytes.len() as u8);
                    out.extend_from_slice(&len_bytes);
                }
                Some(lcn) => {
                    let mut n = 1usize;
                    let off_bytes = loop {
                        if n == 8 {
                            break lcn.to_le_bytes()[..8].to_vec();
                        }
                        let min = -(1i64 << (8 * n - 1));
                        let max = (1i64 << (8 * n - 1)) - 1;
                        if lcn >= min && lcn <= max {
                            break lcn.to_le_bytes()[..n].to_vec();
                        }
                        n += 1;
                    };
                    out.push((len_bytes.len() as u8) | ((off_bytes.len() as u8) << 4));
                    out.extend_from_slice(&len_bytes);
                    out.extend_from_slice(&off_bytes);
                }
            }
        }
        out.push(0);
        out
    }

    fn attr_standard_info(flags: u32) -> Vec<u8> {
        let mut value = vec![0u8; 0x48];
        put_u32(&mut value, 0x20, flags);
        attr_resident(ATTR_STANDARD_INFORMATION, 0, &[], &value)
    }

    fn attr_file_name_units(
        parent_record: u64,
        parent_sequence: u16,
        units: &[u16],
        namespace: u8,
    ) -> Vec<u8> {
        assert!(units.len() <= 255);
        let mut value = vec![0u8; 0x42 + units.len() * 2];
        put_u64(
            &mut value,
            0x00,
            parent_record | (u64::from(parent_sequence) << 48),
        );
        put_u64(&mut value, 0x30, 0);
        put_u32(&mut value, 0x38, 0);
        value[0x40] = units.len() as u8;
        value[0x41] = namespace;
        for (index, unit) in units.iter().enumerate() {
            put_u16(&mut value, 0x42 + index * 2, *unit);
        }
        attr_resident(ATTR_FILE_NAME, 0, &[], &value)
    }

    fn attr_file_name(
        parent_record: u64,
        parent_sequence: u16,
        name: &str,
        namespace: u8,
    ) -> Vec<u8> {
        let units: Vec<u16> = name.encode_utf16().collect();
        attr_file_name_units(parent_record, parent_sequence, &units, namespace)
    }

    fn attr_data_resident(bytes: &[u8]) -> Vec<u8> {
        attr_resident(ATTR_DATA, 0, &[], bytes)
    }

    fn attr_data_resident_named(name: &str, bytes: &[u8]) -> Vec<u8> {
        let units: Vec<u16> = name.encode_utf16().collect();
        attr_resident(ATTR_DATA, 0, &units, bytes)
    }

    fn attr_data_nonresident(
        flags: u16,
        lowest_vcn: u64,
        clusters: u64,
        real_size: u64,
    ) -> Vec<u8> {
        let runs = encode_runlist(&[(clusters, Some(10))]);
        attr_nonresident(
            ATTR_DATA,
            flags,
            &[],
            lowest_vcn,
            lowest_vcn + clusters - 1,
            real_size,
            clusters * 4096,
            &runs,
        )
    }

    fn attr_list_entry(kind: u32, name: &str, lowest_vcn: u64, file_reference: u64) -> Vec<u8> {
        let units: Vec<u16> = name.encode_utf16().collect();
        let name_bytes: Vec<u8> = units.iter().flat_map(|unit| unit.to_le_bytes()).collect();
        assert!(name_bytes.len() <= 510);
        let name_off = 0x1Ausize;
        let length = (name_off + name_bytes.len() + 7) & !7;
        let mut entry = vec![0u8; length];
        put_u32(&mut entry, 0x00, kind);
        put_u16(&mut entry, 0x04, length as u16);
        entry[0x06] = units.len() as u8;
        entry[0x07] = name_off as u8;
        put_u64(&mut entry, 0x08, lowest_vcn);
        put_u64(&mut entry, 0x10, file_reference);
        put_u16(&mut entry, 0x18, 0);
        entry[name_off..name_off + name_bytes.len()].copy_from_slice(&name_bytes);
        entry
    }

    fn attr_attribute_list(entries: &[Vec<u8>]) -> Vec<u8> {
        let value: Vec<u8> = entries.concat();
        attr_resident(ATTR_ATTRIBUTE_LIST, 0, &[], &value)
    }

    fn file_ref(record: u64, sequence: u16) -> u64 {
        record | (u64::from(sequence) << 48)
    }

    fn root_record(sequence: u16) -> Vec<u8> {
        RecordBuilder::new(1024, SEC)
            .record_number(5)
            .sequence(sequence)
            .directory()
            .attr(attr_standard_info(0x10))
            .attr(attr_file_name(5, sequence, "$", 3))
            .build()
    }

    fn free_record() -> Vec<u8> {
        RecordBuilder::new(1024, SEC).free().build()
    }

    fn parse(bytes: &[u8]) -> Result<FileRecord, RecordDefect> {
        parse_record(bytes, SEC)
    }

    fn extract_from(record_number: u64, bytes: &[u8]) -> (FileRecord, Extracted) {
        let record = parse(bytes).unwrap();
        let extracted = extract_record(record_number, &record, &record.attributes);
        (record, extracted)
    }

    struct MemVolume {
        sector: u32,
        data: Vec<u8>,
    }

    impl VolumeIo for MemVolume {
        fn read_aligned(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
            let sector = self.sector as usize;
            assert_eq!(offset as usize % sector, 0, "unaligned read offset");
            assert_eq!(buf.len() % sector, 0, "unaligned read length");
            let start = offset as usize;
            let end = start + buf.len();
            if end > self.data.len() {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "read past image",
                ));
            }
            buf.copy_from_slice(&self.data[start..end]);
            Ok(())
        }
    }

    struct MemRecords {
        sector: u32,
        record_size: usize,
        records: Vec<Option<Vec<u8>>>,
        bytes_per_cluster: u64,
        image: Vec<u8>,
    }

    impl MemRecords {
        fn new(total: usize, entries: &[(usize, Vec<u8>)]) -> Self {
            let mut records: Vec<Option<Vec<u8>>> =
                (0..total).map(|_| Some(free_record())).collect();
            for (index, bytes) in entries {
                records[*index] = Some(bytes.clone());
            }
            Self {
                sector: SEC,
                record_size: 1024,
                records,
                bytes_per_cluster: 512,
                image: Vec::new(),
            }
        }
    }

    impl RecordSource for MemRecords {
        fn bytes_per_sector(&self) -> u32 {
            self.sector
        }
        fn record_size(&self) -> usize {
            self.record_size
        }
        fn record_count(&self) -> u64 {
            self.records.len() as u64
        }
        fn read_record(&mut self, index: u64, out: &mut [u8]) -> io::Result<bool> {
            let Some(Some(bytes)) = self.records.get(index as usize) else {
                return Ok(false);
            };
            if bytes.len() != out.len() {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "record size"));
            }
            out.copy_from_slice(bytes);
            Ok(true)
        }
        fn read_attribute_data(&mut self, attr: &Attribute) -> io::Result<Vec<u8>> {
            if attr.resident {
                return Ok(attr.value.clone());
            }
            let sector = self.sector;
            let cluster = self.bytes_per_cluster;
            let volume_bytes = self.image.len() as u64;
            let data = self.image.as_slice();
            let mut volume = SliceVolume { sector, data };
            read_nonresident_value(&mut volume, u64::from(sector), cluster, volume_bytes, attr)
        }
    }

    struct SliceVolume<'a> {
        sector: u32,
        data: &'a [u8],
    }

    impl VolumeIo for SliceVolume<'_> {
        fn read_aligned(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
            let sector = self.sector as usize;
            assert_eq!(offset as usize % sector, 0, "unaligned read offset");
            assert_eq!(buf.len() % sector, 0, "unaligned read length");
            let start = offset as usize;
            let end = start + buf.len();
            if end > self.data.len() {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "read past image",
                ));
            }
            buf.copy_from_slice(&self.data[start..end]);
            Ok(())
        }
    }

    fn child_names(tree: &Tree, id: NodeId) -> Vec<String> {
        tree.children(id)
            .map(|child| String::from_utf16_lossy(tree.name(child)))
            .collect()
    }

    fn build_from_records(
        total: usize,
        entries: &[(usize, Vec<u8>)],
        limit: Option<usize>,
    ) -> (Tree, BuildStats) {
        let mut source = MemRecords::new(total, entries);
        build_tree(&mut source, &|| false, limit).unwrap()
    }

    // ---- Record parsing and USA fixup ----

    #[test]
    fn ram_pass_counts_classes_with_nonzero_first_record() {
        let geo = VolumeGeometry {
            bytes_per_sector: SEC,
            bytes_per_cluster: 4096,
            record_size: 1024,
            mft_start_lcn: 0,
            mft_valid_data_length: 4096,
            volume_bytes: 4096,
        };
        let file = RecordBuilder::new(1024, SEC)
            .attr(attr_file_name(5, 1, "entry", 0))
            .attr(attr_data_resident(b"abc"))
            .build();
        let complex = RecordBuilder::new(1024, SEC)
            .attr(attr_file_name(5, 1, "a", 1))
            .attr(attr_file_name(5, 1, "b", 1))
            .build();
        let mut bytes = [file, complex, free_record(), vec![1; 1024]].concat();
        assert_eq!(ram_pass(&mut bytes, 16, geo), [1, 1, 1, 1]);
    }

    #[test]
    fn fixup_restores_cross_sector_bytes_and_detects_tears() {
        let payload: Vec<u8> = (0..700).map(|i| (i % 251) as u8).collect();
        let bytes = RecordBuilder::new(1024, SEC)
            .sequence(9)
            .link_count(3)
            .attr(attr_standard_info(0x20))
            .attr(attr_data_resident(&payload))
            .build();
        let record = parse(&bytes).unwrap();
        assert_eq!(record.sequence, 9);
        assert_eq!(record.link_count, 3);
        assert_eq!(unnamed_data_size(&record.attributes), Some(700));
        let data = record
            .attributes
            .iter()
            .find(|attr| attr.kind == ATTR_DATA)
            .expect("data attribute");
        assert_eq!(data.value, payload);

        let mut torn = bytes.clone();
        torn[1022] ^= 0xFF;
        assert_eq!(parse(&torn).unwrap_err(), RecordDefect::FixupMismatch);

        let mut torn_first = bytes.clone();
        torn_first[510] ^= 0x01;
        assert_eq!(parse(&torn_first).unwrap_err(), RecordDefect::FixupMismatch);

        let mut bad_usn = bytes.clone();
        bad_usn[0x30] ^= 0x01;
        assert_eq!(parse(&bad_usn).unwrap_err(), RecordDefect::FixupMismatch);
    }

    #[test]
    fn parse_record_rejects_bad_magic_zeros_and_short_input() {
        let bytes = RecordBuilder::new(1024, SEC)
            .attr(attr_standard_info(0))
            .build();
        let mut baad = bytes.clone();
        baad[0..4].copy_from_slice(b"BAAD");
        assert_eq!(parse(&baad).unwrap_err(), RecordDefect::BadMagic);
        assert_eq!(parse(&vec![0u8; 1024]).unwrap_err(), RecordDefect::BadMagic);
        assert_eq!(parse(&bytes[..0x20]).unwrap_err(), RecordDefect::Truncated);
        assert_eq!(parse(&[]).unwrap_err(), RecordDefect::Truncated);
    }

    #[test]
    fn free_records_are_reported_as_free_and_flags_are_parsed() {
        let free = RecordBuilder::new(1024, SEC)
            .free()
            .attr(attr_standard_info(0))
            .build();
        assert_eq!(parse(&free).unwrap_err(), RecordDefect::Free);

        let file = parse(
            &RecordBuilder::new(1024, SEC)
                .attr(attr_standard_info(0x20))
                .build(),
        )
        .unwrap();
        assert!(!file.is_dir());
        assert!(!file.is_extension());
        assert_eq!(file.base_reference(), None);
        assert_eq!(file.flags & FILE_RECORD_IN_USE, FILE_RECORD_IN_USE);

        let dir = parse(
            &RecordBuilder::new(1024, SEC)
                .directory()
                .attr(attr_standard_info(0x10))
                .build(),
        )
        .unwrap();
        assert!(dir.is_dir());
    }

    #[test]
    fn extension_records_expose_base_reference() {
        let record = parse(
            &RecordBuilder::new(1024, SEC)
                .sequence(2)
                .base_ref(100, 3)
                .build(),
        )
        .unwrap();
        assert!(record.is_extension());
        assert_eq!(record.base_reference(), Some((100, 3)));
    }

    #[test]
    fn records_parse_for_all_supported_sizes_and_sectors() {
        for (record_size, sector) in [(1024usize, 512u32), (4096, 512), (4096, 4096)] {
            let bytes = RecordBuilder::new(record_size, sector)
                .sequence(4)
                .attr(attr_standard_info(0x20))
                .attr(attr_data_resident(b"hello"))
                .build();
            let record = parse_record(&bytes, sector).unwrap();
            assert_eq!(record.sequence, 4);
            assert_eq!(unnamed_data_size(&record.attributes), Some(5));
        }
    }

    // ---- Runlists ----

    #[test]
    fn runlist_decodes_positive_negative_sparse_and_multibyte_runs() {
        let raw = [
            0x21, 0x02, 0x0A, 0x00, // +10 LCN, 2 clusters
            0x11, 0x03, 0xFC, // -4 LCN, 3 clusters
            0x01, 0x01, // sparse, 1 cluster
            0x22, 0x2C, 0x01, 0xE8, 0x03, // +1000 LCN, 300 clusters
            0x00,
        ];
        let extents = parse_runlist(&raw, 5).unwrap();
        assert_eq!(
            extents,
            vec![
                Extent {
                    vcn: 5,
                    lcn: Some(10),
                    clusters: 2
                },
                Extent {
                    vcn: 7,
                    lcn: Some(6),
                    clusters: 3
                },
                Extent {
                    vcn: 10,
                    lcn: None,
                    clusters: 1
                },
                Extent {
                    vcn: 11,
                    lcn: Some(1006),
                    clusters: 300
                },
            ]
        );
        assert_eq!(parse_runlist(&[0x00], 0).unwrap(), Vec::<Extent>::new());
        let encoded = encode_runlist(&[(2, Some(10)), (3, Some(-4)), (1, None), (300, Some(1000))]);
        assert_eq!(parse_runlist(&encoded, 5).unwrap(), extents);
    }

    #[test]
    fn runlist_rejects_malformed_runs() {
        let bad: &[&[u8]] = &[
            &[],
            &[0x01, 0x05],
            &[0x10, 0x01, 0x00],
            &[0x01, 0x00, 0x00],
            &[0x91, 0x01, 0x00, 0x00, 0x00],
            &[0x21, 0x05],
            &[0x11, 0x01, 0xFF, 0x00],
        ];
        for raw in bad {
            assert_eq!(
                parse_runlist(raw, 0).unwrap_err(),
                RecordDefect::BadAttribute,
                "runlist {raw:?}"
            );
        }
        let overflow = [0x01, 0x01, 0x00];
        assert_eq!(
            parse_runlist(&overflow, u64::MAX).unwrap_err(),
            RecordDefect::BadAttribute
        );
    }

    #[test]
    fn nonresident_attribute_requires_contiguous_vcn_coverage() {
        let runs = encode_runlist(&[(2, Some(10))]);
        let bytes = RecordBuilder::new(1024, SEC)
            .attr(attr_nonresident(
                ATTR_DATA,
                0,
                &[],
                0,
                5, // expects 6 clusters, runlist covers 2
                128,
                128,
                &runs,
            ))
            .build();
        assert_eq!(parse(&bytes).unwrap_err(), RecordDefect::BadAttribute);
    }

    // ---- Attributes and extraction ----

    #[test]
    fn empty_nonresident_data_requires_empty_mapping_and_sizes() {
        let mut attr = vec![0u8; 72];
        attr[8] = 1;
        put_u64(&mut attr, 0x18, u64::MAX);
        put_u16(&mut attr, 0x20, 64);
        let empty = parse_attribute(ATTR_DATA, &attr).unwrap();
        assert!(empty.runs.is_empty());
        assert_eq!(empty.real_size, 0);
        for offset in [0x10, 0x28, 0x30, 0x38] {
            let mut bad = attr.clone();
            put_u64(&mut bad, offset, 1);
            assert_eq!(
                parse_attribute(ATTR_DATA, &bad).unwrap_err(),
                RecordDefect::BadAttribute
            );
        }
        attr[64..68].copy_from_slice(&[0x11, 1, 1, 0]);
        assert_eq!(
            parse_attribute(ATTR_DATA, &attr).unwrap_err(),
            RecordDefect::BadAttribute
        );
    }

    #[test]
    fn unnamed_mft_attributes_accept_zero_name_offset() {
        let mut resident = attr_standard_info(0x20);
        let mut data = attr_data_nonresident(0, 0, 1, 100);
        for attr in [&mut resident, &mut data] {
            put_u16(attr, 0x0a, 0);
        }
        let raw = RecordBuilder::new(1024, SEC)
            .attr(resident)
            .attr(data)
            .build();
        let record = parse(&raw).unwrap();
        assert_eq!(record.attributes.len(), 2);
        assert!(record.attributes.iter().all(|a| a.name.is_empty()));
        let mut entry = attr_list_entry(ATTR_DATA, "", 0, file_ref(7, 3));
        entry[7] = 0;
        assert!(parse_attribute_list(&entry).unwrap()[0].name.is_empty());
    }

    #[test]
    fn attribute_names_count_utf16_units_and_cannot_overlap_payload() {
        let units: Vec<_> = "x🦀".encode_utf16().collect();
        let mut attr = attr_resident(ATTR_DATA, 0, &units, &[1; 8]);
        assert_eq!(attr[9], 3);
        assert_eq!(parse_attribute(ATTR_DATA, &attr).unwrap().name, units);
        attr[9] = 5;
        assert_eq!(
            parse_attribute(ATTR_DATA, &attr).unwrap_err(),
            RecordDefect::BadAttribute
        );
        let mut entry = attr_list_entry(ATTR_DATA, "abc", 0, file_ref(7, 3));
        assert_eq!(entry[6], 3);
        entry[6] = 4;
        assert!(parse_attribute_list(&entry).is_err());
    }

    #[test]
    fn attribute_list_entries_parse_and_validate() {
        let entries = [
            attr_list_entry(ATTR_FILE_NAME, "", 0, file_ref(7, 3)),
            attr_list_entry(ATTR_DATA, "ads", 5, file_ref(9, 2)),
        ];
        let value: Vec<u8> = entries.concat();
        let parsed = parse_attribute_list(&value).unwrap();
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].kind, ATTR_FILE_NAME);
        assert_eq!(parsed[0].record_number(), 7);
        assert_eq!(parsed[0].sequence(), 3);
        assert_eq!(parsed[1].kind, ATTR_DATA);
        assert_eq!(parsed[1].name, "ads".encode_utf16().collect::<Vec<_>>());
        assert_eq!(parsed[1].lowest_vcn, 5);

        assert!(parse_attribute_list(&[]).unwrap().is_empty());
        assert!(parse_attribute_list(&[0u8; 4]).is_err());
        let mut bad_length = value.clone();
        put_u16(&mut bad_length, 0x04, 8);
        assert!(parse_attribute_list(&bad_length).is_err());
        let mut bad_off = value.clone();
        bad_off[0x06] = 1;
        bad_off[0x07] = 0xFF;
        assert!(parse_attribute_list(&bad_off).is_err());
    }

    #[test]
    fn file_name_namespaces_and_hardlinks_are_selected() {
        let parent_seq = 5;
        // A DOS name repeats a Win32 one. Every other name is a link of its own,
        // also a POSIX one, which is what CreateHardLink writes.
        let bytes = RecordBuilder::new(1024, SEC)
            .attr(attr_standard_info(0x20))
            .attr(attr_file_name(5, parent_seq, "SHORT~1", 2))
            .attr(attr_file_name(5, parent_seq, "Long Name", 1))
            .attr(attr_file_name(5, parent_seq, "BothName", 3))
            .attr(attr_file_name(5, parent_seq, "posix", 0))
            .build();
        let (_, extracted) = extract_from(20, &bytes);
        let names: Vec<Vec<u16>> = extracted
            .links
            .iter()
            .map(|link| link.name.clone())
            .collect();
        assert_eq!(
            names,
            vec![
                "Long Name".encode_utf16().collect::<Vec<_>>(),
                "BothName".encode_utf16().collect::<Vec<_>>(),
                "posix".encode_utf16().collect::<Vec<_>>(),
            ]
        );
        assert_eq!(extracted.issues, 0);
        assert_eq!(extracted.links[0].parent_record, 5);
        assert_eq!(extracted.links[0].parent_sequence, parent_seq);

        // The same without a Win32 name.
        let bytes = RecordBuilder::new(1024, SEC)
            .attr(attr_standard_info(0x20))
            .attr(attr_file_name(5, parent_seq, "SHORT~1", 2))
            .attr(attr_file_name(5, parent_seq, "posix", 0))
            .build();
        let (_, extracted) = extract_from(20, &bytes);
        assert_eq!(extracted.links.len(), 1);
        assert_eq!(
            extracted.links[0].name,
            "posix".encode_utf16().collect::<Vec<_>>()
        );

        // Only a DOS name: nothing to add.
        let bytes = RecordBuilder::new(1024, SEC)
            .attr(attr_standard_info(0x20))
            .attr(attr_file_name(5, parent_seq, "SHORT~1", 2))
            .build();
        let (_, extracted) = extract_from(20, &bytes);
        assert!(extracted.links.is_empty());

        // Invalid names: POSIX separators, NUL, dot entries and malformed values.
        let bytes = RecordBuilder::new(1024, SEC)
            .attr(attr_file_name(5, parent_seq, ".", 0))
            .attr(attr_file_name(5, parent_seq, "..", 0))
            .attr(attr_file_name(5, parent_seq, "bad\\name", 0))
            .attr(attr_file_name(5, parent_seq, "bad/name", 0))
            .attr(attr_file_name(5, parent_seq, "bad:name", 0))
            .attr(attr_file_name_units(
                5,
                parent_seq,
                &[u16::from(b'a'), 0, u16::from(b'b')],
                0,
            ))
            .attr(attr_resident(ATTR_FILE_NAME, 0, &[], &[0u8; 0x20]))
            .build();
        let (_, extracted) = extract_from(20, &bytes);
        assert!(extracted.links.is_empty());
        assert_eq!(extracted.issues, 5);

        // 255-unit name is accepted; a zero name length is rejected.
        let long = vec![u16::from(b'x'); 255];
        let bytes = RecordBuilder::new(1024, SEC)
            .attr(attr_file_name_units(5, parent_seq, &long, 1))
            .build();
        let (_, extracted) = extract_from(20, &bytes);
        assert_eq!(extracted.links.len(), 1);
        assert_eq!(extracted.links[0].name.len(), 255);

        let mut value = vec![0u8; 0x42];
        value[0x40] = 0;
        let bytes = RecordBuilder::new(1024, SEC)
            .attr(attr_resident(ATTR_FILE_NAME, 0, &[], &value))
            .build();
        let (_, extracted) = extract_from(20, &bytes);
        assert!(extracted.links.is_empty());
        assert_eq!(extracted.issues, 1);
    }

    #[test]
    fn standard_info_flags_mark_reparse_files_and_directories() {
        let flags = FILE_ATTRIBUTE_REPARSE_POINT | 0x10;
        let bytes = RecordBuilder::new(1024, SEC)
            .directory()
            .attr(attr_standard_info(flags))
            .build();
        let (_, extracted) = extract_from(20, &bytes);
        assert_eq!(extracted.info.meta.attributes, flags);
        assert!(extracted.info.is_dir);
        assert!(extracted.info.is_reparse);

        let bytes = RecordBuilder::new(1024, SEC)
            .attr(attr_standard_info(0x20))
            .attr(attr_resident(ATTR_REPARSE_POINT, 0, &[], &[0u8; 8]))
            .build();
        let (_, extracted) = extract_from(20, &bytes);
        assert!(!extracted.info.is_dir);
        assert!(extracted.info.is_reparse);
    }

    #[test]
    fn data_size_uses_unnamed_eof_for_all_stream_flags() {
        let cases: Vec<(Vec<Vec<u8>>, Option<u64>)> = vec![
            (
                vec![attr_standard_info(0x20), attr_data_resident(b"12345")],
                Some(5),
            ),
            (
                vec![
                    attr_standard_info(0x20),
                    attr_data_nonresident(0, 0, 3, 1234),
                ],
                Some(1234),
            ),
            (
                vec![
                    attr_data_resident(b"abc"),
                    attr_data_resident_named("ads", &[9u8; 100]),
                ],
                Some(3),
            ),
            (vec![attr_data_resident_named("ads", b"99999")], None),
            (
                vec![attr_data_nonresident(ATTR_FLAG_SPARSE, 0, 1, 4096)],
                Some(4096),
            ),
            (
                vec![attr_data_nonresident(ATTR_FLAG_COMPRESSED, 0, 1, 8192)],
                Some(8192),
            ),
            (
                vec![attr_data_nonresident(ATTR_FLAG_ENCRYPTED, 0, 1, 2048)],
                Some(2048),
            ),
            (
                vec![
                    attr_data_nonresident(0, 4, 1, 999),
                    attr_data_nonresident(0, 0, 2, 4096),
                ],
                Some(4096),
            ),
            (vec![attr_standard_info(0x20)], None),
        ];
        for (attrs, expected) in cases {
            let mut builder = RecordBuilder::new(1024, SEC);
            for attr in attrs {
                builder = builder.attr(attr);
            }
            let (_, extracted) = extract_from(20, &builder.build());
            assert_eq!(extracted.info.size, expected);
        }
    }

    #[test]
    fn malformed_attribute_headers_and_offsets_are_rejected_without_panics() {
        let valid = RecordBuilder::new(1024, SEC)
            .attr(attr_standard_info(0x20))
            .attr(attr_data_resident(&[7u8; 600]))
            .build();
        let first_attr = u16::from_le_bytes([valid[0x14], valid[0x15]]) as usize;

        let mutate = |offset: usize, bytes: &[u8]| {
            let mut copy = valid.clone();
            copy[offset..offset + bytes.len()].copy_from_slice(bytes);
            parse(&copy).unwrap_err()
        };
        assert_eq!(
            mutate(first_attr + 4, &4u32.to_le_bytes()),
            RecordDefect::BadAttribute
        );
        assert_eq!(
            mutate(first_attr + 4, &20u32.to_le_bytes()),
            RecordDefect::BadAttribute
        );
        assert_eq!(
            mutate(first_attr + 4, &0x2000u32.to_le_bytes()),
            RecordDefect::BadAttribute
        );
        assert_eq!(
            mutate(0x14, &0x10u16.to_le_bytes()),
            RecordDefect::BadAttribute
        );
        assert_eq!(
            mutate(0x14, &0x3000u16.to_le_bytes()),
            RecordDefect::BadAttribute
        );
        assert_eq!(
            mutate(0x18, &0x10u32.to_le_bytes()),
            RecordDefect::BadAttribute
        );
        assert_eq!(
            mutate(first_attr + 0x14, &0x7000u16.to_le_bytes()),
            RecordDefect::BadAttribute
        );
        assert_eq!(mutate(0x04, &0x3000u16.to_le_bytes()), RecordDefect::BadUsa);
        assert_eq!(mutate(0x06, &0xFFFFu16.to_le_bytes()), RecordDefect::BadUsa);
        assert_eq!(mutate(0x04, &0x31u16.to_le_bytes()), RecordDefect::BadUsa);
        assert_eq!(mutate(0x06, &300u16.to_le_bytes()), RecordDefect::BadUsa);

        let nonresident = RecordBuilder::new(1024, SEC)
            .attr(attr_data_nonresident(0, 0, 1, 100))
            .build();
        let first_attr = u16::from_le_bytes([nonresident[0x14], nonresident[0x15]]) as usize;
        let attr_len = u32::from_le_bytes(
            nonresident[first_attr + 4..first_attr + 8]
                .try_into()
                .unwrap(),
        );
        let mut bad = nonresident.clone();
        put_u16(&mut bad, first_attr + 0x20, attr_len as u16);
        assert_eq!(parse(&bad).unwrap_err(), RecordDefect::BadAttribute);

        // Flipping any single byte and truncating at any length must not panic.
        for offset in 0..valid.len() {
            let mut copy = valid.clone();
            copy[offset] ^= 0xFF;
            let _ = parse(&copy);
        }
        for length in 0..=valid.len() {
            let _ = parse(&valid[..length]);
        }
    }

    // ---- Volume geometry and arguments ----

    #[test]
    fn volume_geometry_validation() {
        let valid = VolumeGeometry::from_ntfs_data(512, 4096, 1024, 10, 4096, 1000).unwrap();
        assert_eq!(valid.bytes_per_sector, 512);
        assert_eq!(valid.bytes_per_cluster, 4096);
        assert_eq!(valid.record_size, 1024);
        assert_eq!(valid.mft_start_lcn, 10);
        assert_eq!(valid.mft_valid_data_length, 4096);
        assert_eq!(valid.volume_bytes, 512_000);
        assert!(VolumeGeometry::from_ntfs_data(4096, 4096, 4096, 5, 8192, 100).is_ok());

        for sector in [0, 256, 300, 513, 8192] {
            assert!(
                VolumeGeometry::from_ntfs_data(sector, 4096, 1024, 1, 1024, 100).is_err(),
                "sector {sector}"
            );
        }
        for cluster in [0, 256, 300, 4 * 1024 * 1024] {
            assert!(
                VolumeGeometry::from_ntfs_data(512, cluster, 1024, 1, 1024, 100).is_err(),
                "cluster {cluster}"
            );
        }
        for record in [0, 512, 2048, 8192] {
            assert!(
                VolumeGeometry::from_ntfs_data(512, 4096, record, 1, 1024, 100).is_err(),
                "record {record}"
            );
        }
        assert!(VolumeGeometry::from_ntfs_data(512, 4096, 1024, -1, 1024, 100).is_err());
        assert!(VolumeGeometry::from_ntfs_data(512, 4096, 1024, 1, 0, 100).is_err());
        assert!(VolumeGeometry::from_ntfs_data(512, 4096, 1024, 1, 1500, 100).is_err());
        assert!(VolumeGeometry::from_ntfs_data(512, 4096, 1024, 1, 1024, 0).is_err());
        assert!(VolumeGeometry::from_ntfs_data(512, 4096, 1024, 10, 4096, 10).is_err());
        assert!(VolumeGeometry::from_ntfs_data(512, 4096, 1024, 1, 1024, i64::MAX).is_err());
    }

    #[test]
    fn drive_argument_parses_letters_and_rejects_junk() {
        for input in [
            "E:",
            "E:\\",
            "e:\\",
            "E:\\dir\\file.txt",
            "E:/dir",
            "F:",
            "E:\\dir\\file2",
        ] {
            let drive = parse_drive_argument(OsStr::new(input)).unwrap();
            assert_eq!(drive.volume_name().len(), 3, "{input}");
            assert!(drive.volume_name().ends_with(":\\"), "{input}");
        }
        assert_eq!(
            parse_drive_argument(OsStr::new("e:\\"))
                .unwrap()
                .volume_name(),
            "E:\\"
        );
        for input in [
            "",
            "E",
            "1:",
            ":\\",
            "e:foo",
            "\\\\?\\E:\\",
            "EE:",
            "E;",
            "E:\0",
        ] {
            let error = parse_drive_argument(OsStr::new(input)).unwrap_err();
            assert!(error.contains("--mft"), "{input}: {error}");
        }
    }

    #[test]
    fn error_exit_codes_and_admin_message() {
        assert_eq!(MftError::AccessDenied.exit_code(), 5);
        assert!(MftError::AccessDenied.message().contains("administrator"));
        assert_eq!(MftError::Unsupported("x".into()).exit_code(), 2);
        assert_eq!(MftError::Io("x".into()).exit_code(), 1);
        assert_eq!(MftError::Corrupt("x".into()).exit_code(), 1);
        assert_eq!(MftError::Io("boom".into()).to_string(), "boom");
    }

    #[test]
    fn elevation_check_is_available_without_admin() {
        let first = is_elevated();
        let second = is_elevated();
        assert_eq!(first, second);
    }

    #[test]
    fn read_settings_are_bounded() {
        assert_eq!(read_config("1024,6"), Some((1048576, 6)));
        for bad in [
            "0,6", "257,8", "1024,0", "4096,65", "8192,1", "x", "256,8,1",
        ] {
            assert_eq!(read_config(bad), None);
        }
    }

    #[test]
    fn completion_port_orders_reuses_and_drains() {
        use std::io::Read;
        use std::os::windows::fs::OpenOptionsExt;
        let path = std::env::current_exe().unwrap();
        let mut expected = [0; 8192];
        std::fs::File::open(&path)
            .unwrap()
            .read_exact(&mut expected)
            .unwrap();
        let make = || {
            let handles = (0..2)
                .map(|_| {
                    std::fs::OpenOptions::new()
                        .read(true)
                        .custom_flags(FILE_FLAG_OVERLAPPED | FILE_FLAG_NO_BUFFERING)
                        .open(&path)
                        .unwrap()
                        .into()
                })
                .collect();
            ReadPort::new(handles, 4096).unwrap()
        };
        let plan = [(0, 4096, 4096), (0, 0, 4096), (0, 4096, 4096)];
        let (tx, rx) = crossbeam_channel::bounded(3);
        let (put, pool) = crossbeam_channel::bounded(1);
        put.send(AlignedBuffer::new(STREAM_BLOCK as usize, 4096).unwrap())
            .unwrap();
        make().pump(&plan, vec![tx], pool.clone()).unwrap();
        for (_, offset, len) in plan {
            let mut t = rx.recv().unwrap();
            assert_eq!(t.offset, offset);
            assert_eq!(
                &t.data.as_mut_slice()[..len],
                &expected[offset as usize..offset as usize + len]
            );
        }
        let (tx, rx) = crossbeam_channel::bounded(1);
        drop(rx);
        make().pump(&plan, vec![tx], pool.clone()).unwrap();
        let (tx, _rx) = crossbeam_channel::bounded(2);
        assert!(
            make()
                .pump(&[(0, 0, 4096), (0, 1 << 40, 4096)], vec![tx], pool)
                .is_err()
        );
    }

    #[test]
    fn overlapped_reads_offsets_errors_and_drop_with_prefetch() {
        use std::io::Read;
        use std::os::windows::fs::OpenOptionsExt;
        // A regular file exercises real Windows IO without a raw volume or elevation.
        let path = std::env::current_exe().unwrap();
        let mut reference = std::fs::File::open(&path).unwrap();
        let mut expected = vec![0u8; 8192];
        reference.read_exact(&mut expected).unwrap();
        let file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(FILE_FLAG_OVERLAPPED | FILE_FLAG_NO_BUFFERING)
            .open(&path)
            .unwrap();
        let mut reader = AsyncVolume::new(file.into(), 4096).unwrap();
        let mut out = vec![0u8; 4096];
        reader.prefetch(4096, 4096).unwrap();
        reader.read_aligned(4096, &mut out).unwrap();
        assert_eq!(out, &expected[4096..]);
        let first = reader
            .direct_block(0, 4096, Some((4096, 4096)))
            .unwrap()
            .unwrap();
        assert_eq!(first, &expected[..4096]);
        first.fill(0);
        let second = reader.direct_block(4096, 4096, None).unwrap().unwrap();
        assert_eq!(second, &expected[4096..]);
        assert!(reader.read_aligned(1, &mut out).is_err());
        assert!(reader.read_aligned(1u64 << 40, &mut out).is_err());
        reader.read_aligned(0, &mut out).unwrap();
        assert_eq!(out, &expected[..4096]);
        reader.prefetch(0, 4096).unwrap();
        drop(reader);
    }

    #[test]
    fn aligned_buffer_is_aligned_and_handles_zero_length() {
        let mut buffer = AlignedBuffer::new(100, 4096).unwrap();
        assert_eq!(buffer.len(), 100);
        assert_eq!(buffer.ptr.as_ptr() as usize % 4096, 0);
        buffer.as_mut_slice()[..4].copy_from_slice(&[1, 2, 3, 4]);
        assert_eq!(&buffer.as_mut_slice()[..4], &[1, 2, 3, 4]);
        let empty = AlignedBuffer::new(0, 512).unwrap();
        assert_eq!(empty.len(), 1);
        let odd = AlignedBuffer::new(64, 512).unwrap();
        assert_eq!(odd.ptr.as_ptr() as usize % 512, 0);
    }

    // ---- Extent mapping over a raw image ----

    #[allow(clippy::too_many_arguments)]
    fn mapping_stream(
        sector: u32,
        cluster: u32,
        record_size: u32,
        mft_start_lcn: u64,
        valid_length: u64,
        volume_bytes: u64,
        extents: Vec<Extent>,
        image: Vec<u8>,
    ) -> MftStream<MemVolume> {
        let geometry = VolumeGeometry {
            bytes_per_sector: sector,
            bytes_per_cluster: cluster,
            record_size,
            mft_start_lcn,
            mft_valid_data_length: valid_length,
            volume_bytes,
        };
        MftStream {
            volume: MemVolume {
                sector,
                data: image,
            },
            geometry,
            extents,
            cache: Vec::new(),
            cache_start: 0,
            cache_valid: false,
            scratch: Vec::new(),
        }
    }

    #[test]
    fn mft_stream_maps_fragmented_extents_and_records_on_boundaries() {
        let image_len = 200 * 512usize;
        let mut image = vec![0xA5u8; image_len];
        let pattern0: Vec<u8> = (0..1024).map(|i| ((i * 7) % 251) as u8).collect();
        let pattern1: Vec<u8> = (0..1024).map(|i| ((i * 13) % 253) as u8).collect();
        // Extents: VCN 0..1 at LCN 10, VCN 1..4 at LCN 100. Record 0 spans the
        // two extents; record 1 lives entirely in the second extent.
        image[10 * 512..11 * 512].copy_from_slice(&pattern0[..512]);
        image[100 * 512..101 * 512].copy_from_slice(&pattern0[512..]);
        image[101 * 512..103 * 512].copy_from_slice(&pattern1);
        let mut stream = mapping_stream(
            512,
            512,
            1024,
            10,
            2048,
            image_len as u64,
            vec![
                Extent {
                    vcn: 0,
                    lcn: Some(10),
                    clusters: 1,
                },
                Extent {
                    vcn: 1,
                    lcn: Some(100),
                    clusters: 3,
                },
            ],
            image,
        );
        let mut out = vec![0u8; 1024];
        assert!(stream.read_record(0, &mut out).unwrap());
        assert_eq!(out, pattern0);
        assert!(stream.read_record(1, &mut out).unwrap());
        assert_eq!(out, pattern1);
        assert!(!stream.read_record(2, &mut out).unwrap());
        assert_eq!(stream.record_count(), 2);

        // Sparse extent: a record touching it is skipped, the next one reads.
        let image_len = 200 * 512usize;
        let mut image = vec![0u8; image_len];
        image[100 * 512..102 * 512].copy_from_slice(&pattern1);
        let mut sparse = mapping_stream(
            512,
            512,
            1024,
            10,
            2048,
            image_len as u64,
            vec![
                Extent {
                    vcn: 0,
                    lcn: Some(10),
                    clusters: 1,
                },
                Extent {
                    vcn: 1,
                    lcn: None,
                    clusters: 1,
                },
                Extent {
                    vcn: 2,
                    lcn: Some(100),
                    clusters: 2,
                },
            ],
            image,
        );
        let mut out = vec![0u8; 1024];
        assert!(!sparse.read_record(0, &mut out).unwrap());
        assert!(sparse.read_record(1, &mut out).unwrap());
        assert_eq!(out, pattern1);
    }

    // ---- Tree building ----

    #[test]
    fn build_tree_maps_root_hardlinks_and_skips_system_records() {
        let file = RecordBuilder::new(1024, SEC)
            .sequence(1)
            .attr(attr_standard_info(0x20))
            .attr(attr_file_name(5, 5, "a.txt", 1))
            .attr(attr_file_name(5, 5, "b.txt", 1))
            .attr(attr_data_resident(b"12345"))
            .build();
        let sub = RecordBuilder::new(1024, SEC)
            .sequence(2)
            .directory()
            .attr(attr_standard_info(0x10))
            .attr(attr_file_name(5, 5, "sub", 1))
            .build();
        let inner = RecordBuilder::new(1024, SEC)
            .sequence(1)
            .attr(attr_standard_info(0x20))
            .attr(attr_file_name(21, 2, "inner", 1))
            .attr(attr_data_nonresident(0, 0, 1, 1234))
            .build();
        let system = RecordBuilder::new(1024, SEC)
            .sequence(1)
            .attr(attr_file_name(5, 5, "system", 1))
            .attr(attr_data_resident(b"sys"))
            .build();
        let (tree, stats) = build_from_records(
            32,
            &[
                (0, system),
                (5, root_record(5)),
                (20, file),
                (21, sub),
                (22, inner),
            ],
            None,
        );
        let root = tree.root();
        assert_eq!(tree.len(), 5);
        assert_eq!(child_names(&tree, root), ["a.txt", "b.txt", "sub"]);
        let links: Vec<NodeId> = tree.children(root).collect();
        assert_eq!(tree.file_bytes(links[0]), Some(5));
        assert_eq!(tree.file_bytes(links[1]), Some(5));
        assert_eq!(
            tree.name(links[1]),
            "b.txt".encode_utf16().collect::<Vec<_>>()
        );
        assert!(tree.is_dir(links[2]));
        assert_eq!(child_names(&tree, links[2]), ["inner"]);
        let inner_id = tree.children(links[2]).next().unwrap();
        assert_eq!(tree.file_bytes(inner_id), Some(1234));
        let stats_root = tree.dir_stats(root).unwrap();
        assert_eq!(stats_root.files, 3);
        assert_eq!(stats_root.folders, 1);
        assert_eq!(stats_root.bytes, 5 + 5 + 1234);
        let total = tree.total(root);
        assert_eq!(total.known_bytes, Some(1244));
        assert!(!total.incomplete);
        assert_eq!(stats.records_total, 32);
        assert_eq!(stats.in_use, 5);
        assert_eq!(stats.free, 27);
        assert_eq!(stats.invalid, 0);
        assert_eq!(stats.extensions, 0);
        assert_eq!(stats.orphans, 0);
        assert_eq!(stats.issues, 0);
    }

    #[test]
    fn build_tree_drains_pending_links_in_deterministic_order() {
        let a = RecordBuilder::new(1024, SEC)
            .sequence(3)
            .directory()
            .attr(attr_file_name(60, 9, "a", 1))
            .build();
        let inner = RecordBuilder::new(1024, SEC)
            .sequence(1)
            .attr(attr_file_name(30, 3, "inner", 1))
            .attr(attr_data_resident(b"1"))
            .build();
        let b = RecordBuilder::new(1024, SEC)
            .sequence(1)
            .attr(attr_file_name(60, 9, "b", 1))
            .attr(attr_data_resident(b"22"))
            .build();
        let c = RecordBuilder::new(1024, SEC)
            .sequence(1)
            .attr(attr_file_name(60, 9, "c", 1))
            .attr(attr_data_resident(b"333"))
            .build();
        let p = RecordBuilder::new(1024, SEC)
            .sequence(9)
            .directory()
            .attr(attr_file_name(5, 5, "p", 1))
            .build();
        let entries = [
            (5, root_record(5)),
            (30, a),
            (35, inner),
            (40, b),
            (50, c),
            (60, p),
        ];
        let (tree, stats) = build_from_records(70, &entries, None);
        let root = tree.root();
        assert_eq!(child_names(&tree, root), ["p"]);
        let p_id = tree.children(root).next().unwrap();
        assert_eq!(child_names(&tree, p_id), ["a", "b", "c"]);
        let a_id = tree.children(p_id).next().unwrap();
        assert_eq!(tree.name(a_id), "a".encode_utf16().collect::<Vec<_>>());
        assert_eq!(child_names(&tree, a_id), ["inner"]);
        assert_eq!(stats.orphans, 0);
        assert!(!tree.total(root).incomplete);
        assert_eq!(tree.total(root).known_bytes, Some(6));

        // Rebuilding the same records gives the same child order.
        let (again, _) = build_from_records(70, &entries, None);
        assert_eq!(child_names(&again, p_id), ["a", "b", "c"]);
    }

    #[test]
    fn build_tree_counts_orphans_and_stale_references() {
        let orphan = RecordBuilder::new(1024, SEC)
            .attr(attr_file_name(99, 1, "orphan", 1))
            .attr(attr_data_resident(b"12345"))
            .build();
        let stale = RecordBuilder::new(1024, SEC)
            .attr(attr_file_name(5, 6, "stale", 1))
            .attr(attr_data_resident(b"123456"))
            .build();
        let ok = RecordBuilder::new(1024, SEC)
            .attr(attr_file_name(5, 5, "ok", 1))
            .attr(attr_data_resident(b"1234567"))
            .build();
        let (tree, stats) = build_from_records(
            32,
            &[(5, root_record(5)), (20, orphan), (21, stale), (22, ok)],
            None,
        );
        let root = tree.root();
        assert_eq!(child_names(&tree, root), ["ok"]);
        assert_eq!(stats.orphans, 2);
        assert!(stats.issues >= 2);
        assert!(tree.total(root).incomplete);
        assert_eq!(tree.total(root).known_bytes, Some(7));

        // A directory with a wrong parent sequence cannot adopt children.
        let dir = RecordBuilder::new(1024, SEC)
            .sequence(2)
            .directory()
            .attr(attr_file_name(5, 5, "d", 1))
            .build();
        let child = RecordBuilder::new(1024, SEC)
            .attr(attr_file_name(21, 9, "child", 1))
            .attr(attr_data_resident(b"x"))
            .build();
        let (tree, stats) =
            build_from_records(32, &[(5, root_record(5)), (21, dir), (22, child)], None);
        let root = tree.root();
        let dir_id = tree.children(root).next().unwrap();
        assert!(tree.children(dir_id).next().is_none());
        assert_eq!(stats.orphans, 1);

        // Missing root record: children stay orphaned, root is a gap.
        let child = RecordBuilder::new(1024, SEC)
            .attr(attr_file_name(5, 1, "child", 1))
            .attr(attr_data_resident(b"x"))
            .build();
        let (tree, stats) = build_from_records(32, &[(20, child)], None);
        assert_eq!(tree.len(), 1);
        assert_eq!(stats.orphans, 1);
        assert!(tree.total(tree.root()).incomplete);
    }

    #[test]
    fn build_tree_reparse_directory_skips_children_but_file_reparse_is_sized() {
        let early = RecordBuilder::new(1024, SEC)
            .attr(attr_file_name(30, 4, "early", 1))
            .attr(attr_data_resident(b"e"))
            .build();
        let junction = RecordBuilder::new(1024, SEC)
            .sequence(4)
            .directory()
            .attr(attr_standard_info(FILE_ATTRIBUTE_REPARSE_POINT | 0x10))
            .attr(attr_file_name(5, 5, "junction", 1))
            .build();
        let late = RecordBuilder::new(1024, SEC)
            .attr(attr_file_name(30, 4, "late", 1))
            .attr(attr_data_resident(b"l"))
            .build();
        let link_file = RecordBuilder::new(1024, SEC)
            .attr(attr_standard_info(FILE_ATTRIBUTE_REPARSE_POINT | 0x20))
            .attr(attr_file_name(5, 5, "linkfile", 1))
            .attr(attr_data_resident(b"123456789"))
            .build();
        let (tree, stats) = build_from_records(
            40,
            &[
                (5, root_record(5)),
                (20, early),
                (25, link_file),
                (30, junction),
                (31, late),
            ],
            None,
        );
        let root = tree.root();
        assert_eq!(child_names(&tree, root), ["linkfile", "junction"]);
        let ids: Vec<NodeId> = tree.children(root).collect();
        assert_eq!(tree.file_bytes(ids[0]), Some(9));
        assert!(tree.is_dir(ids[1]));
        assert!(tree.children(ids[1]).next().is_none());
        assert!(tree.total(ids[1]).incomplete);
        assert_eq!(stats.reparse_skipped, 1);
        assert_eq!(stats.orphans, 0);
        assert!(tree.total(root).incomplete);
        assert_eq!(tree.total(root).known_bytes, Some(9));
    }

    #[test]
    fn build_tree_ignores_children_of_skipped_system_records() {
        let extend = RecordBuilder::new(1024, SEC)
            .sequence(1)
            .directory()
            .attr(attr_file_name(5, 5, "$Extend", 1))
            .build();
        let child = RecordBuilder::new(1024, SEC)
            .attr(attr_file_name(11, 1, "$UsnJrnl", 1))
            .attr(attr_data_resident(b"y"))
            .build();
        let (tree, stats) =
            build_from_records(32, &[(5, root_record(5)), (11, extend), (24, child)], None);
        let root = tree.root();
        assert!(tree.children(root).next().is_none());
        assert_eq!(stats.orphans, 0);
        assert_eq!(stats.issues, 0);
        assert_eq!(stats.in_use, 3);
        assert!(!tree.total(root).incomplete);
    }

    #[test]
    fn build_tree_resolves_attribute_list_and_extension_records() {
        let extension = RecordBuilder::new(1024, SEC)
            .sequence(3)
            .base_ref(100, 1)
            .attr(attr_file_name(5, 5, "from-ext", 1))
            .attr(attr_data_nonresident(0, 0, 1, 777))
            .build();
        let base = RecordBuilder::new(1024, SEC)
            .sequence(1)
            .attr(attr_standard_info(0x20))
            .attr(attr_attribute_list(&[
                attr_list_entry(ATTR_FILE_NAME, "", 0, file_ref(101, 3)),
                attr_list_entry(ATTR_DATA, "", 0, file_ref(101, 3)),
            ]))
            .build();
        let (tree, stats) = build_from_records(
            104,
            &[(5, root_record(5)), (100, base), (101, extension)],
            None,
        );
        let root = tree.root();
        assert_eq!(child_names(&tree, root), ["from-ext"]);
        let file = tree.children(root).next().unwrap();
        assert_eq!(tree.file_bytes(file), Some(777));
        assert_eq!(stats.attr_list, 1);
        assert_eq!(stats.extensions, 1);
        assert_eq!(stats.in_use, 3);
        assert_eq!(stats.orphans, 0);
        assert_eq!(stats.issues, 0);
        assert!(!tree.total(root).incomplete);
    }

    #[test]
    fn build_tree_attribute_list_failures_are_gaps_not_empty_files() {
        let base = RecordBuilder::new(1024, SEC)
            .sequence(1)
            .attr(attr_standard_info(0x20))
            .attr(attr_attribute_list(&[attr_list_entry(
                ATTR_DATA,
                "",
                0,
                file_ref(103, 4),
            )]))
            .attr(attr_file_name(5, 5, "visible", 1))
            .build();
        // Record 103 stays free: the extension cannot be resolved.
        let (tree, stats) =
            build_from_records(105, &[(5, root_record(5)), (102, base.clone())], None);
        let root = tree.root();
        assert_eq!(child_names(&tree, root), ["visible"]);
        let file = tree.children(root).next().unwrap();
        assert_eq!(tree.file_bytes(file), None);
        assert_eq!(stats.attr_list, 1);
        assert!(stats.issues >= 1);
        assert!(tree.total(root).incomplete);

        // Extension with a foreign base reference is rejected as well.
        let foreign = RecordBuilder::new(1024, SEC)
            .sequence(4)
            .base_ref(7, 1)
            .attr(attr_data_resident(b"data"))
            .build();
        let (tree, stats) = build_from_records(
            105,
            &[(5, root_record(5)), (102, base), (103, foreign)],
            None,
        );
        let root = tree.root();
        let file = tree.children(root).next().unwrap();
        assert_eq!(tree.file_bytes(file), None);
        assert!(stats.issues >= 1);
        assert!(tree.total(root).incomplete);
    }

    #[test]
    fn build_tree_stops_at_node_limit_and_marks_root_gap() {
        let mut entries = vec![(5, root_record(5))];
        for index in 0..5 {
            entries.push((
                20 + index,
                RecordBuilder::new(1024, SEC)
                    .attr(attr_file_name(5, 5, &format!("f{index}"), 1))
                    .attr(attr_data_resident(b"1"))
                    .build(),
            ));
        }
        let (tree, stats) = build_from_records(32, &entries, Some(3));
        let root = tree.root();
        assert_eq!(tree.len(), 3);
        assert_eq!(tree.children(root).count(), 2);
        assert!(stats.limited);
        assert!(stats.issues >= 1);
        assert!(tree.total(root).incomplete);

        let (full, _) = build_from_records(32, &entries, None);
        assert_eq!(full.children(full.root()).count(), 5);
        assert!(!full.total(full.root()).incomplete);
    }

    #[test]
    fn build_tree_cancellation_marks_gap_and_returns_partial_tree() {
        let entries: Vec<(usize, Vec<u8>)> = vec![
            (5, root_record(5)),
            (
                20,
                RecordBuilder::new(1024, SEC)
                    .attr(attr_file_name(5, 5, "a", 1))
                    .attr(attr_data_resident(b"1"))
                    .build(),
            ),
        ];
        let mut source = MemRecords::new(32, &entries);
        let calls = Cell::new(0u32);
        let cancelled = || {
            let count = calls.get();
            calls.set(count + 1);
            count >= 21
        };
        let (tree, stats) = build_tree(&mut source, &cancelled, None).unwrap();
        assert!(stats.cancelled);
        assert!(tree.total(tree.root()).incomplete);
        assert_eq!(tree.len(), 2);
    }

    // ---- Bootstrap from an in-memory MFT image ----

    #[test]
    fn pipeline_matches_serial_with_partial_last_block_and_cross_block_extensions() {
        let len = 2 * STREAM_BLOCK + 1024;
        let last = len / 1024 - 1;
        let mut image = vec![0; len as usize];
        let mut put = |index: usize, data: Vec<u8>| {
            image[index * 1024..(index + 1) * 1024].copy_from_slice(&data)
        };
        put(5, root_record(5));
        put(
            16,
            RecordBuilder::new(1024, SEC)
                .attr(attr_standard_info(0x20))
                .attr(attr_file_name(5, 5, "żółty", 3))
                .attr(attr_data_resident(b"abc"))
                .attr(attr_data_resident_named("stream", b"ignored"))
                .build(),
        );
        put(
            17,
            RecordBuilder::new(1024, SEC)
                .sequence(1)
                .attr(attr_attribute_list(&[
                    attr_list_entry(ATTR_FILE_NAME, "", 0, file_ref(last, 3)),
                    attr_list_entry(ATTR_DATA, "", 0, file_ref(last, 3)),
                ]))
                .build(),
        );
        put(
            last as usize,
            RecordBuilder::new(1024, SEC)
                .sequence(3)
                .base_ref(17, 1)
                .attr(attr_file_name(5, 5, "extended", 1))
                .attr(attr_data_nonresident(0, 0, 1, 777))
                .build(),
        );
        put(
            1024,
            RecordBuilder::new(1024, SEC)
                .attr(attr_file_name(5, 5, "a", 1))
                .attr(attr_file_name(5, 5, "b", 1))
                .attr(attr_data_resident(b"both"))
                .build(),
        );
        put(
            1025,
            RecordBuilder::new(1024, SEC)
                .attr(attr_file_name(5, 5, "large", 1))
                .attr(attr_data_nonresident(ATTR_FLAG_SPARSE, 0, 4, 12345))
                .build(),
        );
        put(1026, vec![42; 1024]);
        // An extension before its file is remembered. The one of record 17 is
        // over the limit of the test and has to be read from the disk.
        put(
            23,
            RecordBuilder::new(1024, SEC)
                .sequence(4)
                .base_ref(1027, 1)
                .attr(attr_file_name(5, 5, "previous", 1))
                .attr(attr_data_resident(b"ok"))
                .build(),
        );
        put(
            1027,
            RecordBuilder::new(1024, SEC)
                .sequence(1)
                .attr(attr_attribute_list(&[
                    attr_list_entry(ATTR_FILE_NAME, "", 0, file_ref(23, 4)),
                    attr_list_entry(ATTR_DATA, "", 0, file_ref(23, 4)),
                ]))
                .build(),
        );
        // A cached extension with a stale sequence must also be rejected.
        put(
            24,
            RecordBuilder::new(1024, SEC)
                .sequence(1)
                .attr(attr_attribute_list(&[attr_list_entry(
                    ATTR_FILE_NAME,
                    "",
                    0,
                    file_ref(25, 2),
                )]))
                .build(),
        );
        put(
            25,
            RecordBuilder::new(1024, SEC)
                .sequence(3)
                .base_ref(24, 1)
                .attr(attr_file_name(5, 5, "stale extension", 1))
                .build(),
        );
        for (i, name) in ["one", "two", "three"].iter().enumerate() {
            let mut file = RecordBuilder::new(1024, SEC)
                .attr(attr_file_name(5, 5, name, 0))
                .attr(attr_data_resident(&[1, 2][..i]))
                .build();
            put(18 + i, file.clone());
            assert!(matches!(
                parse_slot(18 + i as u64, &mut file, SEC, &mut Vec::new()),
                Ok(Parsed::Simple { .. })
            ));
        }
        put(
            21,
            RecordBuilder::new(1024, SEC)
                .attr(attr_file_name(5, 5, "bad:name", 0))
                .attr(attr_data_resident(b"x"))
                .build(),
        );
        put(
            22,
            RecordBuilder::new(1024, SEC)
                .attr(attr_file_name(5, 6, "stale", 0))
                .attr(attr_data_resident(b"x"))
                .build(),
        );
        let mut stream = mapping_stream(
            SEC,
            SEC,
            1024,
            0,
            len,
            len,
            vec![Extent {
                vcn: 0,
                lcn: Some(0),
                clusters: len / 512,
            }],
            image.clone(),
        );
        let (reference, expected) = build_tree(&mut stream, &|| false, None).unwrap();
        let open = |_| {
            Ok(MemVolume {
                sector: SEC,
                data: image.clone(),
            })
        };
        let (tree, stats, timing) = pipeline(&mut stream, &|| false, open).unwrap();
        assert_eq!((timing.extension_hits, timing.extension_reads), (2, 1));
        assert_eq!(stats, expected);
        assert_eq!(stats.invalid, 1);
        assert_eq!(tree.total(tree.root()), reference.total(reference.root()));
        assert_eq!(
            tree.dir_stats(tree.root()),
            reference.dir_stats(reference.root())
        );
        // Files with an attribute list join the tree last, so compare sorted.
        let children = |tree: &Tree| {
            let mut children = tree
                .children(tree.root())
                .map(|id| {
                    (
                        tree.name(id).to_vec(),
                        #[cfg(feature = "gui")]
                        tree.attributes(id),
                        tree.file_bytes(id),
                    )
                })
                .collect::<Vec<_>>();
            children.sort();
            children
        };
        assert_eq!(children(&tree), children(&reference));
        let shared =
            crate::scan::SharedData::new(crate::scan::ScanData::new(crate::scan::ScanId::next()));
        let (_, live_stats, _) =
            pipeline_with_workers(&mut stream, &|| false, 2, Some(&shared), open).unwrap();
        {
            let data = shared.read().unwrap();
            assert!(data.mft && data.revision > 1);
            assert_eq!(live_stats, expected);
            assert_eq!(children(&data.tree), children(&reference));
            let root = reference.dir_stats(reference.root()).unwrap();
            assert_eq!(
                (data.files, data.directories, data.known_bytes),
                (root.files, root.folders + 1, root.bytes)
            );
            assert_eq!(data.tree.dir_stats(data.tree.root()), Some(root));
        }
        let calls = Cell::new(0);
        let cancel_during_lookahead = || {
            calls.set(calls.get() + 1);
            calls.get() == 2
        };
        assert!(
            pipeline(&mut stream, &cancel_during_lookahead, open)
                .unwrap()
                .1
                .cancelled
        );
        assert!(pipeline(&mut stream, &|| true, open).unwrap().1.cancelled);
        assert!(
            pipeline(&mut stream, &|| false, |_| Err::<MemVolume, _>(
                io::Error::other("open failed")
            ))
            .is_err()
        );
    }

    /// Runs the pipeline over records placed in an otherwise empty MFT.
    fn scan_image(
        blocks: u64,
        records: Vec<(u64, Vec<u8>)>,
        cancelled: &dyn Fn() -> bool,
    ) -> (Vec<String>, BuildStats, Timings) {
        let len = blocks * STREAM_BLOCK;
        let mut image = vec![0; len as usize];
        for (index, data) in records {
            let at = index as usize * 1024;
            image[at..at + 1024].copy_from_slice(&data);
        }
        let extents = vec![Extent {
            vcn: 0,
            lcn: Some(0),
            clusters: len / 512,
        }];
        let mut stream = mapping_stream(SEC, SEC, 1024, 0, len, len, extents, image.clone());
        let image = std::sync::Arc::new(image);
        let (tree, stats, timings) = pipeline(&mut stream, cancelled, |_| {
            Ok(MemVolume {
                sector: SEC,
                data: image.to_vec(),
            })
        })
        .unwrap();
        fn walk(tree: &Tree, dir: NodeId, at: &str, out: &mut Vec<String>) {
            for id in tree.children(dir) {
                let path = format!("{at}/{}", String::from_utf16_lossy(tree.name(id)));
                if tree.is_dir(id) {
                    walk(tree, id, &path, out);
                }
                out.push(path);
            }
        }
        let mut paths = Vec::new();
        walk(&tree, tree.root(), "", &mut paths);
        paths.sort();
        (paths, stats, timings)
    }

    /// A record whose name lies in the extension record `extension`.
    fn listed(extension: u64, folder: bool) -> Vec<u8> {
        let mut record = RecordBuilder::new(1024, SEC);
        if folder {
            record = record.directory();
        }
        record
            .attr(attr_standard_info(0x20))
            .attr(attr_attribute_list(&[attr_list_entry(
                ATTR_FILE_NAME,
                "",
                0,
                file_ref(extension, 1),
            )]))
            .build()
    }

    fn name_of(base: u64, parent: u64, name: &str) -> Vec<u8> {
        RecordBuilder::new(1024, SEC)
            .sequence(1)
            .base_ref(base, 1)
            .attr(attr_file_name(parent, 1, name, 0))
            .build()
    }

    #[test]
    fn directories_with_extensions_before_near_and_far_keep_their_files() {
        let far = 18 * 1024 + 7;
        let child = |parent, name| {
            RecordBuilder::new(1024, SEC)
                .attr(attr_file_name(parent, 1, name, 1))
                .attr(attr_data_resident(b"abc"))
                .build()
        };
        let records = vec![
            (5, root_record(1)),
            // The extension comes first, in the same reach, or past it.
            (20, name_of(1030, 5, "before")),
            (1030, listed(20, true)),
            (1031, child(1030, "a")),
            (1032, listed(2050, true)),
            (2050, name_of(1032, 5, "near")),
            (1033, child(1032, "b")),
            (1034, listed(far, true)),
            (far, name_of(1034, 5, "far")),
            (1035, child(1034, "c")),
            // Files: one in a folder, one in a folder that does not exist.
            (1036, listed(2051, false)),
            (2051, name_of(1036, 1034, "late")),
            (1037, listed(2052, false)),
            (2052, name_of(1037, 999, "lost")),
        ];
        let (paths, stats, timings) = scan_image(20, records.clone(), &|| false);
        let expected = [
            "/before",
            "/before/a",
            "/far",
            "/far/c",
            "/far/late",
            "/near",
            "/near/b",
        ];
        assert_eq!(paths, expected);
        assert_eq!((stats.orphans, stats.attr_list), (1, 5));
        assert!(timings.extension_reads > 0 && timings.extension_hits > 0);

        // Stops inside the lookahead of the first folder.
        let calls = Cell::new(0);
        let stop_at = |at| {
            calls.set(0);
            let calls = &calls;
            move || {
                calls.set(calls.get() + 1);
                calls.get() >= at
            }
        };
        let (_, stats, _) = scan_image(20, records.clone(), &stop_at(4));
        assert!(stats.cancelled);
    }

    #[test]
    fn a_cancelled_scan_keeps_the_files_it_has_passed() {
        let both = RecordBuilder::new(1024, SEC)
            .sequence(1)
            .attr(attr_file_name(5, 1, "base.vhdx", 1))
            .attr(attr_attribute_list(&[
                attr_list_entry(ATTR_FILE_NAME, "", 0, file_ref(16, 1)),
                attr_list_entry(ATTR_FILE_NAME, "", 0, file_ref(17, 1)),
            ]))
            .build();
        let records = vec![
            (5, root_record(1)),
            (16, both),
            (17, name_of(16, 5, "second name")),
        ];
        let (paths, stats, _) = scan_image(1, records.clone(), &|| false);
        assert_eq!(paths, ["/base.vhdx", "/second name"]);
        assert!(!stats.cancelled);
        // The first question is before the only block, the second one after it.
        let calls = Cell::new(0);
        let (paths, stats, timings) = scan_image(1, records, &|| {
            calls.set(calls.get() + 1);
            calls.get() > 1
        });
        assert_eq!(paths, ["/base.vhdx"]);
        assert!(stats.cancelled);
        assert_eq!((timings.extension_hits, timings.extension_reads), (0, 0));
    }

    #[test]
    fn a_reused_remembered_extension_is_read_again() {
        let mut source = MemRecords::new(2, &[(1, name_of(20, 5, "fresh"))]);
        let base = parse_record(&listed(1, false), SEC).unwrap();
        let stale = parse_record(&name_of(21, 5, "stale"), SEC).unwrap();
        let mut scratch = vec![0; 1024];
        let Ok(attributes) = resolve_attributes(20, &base, &mut source, &mut scratch, |_| {
            Some(stale.clone())
        }) else {
            panic!("the record on the disk is right");
        };
        let links = extract_record(20, &base, &attributes).links;
        assert_eq!(String::from_utf16_lossy(&links[0].name), "fresh");
    }

    #[test]
    fn bootstrap_reads_record0_and_scans_in_memory_mft_image() {
        let image_len = 64 * 512usize;
        let mut image = vec![0u8; image_len];
        let mft_start_lcn = 8u64;
        let mft_offset = (mft_start_lcn * 512) as usize;
        let record0 = RecordBuilder::new(1024, SEC)
            .sequence(1)
            .record_number(0)
            .attr(attr_standard_info(0x6))
            .attr(attr_nonresident(
                ATTR_DATA,
                0,
                &[],
                0,
                39,
                20480,
                20480,
                &encode_runlist(&[(40, Some(8))]),
            ))
            .build();
        image[mft_offset..mft_offset + 1024].copy_from_slice(&record0);
        for index in [
            1usize, 2, 3, 4, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 17, 18, 19,
        ] {
            let start = mft_offset + index * 1024;
            image[start..start + 1024].copy_from_slice(&free_record());
        }
        let root = root_record(7);
        image[mft_offset + 5 * 1024..mft_offset + 6 * 1024].copy_from_slice(&root);
        let file = RecordBuilder::new(1024, SEC)
            .attr(attr_standard_info(0x20))
            .attr(attr_file_name(5, 7, "hello.txt", 1))
            .attr(attr_data_resident(b"hello"))
            .build();
        image[mft_offset + 16 * 1024..mft_offset + 17 * 1024].copy_from_slice(&file);

        let geometry =
            VolumeGeometry::from_ntfs_data(512, 512, 1024, mft_start_lcn as i64, 20480, 64)
                .unwrap();
        let mut stream = MftStream::open(
            MemVolume {
                sector: 512,
                data: image,
            },
            geometry,
        )
        .unwrap();
        let (tree, stats) = build_tree(&mut stream, &|| false, None).unwrap();
        let root_id = tree.root();
        assert_eq!(tree.len(), 2);
        assert_eq!(child_names(&tree, root_id), ["hello.txt"]);
        let file_id = tree.children(root_id).next().unwrap();
        assert_eq!(tree.file_bytes(file_id), Some(5));
        assert_eq!(stats.records_total, 20);
        assert_eq!(stats.in_use, 3);
        assert_eq!(stats.free, 17);
        assert_eq!(stats.invalid, 0);
        assert_eq!(stats.orphans, 0);
        assert_eq!(stats.issues, 0);
        assert_eq!(tree.total(root_id).known_bytes, Some(5));
        assert!(!tree.total(root_id).incomplete);
    }

    #[test]
    fn bootstrap_resolves_record0_attribute_list_extents() {
        let image_len = 48 * 512usize;
        let mut base_image = vec![0u8; image_len];
        let mft_start_lcn = 8i64;
        let mft_offset = (mft_start_lcn as usize) * 512;
        let record0 = RecordBuilder::new(1024, SEC)
            .sequence(1)
            .record_number(0)
            .attr(attr_nonresident(
                ATTR_DATA,
                0,
                &[],
                0,
                3,
                3072,
                2048,
                &encode_runlist(&[(4, Some(8))]),
            ))
            .attr(attr_attribute_list(&[attr_list_entry(
                ATTR_DATA,
                "",
                4,
                file_ref(1, 2),
            )]))
            .build();
        base_image[mft_offset..mft_offset + 1024].copy_from_slice(&record0);
        let extension = RecordBuilder::new(1024, SEC)
            .sequence(2)
            .base_ref(0, 1)
            .attr(attr_nonresident(
                ATTR_DATA,
                0,
                &[],
                4,
                5,
                3072,
                1024,
                &encode_runlist(&[(2, Some(30))]),
            ))
            .build();
        let ext_offset = mft_offset + 1024;
        base_image[ext_offset..ext_offset + 1024].copy_from_slice(&extension);
        let pattern: Vec<u8> = (0..1024).map(|i| ((i * 11) % 251) as u8).collect();
        base_image[30 * 512..32 * 512].copy_from_slice(&pattern);

        let geometry =
            VolumeGeometry::from_ntfs_data(512, 512, 1024, mft_start_lcn, 3072, 48).unwrap();
        let mut stream = MftStream::open(
            MemVolume {
                sector: 512,
                data: base_image.clone(),
            },
            geometry,
        )
        .unwrap();
        let mut out = vec![0u8; 1024];
        assert!(stream.read_record(2, &mut out).unwrap());
        assert_eq!(out, pattern);
        assert_eq!(stream.record_count(), 3);

        // Unresolvable extension record: record 7 is outside the known extents.
        let mut bad_image = base_image.clone();
        let bad_record0 = RecordBuilder::new(1024, SEC)
            .sequence(1)
            .record_number(0)
            .attr(attr_nonresident(
                ATTR_DATA,
                0,
                &[],
                0,
                3,
                3072,
                2048,
                &encode_runlist(&[(4, Some(8))]),
            ))
            .attr(attr_attribute_list(&[attr_list_entry(
                ATTR_DATA,
                "",
                4,
                file_ref(7, 2),
            )]))
            .build();
        bad_image[mft_offset..mft_offset + 1024].copy_from_slice(&bad_record0);
        let error = match MftStream::open(
            MemVolume {
                sector: 512,
                data: bad_image,
            },
            geometry,
        ) {
            Ok(_) => panic!("expected corrupt MFT"),
            Err(error) => error,
        };
        assert_eq!(error.exit_code(), 1);
        assert!(error.message().contains("$MFT 7"), "{}", error.message());

        // Extension record whose base reference does not match record 0.
        let mut bad_image = base_image;
        let wrong_base = RecordBuilder::new(1024, SEC)
            .sequence(2)
            .base_ref(1, 1)
            .attr(attr_nonresident(
                ATTR_DATA,
                0,
                &[],
                4,
                5,
                3072,
                1024,
                &encode_runlist(&[(2, Some(30))]),
            ))
            .build();
        bad_image[mft_offset + 1024..mft_offset + 2048].copy_from_slice(&wrong_base);
        assert!(matches!(
            MftStream::open(
                MemVolume {
                    sector: 512,
                    data: bad_image,
                },
                geometry,
            ),
            Err(MftError::Corrupt(_))
        ));
    }

    #[test]
    fn bootstrap_rejects_corrupt_record0_and_bad_mft_extents() {
        let image_len = 48 * 512usize;
        let mft_offset = 8 * 512usize;
        let geometry = VolumeGeometry::from_ntfs_data(512, 512, 1024, 8, 1024, 48).unwrap();

        let mut image = vec![0u8; image_len];
        image[mft_offset..mft_offset + 4].copy_from_slice(b"BAAD");
        let error = match MftStream::open(
            MemVolume {
                sector: 512,
                data: image,
            },
            geometry,
        ) {
            Ok(_) => panic!("expected corrupt record 0"),
            Err(error) => error,
        };
        assert!(matches!(error, MftError::Corrupt(_)));

        // $MFT extents that do not cover MftValidDataLength.
        let mut image = vec![0u8; image_len];
        let record0 = RecordBuilder::new(1024, SEC)
            .sequence(1)
            .attr(attr_nonresident(
                ATTR_DATA,
                0,
                &[],
                0,
                0,
                512,
                512,
                &encode_runlist(&[(1, Some(8))]),
            ))
            .build();
        image[mft_offset..mft_offset + 1024].copy_from_slice(&record0);
        let error = match MftStream::open(
            MemVolume {
                sector: 512,
                data: image,
            },
            geometry,
        ) {
            Ok(_) => panic!("expected uncovered valid length"),
            Err(error) => error,
        };
        assert!(matches!(error, MftError::Corrupt(_)));

        // Record 0 without any $DATA attribute.
        let mut image = vec![0u8; image_len];
        let record0 = RecordBuilder::new(1024, SEC)
            .sequence(1)
            .attr(attr_standard_info(0x6))
            .build();
        image[mft_offset..mft_offset + 1024].copy_from_slice(&record0);
        assert!(matches!(
            MftStream::open(
                MemVolume {
                    sector: 512,
                    data: image,
                },
                geometry,
            ),
            Err(MftError::Corrupt(_))
        ));
    }

    #[test]
    fn parse_record_requires_terminator_and_consistent_used_bounds() {
        let bytes = RecordBuilder::new(1024, SEC)
            .attr(attr_standard_info(0x20))
            .build();
        let first_attr = u16::from_le_bytes([bytes[0x14], bytes[0x15]]) as usize;
        let attr_len =
            u32::from_le_bytes(bytes[first_attr + 4..first_attr + 8].try_into().unwrap()) as usize;

        // Shrinking `used` to end right after the last attribute removes the
        // 0xFFFFFFFF terminator and must be rejected.
        let mut no_terminator = bytes.clone();
        put_u32(&mut no_terminator, 0x18, (first_attr + attr_len) as u32);
        assert_eq!(
            parse(&no_terminator).unwrap_err(),
            RecordDefect::BadAttribute
        );

        let mut used_past_allocated = bytes.clone();
        put_u32(&mut used_past_allocated, 0x18, 0x3FF);
        put_u32(&mut used_past_allocated, 0x1C, 0x300);
        assert_eq!(
            parse(&used_past_allocated).unwrap_err(),
            RecordDefect::BadAttribute
        );

        let mut allocated_past_record = bytes.clone();
        put_u32(&mut allocated_past_record, 0x1C, 0x800);
        assert_eq!(
            parse(&allocated_past_record).unwrap_err(),
            RecordDefect::BadAttribute
        );

        let mut used_past_record = bytes.clone();
        put_u32(&mut used_past_record, 0x18, 0x800);
        assert_eq!(
            parse(&used_past_record).unwrap_err(),
            RecordDefect::BadAttribute
        );

        let mut allocated_too_small = bytes.clone();
        put_u32(&mut allocated_too_small, 0x1C, 0x10);
        assert_eq!(
            parse(&allocated_too_small).unwrap_err(),
            RecordDefect::BadAttribute
        );
    }

    #[test]
    fn build_tree_corrupt_records_mark_root_gap_but_free_and_zero_signals_do_not() {
        let good_file = |name: &str| {
            RecordBuilder::new(1024, SEC)
                .attr(attr_file_name(5, 5, name, 1))
                .attr(attr_data_resident(b"x"))
                .build()
        };
        let mut baad = RecordBuilder::new(1024, SEC)
            .attr(attr_standard_info(0x20))
            .attr(attr_data_resident(b"bad"))
            .build();
        baad[0..4].copy_from_slice(b"BAAD");
        let (tree, stats) = build_from_records(
            32,
            &[(5, root_record(5)), (20, baad), (22, good_file("ok"))],
            None,
        );
        let root = tree.root();
        assert_eq!(child_names(&tree, root), ["ok"]);
        assert!(tree.total(root).incomplete);
        assert_eq!(stats.invalid, 1);
        assert!(stats.issues >= 1);
        assert_eq!(stats.orphans, 0);
        assert!(!is_complete(&tree, &stats));

        // A missing/sparse record slot is a coverage hole, not a free record.
        let mut source = MemRecords::new(
            32,
            &[
                (5, root_record(5)),
                (20, good_file("a")),
                (22, good_file("b")),
            ],
        );
        source.records[21] = None;
        let (tree, stats) = build_tree(&mut source, &|| false, None).unwrap();
        let root = tree.root();
        assert!(tree.total(root).incomplete);
        assert_eq!(stats.invalid, 1);
        assert_eq!(stats.issues, 1);
        assert_eq!(stats.free, 28);
        assert_eq!(child_names(&tree, root), ["a", "b"]);

        // Free records (IN_USE=0) and zero-filled slots are normal and keep the
        // tree complete.
        let zeros = vec![0u8; 1024];
        let (tree, stats) = build_from_records(
            24,
            &[
                (5, root_record(5)),
                (20, zeros),
                (21, free_record()),
                (22, good_file("ok")),
            ],
            None,
        );
        let root = tree.root();
        assert_eq!(child_names(&tree, root), ["ok"]);
        assert!(!tree.total(root).incomplete);
        assert_eq!(stats.in_use, 2);
        assert_eq!(stats.free, 22);
        assert_eq!(stats.invalid, 0);
        assert_eq!(stats.issues, 0);
        assert!(is_complete(&tree, &stats));
    }

    #[test]
    fn build_tree_duplicate_directory_link_is_a_gapped_alias() {
        let dir = RecordBuilder::new(1024, SEC)
            .sequence(2)
            .directory()
            .attr(attr_file_name(5, 5, "d1", 1))
            .attr(attr_file_name(5, 5, "d2", 1))
            .build();
        let inside = RecordBuilder::new(1024, SEC)
            .attr(attr_file_name(30, 2, "inside", 1))
            .attr(attr_data_resident(b"z"))
            .build();
        let (tree, stats) =
            build_from_records(40, &[(5, root_record(5)), (30, dir), (31, inside)], None);
        let root = tree.root();
        assert_eq!(child_names(&tree, root), ["d1", "d2"]);
        let ids: Vec<NodeId> = tree.children(root).collect();
        assert!(tree.is_dir(ids[0]));
        assert!(tree.is_dir(ids[1]));
        assert_eq!(child_names(&tree, ids[0]), ["inside"]);
        assert!(tree.children(ids[1]).next().is_none());
        assert!(tree.total(ids[1]).incomplete);
        assert!(tree.total(root).incomplete);
        assert!(stats.issues >= 1);
        assert_eq!(stats.orphans, 0);
    }

    #[test]
    fn bootstrap_reads_nonresident_record0_attribute_list() {
        let image_len = 48 * 512usize;
        let mft_start_lcn = 8i64;
        let mft_offset = (mft_start_lcn as usize) * 512;
        let list_entry = attr_list_entry(ATTR_DATA, "", 4, file_ref(1, 2));
        assert_eq!(list_entry.len(), 0x20);

        let mut image = vec![0u8; image_len];
        let record0 = RecordBuilder::new(1024, SEC)
            .sequence(1)
            .record_number(0)
            .attr(attr_nonresident(
                ATTR_DATA,
                0,
                &[],
                0,
                3,
                3072,
                2048,
                &encode_runlist(&[(4, Some(8))]),
            ))
            .attr(attr_nonresident(
                ATTR_ATTRIBUTE_LIST,
                0,
                &[],
                0,
                0,
                list_entry.len() as u64,
                512,
                &encode_runlist(&[(1, Some(40))]),
            ))
            .build();
        image[mft_offset..mft_offset + 1024].copy_from_slice(&record0);
        let list_offset = 40 * 512usize;
        image[list_offset..list_offset + list_entry.len()].copy_from_slice(&list_entry);
        let extension = RecordBuilder::new(1024, SEC)
            .sequence(2)
            .base_ref(0, 1)
            .attr(attr_nonresident(
                ATTR_DATA,
                0,
                &[],
                4,
                5,
                3072,
                1024,
                &encode_runlist(&[(2, Some(30))]),
            ))
            .build();
        image[mft_offset + 1024..mft_offset + 2048].copy_from_slice(&extension);
        let pattern: Vec<u8> = (0..1024).map(|i| ((i * 11) % 251) as u8).collect();
        image[30 * 512..32 * 512].copy_from_slice(&pattern);

        let geometry =
            VolumeGeometry::from_ntfs_data(512, 512, 1024, mft_start_lcn, 3072, 48).unwrap();
        let mut stream = MftStream::open(
            MemVolume {
                sector: 512,
                data: image,
            },
            geometry,
        )
        .unwrap();
        let mut out = vec![0u8; 1024];
        assert!(stream.read_record(2, &mut out).unwrap());
        assert_eq!(out, pattern);

        // A non-resident list pointing outside the volume is rejected cleanly.
        let mut bad_image = vec![0u8; image_len];
        let bad_record0 = RecordBuilder::new(1024, SEC)
            .sequence(1)
            .record_number(0)
            .attr(attr_nonresident(
                ATTR_DATA,
                0,
                &[],
                0,
                3,
                3072,
                2048,
                &encode_runlist(&[(4, Some(8))]),
            ))
            .attr(attr_nonresident(
                ATTR_ATTRIBUTE_LIST,
                0,
                &[],
                0,
                0,
                list_entry.len() as u64,
                512,
                &encode_runlist(&[(1, Some(100))]),
            ))
            .build();
        bad_image[mft_offset..mft_offset + 1024].copy_from_slice(&bad_record0);
        let error = match MftStream::open(
            MemVolume {
                sector: 512,
                data: bad_image,
            },
            geometry,
        ) {
            Ok(_) => panic!("expected corrupt non-resident attribute list"),
            Err(error) => error,
        };
        assert_eq!(error.exit_code(), 1);
        assert!(matches!(error, MftError::Corrupt(_)));
    }

    #[test]
    fn build_tree_resolves_nonresident_file_attribute_list() {
        let entries = [
            attr_list_entry(ATTR_FILE_NAME, "", 0, file_ref(101, 3)),
            attr_list_entry(ATTR_DATA, "", 0, file_ref(101, 3)),
        ]
        .concat();
        let image_len = 8 * 512usize;
        let mut image = vec![0u8; image_len];
        image[4 * 512..4 * 512 + entries.len()].copy_from_slice(&entries);

        let base = RecordBuilder::new(1024, SEC)
            .sequence(1)
            .attr(attr_standard_info(0x20))
            .attr(attr_nonresident(
                ATTR_ATTRIBUTE_LIST,
                0,
                &[],
                0,
                0,
                entries.len() as u64,
                512,
                &encode_runlist(&[(1, Some(4))]),
            ))
            .build();
        let extension = RecordBuilder::new(1024, SEC)
            .sequence(3)
            .base_ref(100, 1)
            .attr(attr_file_name(5, 5, "from-ext-nr", 1))
            .attr(attr_data_nonresident(0, 0, 1, 888))
            .build();
        let mut source =
            MemRecords::new(104, &[(5, root_record(5)), (100, base), (101, extension)]);
        source.image = image;
        let (tree, stats) = build_tree(&mut source, &|| false, None).unwrap();
        let root = tree.root();
        assert_eq!(child_names(&tree, root), ["from-ext-nr"]);
        let file = tree.children(root).next().unwrap();
        assert_eq!(tree.file_bytes(file), Some(888));
        assert_eq!(stats.attr_list, 1);
        assert_eq!(stats.extensions, 1);
        assert_eq!(stats.issues, 0);
        assert_eq!(stats.orphans, 0);
        assert!(!tree.total(root).incomplete);

        // Out-of-volume runlist on the list itself is a gap, not a panic.
        let base = RecordBuilder::new(1024, SEC)
            .sequence(1)
            .attr(attr_standard_info(0x20))
            .attr(attr_file_name(5, 5, "visible", 1))
            .attr(attr_nonresident(
                ATTR_ATTRIBUTE_LIST,
                0,
                &[],
                0,
                0,
                entries.len() as u64,
                512,
                &encode_runlist(&[(1, Some(40))]),
            ))
            .build();
        let mut source = MemRecords::new(104, &[(5, root_record(5)), (100, base)]);
        source.image = vec![0u8; image_len];
        let (tree, stats) = build_tree(&mut source, &|| false, None).unwrap();
        let root = tree.root();
        let file = tree.children(root).next().unwrap();
        assert_eq!(tree.file_bytes(file), None);
        assert!(stats.issues >= 1);
        assert!(tree.total(root).incomplete);
    }

    #[test]
    fn mft_stream_invalidates_cache_before_failed_block_read() {
        struct FailOnceVolume {
            inner: MemVolume,
            fail_at_or_above: u64,
            failed: bool,
        }
        impl VolumeIo for FailOnceVolume {
            fn read_aligned(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
                if !self.failed && offset >= self.fail_at_or_above {
                    self.failed = true;
                    return Err(io::Error::other("injected read failure"));
                }
                self.inner.read_aligned(offset, buf)
            }
        }

        let image_len = STREAM_BLOCK as usize + 128 * 512;
        let mut image = vec![0x22u8; image_len];
        let pattern: Vec<u8> = (0..1024).map(|i| ((i * 5) % 253) as u8).collect();
        let lcn = 6usize;
        image[lcn * 512..lcn * 512 + 1024].copy_from_slice(&pattern);
        let geometry = VolumeGeometry {
            bytes_per_sector: 512,
            bytes_per_cluster: 512,
            record_size: 1024,
            mft_start_lcn: lcn as u64,
            mft_valid_data_length: STREAM_BLOCK + 64 * 512,
            volume_bytes: image_len as u64,
        };
        let mut stream = MftStream {
            volume: FailOnceVolume {
                inner: MemVolume {
                    sector: 512,
                    data: image,
                },
                fail_at_or_above: STREAM_BLOCK,
                failed: false,
            },
            geometry,
            extents: vec![Extent {
                vcn: 0,
                lcn: Some(lcn as u64),
                clusters: STREAM_BLOCK / 512 + 64,
            }],
            cache: Vec::new(),
            cache_start: 0,
            cache_valid: false,
            scratch: Vec::new(),
        };
        let mut out = vec![0u8; 1024];
        assert!(stream.read_record(0, &mut out).unwrap());
        assert_eq!(out, pattern);
        // This record lives outside the first cache block; its read fails
        // once after the cache has been cleared.
        assert!(
            stream
                .read_record(STREAM_BLOCK / 1024 + 16, &mut out)
                .is_err()
        );
        let mut again = vec![0u8; 1024];
        assert!(stream.read_record(0, &mut again).unwrap());
        assert_eq!(again, pattern);
    }

    // ---- Optional comparison against the Win32 scanner ----

    #[test]
    #[ignore = "wymaga administratora i wolumenu NTFS (DISK_MFT_VOLUME)"]
    fn mft_and_win32_scans_agree_on_local_volume() {
        let volume = std::env::var("DISK_MFT_VOLUME")
            .expect("DISK_MFT_VOLUME must name an NTFS volume, e.g. C:\\");
        let drive = parse_drive_argument(OsStr::new(&volume)).expect("valid drive");
        let report = scan(drive, &|| false).expect("MFT scan");
        let mft_root = report.tree.root();
        let mft_stats = report.tree.dir_stats(mft_root).expect("root stats");

        let (_, _, captured) =
            crate::scan(std::path::Path::new(&volume), 1, true).expect("Win32 scan");
        let captured = captured.expect("captured tree");
        let tree = &captured.tree;
        fn walk(
            tree: &crate::tree::Tree,
            id: NodeId,
            hidden: bool,
            files: &mut u64,
            bytes: &mut u128,
        ) {
            for child in tree.children(id) {
                let name = tree.name(child);
                let child_hidden =
                    hidden || (id == tree.root() && name.first() == Some(&u16::from(b'$')));
                if tree.is_dir(child) {
                    walk(tree, child, child_hidden, files, bytes);
                } else if !child_hidden {
                    *files += 1;
                    if let Some(len) = tree.file_bytes(child) {
                        *bytes += u128::from(len);
                    }
                }
            }
        }
        let mut win_files = 0u64;
        let mut win_bytes = 0u128;
        walk(tree, tree.root(), false, &mut win_files, &mut win_bytes);
        assert_eq!(mft_stats.files, win_files, "file count differs");
        assert_eq!(mft_stats.bytes, win_bytes, "byte total differs");
    }
}
