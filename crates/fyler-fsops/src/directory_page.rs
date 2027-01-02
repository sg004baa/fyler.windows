use std::path::Path;

use anyhow::{Context, Result};

/// Whether `root` is on a directly mounted fixed NTFS volume.
pub(crate) fn fixed_ntfs(root: &Path) -> Result<bool> {
    use std::os::windows::ffi::OsStrExt;
    use windows::Win32::Storage::FileSystem::{GetDriveTypeW, GetVolumeInformationW};
    use windows::core::PCWSTR;

    let root = crate::long_path::from_fs(root);
    let drive = root
        .ancestors()
        .last()
        .context("Index root has no drive root")?;
    let wide = drive
        .as_os_str()
        .encode_wide()
        .chain([0])
        .collect::<Vec<_>>();
    if unsafe { GetDriveTypeW(PCWSTR(wide.as_ptr())) } != 3 {
        return Ok(false);
    }
    let mut filesystem = [0u16; 32];
    unsafe {
        GetVolumeInformationW(
            PCWSTR(wide.as_ptr()),
            None,
            None,
            None,
            None,
            Some(&mut filesystem),
        )
    }
    .context("Unable to query index volume filesystem")?;
    Ok(filesystem
        .iter()
        .copied()
        .take_while(|&unit| unit != 0)
        .eq("NTFS".encode_utf16()))
}

use std::mem::{align_of, offset_of, size_of};
use std::os::windows::io::AsRawHandle;

use fyler_core::fileinfo::EntryMeta;
use windows_sys::Win32::Foundation::{ERROR_NO_MORE_FILES, GetLastError};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_OFFLINE, FILE_ATTRIBUTE_READONLY, FILE_ATTRIBUTE_SYSTEM,
    FILE_ID_EXTD_DIR_INFO, FileIdExtdDirectoryInfo, FileIdExtdDirectoryRestartInfo,
    GetFileInformationByHandleEx,
};

pub(crate) const BUFFER_WORDS: usize = 64 * 1024 / size_of::<u64>();

/// Reads and visits one page of extended directory entries.
///
/// Returns `true` after visiting the whole page, and `false` when the visitor
/// stops or the directory has no more pages.
pub(crate) fn read_page(
    handle: &std::fs::File,
    restart: bool,
    buffer: &mut [u64],
    mut visit: impl FnMut(&[u16], &FILE_ID_EXTD_DIR_INFO) -> std::io::Result<bool>,
) -> std::io::Result<bool> {
    let bytes = std::mem::size_of_val(buffer);
    // SAFETY: handle is a live borrowed File and buffer is writable for `bytes`.
    let succeeded = unsafe {
        GetFileInformationByHandleEx(
            handle.as_raw_handle() as _,
            if restart {
                FileIdExtdDirectoryRestartInfo
            } else {
                FileIdExtdDirectoryInfo
            },
            buffer.as_mut_ptr().cast(),
            u32::try_from(bytes).expect("directory buffer fits in u32"),
        )
    };
    if succeeded == 0 {
        // SAFETY: GetLastError has no preconditions.
        let error = unsafe { GetLastError() };
        if error == ERROR_NO_MORE_FILES {
            return Ok(false);
        }
        return Err(std::io::Error::from_raw_os_error(error as i32));
    }

    visit_records(buffer, |name, record| {
        if name == [b'.' as u16] || name == [b'.' as u16, b'.' as u16] {
            return Ok(true);
        }
        visit(name, record)
    })
}

fn visit_records(
    buffer: &[u64],
    mut visit: impl FnMut(&[u16], &FILE_ID_EXTD_DIR_INFO) -> std::io::Result<bool>,
) -> std::io::Result<bool> {
    let bytes = std::mem::size_of_val(buffer);
    let base = buffer.as_ptr().cast::<u8>();
    let mut offset = 0usize;

    loop {
        let header_end = offset
            .checked_add(size_of::<FILE_ID_EXTD_DIR_INFO>())
            .filter(|end| *end <= bytes)
            .ok_or_else(invalid_data)?;
        // SAFETY: the fixed header is within the initialized buffer; read_unaligned
        // does not require the entry address to satisfy the struct alignment.
        let entry = unsafe {
            base.add(offset)
                .cast::<FILE_ID_EXTD_DIR_INFO>()
                .read_unaligned()
        };
        let name_length = entry.FileNameLength as usize;
        let name_start = offset
            .checked_add(offset_of!(FILE_ID_EXTD_DIR_INFO, FileName))
            .ok_or_else(invalid_data)?;
        let name_end = name_start
            .checked_add(name_length)
            .ok_or_else(invalid_data)?;

        let next = entry.NextEntryOffset as usize;
        let record_end = if next == 0 {
            bytes
        } else {
            let end = offset.checked_add(next).ok_or_else(invalid_data)?;
            if next < size_of::<FILE_ID_EXTD_DIR_INFO>()
                || !next.is_multiple_of(align_of::<FILE_ID_EXTD_DIR_INFO>())
                || end > bytes
            {
                return Err(invalid_data());
            }
            end
        };
        if name_length == 0
            || !name_length.is_multiple_of(size_of::<u16>())
            || !name_start.is_multiple_of(align_of::<u16>())
            || name_end > record_end
            || header_end > record_end
        {
            return Err(invalid_data());
        }

        // SAFETY: name_start is u16-aligned and name_end is within this initialized record.
        let name = unsafe {
            std::slice::from_raw_parts(
                base.add(name_start).cast::<u16>(),
                name_length / size_of::<u16>(),
            )
        };
        if !visit(name, &entry)? {
            return Ok(false);
        }
        if next == 0 {
            return Ok(true);
        }
        offset = record_end;
    }
}

fn invalid_data() -> std::io::Error {
    std::io::Error::from(std::io::ErrorKind::InvalidData)
}

pub(crate) fn file_meta(record: &FILE_ID_EXTD_DIR_INFO) -> EntryMeta {
    const WINDOWS_EPOCH_TICKS: u64 = 116_444_736_000_000_000;
    let file_time = |ticks: i64| {
        let ticks = u64::try_from(ticks).ok()?;
        let distance = ticks.abs_diff(WINDOWS_EPOCH_TICKS);
        let duration =
            std::time::Duration::new(distance / 10_000_000, (distance % 10_000_000) as u32 * 100);
        if ticks >= WINDOWS_EPOCH_TICKS {
            std::time::UNIX_EPOCH.checked_add(duration)
        } else {
            std::time::UNIX_EPOCH.checked_sub(duration)
        }
    };
    let attributes = record.FileAttributes;
    EntryMeta {
        created: file_time(record.CreationTime),
        accessed: file_time(record.LastAccessTime),
        hidden: record.FileName[0] == u16::from(b'.') || attributes & FILE_ATTRIBUTE_HIDDEN != 0,
        readonly: attributes & FILE_ATTRIBUTE_READONLY != 0,
        system: Some(attributes & FILE_ATTRIBUTE_SYSTEM != 0),
        size: Some(record.EndOfFile as u64),
        modified: file_time(record.LastWriteTime),
        is_placeholder: attributes
            & (FILE_ATTRIBUTE_OFFLINE
                | crate::onedrive::FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS
                | crate::onedrive::FILE_ATTRIBUTE_RECALL_ON_OPEN)
            != 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(name_length: u32, next: u32) -> Vec<u64> {
        let mut buffer = vec![0u64; BUFFER_WORDS];
        let base = buffer.as_mut_ptr().cast::<u8>();
        // SAFETY: both writes target fields inside the allocated test buffer.
        unsafe {
            base.cast::<u32>()
                .add(offset_of!(FILE_ID_EXTD_DIR_INFO, NextEntryOffset) / size_of::<u32>())
                .write_unaligned(next);
            base.add(offset_of!(FILE_ID_EXTD_DIR_INFO, FileNameLength))
                .cast::<u32>()
                .write_unaligned(name_length);
        }
        buffer
    }

    #[test]
    fn rejects_misaligned_or_short_next_offsets() {
        for next in [1, (size_of::<FILE_ID_EXTD_DIR_INFO>() - 1) as u32] {
            let buffer = record(2, next);
            assert_eq!(
                visit_records(&buffer, |_, _| Ok(true)).unwrap_err().kind(),
                std::io::ErrorKind::InvalidData
            );
        }
    }

    #[test]
    fn rejects_name_overlapping_next_record() {
        let next = size_of::<FILE_ID_EXTD_DIR_INFO>();
        let name_start = offset_of!(FILE_ID_EXTD_DIR_INFO, FileName);
        let buffer = record((next - name_start + 2) as u32, next as u32);
        assert_eq!(
            visit_records(&buffer, |_, _| Ok(true)).unwrap_err().kind(),
            std::io::ErrorKind::InvalidData
        );
    }

    #[test]
    fn rejects_odd_name_lengths_and_truncated_headers() {
        let odd = record(1, 0);
        assert_eq!(
            visit_records(&odd, |_, _| Ok(true)).unwrap_err().kind(),
            std::io::ErrorKind::InvalidData
        );

        let truncated = vec![0u64; (size_of::<FILE_ID_EXTD_DIR_INFO>() - 1) / size_of::<u64>()];
        assert_eq!(
            visit_records(&truncated, |_, _| Ok(true))
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::InvalidData
        );
    }
}
