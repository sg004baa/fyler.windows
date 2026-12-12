//! Hold destination directories in place and publish only complete ZIP entries.

use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use anyhow::Context;
use fyler_core::undo::FileIdentity;

use crate::long_path::to_fs;

static SEQUENCE: AtomicU64 = AtomicU64::new(1);

pub(super) fn staging_prefix(operations: &[super::ExtractOp]) -> String {
    loop {
        let sequence = SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let prefix = format!(".fyler-extract-{}-{sequence}-", std::process::id());
        if operations.iter().any(|operation| {
            operation.name.split('/').any(|component| {
                component
                    .as_bytes()
                    .get(..prefix.len())
                    .is_some_and(|head| head.eq_ignore_ascii_case(prefix.as_bytes()))
            })
        }) {
            continue;
        }
        return prefix;
    }
}

pub(super) struct Destination {
    path: PathBuf,
    pins: Vec<Directory>,
}

impl Destination {
    pub(super) fn create(path: &Path, approved_parent: &FileIdentity) -> anyhow::Result<Self> {
        let path = std::path::absolute(path)?;
        let parent = path
            .parent()
            .context("ZIP extraction requires a destination parent")?;
        let ancestors = parent.ancestors().collect::<Vec<_>>();
        let mut pins = ancestors
            .into_iter()
            .rev()
            .map(open_directory)
            .collect::<anyhow::Result<Vec<_>>>()?;
        let confirmed_parent = pins
            .last()
            .context("ZIP destination has no opened parent")?;
        anyhow::ensure!(
            directory_identity(confirmed_parent)? == *approved_parent,
            "ZIP destination parent changed since review"
        );
        fs::create_dir(to_fs(&path))
            .with_context(|| format!("Create a new extract destination: {}", path.display()))?;
        pins.push(open_directory(&path)?);
        Ok(Self { path, pins })
    }

    pub(super) fn directory(&self, relative: &Path) -> anyhow::Result<()> {
        self.pin_subdirectories(relative)?;
        Ok(())
    }

    fn pin_subdirectories(&self, relative: &Path) -> anyhow::Result<Vec<Directory>> {
        let mut path = self.path.clone();
        let mut pins = Vec::new();
        for component in relative.components() {
            path.push(component);
            match fs::create_dir(to_fs(&path)) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => {
                    return Err(error)
                        .with_context(|| format!("Create extract directory {}", path.display()));
                }
            }
            pins.push(open_directory(&path)?);
        }
        Ok(pins)
    }

    pub(super) fn file(
        &self,
        relative: &Path,
        stage_name: &std::ffi::OsStr,
        cancel: &AtomicBool,
        write: impl FnOnce(&mut File) -> anyhow::Result<()>,
    ) -> anyhow::Result<()> {
        let parent = relative.parent().context("Missing ZIP entry parent")?;
        let name = relative.file_name().context("Missing ZIP entry name")?;
        let pins = self.pin_subdirectories(parent)?;
        let directory = pins
            .last()
            .or_else(|| self.pins.last())
            .context("Missing opened ZIP destination")?;
        let mut stage = Staged::create(directory, stage_name)?;
        let result = write(&mut stage.file).and_then(|()| {
            stage.file.sync_all().context("Flush staged ZIP entry")?;
            if cancel.load(Ordering::Relaxed) {
                return Err(super::Cancelled.into());
            }
            Ok(())
        });
        if let Err(error) = result {
            return match stage.discard() {
                Ok(()) => Err(error),
                Err(cleanup) => Err(error.context(StageCleanupUnconfirmed {
                    path: self.path.join(parent).join(stage_name),
                    error: cleanup.to_string(),
                })),
            };
        }

        // If a provider loses the publication reply, retain whatever is on disk.
        stage.publish(directory, name).map_err(|error| {
            error.context(PublicationUnconfirmed {
                output: relative.to_path_buf(),
                staged: self.path.join(parent).join(stage_name),
            })
        })
    }
}

#[derive(Debug)]
pub(super) struct PublicationUnconfirmed {
    output: PathBuf,
    staged: PathBuf,
}

impl std::fmt::Display for PublicationUnconfirmed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Could not confirm publication of {}; staging path: {}",
            self.output.display(),
            self.staged.display()
        )
    }
}

#[derive(Debug)]
pub(super) struct StageCleanupUnconfirmed {
    path: PathBuf,
    error: String,
}

impl std::fmt::Display for StageCleanupUnconfirmed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Could not remove staged ZIP entry at {}: {}",
            self.path.display(),
            self.error
        )
    }
}

impl std::error::Error for StageCleanupUnconfirmed {}

#[cfg(windows)]
type Directory = File;

#[cfg(windows)]
fn open_directory(path: &Path) -> anyhow::Result<Directory> {
    crate::apply::fixture_rename::open_directory(path)
}

#[cfg(windows)]
fn directory_identity(directory: &Directory) -> anyhow::Result<FileIdentity> {
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::Foundation::HANDLE;
    crate::identity::capture_handle_identity(HANDLE(directory.as_raw_handle()))
}

#[cfg(not(windows))]
type Directory = PathBuf;

#[cfg(not(windows))]
fn open_directory(path: &Path) -> anyhow::Result<Directory> {
    anyhow::ensure!(
        fs::symlink_metadata(path)?.is_dir(),
        "Extract parent is not an ordinary directory: {}",
        path.display()
    );
    Ok(path.to_path_buf())
}

#[cfg(not(windows))]
fn directory_identity(directory: &Directory) -> anyhow::Result<FileIdentity> {
    crate::identity::capture_identity(directory)
}

struct Staged {
    file: File,
    #[cfg(not(windows))]
    path: PathBuf,
}

impl Staged {
    fn create(directory: &Directory, name: &std::ffi::OsStr) -> anyhow::Result<Self> {
        #[cfg(windows)]
        let staged = Self {
            file: crate::copy_to_new_file::create_for_publish(directory, name)?,
        };
        #[cfg(not(windows))]
        let staged = {
            let path = directory.join(name);
            Self {
                file: File::create_new(&path)?,
                path,
            }
        };
        Ok(staged)
    }

    #[cfg(windows)]
    fn publish(&self, directory: &Directory, name: &std::ffi::OsStr) -> anyhow::Result<()> {
        crate::copy_to_new_file::rename_relative(&self.file, directory, name)
            .context("Publish ZIP entry without replacing a destination")
    }

    #[cfg(not(windows))]
    fn publish(&self, directory: &Directory, name: &std::ffi::OsStr) -> anyhow::Result<()> {
        fs::hard_link(&self.path, directory.join(name))
            .context("Publish ZIP entry without replacing a destination")?;
        self.discard()
            .context("The entry is complete but its staging link could not be removed")
    }

    #[cfg(windows)]
    fn discard(&self) -> io::Result<()> {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_DISPOSITION_INFO, FileDispositionInfo, SetFileInformationByHandle,
        };
        let mark = FILE_DISPOSITION_INFO { DeleteFile: true };
        let ok = unsafe {
            SetFileInformationByHandle(
                self.file.as_raw_handle(),
                FileDispositionInfo,
                (&raw const mark).cast(),
                size_of::<FILE_DISPOSITION_INFO>() as u32,
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    #[cfg(not(windows))]
    fn discard(&self) -> io::Result<()> {
        fs::remove_file(&self.path)
    }
}
