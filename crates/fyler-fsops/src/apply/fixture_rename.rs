//! Handle-bound namespace changes on fixed local NTFS.

use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    mem::{align_of, offset_of, size_of},
    os::windows::{ffi::OsStrExt, fs::OpenOptionsExt, io::AsRawHandle},
    path::{Component, Path, PathBuf, Prefix},
};

use anyhow::{Context, ensure};
use fyler_core::{
    operation_host::{ApprovedRequest, CONTENT, FixtureIdentity, FixtureName, Observation},
    tree::EntryKind,
    undo::{FileIdentity, Fingerprint},
};
use windows::Win32::{
    Foundation::{GENERIC_READ, HANDLE},
    Storage::FileSystem::{
        FILE_ATTRIBUTE_REPARSE_POINT, FILE_ATTRIBUTE_TAG_INFO, FILE_FLAG_BACKUP_SEMANTICS,
        FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES, FILE_RENAME_INFO, FILE_SHARE_READ,
        FILE_SHARE_WRITE, FILE_STANDARD_INFO, FILE_TRAVERSE, FileAttributeTagInfo, FileRenameInfo,
        FileStandardInfo, GetDriveTypeW, GetFileInformationByHandleEx,
        GetVolumeInformationByHandleW, SetFileInformationByHandle,
    },
};
use windows::core::PCWSTR;

use crate::{identity::capture_handle_identity, long_path};

const DRIVE_FIXED: u32 = 3;
const DELETE_ACCESS: u32 = 0x0001_0000;

/// Holds each path component open without delete sharing so the path cannot be redirected
/// by renaming a parent. Reparse points are opened for inspection and rejected.
#[derive(Debug)]
pub struct LocalDirectory {
    path: PathBuf,
    handles: Vec<File>,
}

impl LocalDirectory {
    pub fn supports_volume(path: &Path) -> anyhow::Result<bool> {
        let path = long_path::from_fs(path);
        let Some(Component::Prefix(drive)) = path.components().next() else {
            return Ok(false);
        };
        if !matches!(drive.kind(), Prefix::Disk(_)) || !path.is_absolute() {
            return Ok(false);
        }
        let mut root = PathBuf::from(drive.as_os_str());
        root.push(r"\");
        let wide: Vec<_> = root.as_os_str().encode_wide().chain([0]).collect();
        if unsafe { GetDriveTypeW(PCWSTR(wide.as_ptr())) } != DRIVE_FIXED {
            return Ok(false);
        }
        is_ntfs(handle(&open_directory(&root)?))
    }

    pub fn open(path: &Path) -> anyhow::Result<Self> {
        let mut components = path.components();
        let Some(Component::Prefix(drive)) = components.next() else {
            anyhow::bail!("fixture must be on an absolute local drive path");
        };
        ensure!(
            matches!(drive.kind(), Prefix::Disk(_)),
            "fixture must be on a local drive"
        );
        ensure!(
            components.next() == Some(Component::RootDir),
            "absolute fixture path required"
        );
        let mut current = PathBuf::from(drive.as_os_str());
        current.push(r"\");
        let wide: Vec<_> = current.as_os_str().encode_wide().chain([0]).collect();
        ensure!(
            unsafe { GetDriveTypeW(PCWSTR(wide.as_ptr())) } == DRIVE_FIXED,
            "fixture requires a fixed local drive"
        );
        let mut handles = vec![open_directory(&current)?];
        for component in components {
            let Component::Normal(name) = component else {
                anyhow::bail!("invalid fixture path component");
            };
            current.push(name);
            handles.push(open_directory(&current)?);
        }
        let directory = Self {
            path: current,
            handles,
        };
        ensure!(is_ntfs(directory.handle())?, "fixture requires NTFS");
        Ok(directory)
    }

    fn handle(&self) -> HANDLE {
        handle(
            self.handles
                .last()
                .expect("at least the volume root is opened"),
        )
    }

    pub fn identity(&self) -> anyhow::Result<FileIdentity> {
        capture_handle_identity(self.handle())
    }

    pub fn open_approved(path: &Path, identity: &FileIdentity) -> anyhow::Result<Self> {
        let directory = Self::open(&long_path::from_fs(path))?;
        ensure!(
            directory.identity()? == *identity,
            "Approved directory changed"
        );
        Ok(directory)
    }

    pub fn create_fixture(&self) -> anyhow::Result<FixtureIdentity> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(long_path::to_fs(
                &self.path.join(FixtureName::Original.as_str()),
            ))?;
        file.write_all(CONTENT)?;
        file.sync_all()?;
        drop(file);
        self.capture_fixture()
    }

    pub fn open_journal(&self, initialize: bool) -> anyhow::Result<File> {
        let journal = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(initialize)
            .share_mode(FILE_SHARE_READ.0)
            .custom_flags((FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS).0)
            .open(long_path::to_fs(&self.path.join("fixture-v1.log")))
            .context("open fixture journal")?;
        let (attributes, standard) = file_info(&journal)?;
        ensure!(
            !standard.Directory
                && !standard.DeletePending
                && standard.NumberOfLinks == 1
                && attributes.FileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0 == 0,
            "fixture journal is not an ordinary file"
        );
        Ok(journal)
    }

    pub fn capture_fixture(&self) -> anyhow::Result<FixtureIdentity> {
        let file = self.open_candidate(FixtureName::Original, false)?;
        let identity = FixtureIdentity {
            parent: self.identity()?,
            file: capture_handle_identity(handle(&file))?,
        };
        ensure!(
            matches_fixture(&file, &identity.file)?,
            "invalid fixture file"
        );
        Ok(identity)
    }

    pub fn observe(
        &self,
        name: FixtureName,
        identity: &FixtureIdentity,
    ) -> anyhow::Result<Observation> {
        ensure!(
            self.identity()? == identity.parent,
            "fixture parent identity changed"
        );
        match self.open_candidate(name, false) {
            Ok(file) if matches_fixture(&file, &identity.file)? => Ok(Observation::Fixture),
            Ok(_) => Ok(Observation::Other),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Observation::Missing),
            Err(e) => Err(e.into()),
        }
    }

    pub fn rename(&self, approved: &ApprovedRequest) -> anyhow::Result<()> {
        let (source, destination) = approved.plan.action.names();
        let identity = &approved.plan.identity;
        ensure!(
            self.identity()? == identity.parent,
            "fixture parent identity changed"
        );
        ensure!(
            self.observe(destination, identity)? == Observation::Missing,
            "fixture destination exists"
        );
        let file = self
            .open_candidate(source, true)
            .context("open approved fixture source")?;
        ensure!(
            matches_fixture(&file, &identity.file)?,
            "fixture source changed"
        );
        rename_by_handle(handle(&file), &self.path.join(destination.as_str()))?;
        Ok(())
    }

    fn open_candidate(&self, name: FixtureName, delete: bool) -> io::Result<File> {
        let mut options = OpenOptions::new();
        options
            .read(true)
            .share_mode(FILE_SHARE_READ.0)
            .custom_flags((FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS).0);
        if delete {
            options.access_mode(GENERIC_READ.0 | DELETE_ACCESS);
        }
        options.open(long_path::to_fs(&self.path.join(name.as_str())))
    }
}

fn is_ntfs(handle: HANDLE) -> anyhow::Result<bool> {
    let mut filesystem = [0; 16];
    unsafe {
        GetVolumeInformationByHandleW(handle, None, None, None, None, Some(&mut filesystem))
    }?;
    Ok(filesystem.starts_with(&[78, 84, 70, 83, 0]))
}

/// Keeps the identities used for approval live until a no-replace rename finishes.
pub struct PinnedRename {
    _source_parent: LocalDirectory,
    _destination_parent: LocalDirectory,
    source: File,
    destination: PathBuf,
    evidence: (FileIdentity, Fingerprint),
    case_only: bool,
}

impl PinnedRename {
    pub fn open(
        source: &Path,
        destination: &Path,
        parents: (&FileIdentity, &FileIdentity),
        approved: (&FileIdentity, &Fingerprint),
    ) -> anyhow::Result<Self> {
        let source_parent = LocalDirectory::open(&long_path::from_fs(
            source.parent().context("Missing source parent")?,
        ))?;
        let destination_parent = LocalDirectory::open(&long_path::from_fs(
            destination.parent().context("Missing destination parent")?,
        ))?;
        ensure!(
            &source_parent.identity()? == parents.0
                && &destination_parent.identity()? == parents.1
                && [parents.0.volume, parents.1.volume]
                    .into_iter()
                    .all(|volume| volume == approved.0.volume),
            "Approved rename parents changed"
        );
        let case_only = source.parent() == destination.parent()
            && source
                .file_name()
                .zip(destination.file_name())
                .is_some_and(|(from, to)| {
                    from != to
                        && from.to_string_lossy().to_lowercase()
                            == to.to_string_lossy().to_lowercase()
                });
        let source =
            open_verified_entry(source, approved, true).context("Open approved rename source")?;
        Ok(Self {
            _source_parent: source_parent,
            _destination_parent: destination_parent,
            source,
            destination: destination.to_path_buf(),
            evidence: (approved.0.clone(), approved.1.clone()),
            case_only,
        })
    }

    pub(super) fn execute(self) -> anyhow::Result<(FileIdentity, Fingerprint)> {
        rename_by_handle(handle(&self.source), &self.destination)
            .with_context(|| format!("Rename approved object to {}", self.destination.display()))?;
        Ok(self.evidence)
    }

    pub(super) fn is_case_only(&self) -> bool {
        self.case_only
    }
}

/// Hold the parent chain and an approved source open while a path-based reader
/// uses it. Opening for read access makes Windows enforce sharing for this
/// handle while other readers can still copy or enumerate the entry.
pub struct PinnedRead {
    parent: LocalDirectory,
    entry: File,
    path: PathBuf,
    evidence: (FileIdentity, Fingerprint),
}

impl PinnedRead {
    pub fn open(
        path: &Path,
        parent: &FileIdentity,
        approved: (&FileIdentity, &Fingerprint),
    ) -> anyhow::Result<Self> {
        let directory = LocalDirectory::open(&long_path::from_fs(
            path.parent().context("Missing approved parent")?,
        ))?;
        ensure!(
            directory.identity()? == *parent && parent.volume == approved.0.volume,
            "Approved parent changed"
        );
        let entry = open_verified_entry(path, approved, false)?;
        Ok(Self {
            parent: directory,
            entry,
            path: path.to_path_buf(),
            evidence: (approved.0.clone(), approved.1.clone()),
        })
    }

    pub(super) fn stage(self, destination: &Path) -> anyhow::Result<PinnedStage> {
        let Self {
            parent,
            entry,
            path,
            evidence,
        } = self;
        let staging_dir = destination.parent().context("Missing staging directory")?;
        ensure!(
            staging_dir.parent() == path.parent() && destination.file_name() == path.file_name(),
            "The staging path must be next to the approved entry"
        );
        let directory = LocalDirectory::open(&long_path::from_fs(staging_dir))?;
        ensure!(
            directory.identity()?.volume == evidence.0.volume,
            "The staging directory changed volumes"
        );
        // Acquiring DELETE requires releasing the backup/read handle. Compare
        // evidence again on the handle which will perform the actual rename.
        drop(entry);
        super::fault_point("pin_for_staging", &path)?;
        let source = open_verified_entry(&path, (&evidence.0, &evidence.1), true)?;
        rename_by_handle(handle(&source), destination)
            .context("Stage the approved object by its handle")?;
        Ok(PinnedStage {
            _parent: parent,
            _directory: directory,
            source,
            evidence,
        })
    }
}

#[derive(Debug)]
pub(super) struct PinnedStage {
    _parent: LocalDirectory,
    _directory: LocalDirectory,
    source: File,
    evidence: (FileIdentity, Fingerprint),
}

impl PinnedStage {
    pub(super) fn restore(&self, original: &Path) -> anyhow::Result<()> {
        rename_by_handle(handle(&self.source), original)
            .context("Return the approved object by its handle")
    }

    pub(super) fn recycle(self, staged: &Path) -> anyhow::Result<()> {
        let Self {
            _parent,
            _directory,
            source,
            evidence,
        } = self;
        // Shell recycling needs its own DELETE handle. Keep the generated
        // staging directory pinned throughout the handoff.
        drop(source);
        drop(open_verified_entry(
            staged,
            (&evidence.0, &evidence.1),
            false,
        )?);
        crate::recycle::delete_to_recycle_bin(staged)
    }
}

fn open_verified_entry(
    path: &Path,
    approved: (&FileIdentity, &Fingerprint),
    delete: bool,
) -> anyhow::Result<File> {
    let access = if delete {
        FILE_READ_ATTRIBUTES.0 | DELETE_ACCESS
    } else {
        GENERIC_READ.0
    };
    let entry = OpenOptions::new()
        .access_mode(access)
        .share_mode(FILE_SHARE_READ.0)
        .custom_flags((FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS).0)
        .open(long_path::to_fs(path))
        .with_context(|| format!("Open approved entry {}", path.display()))?;
    let metadata = entry.metadata()?;
    let kind = crate::scan::kind_from_metadata(&metadata);
    let matches_attributes = match kind {
        EntryKind::Dir => true,
        EntryKind::File => {
            Some(metadata.len()) == approved.1.size && metadata.modified().ok() == approved.1.mtime
        }
        EntryKind::Symlink => {
            fs::read_link(long_path::to_fs(path)).ok().as_ref() == approved.1.link_target.as_ref()
        }
    };
    ensure!(
        &capture_handle_identity(handle(&entry))? == approved.0
            && kind == approved.1.kind
            && matches_attributes,
        "Approved entry changed: {}",
        path.display()
    );
    Ok(entry)
}

fn open_directory(path: &Path) -> anyhow::Result<File> {
    let file = OpenOptions::new()
        .access_mode((FILE_READ_ATTRIBUTES | FILE_TRAVERSE).0)
        .share_mode((FILE_SHARE_READ | FILE_SHARE_WRITE).0)
        .custom_flags((FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS).0)
        .open(long_path::to_fs(path))
        .with_context(|| format!("open fixture ancestor {}", path.display()))?;
    let (attributes, standard) = file_info(&file)?;
    ensure!(
        standard.Directory
            && !standard.DeletePending
            && attributes.FileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0 == 0,
        "fixture ancestor is not an ordinary directory: {}",
        path.display()
    );
    Ok(file)
}

fn matches_fixture(file: &File, identity: &FileIdentity) -> anyhow::Result<bool> {
    let (attributes, standard) = file_info(file)?;
    if standard.Directory
        || standard.DeletePending
        || standard.NumberOfLinks != 1
        || standard.EndOfFile != CONTENT.len() as i64
        || attributes.FileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0
        || capture_handle_identity(handle(file))? != *identity
    {
        return Ok(false);
    }
    let mut bytes = Vec::with_capacity(CONTENT.len());
    file.take(CONTENT.len() as u64 + 1)
        .read_to_end(&mut bytes)?;
    Ok(bytes == CONTENT)
}

fn file_info(file: &File) -> anyhow::Result<(FILE_ATTRIBUTE_TAG_INFO, FILE_STANDARD_INFO)> {
    let mut tag = FILE_ATTRIBUTE_TAG_INFO::default();
    let mut standard = FILE_STANDARD_INFO::default();
    unsafe {
        GetFileInformationByHandleEx(
            handle(file),
            FileAttributeTagInfo,
            (&raw mut tag).cast(),
            size_of::<FILE_ATTRIBUTE_TAG_INFO>() as u32,
        )?;
        GetFileInformationByHandleEx(
            handle(file),
            FileStandardInfo,
            (&raw mut standard).cast(),
            size_of::<FILE_STANDARD_INFO>() as u32,
        )?;
    }
    Ok((tag, standard))
}

fn handle(file: &File) -> HANDLE {
    HANDLE(file.as_raw_handle())
}

fn rename_by_handle(source: HANDLE, destination: &Path) -> windows::core::Result<()> {
    const {
        assert!(align_of::<usize>() >= align_of::<FILE_RENAME_INFO>());
    }
    let name: Vec<u16> = long_path::to_fs(destination)
        .as_os_str()
        .encode_wide()
        .chain([0])
        .collect();
    let offset = offset_of!(FILE_RENAME_INFO, FileName);
    let size = (offset + name.len() * size_of::<u16>()).max(size_of::<FILE_RENAME_INFO>());
    let mut buffer = vec![0usize; size.div_ceil(size_of::<usize>())];
    let info = buffer.as_mut_ptr().cast::<FILE_RENAME_INFO>();
    // The buffer is aligned, zeroed, and long enough for the header and inline wide name.
    // Zero flags request no replacement. The destination's ancestors are held open by the caller.
    unsafe {
        (*info).FileNameLength = ((name.len() - 1) * size_of::<u16>()) as u32;
        std::ptr::copy_nonoverlapping(
            name.as_ptr(),
            (&raw mut (*info).FileName).cast(),
            name.len(),
        );
        SetFileInformationByHandle(source, FileRenameInfo, info.cast(), size as u32)
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use fyler_core::operation_host::{Action, Plan, VERSION};

    use super::*;

    #[test]
    fn the_approved_entry_stays_fixed_from_backup_to_staged_rollback() {
        let temp = tempfile::tempdir().unwrap();
        let original = temp.path().join("entry.txt");
        let staging = temp.path().join(".fyler-staged-test");
        fs::create_dir(&staging).unwrap();
        let staged = staging.join("entry.txt");
        fs::write(&original, b"approved bytes").unwrap();
        let parent = LocalDirectory::open(temp.path())
            .unwrap()
            .identity()
            .unwrap();
        let (identity, attributes) = crate::identity::observe_move_file(&original)
            .unwrap()
            .unwrap();
        let pinned = PinnedRead::open(&original, &parent, (&identity, &attributes)).unwrap();
        assert!(fs::rename(&original, temp.path().join("substitute.txt")).is_err());
        assert!(fs::write(&original, b"changed").is_err());
        assert_eq!(fs::read(&original).unwrap(), b"approved bytes");

        let pinned = pinned.stage(&staged).unwrap();
        assert!(!original.exists());
        assert_eq!(
            crate::identity::capture_identity(&staged).unwrap(),
            identity
        );
        assert!(fs::rename(&staged, temp.path().join("substitute.txt")).is_err());
        fs::write(&original, b"external bytes").unwrap();
        assert!(pinned.restore(&original).is_err());
        assert_eq!(fs::read(&original).unwrap(), b"external bytes");
        assert_eq!(
            crate::identity::capture_identity(&staged).unwrap(),
            identity
        );
    }

    #[test]
    fn the_approved_handle_can_perform_a_case_only_rename() {
        let temp = tempfile::tempdir().unwrap();
        let original = temp.path().join("case.txt");
        let renamed = temp.path().join("CASE.txt");
        fs::write(&original, b"case-only bytes").unwrap();
        let parent = LocalDirectory::open(temp.path())
            .unwrap()
            .identity()
            .unwrap();
        let (identity, attributes) = crate::identity::observe_move_file(&original)
            .unwrap()
            .unwrap();
        let pinned = PinnedRename::open(
            &original,
            &renamed,
            (&parent, &parent),
            (&identity, &attributes),
        )
        .unwrap();
        assert!(pinned.is_case_only());
        pinned.execute().unwrap();
        assert_eq!(
            fs::read_dir(temp.path())
                .unwrap()
                .next()
                .unwrap()
                .unwrap()
                .file_name(),
            "CASE.txt"
        );
        assert_eq!(
            crate::identity::capture_identity(&renamed).unwrap(),
            identity
        );
    }

    #[test]
    fn staging_rechecks_the_entry_after_releasing_the_backup_handle() {
        let temp = tempfile::tempdir().unwrap();
        let original = temp.path().join("entry.txt");
        let saved = temp.path().join("saved.txt");
        let staging = temp.path().join(".fyler-staged-test");
        fs::create_dir(&staging).unwrap();
        fs::write(&original, b"approved").unwrap();
        let parent = LocalDirectory::open(temp.path())
            .unwrap()
            .identity()
            .unwrap();
        let (identity, attributes) = crate::identity::observe_move_file(&original)
            .unwrap()
            .unwrap();
        let pinned = PinnedRead::open(&original, &parent, (&identity, &attributes)).unwrap();
        let park = saved.clone();
        super::super::FAULT_INJECTION.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move |event, path| {
                if event == "pin_for_staging" {
                    fs::rename(path, &park).unwrap();
                    fs::write(path, b"external").unwrap();
                }
                None
            }));
        });
        let result = pinned.stage(&staging.join("entry.txt"));
        super::super::FAULT_INJECTION.with(|hook| drop(hook.borrow_mut().take()));
        assert!(result.is_err());
        assert_eq!(fs::read(&original).unwrap(), b"external");
        assert_eq!(fs::read(&saved).unwrap(), b"approved");
        assert!(!staging.join("entry.txt").exists());
    }

    #[test]
    fn pinned_rename_holds_the_sources_and_parents_and_never_replaces_a_new_target() {
        let temp = tempfile::tempdir().unwrap();
        let from_dir = temp.path().join("from");
        let to_dir = temp.path().join("to");
        fs::create_dir(&from_dir).unwrap();
        fs::create_dir(&to_dir).unwrap();
        let from = from_dir.join("source.txt");
        let to = to_dir.join("target.txt");
        fs::write(&from, b"original").unwrap();
        let from_id = crate::identity::capture_identity(&from_dir).unwrap();
        let to_id = crate::identity::capture_identity(&to_dir).unwrap();
        let (id, post) = crate::identity::observe_move_file(&from).unwrap().unwrap();
        let pin = || PinnedRename::open(&from, &to, (&from_id, &to_id), (&id, &post)).unwrap();

        let rename = pin();
        assert!(fs::rename(&from, from_dir.join("parked.txt")).is_err());
        assert!(fs::rename(&to_dir, temp.path().join("parked")).is_err());
        fs::write(&to, b"late target").unwrap();
        assert!(rename.execute().is_err());
        assert_eq!(fs::read(&from).unwrap(), b"original");
        assert_eq!(fs::read(&to).unwrap(), b"late target");

        fs::remove_file(&to).unwrap();
        assert_eq!(pin().execute().unwrap(), (id.clone(), post));
        assert!(!from.exists());
        assert_eq!(crate::identity::capture_identity(&to).unwrap(), id);
    }

    #[test]
    fn rename_conflict_success_identity_and_undo() {
        let root = tempfile::tempdir().unwrap();
        let original = root.path().join(FixtureName::Original.as_str());
        let renamed = root.path().join(FixtureName::Renamed.as_str());
        let directory = LocalDirectory::open(root.path()).unwrap();
        let identity = directory.create_fixture().unwrap();
        let mut request = ApprovedRequest {
            id: 1,
            plan: Plan {
                version: VERSION,
                pane: 1,
                engine_generation: 1,
                baseline_version: 1,
                changedtick: 1,
                entry: 1,
                identity: identity.clone(),
                action: Action::Rename,
            },
        };

        fs::write(&renamed, b"occupied").unwrap();
        assert!(directory.rename(&request).is_err());
        assert_eq!(fs::read(&original).unwrap(), CONTENT);
        assert_eq!(fs::read(&renamed).unwrap(), b"occupied");
        fs::remove_file(&renamed).unwrap();

        let link = root.path().join("linked.txt");
        fs::hard_link(&original, &link).unwrap();
        assert!(directory.rename(&request).is_err());
        fs::remove_file(&link).unwrap();

        let saved = root.path().join("original.txt");
        fs::rename(&original, &saved).unwrap();
        fs::write(&original, CONTENT).unwrap();
        assert!(directory.rename(&request).is_err());
        assert!(!renamed.exists());
        fs::remove_file(&original).unwrap();
        fs::rename(&saved, &original).unwrap();

        directory.rename(&request).unwrap();
        assert!(!original.exists());
        assert_eq!(fs::read(&renamed).unwrap(), CONTENT);
        assert_eq!(
            crate::identity::capture_identity(&renamed).unwrap(),
            identity.file
        );
        assert!(directory.rename(&request).is_err());

        request.plan.action = Action::Undo { rename_id: 1 };
        directory.rename(&request).unwrap();
        assert!(!renamed.exists());
        assert_eq!(fs::read(&original).unwrap(), CONTENT);
        assert_eq!(
            crate::identity::capture_identity(&original).unwrap(),
            identity.file
        );
    }
}
