use std::collections::HashMap;
use std::mem::{align_of, offset_of, size_of};
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use fyler_core::search::SearchCandidate;
use fyler_core::tree::EntryKind;
use fyler_core::undo::FileIdentity;
use windows::Win32::Foundation::HANDLE;
use windows_sys::Win32::Foundation::{ERROR_NO_MORE_FILES, GetLastError};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_ID_EXTD_DIR_INFO, FileIdExtdDirectoryInfo, FileIdExtdDirectoryRestartInfo,
    GetFileInformationByHandleEx,
};

const BUFFER_BYTES: usize = 64 * 1024;
// Opening one metadata handle is cheaper than scanning a directory for one or two names.
const SMALL_GROUP_LIMIT: usize = 2;

pub(super) fn populate_identities(
    root: &Path,
    candidates: &mut [SearchCandidate],
    cancel: &AtomicBool,
) {
    let mut by_parent: HashMap<String, Vec<usize>> = HashMap::new();
    for (index, candidate) in candidates.iter_mut().enumerate() {
        candidate.identity = None;
        let parent = candidate
            .display
            .rsplit_once('/')
            .map_or("", |(parent, _)| parent)
            .to_owned();
        by_parent.entry(parent).or_default().push(index);
    }

    let mut buffer = vec![0u64; BUFFER_BYTES / size_of::<u64>()];
    for (parent, indices) in by_parent {
        if cancel.load(Ordering::Relaxed) {
            return;
        }
        if indices.len() <= SMALL_GROUP_LIMIT {
            for index in indices {
                if cancel.load(Ordering::Relaxed) {
                    return;
                }
                let (path, is_directory) = {
                    let candidate = &candidates[index];
                    (
                        join_relative(root, &candidate.display),
                        candidate.kind == EntryKind::Dir,
                    )
                };
                let identity =
                    super::open_picker_metadata(&path, is_directory).and_then(|handle| {
                        crate::identity::capture_handle_identity(HANDLE(handle.as_raw_handle()))
                            .ok()
                    });
                candidates[index].identity = identity;
            }
            continue;
        }

        let directory = join_relative(root, &parent);
        let Some(handle) = super::open_picker_metadata(&directory, true) else {
            continue;
        };
        let Ok(directory_identity) =
            crate::identity::capture_handle_identity(HANDLE(handle.as_raw_handle()))
        else {
            continue;
        };

        let mut wanted = HashMap::with_capacity(indices.len());
        for &index in &indices {
            let leaf = candidates[index]
                .display
                .rsplit_once('/')
                .map_or(candidates[index].display.as_ref(), |(_, leaf)| leaf);
            wanted.insert(leaf.encode_utf16().collect::<Vec<_>>(), index);
        }

        // Unsupported filesystems and failed reads leave identities absent; never retry per-file.
        let Ok(found) = enumerate_identities(handle.as_raw_handle(), &wanted, &mut buffer, cancel)
        else {
            continue;
        };
        for (index, file) in found {
            candidates[index].identity = Some(FileIdentity {
                volume: directory_identity.volume,
                file,
            });
        }
    }
}

fn join_relative(root: &Path, relative: &str) -> PathBuf {
    let mut path = root.to_path_buf();
    for component in relative
        .split('/')
        .filter(|component| !component.is_empty())
    {
        path.push(component);
    }
    path
}

fn enumerate_identities(
    handle: std::os::windows::io::RawHandle,
    wanted: &HashMap<Vec<u16>, usize>,
    buffer: &mut [u64],
    cancel: &AtomicBool,
) -> std::io::Result<HashMap<usize, u128>> {
    let bytes = std::mem::size_of_val(buffer);
    let mut found = HashMap::with_capacity(wanted.len());
    let mut restart = true;

    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err(std::io::Error::from(std::io::ErrorKind::Interrupted));
        }
        let info_class = if restart {
            FileIdExtdDirectoryRestartInfo
        } else {
            FileIdExtdDirectoryInfo
        };
        let succeeded = unsafe {
            GetFileInformationByHandleEx(
                handle as _,
                info_class,
                buffer.as_mut_ptr().cast(),
                u32::try_from(bytes).expect("64 KiB buffer fits in u32"),
            )
        };
        if succeeded == 0 {
            let error = unsafe { GetLastError() };
            if error == ERROR_NO_MORE_FILES {
                return Ok(found);
            }
            return Err(std::io::Error::from_raw_os_error(error as i32));
        }
        restart = false;

        let mut offset = 0usize;
        loop {
            if cancel.load(Ordering::Relaxed) {
                return Err(std::io::Error::from(std::io::ErrorKind::Interrupted));
            }
            if offset + size_of::<FILE_ID_EXTD_DIR_INFO>() > bytes {
                return Err(std::io::Error::from(std::io::ErrorKind::InvalidData));
            }
            let base = buffer.as_ptr().cast::<u8>();
            let entry = unsafe {
                base.add(offset)
                    .cast::<FILE_ID_EXTD_DIR_INFO>()
                    .read_unaligned()
            };
            let name_length = entry.FileNameLength as usize;
            let name_offset = offset + offset_of!(FILE_ID_EXTD_DIR_INFO, FileName);
            if name_length == 0
                || !name_length.is_multiple_of(size_of::<u16>())
                || name_offset + name_length > bytes
            {
                return Err(std::io::Error::from(std::io::ErrorKind::InvalidData));
            }
            let name = unsafe {
                std::slice::from_raw_parts(
                    base.add(name_offset).cast::<u16>(),
                    name_length / size_of::<u16>(),
                )
            };
            if let Some(&index) = wanted.get(name) {
                found.insert(index, u128::from_le_bytes(entry.FileId.Identifier));
                if found.len() == wanted.len() {
                    return Ok(found);
                }
            }

            let next = entry.NextEntryOffset as usize;
            if next == 0 {
                break;
            }
            if next < size_of::<FILE_ID_EXTD_DIR_INFO>()
                || !next.is_multiple_of(align_of::<FILE_ID_EXTD_DIR_INFO>())
                || offset + next > bytes
            {
                return Err(std::io::Error::from(std::io::ErrorKind::InvalidData));
            }
            offset += next;
        }
    }
}
