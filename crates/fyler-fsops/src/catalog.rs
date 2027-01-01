//! Fuzzy-finder search catalog over a directory tree.
//!
//! Windows uses the fixed-volume directory-page walker when the root is on
//! NTFS. Other roots use the parallel `ignore` walker. Neither follows
//! symlinks or reparse points.

use std::collections::HashMap;
use std::path::Path;
#[cfg(windows)]
use std::path::PathBuf;

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc;

use anyhow::Context;
use fyler_core::search::SearchCandidate;
use fyler_core::tree::EntryKind;
use fyler_core::undo::FileIdentity;
use ignore::{WalkBuilder, WalkState};

const BATCH_SIZE: usize = 4096;
#[cfg(windows)]
const MAX_THREADS: usize = 2;
#[cfg(not(windows))]
const MAX_THREADS: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CatalogProgress {
    pub indexed_count: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CatalogSummary {
    pub indexed_count: usize,
    pub skipped_directories: usize,
}

/// 変更通知の候補にも初回走査と同じ祖先の隠し属性を反映する。
pub fn candidate_for_path(root: &Path, path: &Path) -> anyhow::Result<Option<SearchCandidate>> {
    let relative = match path.strip_prefix(root) {
        Ok(relative) if !relative.as_os_str().is_empty() => relative,
        _ => return Ok(None),
    };
    let Some(display) = join_relative(relative) else {
        return Ok(None);
    };
    let Some(file_name) = path.file_name() else {
        return Ok(None);
    };
    let mut parent = root.to_path_buf();
    let mut parent_hidden = false;
    let mut components = relative.components().peekable();
    while let Some(component) = components.next() {
        if components.peek().is_none() {
            break;
        }
        parent.push(component.as_os_str());
        let parent_metadata = match std::fs::symlink_metadata(crate::long_path::to_fs(&parent)) {
            Ok(metadata) if metadata.is_dir() && !super::scan::is_link_or_reparse(&metadata) => {
                metadata
            }
            _ => return Ok(None),
        };
        parent_hidden |= super::scan::is_hidden(component.as_os_str(), &parent_metadata);
    }
    let metadata = match std::fs::symlink_metadata(crate::long_path::to_fs(path)) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let kind = super::scan::kind_from_metadata(&metadata);
    #[cfg(unix)]
    let identity = {
        use std::os::unix::fs::MetadataExt;
        FileIdentity {
            volume: metadata.dev(),
            file: u128::from(metadata.ino()),
        }
    };
    #[cfg(not(unix))]
    let Some(identity) = crate::identity::capture_identity(path).ok() else {
        return Ok(None);
    };
    let meta = super::scan::meta_from_metadata(file_name, &metadata);
    let mut candidate = SearchCandidate::new(display, kind, parent_hidden || meta.hidden);
    candidate.identity = Some(identity);
    candidate.meta = Some(meta);
    Ok(Some(candidate))
}

/// Filesystem errors are expected during concurrent edits and therefore fail closed.
pub fn current_candidate_identity(
    root: &Path,
    relative: &str,
    expected_kind: EntryKind,
    include_hidden: bool,
) -> Option<FileIdentity> {
    current_candidate(root, relative, expected_kind, include_hidden).map(|(id, _)| id)
}

/// Read attributes from the same handle or stat as the verified identity.
pub fn current_candidate(
    root: &Path,
    relative: &str,
    expected_kind: EntryKind,
    include_hidden: bool,
) -> Option<(FileIdentity, fyler_core::fileinfo::EntryMeta)> {
    if !root.is_absolute()
        || relative.is_empty()
        || relative.starts_with('/')
        || relative.split('/').any(|name| {
            name.is_empty()
                || matches!(name, "." | "..")
                || (cfg!(windows) && (name.contains('\\') || name.contains(':')))
        })
    {
        return None;
    }

    let mut names = relative.split('/');
    let leaf = names.next_back()?;
    let mut path = root.to_path_buf();
    let _root = open_candidate_directory(&path)?;
    #[cfg(windows)]
    let mut parents = Vec::new();
    for name in names {
        path.push(name);
        let directory = open_candidate_directory(&path)?;
        if !include_hidden
            && super::scan::is_hidden(std::ffi::OsStr::new(name), &directory.metadata)
        {
            return None;
        }
        #[cfg(windows)]
        parents.push(directory._handle);
    }

    path.push(leaf);
    #[cfg(windows)]
    let (metadata, identity) = {
        use std::os::windows::io::AsRawHandle;
        let file = open_picker_metadata(&path, false)?;
        let metadata = file.metadata().ok()?;
        let identity = crate::identity::capture_handle_identity(
            windows::Win32::Foundation::HANDLE(file.as_raw_handle()),
        )
        .ok()?;
        (metadata, identity)
    };
    #[cfg(unix)]
    let (metadata, identity) = {
        use std::os::unix::fs::MetadataExt;
        let metadata = std::fs::symlink_metadata(crate::long_path::to_fs(&path)).ok()?;
        let identity = FileIdentity {
            volume: metadata.dev(),
            file: u128::from(metadata.ino()),
        };
        (metadata, identity)
    };
    #[cfg(not(any(unix, windows)))]
    let (metadata, identity) = {
        let metadata = std::fs::symlink_metadata(crate::long_path::to_fs(&path)).ok()?;
        let identity = crate::identity::capture_identity(&path).ok()?;
        (metadata, identity)
    };

    (super::scan::kind_from_metadata(&metadata) == expected_kind
        && (include_hidden || !super::scan::is_hidden(std::ffi::OsStr::new(leaf), &metadata)))
    .then(|| {
        (
            identity,
            super::scan::meta_from_metadata(std::ffi::OsStr::new(leaf), &metadata),
        )
    })
}

/// Identify the same directory handle that granted list access, before consulting
/// cached names. A reused drive letter alone is never evidence of a matching root.
pub fn current_root_identity(path: &Path) -> Option<FileIdentity> {
    let dir = open_candidate_directory(path)?;
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        crate::identity::capture_handle_identity(windows::Win32::Foundation::HANDLE(
            dir._handle.as_raw_handle(),
        ))
        .ok()
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Some(FileIdentity {
            volume: dir.metadata.dev(),
            file: dir.metadata.ino().into(),
        })
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = dir;
        crate::identity::capture_identity(path).ok()
    }
}

/// Holds validated directory handles for one index batch.
#[cfg(windows)]
pub(crate) struct IndexParent {
    directory: PathBuf,
    ancestors: Vec<std::fs::File>,
}

#[cfg(windows)]
impl IndexParent {
    pub(crate) fn open(root: &Path, relative_directory: &str) -> Option<Self> {
        if !root.is_absolute()
            || relative_directory.starts_with('/')
            || (!relative_directory.is_empty()
                && !crate::index_io::safe_relative(relative_directory))
        {
            return None;
        }
        let mut directory = root.to_path_buf();
        let mut ancestors = Vec::with_capacity(relative_directory.split('/').count() + 1);
        let root_directory = open_candidate_directory(&directory)?;
        ancestors.push(root_directory._handle);
        for component in relative_directory
            .split('/')
            .filter(|part| !part.is_empty())
        {
            directory.push(component);
            let parent = open_candidate_directory(&directory)?;
            ancestors.push(parent._handle);
        }
        Some(Self {
            directory: crate::long_path::to_fs(&directory),
            ancestors,
        })
    }

    pub(crate) fn matches_directory(&self, volume: u64, file: u128) -> bool {
        use std::os::windows::io::AsRawHandle;

        let Some(directory) = self.ancestors.last() else {
            return false;
        };
        crate::identity::capture_handle_identity(windows::Win32::Foundation::HANDLE(
            directory.as_raw_handle(),
        ))
        .is_ok_and(|identity| identity.volume == volume && identity.file == file)
    }

    pub(crate) fn child(
        &self,
        path: &Path,
        kind: EntryKind,
    ) -> Option<(FileIdentity, fyler_core::fileinfo::EntryMeta)> {
        use std::os::windows::io::AsRawHandle;

        let directory = match kind {
            EntryKind::File => false,
            EntryKind::Dir => true,
            EntryKind::Symlink => return None,
        };
        let parent = path.parent()?;
        if !parent.is_absolute()
            || (parent != self.directory && crate::long_path::to_fs(parent) != self.directory)
            || path.file_name().is_none()
        {
            return None;
        }
        let child = open_picker_metadata(path, directory)?;
        let metadata = child.metadata().ok()?;
        if super::scan::kind_from_metadata(&metadata) != kind {
            return None;
        }
        let entry_meta = super::scan::meta_from_metadata(path.file_name()?, &metadata);
        if entry_meta.is_placeholder {
            return None;
        }
        let identity = crate::identity::capture_handle_identity(
            windows::Win32::Foundation::HANDLE(child.as_raw_handle()),
        )
        .ok()?;
        Some((identity, entry_meta))
    }
}

struct CandidateDirectory {
    metadata: std::fs::Metadata,
    #[cfg(windows)]
    _handle: std::fs::File,
}

#[cfg(windows)]
fn open_candidate_directory(path: &Path) -> Option<CandidateDirectory> {
    let handle = open_picker_metadata(path, true)?;
    let metadata = handle.metadata().ok()?;
    (metadata.is_dir() && !super::scan::is_link_or_reparse(&metadata)).then_some(
        CandidateDirectory {
            metadata,
            _handle: handle,
        },
    )
}

#[cfg(not(windows))]
fn open_candidate_directory(path: &Path) -> Option<CandidateDirectory> {
    let metadata = std::fs::symlink_metadata(crate::long_path::to_fs(path)).ok()?;
    (metadata.is_dir() && !super::scan::is_link_or_reparse(&metadata)).then_some(())?;
    std::fs::read_dir(crate::long_path::to_fs(path)).ok()?;
    Some(CandidateDirectory { metadata })
}

#[cfg(windows)]
fn open_picker_metadata(path: &Path, directory: bool) -> Option<std::fs::File> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_LIST_DIRECTORY,
        FILE_READ_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE,
    };
    let access = if directory {
        FILE_LIST_DIRECTORY | FILE_READ_ATTRIBUTES
    } else {
        FILE_READ_ATTRIBUTES
    };
    std::fs::OpenOptions::new()
        .access_mode(access.0)
        .share_mode((FILE_SHARE_READ | FILE_SHARE_WRITE).0)
        .custom_flags((FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT).0)
        .open(crate::long_path::to_fs(path))
        .ok()
}

/// Enumerate `root` and deliver candidates in batches.
///
/// Cancellation returns `Ok(None)`. On Windows NTFS, the directory-page walk
/// runs on the calling thread and publishes each full batch immediately.
pub fn build_catalog(
    root: &Path,
    cancel: &AtomicBool,
    mut on_batch: impl FnMut(Vec<SearchCandidate>),
    mut on_progress: impl FnMut(CatalogProgress),
) -> anyhow::Result<Option<CatalogSummary>> {
    let fs_root = crate::long_path::to_fs(root);
    // rootの列挙失敗はfatal(従来契約)。子dirの失敗はskipped扱いで継続する。
    std::fs::read_dir(&fs_root)
        .with_context(|| format!("failed to enumerate catalog root: {}", root.display()))?;

    #[cfg(windows)]
    if crate::directory_page::fixed_ntfs(root)? {
        let mut batch = Vec::with_capacity(BATCH_SIZE);
        let mut indexed_count = 0usize;
        let skipped_directories = match windows_ids::walk(&fs_root, cancel, |candidate| {
            batch.push(candidate);
            if batch.len() == BATCH_SIZE {
                indexed_count += batch.len();
                on_batch(std::mem::replace(
                    &mut batch,
                    Vec::with_capacity(BATCH_SIZE),
                ));
                on_progress(CatalogProgress { indexed_count });
            }
            Ok(())
        }) {
            Ok(skipped) => skipped,
            Err(error)
                if error.kind() == std::io::ErrorKind::Interrupted
                    && cancel.load(Ordering::Relaxed) =>
            {
                return Ok(None);
            }
            Err(error) => return Err(error.into()),
        };
        if cancel.load(Ordering::Relaxed) {
            return Ok(None);
        }
        if !batch.is_empty() {
            indexed_count += batch.len();
            on_batch(batch);
            on_progress(CatalogProgress { indexed_count });
        }
        return Ok(Some(CatalogSummary {
            indexed_count,
            skipped_directories,
        }));
    }

    let hidden_by_dir: Mutex<HashMap<String, bool>> = Mutex::new(HashMap::new());
    let skipped_directories = AtomicUsize::new(0);
    let (batch_tx, batch_rx) = mpsc::channel::<Vec<SearchCandidate>>();

    let threads = std::thread::available_parallelism()
        .map(|value| value.get())
        .unwrap_or(1)
        .clamp(1, MAX_THREADS);

    let mut indexed_count = 0usize;

    std::thread::scope(|scope| {
        let fs_root = &fs_root;
        let hidden_by_dir = &hidden_by_dir;
        let skipped_directories = &skipped_directories;
        scope.spawn(move || {
            let walker = WalkBuilder::new(fs_root)
                .standard_filters(false)
                .hidden(false)
                .parents(false)
                .ignore(false)
                .git_ignore(false)
                .git_global(false)
                .git_exclude(false)
                .require_git(false)
                .follow_links(false)
                .threads(threads)
                .build_parallel();
            walker.run(|| {
                let mut collector = BatchCollector::new(batch_tx.clone(), fs_root, cancel);

                Box::new(move |result| {
                    if cancel.load(Ordering::Relaxed) {
                        return WalkState::Quit;
                    }
                    let entry = match result {
                        Ok(entry) => entry,
                        Err(_) => {
                            skipped_directories.fetch_add(1, Ordering::Relaxed);
                            return WalkState::Continue;
                        }
                    };
                    // depth 0 はroot自身。候補にしない。
                    if entry.depth() == 0 {
                        return WalkState::Continue;
                    }
                    if let Some(candidate) = make_candidate(fs_root, &entry, hidden_by_dir) {
                        collector.push(candidate);
                    }
                    WalkState::Continue
                })
            });
            // batch_tx(と全collectorの複製)はこのクロージャのdropで閉じる。
        });

        while let Ok(batch) = batch_rx.recv() {
            indexed_count += batch.len();
            on_batch(batch);
            on_progress(CatalogProgress { indexed_count });
        }
    });

    if cancel.load(Ordering::Relaxed) {
        return Ok(None);
    }
    Ok(Some(CatalogSummary {
        indexed_count,
        skipped_directories: skipped_directories.load(Ordering::Relaxed),
    }))
}

/// 相対パスを`/`区切りへ結合する。非UTF-8成分があれば`None`。
fn join_relative(relative: &Path) -> Option<String> {
    relative
        .components()
        .map(|component| component.as_os_str().to_str())
        .collect::<Option<Vec<_>>>()
        .map(|components| components.join("/"))
}

/// entryを候補へ変換し、dirなら累積hiddenを共有mapへ記録する。
fn make_candidate(
    fs_root: &Path,
    entry: &ignore::DirEntry,
    hidden_by_dir: &Mutex<HashMap<String, bool>>,
) -> Option<SearchCandidate> {
    let relative = entry.path().strip_prefix(fs_root).ok()?;
    let display = join_relative(relative)?;
    let file_name = entry.file_name();
    let parent_hidden = {
        let parent = display.rsplit_once('/').map_or("", |(parent, _)| parent);
        if parent.is_empty() {
            false
        } else {
            hidden_by_dir
                .lock()
                .ok()
                .and_then(|map| map.get(parent).copied())
                .unwrap_or(false)
        }
    };
    let dot_name = file_name.as_encoded_bytes().first() == Some(&b'.');
    let file_type = entry.file_type();

    // Windows の並列 walker はリンク自体の列挙情報を保持している。
    #[cfg(not(windows))]
    let metadata = if file_type.is_some_and(|file_type| file_type.is_symlink()) {
        std::fs::symlink_metadata(entry.path()).ok()?
    } else {
        entry.metadata().ok()?
    };
    #[cfg(windows)]
    let metadata = entry.metadata().ok()?;
    let own_hidden = dot_name || super::scan::is_hidden(file_name, &metadata);
    let hidden = parent_hidden || own_hidden;
    let kind = if file_type.is_some_and(|file_type| file_type.is_symlink()) {
        EntryKind::Symlink
    } else {
        super::scan::kind_from_metadata(&metadata)
    };
    if kind == EntryKind::Dir
        && let Ok(mut map) = hidden_by_dir.lock()
    {
        map.insert(display.clone(), hidden);
    }
    let meta = super::scan::meta_from_metadata(file_name, &metadata);
    let mut candidate = SearchCandidate::new(display, kind, hidden);
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        candidate.identity = Some(FileIdentity {
            volume: metadata.dev(),
            file: u128::from(metadata.ino()),
        });
    }
    candidate.meta = Some(meta);
    Some(candidate)
}

#[cfg(windows)]
#[path = "catalog/windows.rs"]
mod windows_ids;
struct BatchCollector<'a> {
    batch: Vec<SearchCandidate>,
    tx: mpsc::Sender<Vec<SearchCandidate>>,
    #[cfg(windows)]
    root: &'a Path,
    cancel: &'a AtomicBool,
}
impl<'a> BatchCollector<'a> {
    fn new(
        tx: mpsc::Sender<Vec<SearchCandidate>>,
        _root: &'a Path,
        cancel: &'a AtomicBool,
    ) -> Self {
        Self {
            batch: Vec::with_capacity(BATCH_SIZE),
            tx,
            #[cfg(windows)]
            root: _root,
            cancel,
        }
    }

    fn push(&mut self, candidate: SearchCandidate) {
        self.batch.push(candidate);
        if self.batch.len() >= BATCH_SIZE {
            self.flush();
        }
    }

    fn flush(&mut self) {
        if !self.batch.is_empty() && !self.cancel.load(Ordering::Relaxed) {
            #[cfg(windows)]
            windows_ids::populate_identities(self.root, &mut self.batch, self.cancel);
            let batch = std::mem::replace(&mut self.batch, Vec::with_capacity(BATCH_SIZE));
            let _ = self.tx.send(batch);
        }
    }
}

impl Drop for BatchCollector<'_> {
    fn drop(&mut self) {
        self.flush();
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::fs;
    use std::sync::atomic::AtomicBool;

    use tempfile::tempdir;

    use super::*;

    fn collect(root: &Path, cancel: &AtomicBool) -> anyhow::Result<Option<Vec<SearchCandidate>>> {
        let mut candidates = Vec::new();
        let result = build_catalog(root, cancel, |batch| candidates.extend(batch), |_| {})?;
        Ok(result.map(|_| candidates))
    }

    #[test]
    fn walker_lists_all_entries_and_propagates_hidden() {
        let root = tempdir().unwrap();
        fs::create_dir(root.path().join("visible")).unwrap();
        fs::write(root.path().join("visible/file.txt"), b"x").unwrap();
        fs::create_dir(root.path().join(".hidden")).unwrap();
        fs::write(root.path().join(".hidden/child.txt"), b"x").unwrap();

        let candidates = collect(root.path(), &AtomicBool::new(false))
            .unwrap()
            .unwrap();
        let by_path = candidates
            .iter()
            .map(|candidate| (&*candidate.display, candidate.hidden))
            .collect::<HashMap<_, _>>();
        #[cfg(windows)]
        {
            let directory = candidates
                .iter()
                .find(|candidate| candidate.display.as_ref() == "visible")
                .unwrap();
            assert_eq!(directory.meta.as_ref().unwrap().size, None);
            assert!(directory.identity.is_some());
        }
        assert_eq!(by_path.len(), 4);
        assert!(!by_path["visible"]);
        assert!(!by_path["visible/file.txt"]);
        assert!(by_path[".hidden"]);
        assert!(by_path[".hidden/child.txt"]);
    }

    #[test]
    fn candidate_identity_recheck_rejects_disappearance_kind_change_and_hidden_ancestry() {
        let root = tempdir().unwrap();
        let file = root.path().join("item");
        fs::write(&file, b"x").unwrap();
        assert!(current_candidate_identity(root.path(), "item", EntryKind::File, false).is_some());
        fs::remove_file(&file).unwrap();
        assert_eq!(
            current_candidate_identity(root.path(), "item", EntryKind::File, false),
            None
        );

        fs::write(&file, b"x").unwrap();
        fs::remove_file(&file).unwrap();
        fs::create_dir(&file).unwrap();
        assert_eq!(
            current_candidate_identity(root.path(), "item", EntryKind::File, false),
            None
        );

        fs::remove_dir(&file).unwrap();
        fs::write(&file, b"x").unwrap();
        let identity =
            current_candidate_identity(root.path(), "item", EntryKind::File, false).unwrap();
        fs::rename(&file, root.path().join("moved-aside")).unwrap();
        fs::write(&file, b"x").unwrap();
        let replacement =
            current_candidate_identity(root.path(), "item", EntryKind::File, false).unwrap();
        assert_ne!(replacement, identity);

        let hidden = root.path().join(".hidden");
        fs::create_dir(&hidden).unwrap();
        let hidden_leaf = hidden.join("leaf");
        fs::write(&hidden_leaf, b"x").unwrap();
        assert_eq!(
            current_candidate_identity(root.path(), ".hidden/leaf", EntryKind::File, false),
            None
        );
        assert!(
            current_candidate_identity(root.path(), ".hidden/leaf", EntryKind::File, true)
                .is_some()
        );
    }

    #[cfg(windows)]
    #[test]
    fn index_parent_reuses_handles_for_direct_children_of_requested_kind() {
        let root = tempdir().unwrap();
        let nested = root.path().join("nested");
        fs::create_dir(&nested).unwrap();
        let first = nested.join("first.txt");
        let second = nested.join("second.txt");
        fs::write(&first, b"one").unwrap();
        fs::write(&second, b"two").unwrap();
        let subdir = nested.join("subdir");
        fs::create_dir(&subdir).unwrap();
        let root_file = root.path().join("root.txt");
        fs::write(&root_file, b"root").unwrap();

        let parent = IndexParent::open(root.path(), "nested").unwrap();
        assert!(parent.child(&first, EntryKind::File).is_some());
        assert!(parent.child(&second, EntryKind::File).is_some());
        assert!(parent.child(&first, EntryKind::Dir).is_none());
        assert!(parent.child(&subdir, EntryKind::File).is_none());
        assert!(parent.child(&subdir, EntryKind::Dir).is_some());
        assert!(parent.child(&subdir, EntryKind::Symlink).is_none());
        assert!(parent.child(&root_file, EntryKind::File).is_none());
        assert!(
            parent
                .child(&nested.join("subdir/foreign.txt"), EntryKind::File)
                .is_none()
        );

        let root_parent = IndexParent::open(root.path(), "").unwrap();
        assert!(root_parent.child(&root_file, EntryKind::File).is_some());
        assert!(root_parent.child(&nested, EntryKind::Dir).is_some());
    }

    #[cfg(windows)]
    #[test]
    fn catalog_identity_matches_selection_and_rejects_same_path_replacement() {
        let root = tempdir().unwrap();
        let nested = root.path().join("nested");
        fs::create_dir(&nested).unwrap();
        let path = nested.join("item.txt");
        fs::write(&path, b"first").unwrap();

        let candidates = collect(root.path(), &AtomicBool::new(false))
            .unwrap()
            .unwrap();
        let candidate = candidates
            .iter()
            .find(|candidate| candidate.display.as_ref() == "nested/item.txt")
            .unwrap();
        let catalog_identity = candidate.identity.clone().unwrap();
        assert_eq!(
            current_candidate_identity(root.path(), "nested/item.txt", EntryKind::File, true),
            Some(catalog_identity.clone())
        );

        fs::rename(&path, nested.join("moved-aside.txt")).unwrap();
        fs::write(&path, b"replacement").unwrap();
        let replacement_candidates = collect(root.path(), &AtomicBool::new(false))
            .unwrap()
            .unwrap();
        let replacement = replacement_candidates
            .iter()
            .find(|candidate| candidate.display.as_ref() == "nested/item.txt")
            .unwrap()
            .identity
            .clone();
        assert_ne!(replacement, Some(catalog_identity.clone()));
        assert_ne!(
            current_candidate_identity(root.path(), "nested/item.txt", EntryKind::File, true),
            Some(catalog_identity.clone())
        );
    }

    #[cfg(windows)]
    #[test]
    fn catalog_identities_match_selection_across_directory_id_buffers() {
        let root = tempdir().unwrap();
        let suffix = "x".repeat(180);
        let first = format!("file-0000-{suffix}");
        let last = format!("file-0599-{suffix}");
        for index in 0..600 {
            let name = format!("file-{index:04}-{suffix}");
            fs::write(root.path().join(name), b"").unwrap();
        }

        let candidates = collect(root.path(), &AtomicBool::new(false))
            .unwrap()
            .unwrap();
        for name in [&first, &last] {
            let candidate = candidates
                .iter()
                .find(|candidate| candidate.display.as_ref() == name)
                .unwrap();
            let identity = candidate.identity.clone().unwrap();
            assert_eq!(
                current_candidate_identity(root.path(), name, EntryKind::File, true),
                Some(identity)
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn nested_candidate_identity_rejects_symlink_ancestry() {
        use std::os::unix::fs::symlink;

        let root = tempdir().unwrap();
        let nested = root.path().join("nested");
        fs::create_dir(&nested).unwrap();
        fs::write(nested.join("item"), b"x").unwrap();
        let expected =
            current_candidate_identity(root.path(), "nested/item", EntryKind::File, true).unwrap();
        assert_eq!(
            expected,
            current_candidate_identity(root.path(), "nested/item", EntryKind::File, true).unwrap()
        );

        symlink(&nested, root.path().join("alias")).unwrap();
        assert_eq!(
            current_candidate_identity(root.path(), "alias/item", EntryKind::File, true),
            None
        );
    }

    #[cfg(windows)]
    #[test]
    fn candidate_identity_recheck_observes_directory_list_acl_changes() {
        use std::process::Command;

        let root = tempdir().unwrap();
        let parent = root.path().join("parent");
        fs::create_dir(&parent).unwrap();
        fs::write(parent.join("item"), b"x").unwrap();
        let identity =
            current_candidate_identity(root.path(), "parent/item", EntryKind::File, true).unwrap();
        let whoami = Command::new("whoami")
            .args(["/user", "/fo", "csv", "/nh"])
            .output()
            .unwrap();
        assert!(whoami.status.success());
        let whoami = String::from_utf8_lossy(&whoami.stdout);
        let (_, sid) = whoami.trim().rsplit_once(',').unwrap();
        let sid = sid.trim_matches('"');
        let deny = Command::new("icacls")
            .arg(&parent)
            .arg("/deny")
            .arg(format!("*{sid}:(RD)"))
            .status()
            .unwrap();
        let denied_state =
            current_candidate_identity(root.path(), "parent/item", EntryKind::File, true);
        let restore = Command::new("icacls")
            .arg(&parent)
            .args(["/remove:d"])
            .arg(format!("*{sid}"))
            .status()
            .unwrap();
        assert!(restore.success());
        assert!(deny.success());
        assert_eq!(denied_state, None);
        assert_eq!(
            current_candidate_identity(root.path(), "parent/item", EntryKind::File, true),
            Some(identity)
        );
    }

    #[test]
    fn missing_root_is_a_fatal_error() {
        let root = tempdir().unwrap();
        let missing = root.path().join("does-not-exist");
        assert!(build_catalog(&missing, &AtomicBool::new(false), |_| {}, |_| {}).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn walker_does_not_descend_into_symlinks() {
        use std::os::unix::fs::symlink;

        let root = tempdir().unwrap();
        fs::create_dir(root.path().join("target")).unwrap();
        fs::write(root.path().join("target/file.txt"), b"x").unwrap();
        symlink(root.path().join("target"), root.path().join("link")).unwrap();

        let candidates = collect(root.path(), &AtomicBool::new(false))
            .unwrap()
            .unwrap();
        assert!(
            candidates
                .iter()
                .any(|candidate| candidate.display.as_ref() == "link")
        );
        assert!(
            !candidates
                .iter()
                .any(|candidate| candidate.display.as_ref() == "link/file.txt")
        );
    }

    #[test]
    fn walker_cancels_after_a_partial_batch() {
        let root = tempdir().unwrap();
        for index in 0..(BATCH_SIZE + 10) {
            fs::write(root.path().join(format!("file-{index}")), b"x").unwrap();
        }
        let cancel = AtomicBool::new(false);
        let result = build_catalog(
            root.path(),
            &cancel,
            |_| cancel.store(true, Ordering::Relaxed),
            |_| {},
        )
        .unwrap();
        assert_eq!(result, None);
    }

    #[cfg(unix)]
    #[test]
    fn unreadable_directory_is_skipped_and_siblings_continue() {
        use std::os::unix::fs::PermissionsExt;

        let root = tempdir().unwrap();
        let blocked = root.path().join("blocked");
        fs::create_dir(&blocked).unwrap();
        fs::write(blocked.join("hidden.txt"), b"x").unwrap();
        fs::write(root.path().join("sibling.txt"), b"x").unwrap();
        let original = fs::metadata(&blocked).unwrap().permissions();
        fs::set_permissions(&blocked, fs::Permissions::from_mode(0o000)).unwrap();
        struct Restore<'a>(&'a Path, fs::Permissions);
        impl Drop for Restore<'_> {
            fn drop(&mut self) {
                fs::set_permissions(self.0, self.1.clone()).unwrap();
            }
        }
        let _restore = Restore(&blocked, original);
        if fs::read_dir(&blocked).is_ok() {
            return;
        }

        let candidates = collect(root.path(), &AtomicBool::new(false))
            .unwrap()
            .unwrap();
        assert!(
            candidates
                .iter()
                .any(|candidate| candidate.display.as_ref() == "sibling.txt")
        );
        assert!(
            !candidates
                .iter()
                .any(|candidate| candidate.display.as_ref() == "blocked/hidden.txt")
        );
    }

    /// 旧実装(単一スレッド再帰walker)。before計測のベースラインとして温存する。
    fn old_build_catalog(root: &Path) -> usize {
        fn walk(directory: &Path, relative: &str, out: &mut Vec<SearchCandidate>) {
            let Ok(entries) = fs::read_dir(crate::long_path::to_fs(directory)) else {
                return;
            };
            for entry in entries.flatten() {
                let file_name = entry.file_name();
                let Some(name) = file_name.to_str() else {
                    continue;
                };
                let logical_path = directory.join(&file_name);
                let Ok(file_type) = entry.file_type() else {
                    continue;
                };
                let display = if relative.is_empty() {
                    name.to_owned()
                } else {
                    format!("{relative}/{name}")
                };
                if file_type.is_symlink() {
                    out.push(SearchCandidate::new(display, EntryKind::Symlink, false));
                    continue;
                }
                let Ok(metadata) = entry.metadata() else {
                    continue;
                };
                let kind = crate::scan::kind_from_metadata(&metadata);
                out.push(SearchCandidate::new(display.clone(), kind, false));
                if kind == EntryKind::Dir {
                    walk(&logical_path, &display, out);
                }
            }
        }
        let mut out = Vec::new();
        walk(root, "", &mut out);
        out.len()
    }

    #[test]
    #[ignore = "environment-dependent performance measurement with a ~50k entry tree"]
    fn bench_build_catalog_on_50k_entries() {
        use std::time::Instant;

        const DIRECTORY_COUNT: usize = 200;
        const FILES_PER_DIRECTORY: usize = 250;
        const ITERATIONS: usize = 10;

        let root = tempdir().unwrap();
        for directory in 0..DIRECTORY_COUNT {
            let dir = root.path().join(format!("dir_{directory:04}"));
            fs::create_dir(&dir).unwrap();
            for file in 0..FILES_PER_DIRECTORY {
                fs::write(dir.join(format!("file_{file:04}.txt")), b"x").unwrap();
            }
        }

        let mut before_total = std::time::Duration::ZERO;
        let mut before_count = 0usize;
        for _ in 0..ITERATIONS {
            let started = Instant::now();
            before_count = old_build_catalog(root.path());
            before_total += started.elapsed();
        }

        let mut after_total = std::time::Duration::ZERO;
        let mut after_count = 0usize;
        for _ in 0..ITERATIONS {
            let started = Instant::now();
            let mut count = 0usize;
            let summary = build_catalog(
                root.path(),
                &AtomicBool::new(false),
                |batch| count += batch.len(),
                |_| {},
            )
            .unwrap()
            .unwrap();
            after_total += started.elapsed();
            after_count = count;
            assert_eq!(summary.indexed_count, count);
        }

        assert_eq!(before_count, after_count);
        eprintln!(
            "build_catalog bench: entries={after_count}, iterations={ITERATIONS}, threads={}, before(single-thread)={:?}, after(parallel)={:?}",
            std::thread::available_parallelism()
                .map(|value| value.get())
                .unwrap_or(1)
                .clamp(1, MAX_THREADS),
            before_total / ITERATIONS as u32,
            after_total / ITERATIONS as u32,
        );
    }
}
