use std::collections::VecDeque;
use std::fs::File;
use std::io;
use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
use std::path::{Path, PathBuf};

use crate::index_io::{Entry, Exclusions, IndexRoot, ScanSummary};
use anyhow::{Result, ensure};
use fyler_core::tree::EntryKind;

use windows::Win32::{
    Foundation::HANDLE,
    Storage::FileSystem::{
        FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS,
        FILE_FLAG_OPEN_NO_RECALL, FILE_FLAG_OPEN_REPARSE_POINT, FILE_LIST_DIRECTORY,
        FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    },
};

pub(super) fn walk(
    root: &IndexRoot,
    excluded: &Exclusions,
    still_current: impl FnMut() -> bool,
    emit: impl FnMut(Entry) -> Result<()>,
) -> Result<ScanSummary> {
    walk_from(
        root,
        excluded,
        String::new(),
        root.identity.file,
        true,
        still_current,
        emit,
    )
}

pub(super) fn walk_from(
    root: &IndexRoot,
    excluded: &Exclusions,
    relative: String,
    id: u128,
    recursive: bool,
    mut still_current: impl FnMut() -> bool,
    mut emit: impl FnMut(Entry) -> Result<()>,
) -> Result<ScanSummary> {
    let mut summary = ScanSummary::default();
    let path = if relative.is_empty() {
        crate::long_path::to_fs(&root.path)
    } else {
        crate::long_path::to_fs(&root.path.join(&relative))
    };
    let mut scan = crate::directory_page::ScanLease::begin(&path, root.identity.volume);
    let mut queue = VecDeque::from([Directory {
        relative,
        path,
        id,
        emit: false,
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
        let metadata = validate_directory(root, &directory, &handle)?;
        if directory.emit {
            let name = directory
                .path
                .file_name()
                .ok_or_else(|| io::Error::other("Unable to determine indexed directory name"))?;
            let entry = Entry {
                relative: directory.relative.clone(),
                kind: EntryKind::Dir,
                identity: fyler_core::undo::FileIdentity {
                    volume: root.identity.volume,
                    file: directory.id,
                },
                meta: crate::scan::meta_from_metadata(name, &metadata),
            };
            if !still_current() {
                anyhow::bail!("Index walk interrupted");
            }
            emit(entry)?;
            summary.observed += 1;
        }
        let mut parent = None;
        let mut checked = Vec::<Checked>::new();
        let mut emit_error = None;
        let page_result = scan.read_pages(
            &directory.path,
            directory.id,
            metadata.modified().ok(),
            &handle,
            &mut buffer,
            |event| match event {
                crate::directory_page::PageEvent::End => {
                    parent = None;
                    for verified in checked.drain(..) {
                        if verified.depth_limited {
                            summary.inaccessible += 1;
                        }
                        if !still_current() {
                            return Err(io::Error::from(io::ErrorKind::Interrupted));
                        }
                        if let Err(error) = emit(verified.entry) {
                            emit_error = Some(error);
                            return Err(io::Error::other("Index entry emission failed"));
                        }
                        summary.observed += 1;
                    }
                    Ok(true)
                }
                crate::directory_page::PageEvent::Entry(component, record) => {
                    if parent.is_none() && !still_current() {
                        return Err(io::Error::from(io::ErrorKind::Interrupted));
                    }
                    if parent.is_none() {
                        parent = crate::catalog::IndexParent::open(&root.path, &directory.relative);
                        let Some(guard) = parent.as_ref() else {
                            if directory.relative.is_empty() {
                                return Err(io::Error::other("Unable to validate index root"));
                            }
                            summary.inaccessible += 1;
                            return Ok(false);
                        };
                        if !guard.matches_directory(root.identity.volume, directory.id) {
                            return Err(io::Error::other(
                                "Index traversal parent changed during enumeration",
                            ));
                        }
                    }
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
                    if excluded.excludes_child(&path) {
                        return Ok(true);
                    }
                    let defer_directory = recursive
                        && attributes & FILE_ATTRIBUTE_DIRECTORY.0 != 0
                        && attributes & FILE_ATTRIBUTE_REPARSE_POINT.0 == 0
                        && attributes
                            & (crate::onedrive::FILE_ATTRIBUTE_OFFLINE
                                | crate::onedrive::FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS
                                | crate::onedrive::FILE_ATTRIBUTE_RECALL_ON_OPEN)
                            == 0
                        && relative.split('/').count() < MAX_DEPTH
                        && !excluded.is_pruned(root, &path);
                    if defer_directory {
                        queue.push_back(Directory {
                            relative,
                            path,
                            id: u128::from_le_bytes(record.FileId.Identifier),
                            emit: true,
                        });
                    } else if let Some(item) =
                        verify_item(root, path, relative, record, parent.as_ref())?
                    {
                        checked.push(item);
                    } else {
                        summary.inaccessible += 1;
                    }
                    Ok(true)
                }
            },
        );
        if let Some(error) = emit_error {
            return Err(error);
        }
        page_result?;
    }
    ensure!(
        still_current() && root.current(),
        "Index volume changed while enumerating"
    );
    Ok(summary)
}

const PAGE_WORDS: usize = crate::directory_page::BUFFER_WORDS;
const MAX_DEPTH: usize = 128;

struct Directory {
    relative: String,
    path: PathBuf,
    id: u128,
    emit: bool,
}

struct Checked {
    entry: Entry,
    depth_limited: bool,
}

fn verify_item(
    root: &IndexRoot,
    path: PathBuf,
    relative: String,
    record: &windows_sys::Win32::Storage::FileSystem::FILE_ID_EXTD_DIR_INFO,
    parent: Option<&crate::catalog::IndexParent>,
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
        let Some((identity, meta)) = parent.and_then(|parent| parent.child(&path, kind)) else {
            return Ok(None);
        };
        (identity, meta)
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
    Ok(Some(Checked {
        depth_limited,
        entry: Entry {
            relative,
            kind,
            identity,
            meta,
        },
    }))
}

fn validate_directory(
    root: &IndexRoot,
    directory: &Directory,
    handle: &File,
) -> Result<std::fs::Metadata> {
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
    Ok(metadata)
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
