use std::collections::VecDeque;
use std::fs::File;
use std::io;
use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use fyler_core::tree::EntryKind;

use windows::Win32::{
    Foundation::HANDLE,
    Storage::FileSystem::{
        FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS,
        FILE_FLAG_OPEN_NO_RECALL, FILE_FLAG_OPEN_REPARSE_POINT, FILE_LIST_DIRECTORY,
        FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, GetDriveTypeW,
        GetVolumeInformationW,
    },
};
use windows::core::PCWSTR;

use crate::index_io::{Entry, Exclusions, IndexRoot, ScanSummary};

const PAGE_WORDS: usize = crate::directory_page::BUFFER_WORDS;
const MAX_DEPTH: usize = 128;

struct Directory {
    relative: String,
    path: PathBuf,
    id: u128,
}

struct Checked {
    entry: Entry,
    directory: Option<Directory>,
    depth_limited: bool,
}

/// Bulk enumeration is only appropriate for a directly mounted fixed NTFS volume.
pub(super) fn supported(root: &IndexRoot) -> Result<bool> {
    let drive = root
        .path
        .ancestors()
        .last()
        .context("Index root has no drive root")?;
    let drive_wide = wide_z(drive);
    if unsafe { GetDriveTypeW(PCWSTR(drive_wide.as_ptr())) } != 3 {
        return Ok(false);
    }
    let mut fs_name = [0u16; 32];
    unsafe {
        GetVolumeInformationW(
            PCWSTR(drive_wide.as_ptr()),
            None,
            None,
            None,
            None,
            Some(&mut fs_name),
        )
    }
    .context("Unable to query index volume filesystem")?;
    Ok(fs_name
        .iter()
        .copied()
        .take_while(|&c| c != 0)
        .eq("NTFS".encode_utf16()))
}

pub(super) fn walk(
    root: &IndexRoot,
    excluded: &Exclusions,
    mut still_current: impl FnMut() -> bool,
    mut emit: impl FnMut(Entry) -> Result<()>,
) -> Result<ScanSummary> {
    let mut summary = ScanSummary::default();
    let mut queue = VecDeque::from([Directory {
        relative: String::new(),
        path: crate::long_path::to_fs(&root.path),
        id: root.identity.file,
    }]);
    let mut buffer = vec![0u64; PAGE_WORDS];

    while let Some(directory) = queue.pop_front() {
        if !still_current() {
            anyhow::bail!("Index walk interrupted");
        }
        let handle = match open_directory(&directory.path) {
            Ok(handle) => handle,
            Err(error) if directory.relative.is_empty() => return Err(error.into()),
            Err(_) => {
                summary.inaccessible += 1;
                continue;
            }
        };
        validate_directory(root, &directory, &handle)?;
        let mut restart = true;
        let mut checked = Vec::new();
        loop {
            if !still_current() {
                anyhow::bail!("Index walk interrupted");
            }
            let Some(parent) = crate::catalog::IndexParent::open(&root.path, &directory.relative)
            else {
                ensure!(
                    !directory.relative.is_empty(),
                    "Unable to validate index root"
                );
                summary.inaccessible += 1;
                break;
            };
            ensure!(
                parent.matches_directory(root.identity.volume, directory.id),
                "Index traversal parent changed during enumeration"
            );

            let more = crate::directory_page::read_page(
                &handle,
                restart,
                &mut buffer,
                |component, record| {
                    let Ok(name) = String::from_utf16(component) else {
                        summary.inaccessible += 1;
                        return Ok(true);
                    };
                    let attributes = record.FileAttributes;
                    if directory.relative.is_empty()
                        && super::permanent_system_attributes(root, &name, attributes)
                    {
                        return Ok(true);
                    }
                    let path = directory.path.join(&name);
                    let relative = if directory.relative.is_empty() {
                        name
                    } else {
                        format!("{}/{name}", directory.relative)
                    };
                    if !crate::index_io::safe_relative(&relative) {
                        summary.inaccessible += 1;
                        return Ok(true);
                    }
                    if excluded.excludes(&root.path, &path) {
                        return Ok(true);
                    }
                    if let Some(item) = verify_item(root, &parent, path, relative, record)? {
                        checked.push(item);
                    } else {
                        summary.inaccessible += 1;
                    }
                    Ok(true)
                },
            )?;
            restart = false;
            drop(parent);
            for verified in checked.drain(..) {
                if let Some(directory) = verified.directory
                    && !excluded.is_pruned(root, &directory.path)
                {
                    queue.push_back(directory);
                }
                if verified.depth_limited {
                    summary.inaccessible += 1;
                }
                if !still_current() {
                    anyhow::bail!("Index walk interrupted");
                }
                emit(verified.entry)?;
                summary.observed += 1;
            }
            if !more {
                break;
            }
        }
    }
    ensure!(
        still_current() && root.current(),
        "Index volume changed while enumerating"
    );
    Ok(summary)
}

fn verify_item(
    root: &IndexRoot,
    parent: &crate::catalog::IndexParent,
    path: PathBuf,
    relative: String,
    record: &windows_sys::Win32::Storage::FileSystem::FILE_ID_EXTD_DIR_INFO,
) -> io::Result<Option<Checked>> {
    let attributes = record.FileAttributes;
    let id = u128::from_le_bytes(record.FileId.Identifier);
    let reparse = attributes & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0;
    let placeholder = attributes
        & (crate::onedrive::FILE_ATTRIBUTE_OFFLINE
            | crate::onedrive::FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS
            | crate::onedrive::FILE_ATTRIBUTE_RECALL_ON_OPEN)
        != 0;
    let kind = if reparse && !placeholder {
        EntryKind::Symlink
    } else if attributes & FILE_ATTRIBUTE_DIRECTORY.0 != 0 {
        EntryKind::Dir
    } else {
        EntryKind::File
    };
    let (identity, meta) = if kind == EntryKind::Symlink || placeholder {
        let Some(entry) = crate::index_io::current_entry(root, &relative, kind) else {
            return Ok(None);
        };
        entry
    } else if kind == EntryKind::Dir {
        let Some(entry) = parent.child(&path, kind) else {
            return Ok(None);
        };
        entry
    } else {
        (
            fyler_core::undo::FileIdentity {
                volume: root.identity.volume,
                file: id,
            },
            crate::directory_page::file_meta(record),
        )
    };
    if identity.volume != root.identity.volume || identity.file != id {
        return Err(io::Error::other(
            "Index traversal entry changed during enumeration",
        ));
    }
    let depth_limited =
        kind == EntryKind::Dir && !placeholder && relative.split('/').count() >= MAX_DEPTH;
    let descend = kind == EntryKind::Dir && !placeholder && !meta.is_placeholder && !depth_limited;
    let directory = descend.then(|| Directory {
        relative: relative.clone(),
        path,
        id: identity.file,
    });
    Ok(Some(Checked {
        directory,
        depth_limited,
        entry: Entry {
            relative,
            kind,
            identity,
            meta,
        },
    }))
}

fn validate_directory(root: &IndexRoot, directory: &Directory, handle: &File) -> Result<()> {
    let metadata = handle.metadata()?;
    ensure!(
        metadata.is_dir(),
        "Index traversal target is not a directory"
    );
    ensure!(
        !crate::scan::is_link_or_reparse(&metadata) && !crate::scan::is_placeholder(&metadata),
        "Index traversal target became a reparse point"
    );
    let identity = crate::identity::capture_handle_identity(HANDLE(handle.as_raw_handle()))?;
    ensure!(
        identity.volume == root.identity.volume,
        "Index directory crossed volumes"
    );
    ensure!(
        identity.file == directory.id,
        "Index directory identity changed"
    );
    Ok(())
}

fn open_directory(path: &Path) -> io::Result<File> {
    File::options()
        .access_mode((FILE_LIST_DIRECTORY | FILE_READ_ATTRIBUTES).0)
        .share_mode((FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE).0)
        .custom_flags(
            (FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_NO_RECALL | FILE_FLAG_OPEN_REPARSE_POINT)
                .0,
        )
        .open(crate::long_path::to_fs(path))
}

fn wide_z(path: &Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    path.as_os_str().encode_wide().chain([0]).collect()
}
