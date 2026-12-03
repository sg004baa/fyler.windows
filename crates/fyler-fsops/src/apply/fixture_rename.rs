//! A no-replace, same-directory rename for an identified generated fixture on local NTFS.

use std::{
    fs::{File, OpenOptions},
    io::{self, Read, Write},
    mem::{align_of, offset_of, size_of},
    os::windows::{ffi::OsStrExt, fs::OpenOptionsExt, io::AsRawHandle},
    path::{Component, Path, PathBuf, Prefix},
};

use anyhow::{Context, ensure};
use fyler_core::{
    operation_host::{ApprovedRequest, CONTENT, FixtureIdentity, FixtureName, Observation},
    undo::FileIdentity,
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
pub struct LocalDirectory {
    path: PathBuf,
    handles: Vec<File>,
}

impl LocalDirectory {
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
        let mut filesystem = [0; 16];
        unsafe {
            GetVolumeInformationByHandleW(
                directory.handle(),
                None,
                None,
                None,
                None,
                Some(&mut filesystem),
            )
        }?;
        ensure!(
            filesystem.starts_with(&[78, 84, 70, 83, 0]),
            "fixture requires NTFS"
        );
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
