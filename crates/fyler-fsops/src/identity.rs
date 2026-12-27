//! undo receipt用の実体識別子と属性fingerprint採取。

use std::collections::HashSet;
use std::fs;
use std::path::Path;

use anyhow::Context;
use fyler_core::path::TreePath;
use fyler_core::tree::EntryKind;
use fyler_core::undo::{FileIdentity, Fingerprint, ManifestEntry};

/// 実体識別子を採取する。symlinkは辿らず、link自身のidentityを返す。
pub fn capture_identity(path: &Path) -> anyhow::Result<FileIdentity> {
    capture_identity_impl(path)
        .with_context(|| format!("Failed to capture object identity: {}", path.display()))
}

/// Identifies an ordinary directory for interrupted-move recovery. On Windows
/// this uses the existing fixed NTFS check and rejects redirected ancestors.
#[cfg(windows)]
pub fn capture_move_parent(path: &Path) -> anyhow::Result<FileIdentity> {
    crate::apply::fixture_rename::LocalDirectory::open(&crate::long_path::from_fs(path))?.identity()
}

#[cfg(not(windows))]
pub fn capture_move_parent(path: &Path) -> anyhow::Result<FileIdentity> {
    anyhow::ensure!(path.is_absolute(), "An absolute move parent is required");
    for ancestor in path.ancestors() {
        anyhow::ensure!(
            fs::symlink_metadata(ancestor)?.is_dir(),
            "The move parent path must contain ordinary directories"
        );
    }
    capture_identity(path)
}

/// Reads identity and attributes from one observation. Only a missing leaf is
/// equivalent to absence, so other file types and access errors stay unknown.
pub fn observe_move_file(path: &Path) -> anyhow::Result<Option<(FileIdentity, Fingerprint)>> {
    let Some((identity, metadata)) = inspect_move_leaf(path)? else {
        return Ok(None);
    };
    anyhow::ensure!(
        metadata.is_file() && !crate::scan::is_link_or_reparse(&metadata),
        "The move entry is not an ordinary file"
    );
    let mtime = metadata.modified()?;
    // The save journal's timestamp encoding uses UNIX_EPOCH as its origin.
    mtime.duration_since(std::time::UNIX_EPOCH)?;
    Ok(Some((
        identity,
        Fingerprint {
            kind: EntryKind::File,
            size: Some(metadata.len()),
            mtime: Some(mtime),
            link_target: None,
        },
    )))
}

#[cfg(windows)]
fn inspect_move_leaf(path: &Path) -> anyhow::Result<Option<(FileIdentity, fs::Metadata)>> {
    use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
    use windows::Win32::{
        Foundation::HANDLE,
        Storage::FileSystem::{
            FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
            FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
        },
    };
    let file = match fs::OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES.0)
        .share_mode((FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE).0)
        .custom_flags((FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS).0)
        .open(crate::long_path::to_fs(path))
    {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let identity = capture_handle_identity(HANDLE(file.as_raw_handle()))?;
    Ok(Some((identity, file.metadata()?)))
}

#[cfg(unix)]
fn inspect_move_leaf(path: &Path) -> anyhow::Result<Option<(FileIdentity, fs::Metadata)>> {
    use std::os::unix::fs::MetadataExt;
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let identity = FileIdentity {
        volume: metadata.dev(),
        file: u128::from(metadata.ino()),
    };
    Ok(Some((identity, metadata)))
}

#[cfg(not(any(unix, windows)))]
fn inspect_move_leaf(_path: &Path) -> anyhow::Result<Option<(FileIdentity, fs::Metadata)>> {
    anyhow::bail!("Identifying a move entry is not supported on this platform")
}

#[cfg(windows)]
fn capture_identity_impl(path: &Path) -> anyhow::Result<FileIdentity> {
    use std::os::windows::ffi::OsStrExt;

    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::Storage::FileSystem::{
        CreateFileW, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
        FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
    };
    use windows::core::PCWSTR;

    struct OwnedHandle(HANDLE);

    impl Drop for OwnedHandle {
        fn drop(&mut self) {
            let _ = unsafe { CloseHandle(self.0) };
        }
    }

    let fs_path = crate::long_path::to_fs(path);
    let wide_path: Vec<u16> = fs_path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let handle = unsafe {
        CreateFileW(
            PCWSTR::from_raw(wide_path.as_ptr()),
            FILE_READ_ATTRIBUTES.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
            None,
        )
    }?;
    let handle = OwnedHandle(handle);

    capture_handle_identity(handle.0)
}

#[cfg(windows)]
pub(crate) fn capture_handle_identity(
    handle: windows::Win32::Foundation::HANDLE,
) -> anyhow::Result<FileIdentity> {
    use std::{ffi::c_void, mem::size_of};
    use windows::Win32::Storage::FileSystem::{
        FILE_ID_INFO, FileIdInfo, GetFileInformationByHandleEx,
    };

    let mut info = FILE_ID_INFO::default();
    unsafe {
        GetFileInformationByHandleEx(
            handle,
            FileIdInfo,
            (&raw mut info).cast::<c_void>(),
            size_of::<FILE_ID_INFO>() as u32,
        )
    }?;

    Ok(FileIdentity {
        volume: info.VolumeSerialNumber,
        file: u128::from_le_bytes(info.FileId.Identifier),
    })
}

#[cfg(unix)]
fn capture_identity_impl(path: &Path) -> anyhow::Result<FileIdentity> {
    use std::os::unix::fs::MetadataExt;

    let metadata = fs::symlink_metadata(crate::long_path::to_fs(path))?;
    Ok(FileIdentity {
        volume: metadata.dev(),
        file: u128::from(metadata.ino()),
    })
}

#[cfg(not(any(unix, windows)))]
fn capture_identity_impl(path: &Path) -> anyhow::Result<FileIdentity> {
    let _ = path;
    anyhow::bail!("Capturing object identity is not supported on this platform")
}

/// 属性のみのfingerprintを採取する。内容は読まない(placeholder hydration防止)。
///
/// Fileはsize+mtime、Dirは両方None、Symlinkは`read_link`したlink targetを記録する。
pub fn capture_fingerprint(path: &Path) -> anyhow::Result<Fingerprint> {
    let fs_path = crate::long_path::to_fs(path);
    let metadata = fs::symlink_metadata(&fs_path)
        .with_context(|| format!("Failed to get metadata for fingerprint: {}", path.display()))?;
    let kind = crate::scan::kind_from_metadata(&metadata);
    match kind {
        EntryKind::File => Ok(Fingerprint {
            kind,
            size: Some(metadata.len()),
            mtime: metadata.modified().ok(),
            link_target: None,
        }),
        EntryKind::Dir => Ok(Fingerprint {
            kind,
            size: None,
            mtime: None,
            link_target: None,
        }),
        EntryKind::Symlink => {
            Ok(Fingerprint {
                kind,
                size: None,
                mtime: None,
                link_target: Some(fs::read_link(&fs_path).with_context(|| {
                    format!("Failed to read symlink target: {}", path.display())
                })?),
            })
        }
    }
}

/// ディレクトリ子孫のmanifestを採取する。symlinkへは潜らない。
///
/// `rel_path`は`/`区切り・ソート済みの決定的順序で返す。非UTF-8名はErr。
pub fn capture_manifest(dir: &Path) -> anyhow::Result<Vec<ManifestEntry>> {
    let mut entries = Vec::new();
    visit_manifest_entries(dir, &mut Vec::new(), &mut |_, entry| {
        entries.push(entry);
        Ok(())
    })?;
    entries.sort_by(|left, right| left.rel_path.cmp(&right.rel_path));
    Ok(entries)
}

/// A read-only snapshot used to reject recursive save retries when the
/// directory or its contents changed. Windows starts from a fixed NTFS path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SaveDirectorySnapshot {
    root: FileIdentity,
    entries: Vec<(ManifestEntry, FileIdentity)>,
}

impl SaveDirectorySnapshot {
    /// Project a confirmed same-volume rename at paths relative to the snapshot.
    pub fn record_file_move(&mut self, from: &TreePath, to: &TreePath) -> Option<()> {
        let index = self.entry_index(&from.to_string()).ok()?;
        if self.entries[index].0.kind != EntryKind::File {
            return None;
        }
        let path = to.to_string();
        let destination = self.entry_index(&path).err()?;
        let (mut entry, identity) = self.entries.remove(index);
        entry.rel_path = path;
        self.entries.insert(
            destination - usize::from(index < destination),
            (entry, identity),
        );
        Some(())
    }

    /// Project a confirmed copy using the destination identity and attributes.
    pub fn record_file_copy(
        &mut self,
        to: &TreePath,
        identity: &FileIdentity,
        post: &Fingerprint,
    ) -> Option<()> {
        if post.kind != EntryKind::File || identity.volume != self.root.volume {
            return None;
        }
        let rel_path = to.to_string();
        let index = self.entry_index(&rel_path).err()?;
        let entry = ManifestEntry {
            rel_path,
            kind: post.kind,
            size: post.size,
            mtime: post.mtime,
        };
        self.entries.insert(index, (entry, identity.clone()));
        Some(())
    }

    fn entry_index(&self, path: &str) -> Result<usize, usize> {
        self.entries
            .binary_search_by(|(entry, _)| entry.rel_path.as_str().cmp(path))
    }

    /// The current tree may lack only entries removed by confirmed deletes.
    /// Paths are relative to this snapshot's directory.
    pub fn matches_after_deletes(&self, current: &Self, removed: &[TreePath]) -> bool {
        if removed.is_empty() {
            return self == current;
        }
        let removed: HashSet<_> = removed.iter().map(ToString::to_string).collect();
        self.root == current.root
            && self
                .entries
                .iter()
                .filter(|(entry, _)| {
                    let path = &entry.rel_path;
                    !removed.contains(path)
                        && !path
                            .match_indices('/')
                            .any(|(index, _)| removed.contains(&path[..index]))
                })
                .eq(&current.entries)
    }
}

pub fn capture_save_directory(dir: &Path) -> anyhow::Result<SaveDirectorySnapshot> {
    let root = capture_move_parent(dir)?;
    let mut entries = Vec::new();
    visit_manifest_entries(dir, &mut Vec::new(), &mut |path, entry| {
        let identity = match entry.kind {
            EntryKind::Dir => {
                let (identity, metadata) = inspect_move_leaf(path)?.with_context(|| {
                    format!("Directory disappeared while checking {}", path.display())
                })?;
                anyhow::ensure!(
                    metadata.is_dir() && !crate::scan::is_link_or_reparse(&metadata),
                    "Directory changed type while checking {}",
                    path.display()
                );
                identity
            }
            EntryKind::File => {
                let (identity, fingerprint) = observe_move_file(path)?.with_context(|| {
                    format!("File disappeared while checking {}", path.display())
                })?;
                anyhow::ensure!(
                    fingerprint.size == entry.size && fingerprint.mtime == entry.mtime,
                    "File changed while checking {}",
                    path.display()
                );
                identity
            }
            EntryKind::Symlink => anyhow::bail!("Cannot verify recursive save across a link"),
        };
        anyhow::ensure!(
            identity.volume == root.volume,
            "Directory contains another volume"
        );
        entries.push((entry, identity));
        Ok(())
    })?;
    anyhow::ensure!(
        capture_move_parent(dir)? == root,
        "Directory changed during snapshot"
    );
    entries.sort_by(|(left, _), (right, _)| left.rel_path.cmp(&right.rel_path));
    Ok(SaveDirectorySnapshot { root, entries })
}

fn visit_manifest_entries(
    directory: &Path,
    relative: &mut Vec<String>,
    visit: &mut impl FnMut(&Path, ManifestEntry) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let read_dir = fs::read_dir(crate::long_path::to_fs(directory)).with_context(|| {
        format!(
            "Failed to enumerate directory for manifest: {}",
            directory.display()
        )
    })?;
    for entry in read_dir {
        let entry = entry.with_context(|| {
            format!(
                "Failed to get directory entry for manifest: {}",
                directory.display()
            )
        })?;
        let name = entry.file_name();
        let name = name.to_str().with_context(|| {
            format!(
                "Manifest contains a name that cannot be represented as UTF-8: {}",
                entry.path().display()
            )
        })?;
        let path = entry.path();
        let metadata = fs::symlink_metadata(crate::long_path::to_fs(&path)).with_context(|| {
            format!(
                "Failed to get metadata for manifest entry: {}",
                path.display()
            )
        })?;
        let kind = crate::scan::kind_from_metadata(&metadata);

        relative.push(name.to_owned());
        visit(
            &path,
            ManifestEntry {
                rel_path: relative.join("/"),
                kind,
                size: (kind != EntryKind::Dir).then_some(metadata.len()),
                mtime: (kind != EntryKind::Dir)
                    .then(|| metadata.modified().ok())
                    .flatten(),
            },
        )?;

        if kind == EntryKind::Dir {
            visit_manifest_entries(&path, relative, visit)?;
        }
        relative.pop();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::time::SystemTime;

    use tempfile::tempdir;

    use super::*;

    #[test]
    fn identity_is_stable_for_same_file_and_rename() {
        let root = tempdir().unwrap();
        let first = root.path().join("first.txt");
        let renamed = root.path().join("renamed.txt");
        let other = root.path().join("other.txt");
        fs::write(&first, b"first").unwrap();
        fs::write(&other, b"other").unwrap();

        let before = capture_identity(&first).unwrap();
        assert_eq!(capture_identity(&first).unwrap(), before);
        assert_ne!(capture_identity(&other).unwrap(), before);

        fs::rename(&first, &renamed).unwrap();
        assert_eq!(capture_identity(&renamed).unwrap(), before);
    }

    #[test]
    fn fingerprint_records_file_and_directory_attributes_without_content() {
        let root = tempdir().unwrap();
        let file = root.path().join("file.txt");
        let dir = root.path().join("dir");
        fs::write(&file, b"hello").unwrap();
        fs::create_dir(&dir).unwrap();

        let file_fp = capture_fingerprint(&file).unwrap();
        assert_eq!(file_fp.kind, EntryKind::File);
        assert_eq!(file_fp.size, Some(5));
        assert!(matches!(file_fp.mtime, Some(time) if time <= SystemTime::now()));
        assert_eq!(file_fp.link_target, None);

        let dir_fp = capture_fingerprint(&dir).unwrap();
        assert_eq!(dir_fp.kind, EntryKind::Dir);
        assert_eq!(dir_fp.size, None);
        assert_eq!(dir_fp.mtime, None);
        assert_eq!(dir_fp.link_target, None);
    }

    #[cfg(unix)]
    #[test]
    fn fingerprint_records_symlink_target_without_descending() {
        use std::path::PathBuf;

        let root = tempdir().unwrap();
        fs::write(root.path().join("target.txt"), b"target").unwrap();
        let link = root.path().join("link.txt");
        std::os::unix::fs::symlink("target.txt", &link).unwrap();

        let fingerprint = capture_fingerprint(&link).unwrap();

        assert_eq!(fingerprint.kind, EntryKind::Symlink);
        assert_eq!(fingerprint.size, None);
        assert_eq!(fingerprint.mtime, None);
        assert_eq!(fingerprint.link_target, Some(PathBuf::from("target.txt")));
    }

    #[test]
    fn manifest_records_nested_entries_in_deterministic_order() {
        let root = tempdir().unwrap();
        let dir = root.path().join("dir");
        fs::create_dir(&dir).unwrap();
        fs::create_dir(dir.join("nested")).unwrap();
        fs::write(dir.join("z.txt"), b"zz").unwrap();
        fs::write(dir.join("nested/a.txt"), b"a").unwrap();

        let manifest = capture_manifest(&dir).unwrap();
        let paths = manifest
            .iter()
            .map(|entry| (entry.rel_path.as_str(), entry.kind, entry.size))
            .collect::<Vec<_>>();

        assert_eq!(
            paths,
            [
                ("nested", EntryKind::Dir, None),
                ("nested/a.txt", EntryKind::File, Some(1)),
                ("z.txt", EntryKind::File, Some(2)),
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn manifest_records_symlink_itself_without_descending() {
        let root = tempdir().unwrap();
        let dir = root.path().join("dir");
        let outside = root.path().join("outside");
        fs::create_dir(&dir).unwrap();
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("child.txt"), b"child").unwrap();
        std::os::unix::fs::symlink("../outside", dir.join("link")).unwrap();

        let manifest = capture_manifest(&dir).unwrap();

        assert_eq!(manifest.len(), 1);
        assert_eq!(manifest[0].rel_path, "link");
        assert_eq!(manifest[0].kind, EntryKind::Symlink);
    }
}
