use std::collections::{HashMap, VecDeque};
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use fyler_core::search::SearchCandidate;
use fyler_core::tree::EntryKind;
use fyler_core::undo::FileIdentity;
use windows::Win32::Foundation::HANDLE;

const BUFFER_WORDS: usize = crate::directory_page::BUFFER_WORDS;
// Opening one metadata handle is cheaper than scanning a directory for one or two names.
const SMALL_GROUP_LIMIT: usize = 2;

pub(super) fn walk(
    root: &Path,
    cancel: &AtomicBool,
    mut emit: impl FnMut(SearchCandidate) -> std::io::Result<()>,
) -> std::io::Result<usize> {
    use windows::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT,
    };

    let root_handle =
        super::open_picker_metadata(root, true).ok_or_else(std::io::Error::last_os_error)?;
    let root_metadata = root_handle.metadata()?;
    if !root_metadata.is_dir() || crate::scan::is_link_or_reparse(&root_metadata) {
        return Err(std::io::Error::other(
            "catalog root is not a real directory",
        ));
    }
    let root_identity =
        crate::identity::capture_handle_identity(HANDLE(root_handle.as_raw_handle()))
            .map_err(std::io::Error::other)?;
    let mut scan = crate::directory_page::ScanLease::begin(root, root_identity.volume);
    let mut pending = VecDeque::from([(
        root.to_path_buf(),
        String::new(),
        false,
        root_identity.file,
        Some(root_handle),
    )]);
    let mut buffer = vec![0u64; BUFFER_WORDS];
    let mut skipped_directories = 0;

    while let Some((path, relative, parent_hidden, expected_id, existing_handle)) =
        pending.pop_front()
    {
        if cancel.load(Ordering::Relaxed) {
            return Err(std::io::Error::from(std::io::ErrorKind::Interrupted));
        }
        let handle = match existing_handle {
            Some(handle) => handle,
            None => match super::open_picker_metadata(&path, true) {
                Some(handle) => handle,
                None => {
                    skipped_directories += 1;
                    continue;
                }
            },
        };
        let metadata = if relative.is_empty() {
            root_metadata.clone()
        } else {
            handle.metadata()?
        };
        if !relative.is_empty() {
            let identity = crate::identity::capture_handle_identity(HANDLE(handle.as_raw_handle()))
                .map_err(std::io::Error::other)?;
            if !metadata.is_dir()
                || crate::scan::is_link_or_reparse(&metadata)
                || identity.volume != root_identity.volume
                || identity.file != expected_id
            {
                skipped_directories += 1;
                continue;
            }
        }

        let result = scan.read_pages(
            &path,
            expected_id,
            metadata.modified().ok(),
            &handle,
            &mut buffer,
            |event| match event {
                crate::directory_page::PageEvent::End => Ok(true),
                crate::directory_page::PageEvent::Entry(name, record) => {
                    if cancel.load(Ordering::Relaxed) {
                        return Ok(false);
                    }
                    let Ok(name) = String::from_utf16(name) else {
                        return Ok(true);
                    };
                    let child_relative = if relative.is_empty() {
                        name
                    } else {
                        format!("{relative}/{name}")
                    };
                    let metadata = crate::directory_page::file_meta(record);
                    let directory = record.FileAttributes & FILE_ATTRIBUTE_DIRECTORY.0 != 0;
                    let reparse = record.FileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0;
                    let kind = if reparse {
                        EntryKind::Symlink
                    } else if directory {
                        EntryKind::Dir
                    } else {
                        EntryKind::File
                    };
                    let hidden = parent_hidden || metadata.hidden;
                    let file = u128::from_le_bytes(record.FileId.Identifier);
                    if directory && !reparse && !metadata.is_placeholder {
                        pending.push_back((
                            crate::long_path::to_fs(&root.join(&child_relative)),
                            child_relative.clone(),
                            hidden,
                            file,
                            None,
                        ));
                    }
                    let mut candidate = SearchCandidate::new(child_relative, kind, hidden);
                    candidate.identity = Some(FileIdentity {
                        volume: root_identity.volume,
                        file,
                    });
                    let mut meta = metadata;
                    if kind == EntryKind::Dir {
                        meta.size = None;
                    }
                    candidate.meta = Some(meta);
                    emit(candidate)?;
                    Ok(true)
                }
            },
        );
        if let Err(error) = result {
            if !relative.is_empty() {
                skipped_directories += 1;
                continue;
            }
            return Err(error);
        }
        if cancel.load(Ordering::Relaxed) {
            return Err(std::io::Error::from(std::io::ErrorKind::Interrupted));
        }
    }
    Ok(skipped_directories)
}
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

    let mut buffer = vec![0u64; BUFFER_WORDS];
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
        let Ok(found) = enumerate_identities(&handle, &wanted, &mut buffer, cancel) else {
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
    handle: &std::fs::File,
    wanted: &HashMap<Vec<u16>, usize>,
    buffer: &mut [u64],
    cancel: &AtomicBool,
) -> std::io::Result<HashMap<usize, u128>> {
    let mut found = HashMap::with_capacity(wanted.len());
    let mut restart = true;

    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err(std::io::Error::from(std::io::ErrorKind::Interrupted));
        }
        let page_end =
            crate::directory_page::read_page(handle, restart, buffer, |name, record| {
                if cancel.load(Ordering::Relaxed) {
                    return Ok(false);
                }
                if let Some(&index) = wanted.get(name) {
                    found.insert(index, u128::from_le_bytes(record.FileId.Identifier));
                    if found.len() == wanted.len() {
                        return Ok(false);
                    }
                }
                Ok(true)
            })?;
        if cancel.load(Ordering::Relaxed) {
            return Err(std::io::Error::from(std::io::ErrorKind::Interrupted));
        }
        if found.len() == wanted.len() || !page_end {
            return Ok(found);
        }
        restart = false;
    }
}
