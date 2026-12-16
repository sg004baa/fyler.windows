//! Read-only filesystem boundary for the separately scheduled filename index.
use std::fs::{self, ReadDir};
use std::path::{Path, PathBuf};
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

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
        if crate::catalog::current_root_identity(&self.path).as_ref() != Some(&self.identity) {
            return false;
        }
        #[cfg(windows)]
        if let Some(expected) = &self.volume {
            return crate::drives::VolumeLocation::capture(&self.path)
                .is_ok_and(|location| &location.volume_device() == expected);
        }
        true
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

fn is_excluded(path: &Path, excluded: &[PathBuf]) -> bool {
    excluded.iter().any(|p| {
        #[cfg(windows)]
        {
            let p = crate::long_path::from_fs(p);
            let path = crate::long_path::from_fs(path);
            let mut parts = path.components();
            p.components().all(|c| {
                parts
                    .next()
                    .is_some_and(|a| same_component(a.as_os_str(), c.as_os_str()))
            })
        }
        #[cfg(not(windows))]
        {
            path.starts_with(p)
        }
    })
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

/// Session-only conservatively invalidating watcher. Ambiguous events,
/// overflow/rescan and watcher loss must never refresh the last good lease.
pub struct IndexWatch {
    _watcher: RecommendedWatcher,
    epoch: Arc<AtomicU64>,
}
impl IndexWatch {
    pub fn start(root: &Path, excluded: Vec<PathBuf>) -> Result<Self> {
        let epoch = Arc::new(AtomicU64::new(1));
        let advance = epoch.clone();
        let watch_root = root.to_owned();
        let mut watcher =
            notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
                let invalidate = event.map_or(true, |e| {
                    if e.need_rescan() || e.paths.is_empty() {
                        return true;
                    }
                    if matches!(
                        e.kind,
                        EventKind::Access(_)
                            | EventKind::Modify(notify::event::ModifyKind::Data(_))
                    ) {
                        return false;
                    }
                    e.paths.iter().any(|p| {
                        !is_excluded(p, &excluded)
                            && !p
                                .strip_prefix(&watch_root)
                                .ok()
                                .and_then(|p| p.components().next())
                                .and_then(|p| p.as_os_str().to_str())
                                .is_some_and(system_area)
                    })
                });
                if invalidate {
                    advance.fetch_add(1, Ordering::AcqRel);
                }
            })
            .context("Index notifications are not available")?;
        watcher.watch(root, RecursiveMode::Recursive)?;
        Ok(Self {
            _watcher: watcher,
            epoch,
        })
    }
    pub fn epoch(&self) -> u64 {
        self.epoch.load(Ordering::Acquire)
    }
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
pub use windows_io::{Background, fixed_roots, local_cache_available, single_cache_file};

#[cfg(test)]
mod tests {
    use super::*;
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
