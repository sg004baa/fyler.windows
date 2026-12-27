//! Read-only filesystem boundary for the separately scheduled filename index.
mod continuity;
mod notices;
#[cfg(windows)]
pub use continuity::PowerNotifications;
pub use continuity::{note_discontinuity, revision};
pub use notices::IndexLease;

use std::fs::{self, ReadDir};
use std::path::{Path, PathBuf};
use std::{collections::BTreeSet, sync::Arc};

use anyhow::{Context, Result, ensure};
use fyler_core::{tree::EntryKind, undo::FileIdentity};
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
}
#[derive(Debug, Default)]
pub struct ScanSummary {
    pub observed: u64,
    pub inaccessible: u64,
}

struct Level {
    relative: String,
    children: ReadDir,
}
/// Bounded-depth walker, one live enumerator per ancestor, no link following,
/// one record per callback and nothing opening files for their contents.
pub fn walk(
    root: &IndexRoot,
    excluded: &[PathBuf],
    mut still_current: impl FnMut() -> bool,
    mut emit: impl FnMut(Entry) -> Result<()>,
) -> Result<ScanSummary> {
    ensure!(root.current(), "Index volume unavailable");
    let mut summary = ScanSummary::default();
    let mut stack = vec![Level {
        relative: String::new(),
        children: fs::read_dir(crate::long_path::to_fs(&root.path))?,
    }];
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
        let absolute = relative
            .split('/')
            .fold(root.path.clone(), |base, part| base.join(part));
        if is_excluded(&absolute, excluded) || (at_root && system_area(name)) {
            continue;
        }
        if !safe_relative(&relative) {
            summary.inaccessible += 1;
            continue;
        }
        let Ok(meta) = fs::symlink_metadata(entry.path()) else {
            summary.inaccessible += 1;
            continue;
        };
        if crate::scan::is_link_or_reparse(&meta) {
            continue;
        }
        let kind = match (meta.is_dir(), meta.is_file()) {
            (true, _) => EntryKind::Dir,
            (_, true) => EntryKind::File,
            _ => continue,
        };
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
            if stack.len() >= 128
                || crate::catalog::current_root_identity(&absolute).as_ref() != Some(&identity)
            {
                summary.inaccessible += 1;
                continue;
            }
            match fs::read_dir(crate::long_path::to_fs(&absolute)) {
                Ok(children) => stack.push(Level {
                    relative: relative.clone(),
                    children,
                }),
                Err(_) => {
                    summary.inaccessible += 1;
                    continue;
                }
            }
        }
        emit(Entry {
            relative,
            kind,
            identity,
        })?;
        summary.observed += 1;
    }
    ensure!(
        still_current() && root.current(),
        "Index volume changed while enumerating"
    );
    Ok(summary)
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

fn is_excluded(path: &Path, excluded: &[PathBuf]) -> bool {
    excluded.iter().any(|root| within_path(path, root))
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

/// Session-only watcher. Buffered path changes may be reconciled only if
/// every generation since the last verified snapshot still exists in order.
pub struct IndexWatch {
    _watcher: RecommendedWatcher,
    journal: Arc<notices::Notices>,
}
impl IndexWatch {
    pub fn start(root: &Path, excluded: Vec<PathBuf>) -> Result<Self> {
        use notify::event::{CreateKind, ModifyKind, RemoveKind};
        let journal = Arc::new(notices::Notices::default());
        let writer = journal.clone();
        let watch_root = root.to_owned();
        let mut watcher =
            notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
                let Ok(event) = event else {
                    writer.record(Err("Windows filesystem watcher reported an error"));
                    return;
                };
                if event.need_rescan() || event.paths.is_empty() || event.paths.len() > 4 {
                    writer.record(Err(
                        "watcher requested rescan or returned an invalid path count",
                    ));
                    return;
                }
                if matches!(
                    event.kind,
                    EventKind::Access(_) | EventKind::Modify(ModifyKind::Data(_))
                ) {
                    return;
                }
                let paths = event
                    .paths
                    .into_iter()
                    .filter(|p| {
                        !is_excluded(p, &excluded)
                            && !p
                                .strip_prefix(&watch_root)
                                .ok()
                                .and_then(|p| p.components().next())
                                .and_then(|p| p.as_os_str().to_str())
                                .is_some_and(system_area)
                    })
                    .collect::<Vec<_>>();
                if paths.is_empty() {
                    return;
                }
                let known = matches!(
                    event.kind,
                    EventKind::Create(CreateKind::File | CreateKind::Any)
                        | EventKind::Remove(RemoveKind::File | RemoveKind::Any)
                        | EventKind::Modify(ModifyKind::Name(_))
                );
                if known
                    && paths
                        .iter()
                        .all(|p| within_path(p, &watch_root) && p.as_os_str().len() <= 4_096)
                {
                    writer.record(Ok(paths));
                } else {
                    writer.record(Err(match event.kind {
                        EventKind::Create(_) | EventKind::Remove(_) => {
                            "unsupported create/remove notification or unverified path"
                        }
                        EventKind::Modify(_) => {
                            "unsupported modify notification or unverified path"
                        }
                        _ => "unknown notification or unverified path",
                    }));
                }
            })
            .context("Index notifications are not available")?;
        watcher.watch(root, RecursiveMode::Recursive)?;
        Ok(Self {
            _watcher: watcher,
            journal,
        })
    }
    pub fn lease(&self) -> IndexLease {
        self.journal.lease()
    }
    pub fn changes_since(&self, prior: &IndexLease) -> Option<(IndexLease, BTreeSet<PathBuf>)> {
        self.checked_changes_since(prior).ok()
    }

    /// Identical fail-closed validation, with a reason for local diagnostics.
    pub fn checked_changes_since(
        &self,
        prior: &IndexLease,
    ) -> std::result::Result<(IndexLease, BTreeSet<PathBuf>), &'static str> {
        self.journal.since(prior)
    }
}
impl Drop for IndexWatch {
    fn drop(&mut self) {
        self.journal.record(Err("notification watcher closed"));
    }
}

/// Turn an absolute OS notification into a scoped relative path without
/// following anything. Ambiguity falls back to a fresh enumeration.
pub fn notification_leaf(root: &IndexRoot, path: &Path) -> Result<String> {
    ensure!(
        within_path(path, &root.path),
        "Index notification outside its observed scope"
    );
    let parts = path
        .components()
        .skip(root.path.components().count())
        .map(|c| match c {
            std::path::Component::Normal(s) => s.to_str(),
            _ => None,
        })
        .collect::<Option<Vec<_>>>()
        .context("Unknown indexed path component")?;
    let name = parts.join("/");
    ensure!(safe_relative(&name), "Unusable index notification path");
    Ok(name)
}

/// Only ordinary file post-images are accepted for bounded reconciliation.
/// Parent/root access, identity and stability are checked by the caller.
pub fn observed_leaf(root: &IndexRoot, relative: &str) -> Result<Option<FileIdentity>> {
    ensure!(safe_relative(relative), "Invalid notified leaf");
    let path = relative
        .split('/')
        .fold(root.path.clone(), |p, c| p.join(c));
    let meta = match fs::symlink_metadata(crate::long_path::to_fs(&path)) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    ensure!(
        meta.is_file() && !crate::scan::is_link_or_reparse(&meta),
        "Notified object needs a full index rebuild"
    );
    let (id, attrs) =
        crate::catalog::current_candidate(&root.path, relative, EntryKind::File, true)
            .context("Notify leaf cannot be checked")?;
    ensure!(
        id.volume == root.identity.volume && !attrs.is_placeholder,
        "Notified object is outside or offline"
    );
    #[cfg(windows)]
    ensure!(
        authoritative_spelling(&path, &id)?,
        "Notified spelling is not authoritative"
    );
    Ok(Some(id))
}

#[cfg(windows)]
fn authoritative_spelling(path: &Path, id: &FileIdentity) -> Result<bool> {
    use std::os::windows::{ffi::OsStringExt, fs::OpenOptionsExt, io::AsRawHandle};
    use windows::Win32::{
        Foundation::HANDLE,
        Storage::FileSystem::{
            FILE_FLAG_OPEN_NO_RECALL, FILE_FLAG_OPEN_REPARSE_POINT, FILE_NAME_NORMALIZED,
            FILE_READ_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE, GetFinalPathNameByHandleW,
        },
    };
    let file = fs::OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES.0)
        .share_mode((FILE_SHARE_READ | FILE_SHARE_WRITE).0)
        .custom_flags((FILE_FLAG_OPEN_NO_RECALL | FILE_FLAG_OPEN_REPARSE_POINT).0)
        .open(crate::long_path::to_fs(path))?;
    let metadata = file.metadata()?;
    ensure!(
        metadata.is_file() && !crate::scan::is_link_or_reparse(&metadata),
        "Notified spelling changed to a non-ordinary object"
    );
    let handle = HANDLE(file.as_raw_handle());
    ensure!(
        &crate::identity::capture_handle_identity(handle)? == id,
        "Notified file changed during spelling validation"
    );
    let mut name = vec![0; 32_768];
    // Query only the name of this metadata handle; do not canonicalize
    // through a different opened file or request any content from a provider.
    let len =
        unsafe { GetFinalPathNameByHandleW(handle, &mut name, FILE_NAME_NORMALIZED) } as usize;
    ensure!(
        len > 0 && len < name.len(),
        "Notified file spelling unavailable"
    );
    let path_from_handle = PathBuf::from(std::ffi::OsString::from_wide(&name[..len]));
    Ok(path_from_handle.file_name() == path.file_name())
}

/// Parse only literal absolute Windows paths. Lexical admission never
/// contacts a drive, resolves a share name, or reads a directory.
/// Pin the exact ordinary local file and every parent across Shell
/// dispatch. This does not promise that another application keeps its own
/// future path accesses bound, or allow a move/delete through this ticket.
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
            let location = crate::drives::VolumeLocation::capture(&path)?;
            ensure!(
                location.mounted_paths()?.iter().any(|bound| is_excluded(
                    &path,
                    std::slice::from_ref(bound)
                ) && is_excluded(
                    bound,
                    std::slice::from_ref(&path)
                )),
                "Aliased drives and redirected folders are not indexed"
            );
            Some(location.volume_device())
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
            &[temp.path().join("private-cache")],
            || true,
            |e| {
                seen.push(e.relative);
                Ok(())
            },
        )?;
        seen.sort();
        assert_eq!(seen, ["visible", "visible/test.txt"]);
        assert_eq!(summary.observed, 2);
        assert!(walk(&root, &[], || false, |_| unreachable!()).is_err());
        Ok(())
    }
}
