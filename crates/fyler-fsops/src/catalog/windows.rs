use std::collections::HashMap;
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
