//! Read-only filesystem boundary for the separately scheduled filename index.
mod continuity;
#[cfg(any(test, windows))]
mod directory_notifications;
mod notices;
#[cfg(windows)]
pub use continuity::PowerNotifications;
pub use continuity::{note_discontinuity, revision};
pub use notices::IndexLease;

use std::fs::{self, ReadDir};
use std::iter::Peekable;
use std::path::{Path, PathBuf};
use std::{collections::BTreeSet, sync::Arc};

use anyhow::{Context, Result, ensure};
use fyler_core::{fileinfo::EntryMeta, tree::EntryKind, undo::FileIdentity};
#[cfg(not(windows))]
use notify::{EventKind, RecommendedWatcher, RecursiveMode, Watcher};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IndexRoot {
    pub path: PathBuf,
    pub identity: FileIdentity,
    // The volume GUID is retained in addition to the opened root/file ID
    // for local drives. A different disk reusing a letter is not current.
    pub volume: Option<PathBuf>,
}
impl IndexRoot {
    pub fn current(&self) -> bool {
        let current =
            crate::catalog::current_root_identity(&self.path).as_ref() == Some(&self.identity);
        #[cfg(windows)]
        let current = current
            && self.volume.as_ref().is_none_or(|expected| {
                crate::drives::VolumeLocation::capture(&self.path)
                    .is_ok_and(|location| &location.volume_device() == expected)
            });
        current
    }
}

#[derive(Debug)]
pub struct Entry {
    pub relative: String,
    pub kind: EntryKind,
    pub identity: FileIdentity,
    pub meta: EntryMeta,
}
#[derive(Debug, Default)]
pub struct ScanSummary {
    pub observed: u64,
    pub inaccessible: u64,
}

struct Level {
    relative: String,
    children: Peekable<ReadDir>,
}

impl Level {
    fn new(relative: String, children: ReadDir) -> Self {
        Self {
            relative,
            children: children.peekable(),
        }
    }
}
/// Bounded-depth walker, one live enumerator per ancestor, no link following,
/// one record per callback and nothing opening files for their contents.
pub fn walk(
    root: &IndexRoot,
    excluded: &Exclusions,
    still_current: impl FnMut() -> bool,
    emit: impl FnMut(Entry) -> Result<()>,
) -> Result<ScanSummary> {
    ensure!(root.current(), "Index volume unavailable");
    let stack = vec![Level::new(
        String::new(),
        fs::read_dir(crate::long_path::to_fs(&root.path))?,
    )];
    walk_from(
        root,
        excluded,
        stack,
        0,
        ScanSummary::default(),
        still_current,
        emit,
    )
}

fn walk_from(
    root: &IndexRoot,
    excluded: &Exclusions,
    mut stack: Vec<Level>,
    base_depth: usize,
    mut summary: ScanSummary,
    mut still_current: impl FnMut() -> bool,
    mut emit: impl FnMut(Entry) -> Result<()>,
) -> Result<ScanSummary> {
    while let Some(level) = stack.last_mut() {
        ensure!(still_current(), "Index walk interrupted");
        let Some(child) = level.children.next() else {
            stack.pop();
            continue;
        };
        let entry = match child {
            Ok(entry) => entry,
            Err(_) => {
                summary.inaccessible += 1;
                continue;
            }
        };
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else {
            summary.inaccessible += 1;
            continue;
        };
        let at_root = level.relative.is_empty();
        let relative = if at_root {
            name.to_owned()
        } else {
            format!("{}/{name}", level.relative)
        };
        let absolute = entry.path();
        if excluded.excludes(&root.path, &absolute, false) || (at_root && system_area(name)) {
            continue;
        }
        if !safe_relative(&relative) {
            summary.inaccessible += 1;
            continue;
        }
        let metadata = match entry.metadata() {
            Ok(metadata) => metadata,
            Err(_) => {
                summary.inaccessible += 1;
                continue;
            }
        };
        if crate::scan::is_link_or_reparse(&metadata) {
            continue;
        }
        let kind = if metadata.is_dir() {
            EntryKind::Dir
        } else if metadata.is_file() {
            EntryKind::File
        } else {
            continue;
        };
        if kind == EntryKind::Dir && excluded.excludes(&root.path, &absolute, true) {
            continue;
        }
        #[cfg(windows)]
        if kind == EntryKind::File {
            let batch = prepare_file_batch(root, level, entry, relative, excluded, &mut summary);
            for candidate in batch {
                ensure!(still_current(), "Index walk interrupted");
                emit(candidate)?;
                summary.observed += 1;
            }
            continue;
        }
        let Some((identity, attrs)) =
            crate::catalog::current_candidate(&root.path, &relative, kind, true)
        else {
            summary.inaccessible += 1;
            continue;
        };
        if attrs.is_placeholder || identity.volume != root.identity.volume {
            continue;
        }
        if kind == EntryKind::Dir {
            if stack.len() + base_depth >= 128
                || crate::catalog::current_root_identity(&absolute).as_ref() != Some(&identity)
            {
                summary.inaccessible += 1;
                continue;
            }
            match fs::read_dir(crate::long_path::to_fs(&absolute)) {
                Ok(children) => stack.push(Level::new(relative.clone(), children)),
                Err(_) => {
                    summary.inaccessible += 1;
                    continue;
                }
            }
        }
        ensure!(still_current(), "Index walk interrupted");
        emit(Entry {
            relative,
            kind,
            identity,
            meta: attrs,
        })?;
        summary.observed += 1;
    }
    ensure!(
        still_current() && root.current(),
        "Index volume changed while enumerating"
    );
    Ok(summary)
}
#[cfg(windows)]
fn prepare_file_batch(
    root: &IndexRoot,
    level: &mut Level,
    first: fs::DirEntry,
    first_relative: String,
    excluded: &Exclusions,
    summary: &mut ScanSummary,
) -> Vec<Entry> {
    let Some(parent) = crate::catalog::IndexParent::open(&root.path, &level.relative) else {
        summary.inaccessible += 1;
        return Vec::new();
    };
    let mut batch = Vec::with_capacity(32);
    match parent.file(&first.path()) {
        Some((identity, meta)) if identity.volume == root.identity.volume => {
            batch.push(Entry {
                relative: first_relative,
                kind: EntryKind::File,
                identity,
                meta,
            });
        }
        _ => summary.inaccessible += 1,
    }
    let mut consumed = 1;
    while consumed < 32 {
        let Some(Ok(next)) = level.children.peek() else {
            break;
        };
        let Ok(metadata) = next.metadata() else {
            break;
        };
        if crate::scan::is_link_or_reparse(&metadata) || !metadata.is_file() {
            break;
        }
        let Some(Ok(next)) = level.children.next() else {
            unreachable!("peeked directory entry disappeared");
        };
        consumed += 1;
        let Some(name) = next.file_name().to_str().map(str::to_owned) else {
            summary.inaccessible += 1;
            continue;
        };
        let absolute = next.path();
        if excluded.excludes(&root.path, &absolute, false)
            || (level.relative.is_empty() && system_area(&name))
        {
            continue;
        }
        let relative = if level.relative.is_empty() {
            name.clone()
        } else {
            format!("{}/{name}", level.relative)
        };
        if !safe_relative(&relative) {
            summary.inaccessible += 1;
            continue;
        }
        match parent.file(&absolute) {
            Some((identity, meta)) if identity.volume == root.identity.volume => {
                batch.push(Entry {
                    relative,
                    kind: EntryKind::File,
                    identity,
                    meta,
                });
            }
            _ => summary.inaccessible += 1,
        }
    }
    batch
}

pub fn safe_relative(path: &str) -> bool {
    !path.is_empty()
        && path.len() <= 32_768
        && path.split('/').all(|part| {
            !matches!(part, "" | "." | "..")
                && !part.contains(['\\', ':', '\0'])
                && !part.ends_with(['.', ' '])
        })
}

/// Component-by-component containment, not a string prefix.
pub fn within_path(path: &Path, prefix: &Path) -> bool {
    #[cfg(windows)]
    {
        let prefix = crate::long_path::from_fs(prefix);
        let path = crate::long_path::from_fs(path);
        let mut parts = path.components();
        prefix.components().all(|c| {
            parts
                .next()
                .is_some_and(|a| same_component(a.as_os_str(), c.as_os_str()))
        })
    }
    #[cfg(not(windows))]
    {
        path.starts_with(prefix)
    }
}

/// Admit a normal folder on the verified directly mounted drive, not an
/// alias or a different volume mounted within that drive.
#[cfg(any(windows, test))]
fn mounted_drive_contains(bound: &Path, drive: &Path, path: &Path) -> bool {
    within_path(bound, drive) && within_path(drive, bound) && within_path(path, bound)
}

pub fn valid_exclusion_target(root: &IndexRoot, path: &Path) -> bool {
    if !root.current() || !within_path(path, &root.path) {
        return false;
    }
    let parts = path
        .components()
        .skip(root.path.components().count())
        .collect::<Vec<_>>();
    if parts.is_empty() {
        return root.current();
    }
    let Some(parts) = parts
        .iter()
        .map(|part| match part {
            std::path::Component::Normal(p) => p.to_str(),
            _ => None,
        })
        .collect::<Option<Vec<_>>>()
    else {
        return false;
    };
    let relative = parts.join("/");
    if !safe_relative(&relative) {
        return false;
    }
    let Ok(meta) = fs::symlink_metadata(crate::long_path::to_fs(path)) else {
        return false;
    };
    if crate::scan::is_link_or_reparse(&meta) {
        return false;
    }
    let kind = if meta.is_dir() {
        EntryKind::Dir
    } else if meta.is_file() {
        EntryKind::File
    } else {
        return false;
    };
    crate::catalog::current_candidate(&root.path, &relative, kind, true).is_some_and(
        |(id, attrs)| {
            !attrs.is_placeholder
                && id.volume == root.identity.volume
                && (kind == EntryKind::File
                    || crate::catalog::current_root_identity(path).as_ref() == Some(&id))
        },
    ) && root.current()
}

/// One exclusion policy for enumeration and notifications. Absolute paths
/// include manual rules and the cache; automatic fixed-drive scopes also
/// skip exact directory names wherever they occur below that scope root.
#[derive(Clone, Default)]
pub struct Exclusions {
    paths: Vec<PathBuf>,
    automatic: bool,
}

impl Exclusions {
    pub fn new(paths: Vec<PathBuf>, automatic: bool) -> Self {
        Self { paths, automatic }
    }

    /// The last component is a directory only when attested by enumeration.
    /// Notification paths have no typed leaf: skip known directory ancestors
    /// but reconcile the last component to distinguish a directory from a
    /// regular file of the same name (e.g. Git worktree .git files).
    fn excludes(&self, root: &Path, path: &Path, leaf_is_directory: bool) -> bool {
        if self.paths.iter().any(|p| within_path(path, p)) {
            return true;
        }
        if !self.automatic || !within_path(path, root) {
            return false;
        }
        let mut relative = path.components().skip(root.components().count()).peekable();
        while let Some(component) = relative.next() {
            if (leaf_is_directory || relative.peek().is_some())
                && component.as_os_str().to_str().is_some_and(|name| {
                    ["node_modules", "__pycache__", ".git"]
                        .iter()
                        .any(|excluded| name.eq_ignore_ascii_case(excluded))
                })
            {
                return true;
            }
        }
        false
    }
}
#[cfg(windows)]
fn same_component(left: &std::ffi::OsStr, right: &std::ffi::OsStr) -> bool {
    use std::os::windows::ffi::OsStrExt;
    use windows::Win32::Globalization::{CSTR_EQUAL, CompareStringOrdinal};
    let left: Vec<_> = left.encode_wide().collect();
    let right: Vec<_> = right.encode_wide().collect();
    // Both slices have explicit lengths and remain live through this call.
    unsafe { CompareStringOrdinal(&left, &right, true) == CSTR_EQUAL }
}
fn system_area(name: &str) -> bool {
    name.eq_ignore_ascii_case("$Recycle.Bin")
        || name.eq_ignore_ascii_case("System Volume Information")
}

/// Session-only watcher. One worker atomically drains coalesced paths.
pub struct IndexWatch {
    #[cfg(not(windows))]
    _watcher: RecommendedWatcher,
    #[cfg(windows)]
    _watcher: directory_notifications::NativeWatcher,
    journal: Arc<notices::Notices>,
}
impl IndexWatch {
    pub fn start(root: &IndexRoot, excluded: Exclusions) -> Result<Self> {
        let journal = Arc::new(notices::Notices::waking_current_thread());
        #[cfg(windows)]
        let watcher =
            directory_notifications::NativeWatcher::start(root, excluded, journal.clone())?;
        #[cfg(not(windows))]
        let watcher = {
            use notify::event::{CreateKind, MetadataKind, ModifyKind, RemoveKind};
            let writer = journal.clone();
            let watch_root = root.path.clone();
            let mut watcher =
                notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
                    let Ok(event) = event else {
                        writer.record(Err("filesystem watcher reported an error"));
                        return;
                    };
                    if event.need_rescan() || event.paths.is_empty() || event.paths.len() > 4 {
                        writer.record(Err(
                            "watcher requested rescan or returned an invalid path count",
                        ));
                        return;
                    }
                    if matches!(event.kind, EventKind::Access(_)) {
                        return;
                    }
                    let known = matches!(
                        event.kind,
                        EventKind::Create(CreateKind::File | CreateKind::Folder | CreateKind::Any)
                            | EventKind::Remove(
                                RemoveKind::File | RemoveKind::Folder | RemoveKind::Any
                            )
                            | EventKind::Modify(ModifyKind::Name(_) | ModifyKind::Data(_))
                            | EventKind::Modify(ModifyKind::Metadata(
                                MetadataKind::Permissions
                                    | MetadataKind::Ownership
                                    | MetadataKind::WriteTime
                            ))
                    );
                    if !known {
                        writer.record(Err("unknown notification kind"));
                        return;
                    }
                    record_notification_paths(&writer, &watch_root, &excluded, event.paths);
                })
                .context("Index notifications are not available")?;
            watcher.watch(&root.path, RecursiveMode::Recursive)?;
            watcher
        };
        Ok(Self {
            _watcher: watcher,
            journal,
        })
    }

    pub fn lease(&self) -> IndexLease {
        self.journal.lease()
    }

    pub fn drain(&self) -> std::result::Result<(IndexLease, BTreeSet<PathBuf>), &'static str> {
        self.journal.drain()
    }

    pub fn retire(&self) {
        self.journal.retire();
    }
}
impl Drop for IndexWatch {
    fn drop(&mut self) {
        self.journal.retire();
    }
}

/// Both native notification sources use exactly the same scope/exclusion and
/// bounded-journal checks. An ambiguous batch is never partially admitted.
fn record_notification_paths(
    journal: &notices::Notices,
    root: &Path,
    excluded: &Exclusions,
    paths: Vec<PathBuf>,
) {
    let mut admitted = Vec::with_capacity(paths.len());
    for path in paths {
        // Prove containment and ordinary relative components first. An
        // excluded, very deep cache path need not satisfy the stored-name
        // length limit, but malformed paths must never be admitted.
        if !within_path(&path, root)
            || path.components().count() <= root.components().count()
            || !path
                .components()
                .skip(root.components().count())
                .all(|part| matches!(part, std::path::Component::Normal(_)))
        {
            journal.record(Err("notification path outside scope or ambiguous"));
            return;
        }
        if excluded.excludes(root, &path, false) {
            continue;
        }
        let relative = match notification_leaf_from_root(root, &path) {
            Ok(relative) if path.as_os_str().len() <= 4_096 => relative,
            _ => {
                journal.record(Err("notification path is outside or exceeds scope"));
                return;
            }
        };
        if !relative.split('/').next().is_some_and(system_area) {
            admitted.push(path);
        }
    }
    if !admitted.is_empty() {
        journal.record(Ok(admitted));
    }
}

fn notification_leaf_from_root(root: &Path, path: &Path) -> Result<String> {
    ensure!(
        within_path(path, root),
        "Index notification outside its observed scope"
    );
    let parts = path
        .components()
        .skip(root.components().count())
        .map(|component| match component {
            std::path::Component::Normal(part) => part.to_str(),
            _ => None,
        })
        .collect::<Option<Vec<_>>>()
        .context("Unknown indexed path component")?;
    let relative = parts.join("/");
    ensure!(safe_relative(&relative), "Unusable index notification path");
    Ok(relative)
}

/// Turn an absolute OS notification into a scoped relative path without
/// following anything. Ambiguity fails closed.
pub fn notification_leaf(root: &IndexRoot, path: &Path) -> Result<String> {
    notification_leaf_from_root(&root.path, path)
}

/// Reconcile one changed path and its descendants without enumerating siblings.
/// A missing target has an empty post-image; unverified rows are never emitted.
pub fn walk_change(
    root: &IndexRoot,
    relative: &str,
    excluded: &Exclusions,
    mut still_current: impl FnMut() -> bool,
    mut emit: impl FnMut(Entry) -> Result<()>,
) -> Result<ScanSummary> {
    ensure!(safe_relative(relative), "Invalid changed path");
    ensure!(root.current() && still_current(), "Index scope retired");
    let mut path = root.path.clone();
    let mut kind = EntryKind::Dir;
    let unavailable = || ScanSummary {
        observed: 0,
        inaccessible: 1,
    };
    let mut components = relative.split('/').enumerate().peekable();
    while let Some((depth, component)) = components.next() {
        ensure!(still_current(), "Index scope retired");
        path.push(component);
        if (depth == 0 && system_area(component))
            || excluded.excludes(&root.path, &path, components.peek().is_some())
        {
            return Ok(ScanSummary::default());
        }
        let metadata = match fs::symlink_metadata(crate::long_path::to_fs(&path)) {
            Ok(metadata) => metadata,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(ScanSummary::default()),
            Err(_) => return Ok(unavailable()),
        };
        if crate::scan::is_link_or_reparse(&metadata) {
            return Ok(ScanSummary::default());
        }
        kind = if metadata.is_dir() {
            EntryKind::Dir
        } else if metadata.is_file() {
            EntryKind::File
        } else {
            return Ok(ScanSummary::default());
        };
        if kind == EntryKind::Dir && excluded.excludes(&root.path, &path, true) {
            return Ok(ScanSummary::default());
        }
        if components.peek().is_some() && kind != EntryKind::Dir {
            return Ok(ScanSummary::default());
        }
        if kind == EntryKind::Dir && depth >= 127 {
            return Ok(unavailable());
        }
    }
    let (identity, attrs) =
        match crate::catalog::current_candidate(&root.path, relative, kind, true) {
            Some(candidate) => candidate,
            None => return Ok(unavailable()),
        };
    if attrs.is_placeholder || identity.volume != root.identity.volume {
        return Ok(ScanSummary::default());
    }
    if kind == EntryKind::Dir
        && crate::catalog::current_root_identity(&path).as_ref() != Some(&identity)
    {
        return Ok(unavailable());
    }
    #[cfg(windows)]
    match authoritative_spelling(&path, &identity, kind == EntryKind::Dir) {
        Ok(true) => (),
        Ok(false) => return Ok(ScanSummary::default()),
        Err(_) => return Ok(unavailable()),
    }
    let children = if kind == EntryKind::Dir {
        match fs::read_dir(crate::long_path::to_fs(&path)) {
            Ok(children) => Some(children),
            Err(_) => return Ok(unavailable()),
        }
    } else {
        None
    };
    ensure!(still_current(), "Index walk interrupted");
    emit(Entry {
        relative: relative.to_owned(),
        kind,
        identity,
        meta: attrs,
    })?;
    if let Some(children) = children {
        let stack = vec![Level::new(relative.to_owned(), children)];
        walk_from(
            root,
            excluded,
            stack,
            relative.split('/').count(),
            ScanSummary {
                observed: 1,
                inaccessible: 0,
            },
            &mut still_current,
            &mut emit,
        )
    } else {
        ensure!(
            still_current() && root.current(),
            "Index scope changed during reconciliation"
        );
        Ok(ScanSummary {
            observed: 1,
            inaccessible: 0,
        })
    }
}

#[cfg(windows)]
fn authoritative_spelling(path: &Path, id: &FileIdentity, directory: bool) -> Result<bool> {
    use std::os::windows::{ffi::OsStringExt, fs::OpenOptionsExt, io::AsRawHandle};
    use windows::Win32::{
        Foundation::HANDLE,
        Storage::FileSystem::{
            FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_NO_RECALL, FILE_FLAG_OPEN_REPARSE_POINT,
            FILE_NAME_NORMALIZED, FILE_READ_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE,
            GetFinalPathNameByHandleW,
        },
    };
    let mut flags = FILE_FLAG_OPEN_NO_RECALL | FILE_FLAG_OPEN_REPARSE_POINT;
    if directory {
        flags |= FILE_FLAG_BACKUP_SEMANTICS;
    }
    let file = fs::OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES.0)
        .share_mode((FILE_SHARE_READ | FILE_SHARE_WRITE).0)
        .custom_flags(flags.0)
        .open(crate::long_path::to_fs(path))?;
    let metadata = file.metadata()?;
    ensure!(
        (directory && metadata.is_dir() || !directory && metadata.is_file())
            && !crate::scan::is_link_or_reparse(&metadata),
        "Notified spelling changed to an unexpected object"
    );
    let handle = HANDLE(file.as_raw_handle());
    ensure!(
        &crate::identity::capture_handle_identity(handle)? == id,
        "Notified path changed during spelling validation"
    );
    let mut name = vec![0; 32_768];
    let len =
        unsafe { GetFinalPathNameByHandleW(handle, &mut name, FILE_NAME_NORMALIZED) } as usize;
    ensure!(len > 0 && len < name.len(), "Notified spelling unavailable");
    let actual = PathBuf::from(std::ffi::OsString::from_wide(&name[..len]));
    Ok(actual.file_name() == path.file_name())
}

/// Pin an exact ordinary local file and its parent across Shell dispatch.
/// This does not bind later accesses made by another application or allow
/// moving or deleting the file through this ticket.
#[cfg(windows)]
pub fn with_pinned_local_file<T>(
    path: &Path,
    parent: &FileIdentity,
    item: &FileIdentity,
    action: impl FnOnce() -> Result<T>,
) -> Result<T> {
    let (observed, attrs) =
        crate::identity::observe_move_file(path)?.context("Indexed file is unavailable")?;
    ensure!(&observed == item, "Indexed file was replaced");
    let _pinned = crate::apply::fixture_rename::PinnedRead::open(path, parent, (item, &attrs))?;
    action()
}

/// Parse only literal absolute Windows drive paths or UNC share paths.
/// Lexical admission never contacts a drive, resolves a share, or reads a directory.
pub fn explicit_path(input: &str) -> Option<PathBuf> {
    if input.is_empty()
        || input.len() > 1024
        || input.contains(['/', '\0'])
        || input.chars().any(char::is_control)
    {
        return None;
    }
    let tail = if let Some(unc) = input.strip_prefix(r"\\") {
        let host_parts = unc.trim_end_matches('\\').split('\\').count();
        if host_parts < 2 {
            return None;
        }
        unc
    } else {
        let bytes = input.as_bytes();
        if bytes.len() < 3
            || !bytes[0].is_ascii_alphabetic()
            || bytes[1] != b':'
            || bytes[2] != b'\\'
        {
            return None;
        }
        &input[3..]
    };
    if !tail.is_empty()
        && !tail.trim_end_matches('\\').split('\\').all(|part| {
            !matches!(part, "" | "." | "..")
                && !part.contains([':', '?', '*', '"', '<', '>', '|'])
                && !part.ends_with(['.', ' '])
        })
    {
        return None;
    }
    Some(PathBuf::from(input))
}

#[cfg(windows)]
mod windows_io {
    use super::*;
    use std::collections::BTreeSet;
    use std::os::windows::ffi::OsStrExt;
    use windows::Win32::{
        Storage::FileSystem::{GetDiskFreeSpaceExW, GetDriveTypeW},
        System::Threading::{
            GetCurrentThread, SetThreadPriority, THREAD_MODE_BACKGROUND_BEGIN,
            THREAD_MODE_BACKGROUND_END,
        },
    };
    use windows::core::PCWSTR;

    fn wide(path: &Path) -> Vec<u16> {
        path.as_os_str().encode_wide().chain([0]).collect()
    }

    fn confirmed_internal(volume: &Path) -> bool {
        use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
        use windows::Win32::{
            Foundation::HANDLE,
            Storage::FileSystem::{
                BusTypeAta, BusTypeNvme, BusTypeSas, BusTypeSata, FILE_SHARE_DELETE,
                FILE_SHARE_READ, FILE_SHARE_WRITE, STORAGE_BUS_TYPE,
            },
            System::{
                IO::DeviceIoControl,
                Ioctl::{
                    IOCTL_STORAGE_GET_HOTPLUG_INFO, IOCTL_STORAGE_QUERY_PROPERTY,
                    PropertyStandardQuery, STORAGE_DEVICE_DESCRIPTOR, STORAGE_HOTPLUG_INFO,
                    STORAGE_PROPERTY_QUERY, StorageDeviceProperty,
                },
            },
        };
        let Ok(open) = fs::OpenOptions::new()
            .access_mode(0)
            .share_mode((FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE).0)
            .open(volume)
        else {
            return false;
        };
        let handle = HANDLE(open.as_raw_handle());
        let mut hotplug = [0u8; std::mem::size_of::<STORAGE_HOTPLUG_INFO>()];
        let mut got = 0;
        // Metadata-only FILE_ANY_ACCESS control requests on this volume. Do
        // not infer an internal disk if either storage query is unavailable.
        if unsafe {
            DeviceIoControl(
                handle,
                IOCTL_STORAGE_GET_HOTPLUG_INFO,
                None,
                0,
                Some(hotplug.as_mut_ptr().cast()),
                hotplug.len() as u32,
                Some(&mut got),
                None,
            )
        }
        .is_err()
            || (got as usize) < hotplug.len()
            || hotplug[std::mem::offset_of!(STORAGE_HOTPLUG_INFO, MediaRemovable)] != 0
            || hotplug[std::mem::offset_of!(STORAGE_HOTPLUG_INFO, MediaHotplug)] != 0
            || hotplug[std::mem::offset_of!(STORAGE_HOTPLUG_INFO, DeviceHotplug)] != 0
        {
            return false;
        }
        let query = STORAGE_PROPERTY_QUERY {
            PropertyId: StorageDeviceProperty,
            QueryType: PropertyStandardQuery,
            AdditionalParameters: [0],
        };
        let mut data = [0u8; 4096];
        let bus_offset = std::mem::offset_of!(STORAGE_DEVICE_DESCRIPTOR, BusType);
        // Parse only returned byte ranges; don't reinterpret driver data as
        // a Rust struct containing bool or enum fields.
        if unsafe {
            DeviceIoControl(
                handle,
                IOCTL_STORAGE_QUERY_PROPERTY,
                Some((&raw const query).cast()),
                std::mem::size_of_val(&query) as u32,
                Some(data.as_mut_ptr().cast()),
                data.len() as u32,
                Some(&mut got),
                None,
            )
        }
        .is_err()
            || (got as usize) < bus_offset + 4
            || data[std::mem::offset_of!(STORAGE_DEVICE_DESCRIPTOR, RemovableMedia)] != 0
        {
            return false;
        }
        let bus = STORAGE_BUS_TYPE(i32::from_le_bytes(
            data[bus_offset..bus_offset + 4].try_into().unwrap(),
        ));
        [BusTypeAta, BusTypeSata, BusTypeNvme, BusTypeSas].contains(&bus)
    }

    pub fn explicit_root(typed: &str) -> Result<IndexRoot> {
        let path = explicit_path(typed).context("Enter an absolute drive folder or UNC share")?;
        let drive = path
            .ancestors()
            .last()
            .context("Missing drive or share root")?;
        frugal_ancestry(&path)?;
        let mut input = wide(drive);
        if !input.ends_with(&[u16::from(b'\\'), 0]) {
            input.pop();
            input.extend([u16::from(b'\\'), 0]);
        }
        // This is entered by the user, never discovered from a mapped share
        // or inferred from names under a fixed drive.
        let drive_type = unsafe { GetDriveTypeW(PCWSTR(input.as_ptr())) };
        let volume = if typed.starts_with(r"\\") {
            ensure!(drive_type == 4, "The UNC share is not available");
            None
        } else {
            ensure!(
                matches!(drive_type, 2 | 3),
                "Choose a directly mounted drive or use the UNC share name"
            );
            // mounted_paths() resolves the captured location, including its
            // relative components. Capture the drive root for the mount
            // comparison, and independently prove the folder is on that
            // same volume (not a nested mount, redirected path or alias).
            let drive_location = crate::drives::VolumeLocation::capture(drive)?;
            let location = crate::drives::VolumeLocation::capture(&path)?;
            let volume = location.volume_device();
            ensure!(
                drive_location.volume_device() == volume
                    && drive_location
                        .mounted_paths()?
                        .iter()
                        .any(|bound| mounted_drive_contains(bound, drive, &path)),
                "Aliased drives and redirected folders are not indexed"
            );
            Some(volume)
        };
        let identity = crate::catalog::current_root_identity(&path)
            .context("Index source cannot be listed")?;
        Ok(IndexRoot {
            path,
            identity,
            volume,
        })
    }

    fn frugal_ancestry(path: &Path) -> Result<()> {
        for ancestor in path.ancestors().filter(|p| !p.as_os_str().is_empty()) {
            ensure!(
                crate::catalog::current_root_identity(ancestor).is_some(),
                "Index directory ancestry unavailable"
            );
        }
        Ok(())
    }
    pub fn fixed_roots() -> Vec<IndexRoot> {
        let mut volumes = BTreeSet::new();
        crate::drives::list_drives()
            .into_iter()
            .filter_map(|path| {
                let native = wide(&path);
                // NUL-terminated drive root owned through this call. DRIVE_FIXED=3.
                if unsafe { GetDriveTypeW(PCWSTR(native.as_ptr())) } != 3 {
                    return None;
                }
                let location = crate::drives::VolumeLocation::capture(&path).ok()?;
                let volume = location.volume_device();
                if !confirmed_internal(&volume) {
                    return None;
                }
                // Exclude SUBST and non-mounted aliases.
                if !location.mounted_paths().ok()?.iter().any(|p| p == &path)
                    || !volumes.insert(volume.clone())
                {
                    return None;
                }
                let identity = crate::catalog::current_root_identity(&path)?;
                Some(IndexRoot {
                    path,
                    identity,
                    volume: Some(volume),
                })
            })
            .collect()
    }

    pub fn single_cache_file(path: &Path) -> Result<bool> {
        use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
        use windows::Win32::{
            Foundation::HANDLE,
            Storage::FileSystem::{
                BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_REPARSE_POINT,
                FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES, FILE_SHARE_READ,
                FILE_SHARE_WRITE, GetFileInformationByHandle,
            },
        };
        let file = fs::OpenOptions::new()
            .access_mode(FILE_READ_ATTRIBUTES.0)
            .share_mode((FILE_SHARE_READ | FILE_SHARE_WRITE).0)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0)
            .open(crate::long_path::to_fs(path))?;
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        // This file handle and output buffer are owned by the caller.
        unsafe { GetFileInformationByHandle(HANDLE(file.as_raw_handle()), &mut info) }?;
        Ok(info.nNumberOfLinks == 1 && info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0 == 0)
    }

    pub fn local_cache_available(path: &Path) -> Result<u64> {
        // Never use redirected (including junction) app-data storage.
        for ancestor in path.ancestors().filter(|p| !p.as_os_str().is_empty()) {
            ensure!(
                crate::catalog::current_root_identity(ancestor).is_some(),
                "Index directory ancestry unavailable"
            );
        }
        let drive = path
            .ancestors()
            .last()
            .filter(|p| !p.as_os_str().is_empty())
            .context("Index cache is not on a local drive")?;
        let root = wide(drive);
        ensure!(
            unsafe { GetDriveTypeW(PCWSTR(root.as_ptr())) } == 3,
            "Index cache requires a fixed local disk"
        );
        let path = wide(&crate::long_path::to_fs(path));
        let mut available = 0;
        // Valid UTF-16 path and output for bytes available to this user.
        unsafe { GetDiskFreeSpaceExW(PCWSTR(path.as_ptr()), Some(&mut available), None, None) }?;
        Ok(available)
    }

    /// Lower this dedicated worker's I/O and CPU scheduling priority before
    /// touching a volume. Dropping it restores priority on the same thread.
    pub struct Background(std::marker::PhantomData<std::rc::Rc<()>>);
    impl Background {
        pub fn begin() -> Result<Self> {
            // The pseudo-handle always denotes the calling worker thread.
            unsafe { SetThreadPriority(GetCurrentThread(), THREAD_MODE_BACKGROUND_BEGIN) }?;
            Ok(Self(std::marker::PhantomData))
        }
    }
    impl Drop for Background {
        fn drop(&mut self) {
            // The guard is not Send; end on the original thread.
            let _ = unsafe { SetThreadPriority(GetCurrentThread(), THREAD_MODE_BACKGROUND_END) };
        }
    }
}
#[cfg(windows)]
pub use windows_io::{
    Background, explicit_root, fixed_roots, local_cache_available, single_cache_file,
};

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn explicit_scope_requires_a_literal_absolute_drive_or_share() {
        for approved in [
            r"F:\",
            r"F:\folder",
            r"\\host\share",
            r"\\host\share\directory",
        ] {
            assert!(explicit_path(approved).is_some(), "{approved}");
        }
        for rejected in [
            r"F:",
            r"\Windows",
            r"\\.\PhysicalDrive0",
            r"\\?\C:\Windows",
            r"F:\..\x",
            r"\\host",
            r"x",
            r"C:\a:stream",
        ] {
            assert!(explicit_path(rejected).is_none(), "{rejected}");
        }
    }

    #[test]
    fn registered_directory_stays_on_its_verified_drive() {
        // Native platform paths exercise component containment. A different
        // drive/alias or nested volume mount must not be accepted.
        let root = tempfile::tempdir().unwrap();
        let drive = root.path().join("drive");
        let child = drive.join("ordinary/folder");
        assert!(mounted_drive_contains(&drive, &drive, &child));
        assert!(!mounted_drive_contains(
            &root.path().join("alias"),
            &drive,
            &child
        ));
        assert!(!mounted_drive_contains(
            &drive.join("mounted"),
            &drive,
            &child
        ));
        assert!(!mounted_drive_contains(
            &drive,
            &drive,
            &root.path().join("drive-other")
        ));
    }

    #[cfg(windows)]
    #[test]
    fn explicit_registration_accepts_a_normal_folder_on_direct_mount() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = explicit_root(dir.path().to_str().context("Non-Unicode test path")?)?;
        assert!(root.current());
        assert!(within_path(&root.path, dir.path()) && within_path(dir.path(), &root.path));
        Ok(())
    }

    #[test]
    fn index_walker_is_bounded_and_does_not_read_contents_or_excluded_data() -> Result<()> {
        let temp = tempfile::tempdir()?;
        for folder in ["private-cache", "$Recycle.Bin", "visible"] {
            fs::create_dir(temp.path().join(folder))?;
            fs::write(
                temp.path().join(folder).join("test.txt"),
                "body not indexed",
            )?;
        }
        #[cfg(unix)]
        std::os::unix::fs::symlink("visible", temp.path().join("alias"))?;
        let root = IndexRoot {
            path: temp.path().to_owned(),
            identity: crate::catalog::current_root_identity(temp.path()).unwrap(),
            volume: None,
        };
        let mut seen = Vec::new();
        let summary = walk(
            &root,
            &Exclusions::new(vec![temp.path().join("private-cache")], false),
            || true,
            |e| {
                seen.push(e.relative);
                Ok(())
            },
        )?;
        seen.sort();
        assert_eq!(seen, ["visible", "visible/test.txt"]);
        assert_eq!(summary.observed, 2);
        assert!(walk(&root, &Exclusions::default(), || false, |_| unreachable!()).is_err());
        Ok(())
    }

    #[test]
    fn changed_walk_is_confined_and_missing_paths_are_empty() -> Result<()> {
        let temp = tempfile::tempdir()?;
        fs::create_dir(temp.path().join("scope"))?;
        fs::write(temp.path().join("scope/inside"), "indexed")?;
        fs::write(temp.path().join("sibling"), "not in scope")?;
        let root = IndexRoot {
            path: temp.path().to_owned(),
            identity: crate::catalog::current_root_identity(temp.path()).unwrap(),
            volume: None,
        };
        let mut seen = Vec::new();
        walk_change(
            &root,
            "scope",
            &Exclusions::default(),
            || true,
            |entry| {
                seen.push(entry.relative);
                Ok(())
            },
        )?;
        seen.sort();
        assert_eq!(seen, ["scope", "scope/inside"]);

        let summary = walk_change(
            &root,
            "removed/child",
            &Exclusions::default(),
            || true,
            |_| unreachable!(),
        )?;
        assert_eq!(summary.inaccessible, 0);
        assert_eq!(summary.observed, 0);
        Ok(())
    }
    #[test]
    fn automatic_exclusion_notifications_skip_descendants_not_ambiguous_leaf_files() {
        let root = Path::new("root");
        let cache = root.join("profile/.cache");
        let exclusions = Exclusions::new(vec![cache.clone()], true);
        let journal = notices::Notices::default();
        let before = journal.lease();
        record_notification_paths(
            &journal,
            root,
            &exclusions,
            vec![
                root.join("project/NODE_MODULES/pkg/a.txt"),
                root.join("project/.git/objects/entry"),
                root.join("project/__pycache__/bytecode"),
                cache.join("a"),
                cache.join("x".repeat(4_200)),
            ],
        );
        assert!(before.current());
        record_notification_paths(
            &journal,
            root,
            &exclusions,
            vec![
                root.join("project/.git"), // possible regular file
                root.join("project/node_modules_backup/a"),
            ],
        );
        assert!(!before.current());
        assert_eq!(
            journal.drain().unwrap().1,
            [
                root.join("project/.git"),
                root.join("project/node_modules_backup/a"),
            ]
            .into_iter()
            .collect()
        );
        // Explicit roots still respect manual exclusions, but skip no generic
        // names. An ambiguous path retires the complete lease.
        let journal = notices::Notices::default();
        let explicit = Exclusions::new(vec![cache], false);
        record_notification_paths(
            &journal,
            root,
            &explicit,
            vec![
                root.join("project/.git/objects/entry"),
                root.join("profile/.cache/a"),
            ],
        );
        assert_eq!(
            journal.drain().unwrap().1,
            [root.join("project/.git/objects/entry"),]
                .into_iter()
                .collect()
        );
        record_notification_paths(&journal, root, &explicit, vec![PathBuf::from("outside")]);
        assert!(!journal.lease().current());
        assert!(journal.drain().is_err());
    }

    #[cfg(windows)]
    #[test]
    fn index_file_callback_can_rename_after_batch_verification() -> Result<()> {
        let temp = tempfile::tempdir()?;
        fs::write(temp.path().join("first.txt"), "first")?;
        fs::write(temp.path().join("second.txt"), "second")?;
        let root = IndexRoot {
            path: temp.path().to_owned(),
            identity: crate::catalog::current_root_identity(temp.path()).unwrap(),
            volume: None,
        };
        let mut renamed = false;
        walk(
            &root,
            &Exclusions::default(),
            || true,
            |entry| {
                if !renamed && entry.kind == EntryKind::File {
                    fs::rename(
                        temp.path().join(&entry.relative),
                        temp.path().join("renamed.txt"),
                    )?;
                    renamed = true;
                }
                Ok(())
            },
        )?;
        assert!(renamed);
        assert!(temp.path().join("renamed.txt").exists());
        Ok(())
    }
    #[cfg(windows)]
    #[test]
    fn index_file_batch_honors_exclusions_for_every_sibling() -> Result<()> {
        let temp = tempfile::tempdir()?;
        for index in 0..16 {
            fs::write(temp.path().join(format!("file-{index:02}.txt")), "indexed")?;
        }
        let root = IndexRoot {
            path: temp.path().to_owned(),
            identity: crate::catalog::current_root_identity(temp.path()).unwrap(),
            volume: None,
        };
        let excluded: Vec<_> = (1..16)
            .step_by(2)
            .map(|index| temp.path().join(format!("file-{index:02}.txt")))
            .collect();
        let mut seen = Vec::new();
        walk(
            &root,
            &Exclusions::new(excluded, false),
            || true,
            |entry| {
                seen.push(entry.relative);
                Ok(())
            },
        )?;
        seen.sort();
        let expected: Vec<_> = (0..16)
            .step_by(2)
            .map(|index| format!("file-{index:02}.txt"))
            .collect();
        assert_eq!(seen, expected);
        Ok(())
    }
}
