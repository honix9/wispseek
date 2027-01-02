//! Optional NTFS USN Journal fast-change probe and true incremental delta reader for elevated
//! Windows sessions (`FSCTL_QUERY_USN_JOURNAL` + `FSCTL_READ_USN_JOURNAL`).
//!
//! When running with volume-query privileges:
//! 1. Unchanged volumes (`next_usn` identical) skip directory walking in sub-millisecond time.
//! 2. Volumes with bounded file mutations pull only the dirty `USN_RECORD_V2` entries since the
//!    last persisted `(journal_id, next_usn)` checkpoint, resolve their full paths via
//!    `OpenFileById` + `GetFinalPathNameByHandleW`, and feed only those paths to incremental
//!    upsert/remove — avoiding full 800k-file tree walks.
//! 3. Standard non-admin users, journal wrap-arounds, directory renames, or non-NTFS volumes
//!    seamlessly return `UsnDelta::FallbackFullWalk` with zero errors.

#[cfg(windows)]
use std::collections::HashSet;
use std::path::{Path, PathBuf};

use serde::Serialize;

/// Metadata snapshot of an NTFS volume's USN Change Journal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct UsnJournalInfo {
    /// Uppercase Windows drive letter (e.g. `'C'`).
    pub drive: char,
    /// Unique identifier for the current USN journal instance on this volume.
    pub journal_id: u64,
    /// Monotonically increasing next USN value; unchanged means zero filesystem mutations occurred.
    pub next_usn: i64,
}

/// Parsed fields of a single Windows `USN_RECORD_V2` entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsnRecordSummary {
    /// 64-bit NTFS file reference number (FRN) of the modified file or directory.
    pub file_ref: u64,
    /// 64-bit NTFS FRN of the entry's parent directory.
    pub parent_file_ref: u64,
    /// USN assigned to this journal record.
    pub usn: i64,
    /// Bitmask of `USN_REASON_*` flags describing the mutation.
    pub reason: u32,
    /// Win32 `FILE_ATTRIBUTE_*` flags for the entry.
    pub file_attributes: u32,
    /// Leaf filename decoded from UTF-16LE.
    pub file_name: String,
}

/// Result of querying an NTFS volume's USN journal for changes since a prior checkpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UsnDelta {
    /// Volume had zero filesystem mutations since `start_usn`.
    Quiet {
        /// Current `next_usn` to keep persisted.
        next_usn: i64,
    },
    /// Volume had a bounded set of file-level changes resolved to absolute paths.
    Changed {
        /// Updated `next_usn` checkpoint to persist after applying `dirty_paths`.
        next_usn: i64,
        /// Deduplicated list of created, modified, moved, or deleted file paths.
        dirty_paths: Vec<PathBuf>,
    },
    /// Journal unavailable (non-admin/non-NTFS), wrapped, directory-tree renamed, or exceeded cap;
    /// caller must fall back to standard directory walking.
    FallbackFullWalk,
}

/// USN mutation reason flags relevant to index freshness.
pub const USN_REASON_DATA_OVERWRITE: u32 = 0x0000_0001;
pub const USN_REASON_DATA_EXTEND: u32 = 0x0000_0002;
pub const USN_REASON_DATA_TRUNCATION: u32 = 0x0000_0004;
pub const USN_REASON_FILE_CREATE: u32 = 0x0000_0100;
pub const USN_REASON_FILE_DELETE: u32 = 0x0000_0200;
pub const USN_REASON_RENAME_OLD_NAME: u32 = 0x0000_1000;
pub const USN_REASON_RENAME_NEW_NAME: u32 = 0x0000_2000;
pub const USN_REASON_BASIC_INFO_CHANGE: u32 = 0x0000_8000;
pub const USN_REASON_CLOSE: u32 = 0x8000_0000;

/// Combined reason mask monitored by WispSeek's incremental USN reader.
pub const USN_WATCHED_REASONS: u32 = USN_REASON_DATA_OVERWRITE
    | USN_REASON_DATA_EXTEND
    | USN_REASON_DATA_TRUNCATION
    | USN_REASON_FILE_CREATE
    | USN_REASON_FILE_DELETE
    | USN_REASON_RENAME_OLD_NAME
    | USN_REASON_RENAME_NEW_NAME
    | USN_REASON_BASIC_INFO_CHANGE
    | USN_REASON_CLOSE;

const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x0000_0010;

/// Extracts the Windows drive letter from `path` if it begins with `<letter>:`.
pub fn extract_drive_letter(path: &Path) -> Option<char> {
    let s = path.to_string_lossy();
    let trimmed = s.strip_prefix(r"\\?\").unwrap_or(&s);
    let mut chars = trimmed.chars();
    let drive = chars.next()?;
    if drive.is_ascii_alphabetic() && chars.next() == Some(':') {
        Some(drive.to_ascii_uppercase())
    } else {
        None
    }
}

/// Parses a persisted `"<journal_id>:<next_usn>"` checkpoint string from SQLite `settings`.
pub fn parse_usn_checkpoint(raw: &str) -> Option<(u64, i64)> {
    let (jid_s, usn_s) = raw.split_once(':')?;
    let journal_id = jid_s.parse::<u64>().ok()?;
    let next_usn = usn_s.parse::<i64>().ok()?;
    Some((journal_id, next_usn))
}

/// Safely parses a raw `FSCTL_READ_USN_JOURNAL` output buffer (`[next_usn: i64][USN_RECORD_V2...]`).
///
/// Strictly validates every record length, alignment, and UTF-16LE filename slice so truncated
/// or unexpected kernel buffers can never panic or read out of bounds.
pub fn parse_usn_v2_buffer(buf: &[u8]) -> Option<(i64, Vec<UsnRecordSummary>)> {
    if buf.len() < 8 {
        return None;
    }
    let next_usn = i64::from_le_bytes(buf[0..8].try_into().ok()?);
    let mut records = Vec::new();
    let mut offset = 8usize;

    while offset + 60 <= buf.len() {
        let rec_len = u32::from_le_bytes(buf[offset..offset + 4].try_into().ok()?) as usize;
        if rec_len < 60
            || offset
                .checked_add(rec_len)
                .is_none_or(|end| end > buf.len())
        {
            break;
        }
        let major = u16::from_le_bytes(buf[offset + 4..offset + 6].try_into().ok()?);
        if major == 2 {
            let file_ref = u64::from_le_bytes(buf[offset + 8..offset + 16].try_into().ok()?);
            let parent_file_ref =
                u64::from_le_bytes(buf[offset + 16..offset + 24].try_into().ok()?);
            let usn = i64::from_le_bytes(buf[offset + 24..offset + 32].try_into().ok()?);
            let reason = u32::from_le_bytes(buf[offset + 40..offset + 44].try_into().ok()?);
            let file_attributes =
                u32::from_le_bytes(buf[offset + 52..offset + 56].try_into().ok()?);
            let name_len =
                u16::from_le_bytes(buf[offset + 56..offset + 58].try_into().ok()?) as usize;
            let name_off =
                u16::from_le_bytes(buf[offset + 58..offset + 60].try_into().ok()?) as usize;

            if name_off >= 60
                && name_len.is_multiple_of(2)
                && name_off
                    .checked_add(name_len)
                    .is_some_and(|end| end <= rec_len)
            {
                let name_bytes = &buf[offset + name_off..offset + name_off + name_len];
                let mut u16s = Vec::with_capacity(name_len / 2);
                for pair in name_bytes.as_chunks::<2>().0 {
                    u16s.push(u16::from_le_bytes(*pair));
                }
                let file_name = String::from_utf16_lossy(&u16s);
                records.push(UsnRecordSummary {
                    file_ref,
                    parent_file_ref,
                    usn,
                    reason,
                    file_attributes,
                    file_name,
                });
            }
        }
        offset += rec_len;
    }

    Some((next_usn, records))
}

/// Checks whether a parsed USN record represents a directory rename or delete that requires
/// a full subtree reconcile rather than individual file upserts.
pub fn is_structural_dir_mutation(rec: &UsnRecordSummary) -> bool {
    (rec.file_attributes & FILE_ATTRIBUTE_DIRECTORY) != 0
        && (rec.reason
            & (USN_REASON_FILE_DELETE | USN_REASON_RENAME_OLD_NAME | USN_REASON_RENAME_NEW_NAME))
            != 0
}

/// Queries the NTFS USN Journal state for `drive` (e.g. `'C'`), returning `None` if unsupported
/// or if the current process does not hold volume-query privileges.
#[cfg(windows)]
pub fn query_drive_usn_journal(drive: char) -> Option<UsnJournalInfo> {
    use windows_sys::Win32::Foundation::CloseHandle;

    let handle = open_volume_handle(drive)?;
    let data = query_journal_data_v0(handle);
    unsafe { CloseHandle(handle) };
    let data = data?;
    Some(UsnJournalInfo {
        drive: drive.to_ascii_uppercase(),
        journal_id: data.usn_journal_id,
        next_usn: data.next_usn,
    })
}

/// Reads incremental NTFS USN Journal mutations for `drive` since `(journal_id, start_usn)`.
///
/// Returns `UsnDelta::Quiet` if unchanged, `UsnDelta::Changed` with resolved absolute file paths
/// when mutations fit within `max_records` and contain no directory renames/deletes, or
/// `UsnDelta::FallbackFullWalk` whenever privileges, journal validity, or caps require a full walk.
#[cfg(windows)]
pub fn read_drive_usn_delta(
    drive: char,
    journal_id: u64,
    start_usn: i64,
    max_records: usize,
) -> UsnDelta {
    use core::ffi::c_void;
    use std::collections::HashMap;
    use std::mem::size_of;
    use windows_sys::Win32::Foundation::CloseHandle;

    const FSCTL_READ_USN_JOURNAL: u32 = 0x0009_00BB;

    #[repr(C)]
    struct ReadUsnJournalDataV0 {
        start_usn: i64,
        reason_mask: u32,
        return_only_on_close: u32,
        timeout: u64,
        bytes_to_wait_for: u64,
        usn_journal_id: u64,
    }

    let Some(vol_handle) = open_volume_handle(drive) else {
        return UsnDelta::FallbackFullWalk;
    };

    let result = (|| {
        let Some(jdata) = query_journal_data_v0(vol_handle) else {
            return UsnDelta::FallbackFullWalk;
        };
        if jdata.usn_journal_id != journal_id || start_usn < jdata.first_usn {
            return UsnDelta::FallbackFullWalk;
        }
        if start_usn >= jdata.next_usn {
            return UsnDelta::Quiet {
                next_usn: jdata.next_usn,
            };
        }

        let target_usn = jdata.next_usn;
        let mut cursor_usn = start_usn;
        let mut buf = vec![0u8; 64 * 1024];
        let mut total_records = 0usize;
        let mut parent_cache: HashMap<u64, Option<PathBuf>> = HashMap::new();
        let mut dirty_set: HashSet<PathBuf> = HashSet::new();
        let mut dirty_paths: Vec<PathBuf> = Vec::new();
        let mut pages = 0usize;
        const MAX_PAGES: usize = 256;

        while cursor_usn < target_usn && pages < MAX_PAGES {
            pages += 1;
            let input = ReadUsnJournalDataV0 {
                start_usn: cursor_usn,
                reason_mask: USN_WATCHED_REASONS,
                return_only_on_close: 0,
                timeout: 0,
                bytes_to_wait_for: 0,
                usn_journal_id: journal_id,
            };
            let mut returned: u32 = 0;
            let ok = unsafe {
                DeviceIoControl(
                    vol_handle,
                    FSCTL_READ_USN_JOURNAL,
                    (&input as *const ReadUsnJournalDataV0).cast::<c_void>(),
                    size_of::<ReadUsnJournalDataV0>() as u32,
                    buf.as_mut_ptr().cast::<c_void>(),
                    buf.len() as u32,
                    &mut returned,
                    std::ptr::null_mut(),
                )
            };
            if ok == 0 || (returned as usize) < 8 {
                return UsnDelta::FallbackFullWalk;
            }
            let Some((next_cursor, records)) = parse_usn_v2_buffer(&buf[..returned as usize])
            else {
                return UsnDelta::FallbackFullWalk;
            };
            if next_cursor <= cursor_usn {
                break;
            }
            cursor_usn = next_cursor;
            if records.is_empty() {
                if cursor_usn >= target_usn {
                    break;
                }
                continue;
            }

            total_records += records.len();
            if total_records > max_records {
                return UsnDelta::FallbackFullWalk;
            }

            for rec in records {
                if is_structural_dir_mutation(&rec) {
                    return UsnDelta::FallbackFullWalk;
                }
                // Skip non-structural directory attribute/timestamp noise
                if (rec.file_attributes & FILE_ATTRIBUTE_DIRECTORY) != 0 {
                    continue;
                }
                if rec.file_name.is_empty() {
                    continue;
                }
                // Resolve current path via parent directory FRN + filename (works for both
                // existing files and deleted/renamed-away filenames!).
                let parent_opt = parent_cache
                    .entry(rec.parent_file_ref)
                    .or_insert_with(|| resolve_frn_to_path(vol_handle, rec.parent_file_ref))
                    .clone();
                if let Some(parent_dir) = parent_opt {
                    let full = parent_dir.join(&rec.file_name);
                    if dirty_set.insert(full.clone()) {
                        dirty_paths.push(full);
                    }
                } else if let Some(direct) = resolve_frn_to_path(vol_handle, rec.file_ref) {
                    if dirty_set.insert(direct.clone()) {
                        dirty_paths.push(direct);
                    }
                }
            }
        }

        if cursor_usn < target_usn {
            return UsnDelta::FallbackFullWalk;
        }
        if dirty_paths.is_empty() {
            UsnDelta::Quiet {
                next_usn: cursor_usn,
            }
        } else {
            UsnDelta::Changed {
                next_usn: cursor_usn,
                dirty_paths,
            }
        }
    })();

    unsafe { CloseHandle(vol_handle) };
    result
}

#[cfg(windows)]
#[repr(C)]
struct UsnJournalDataV0 {
    usn_journal_id: u64,
    first_usn: i64,
    next_usn: i64,
    lowest_valid_usn: i64,
    max_usn: i64,
    maximum_size: u64,
    allocation_delta: u64,
}

#[cfg(windows)]
fn open_volume_handle(drive: char) -> Option<windows_sys::Win32::Foundation::HANDLE> {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;

    const FILE_SHARE_READ_WRITE: u32 = 0x0000_0001 | 0x0000_0002;
    const OPEN_EXISTING: u32 = 3;
    const GENERIC_READ: u32 = 0x8000_0000;

    let vol = format!(r"\\.\{}:", drive.to_ascii_uppercase());
    let wide: Vec<u16> = OsStr::new(&vol).encode_wide().chain(Some(0)).collect();

    let handle = unsafe {
        CreateFileW(
            wide.as_ptr(),
            GENERIC_READ,
            FILE_SHARE_READ_WRITE,
            std::ptr::null(),
            OPEN_EXISTING,
            0,
            std::ptr::null_mut(),
        )
    };
    if handle.is_null() || handle == INVALID_HANDLE_VALUE {
        None
    } else {
        Some(handle)
    }
}

#[cfg(windows)]
fn query_journal_data_v0(
    handle: windows_sys::Win32::Foundation::HANDLE,
) -> Option<UsnJournalDataV0> {
    use core::ffi::c_void;
    use std::mem::{size_of, zeroed};

    const FSCTL_QUERY_USN_JOURNAL: u32 = 0x0009_00F4;
    let mut data: UsnJournalDataV0 = unsafe { zeroed() };
    let mut returned: u32 = 0;
    let ok = unsafe {
        DeviceIoControl(
            handle,
            FSCTL_QUERY_USN_JOURNAL,
            std::ptr::null(),
            0,
            (&mut data as *mut UsnJournalDataV0).cast::<c_void>(),
            size_of::<UsnJournalDataV0>() as u32,
            &mut returned,
            std::ptr::null_mut(),
        )
    };
    if ok == 0 {
        None
    } else {
        Some(data)
    }
}

#[cfg(windows)]
fn resolve_frn_to_path(
    vol_handle: windows_sys::Win32::Foundation::HANDLE,
    file_ref: u64,
) -> Option<PathBuf> {
    use std::mem::size_of;
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};

    const FILE_SHARE_ALL: u32 = 0x0000_0001 | 0x0000_0002 | 0x0000_0004;
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    const FILE_NAME_NORMALIZED: u32 = 0x0;

    #[repr(C)]
    struct FileIdDescriptor {
        dw_size: u32,
        id_type: u32, // 0 = FileIdType (64-bit LARGE_INTEGER)
        file_id: i64,
        _pad: u64, // room for 16-byte union alignment (GUID/ExtendedFileId)
    }

    let desc = FileIdDescriptor {
        dw_size: size_of::<FileIdDescriptor>() as u32,
        id_type: 0,
        file_id: file_ref as i64,
        _pad: 0,
    };
    let fh = unsafe {
        OpenFileById(
            vol_handle,
            (&desc as *const FileIdDescriptor).cast(),
            0, // metadata-only handle, zero read/write lock contention
            FILE_SHARE_ALL,
            std::ptr::null(),
            FILE_FLAG_BACKUP_SEMANTICS,
        )
    };
    if fh.is_null() || fh == INVALID_HANDLE_VALUE {
        return None;
    }

    let mut out = vec![0u16; 1024];
    let len = unsafe {
        GetFinalPathNameByHandleW(fh, out.as_mut_ptr(), out.len() as u32, FILE_NAME_NORMALIZED)
    } as usize;
    unsafe { CloseHandle(fh) };

    if len == 0 || len >= out.len() {
        return None;
    }
    let raw = String::from_utf16_lossy(&out[..len]);
    let clean = raw.strip_prefix(r"\\?\").unwrap_or(&raw);
    Some(PathBuf::from(clean))
}

#[cfg(windows)]
#[link(name = "kernel32")]
extern "system" {
    fn CreateFileW(
        lp_file_name: *const u16,
        dw_desired_access: u32,
        dw_share_mode: u32,
        lp_security_attributes: *const core::ffi::c_void,
        dw_creation_disposition: u32,
        dw_flags_and_attributes: u32,
        h_template_file: windows_sys::Win32::Foundation::HANDLE,
    ) -> windows_sys::Win32::Foundation::HANDLE;

    fn DeviceIoControl(
        h_device: windows_sys::Win32::Foundation::HANDLE,
        dw_io_control_code: u32,
        lp_in_buffer: *const core::ffi::c_void,
        n_in_buffer_size: u32,
        lp_out_buffer: *mut core::ffi::c_void,
        n_out_buffer_size: u32,
        lp_bytes_returned: *mut u32,
        lp_overlapped: *mut core::ffi::c_void,
    ) -> i32;

    fn OpenFileById(
        h_volume_hint: windows_sys::Win32::Foundation::HANDLE,
        lp_file_id: *const core::ffi::c_void,
        dw_desired_access: u32,
        dw_share_mode: u32,
        lp_security_attributes: *const core::ffi::c_void,
        dw_flags_and_attributes: u32,
    ) -> windows_sys::Win32::Foundation::HANDLE;

    fn GetFinalPathNameByHandleW(
        h_file: windows_sys::Win32::Foundation::HANDLE,
        lpsz_file_path: *mut u16,
        cch_file_path: u32,
        dw_flags: u32,
    ) -> u32;
}

/// Non-Windows stub returning `None`.
#[cfg(not(windows))]
pub fn query_drive_usn_journal(_drive: char) -> Option<UsnJournalInfo> {
    None
}

/// Non-Windows stub returning `UsnDelta::FallbackFullWalk`.
#[cfg(not(windows))]
pub fn read_drive_usn_delta(
    _drive: char,
    _journal_id: u64,
    _start_usn: i64,
    _max_records: usize,
) -> UsnDelta {
    UsnDelta::FallbackFullWalk
}

#[cfg(test)]
mod tests {
    use super::*;

    fn push_synthetic_usn_v2(
        buf: &mut Vec<u8>,
        file_ref: u64,
        parent_ref: u64,
        usn: i64,
        reason: u32,
        attrs: u32,
        name: &str,
    ) {
        let name_u16: Vec<u16> = name.encode_utf16().collect();
        let name_bytes = name_u16.len() * 2;
        let raw_len = 60 + name_bytes;
        let rec_len = (raw_len + 7) & !7; // 8-byte aligned like NTFS USN_RECORD_V2
        let start = buf.len();
        buf.resize(start + rec_len, 0);
        buf[start..start + 4].copy_from_slice(&(rec_len as u32).to_le_bytes());
        buf[start + 4..start + 6].copy_from_slice(&2u16.to_le_bytes()); // MajorVersion = 2
        buf[start + 8..start + 16].copy_from_slice(&file_ref.to_le_bytes());
        buf[start + 16..start + 24].copy_from_slice(&parent_ref.to_le_bytes());
        buf[start + 24..start + 32].copy_from_slice(&usn.to_le_bytes());
        buf[start + 40..start + 44].copy_from_slice(&reason.to_le_bytes());
        buf[start + 52..start + 56].copy_from_slice(&attrs.to_le_bytes());
        buf[start + 56..start + 58].copy_from_slice(&(name_bytes as u16).to_le_bytes());
        buf[start + 58..start + 60].copy_from_slice(&60u16.to_le_bytes());
        for (i, unit) in name_u16.iter().enumerate() {
            buf[start + 60 + i * 2..start + 62 + i * 2].copy_from_slice(&unit.to_le_bytes());
        }
    }

    #[test]
    fn extracts_drive_letters_and_checkpoints_safely() {
        assert_eq!(extract_drive_letter(Path::new(r"C:\Users\me")), Some('C'));
        assert_eq!(
            extract_drive_letter(Path::new(r"\\?\d:\docs\a.pdf")),
            Some('D')
        );
        assert_eq!(extract_drive_letter(Path::new("/usr/local/bin")), None);
        assert_eq!(
            parse_usn_checkpoint("123456:789012"),
            Some((123456, 789012))
        );
        assert_eq!(parse_usn_checkpoint("bad"), None);
    }

    #[test]
    fn parses_usn_v2_buffer_with_chinese_names_and_rejects_truncation() {
        let mut buf = Vec::new();
        buf.extend_from_slice(&999_000i64.to_le_bytes());
        push_synthetic_usn_v2(
            &mut buf,
            42,
            10,
            500_000,
            USN_REASON_DATA_OVERWRITE | USN_REASON_CLOSE,
            0x20,
            "年度审计报告2026.docx",
        );
        push_synthetic_usn_v2(
            &mut buf,
            99,
            10,
            600_000,
            USN_REASON_RENAME_OLD_NAME,
            FILE_ATTRIBUTE_DIRECTORY,
            "旧目录",
        );

        let (next_usn, recs) = parse_usn_v2_buffer(&buf).expect("parse valid buffer");
        assert_eq!(next_usn, 999_000);
        assert_eq!(recs.len(), 2);
        assert_eq!(recs[0].file_ref, 42);
        assert_eq!(recs[0].parent_file_ref, 10);
        assert_eq!(recs[0].file_name, "年度审计报告2026.docx");
        assert!(!is_structural_dir_mutation(&recs[0]));
        assert_eq!(recs[1].file_name, "旧目录");
        assert!(is_structural_dir_mutation(&recs[1]));

        // Truncated buffer must never panic
        assert!(parse_usn_v2_buffer(&buf[..4]).is_none());
        let (nu, partial) = parse_usn_v2_buffer(&buf[..buf.len() - 5]).expect("partial parse");
        assert_eq!(nu, 999_000);
        assert_eq!(partial.len(), 1);
    }

    #[test]
    fn usn_probe_and_delta_never_panic_regardless_of_privileges() {
        let _ = query_drive_usn_journal('C');
        // Mismatched journal_id 0 must always return FallbackFullWalk cleanly
        assert_eq!(
            read_drive_usn_delta('C', 0, 0, 1024),
            UsnDelta::FallbackFullWalk
        );
    }
}
