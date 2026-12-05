//! Copy a regular file to a vacant name relative to the verified directory.

use std::ffi::OsStr;
use std::fs::{File, FileTimes, OpenOptions};
use std::io::{self, Read, Write};
use std::mem::{offset_of, size_of};
use std::os::windows::{
    ffi::OsStrExt,
    fs::{FileTimesExt, MetadataExt, OpenOptionsExt},
    io::{AsRawHandle, FromRawHandle},
};
use std::path::Path;
use std::ptr::{null, null_mut};

use anyhow::{Context, ensure};
use fyler_core::undo::{FileIdentity, Fingerprint};
use windows::Win32::Foundation::HANDLE;
use windows_sys::Wdk::{
    Foundation::OBJECT_ATTRIBUTES,
    Storage::FileSystem::{
        FILE_CREATE, FILE_NON_DIRECTORY_FILE, FILE_OPEN, FILE_OPEN_REPARSE_POINT,
        FILE_RENAME_INFORMATION, FILE_SYNCHRONOUS_IO_NONALERT, FileRenameInformation,
        NTCREATEFILE_CREATE_DISPOSITION, NtCreateFile, NtSetInformationFile,
        RtlNtStatusToDosErrorNoTeb,
    },
};
use windows_sys::Win32::{
    Foundation::{GENERIC_READ, NTSTATUS, OBJ_CASE_INSENSITIVE, OBJ_DONT_REPARSE, UNICODE_STRING},
    Storage::FileSystem::{
        DELETE, FILE_ATTRIBUTE_ENCRYPTED, FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_OFFLINE,
        FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS, FILE_ATTRIBUTE_REPARSE_POINT,
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_GENERIC_WRITE,
        FILE_READ_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_STREAM_INFO, FILE_TRAVERSE,
        FileStreamInfo, GetFileInformationByHandleEx, GetVolumeInformationByHandleW, SYNCHRONIZE,
    },
    System::IO::IO_STATUS_BLOCK,
};

/// Opens both parents and the source before doing anything that can modify disk.
pub struct CopyToNewFile {
    source: File,
    destination: File,
}

pub enum PublishError {
    Staging(anyhow::Error),
    TargetOccupied(anyhow::Error),
    Unconfirmed(anyhow::Error),
}

impl CopyToNewFile {
    pub fn prepare(
        from: &Path,
        to: &Path,
        source_parent: &FileIdentity,
        target_parent: &FileIdentity,
        source: (&FileIdentity, &Fingerprint),
    ) -> anyhow::Result<Self> {
        let parent = |path: &Path| -> anyhow::Result<File> {
            let path = path.parent().context("Missing file parent")?;
            let file = OpenOptions::new()
                .access_mode(FILE_READ_ATTRIBUTES | FILE_TRAVERSE | SYNCHRONIZE)
                .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
                .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
                .open(crate::long_path::to_fs(path))?;
            let metadata = file.metadata()?;
            ensure!(
                metadata.is_dir() && metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0,
                "File parent is not an ordinary directory"
            );
            Ok(file)
        };
        let from_directory = parent(from).context("Open approved source parent")?;
        let destination = parent(to).context("Open approved destination parent")?;
        ensure!(
            identity(&from_directory)? == *source_parent
                && identity(&destination)? == *target_parent,
            "An approved directory changed"
        );
        let source_file = open_relative(
            &from_directory,
            from.file_name().context("Missing source name")?,
            GENERIC_READ | SYNCHRONIZE,
            FILE_SHARE_READ,
            FILE_OPEN,
        )
        .context("Open approved copy source")?;
        let metadata = source_file.metadata()?;
        ensure!(
            metadata.is_file()
                && metadata.file_attributes()
                    & (FILE_ATTRIBUTE_REPARSE_POINT
                        | FILE_ATTRIBUTE_OFFLINE
                        | FILE_ATTRIBUTE_ENCRYPTED
                        | FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS)
                    == 0
                && identity(&source_file)? == *source.0
                && Some(metadata.len()) == source.1.size
                && metadata.modified().ok() == source.1.mtime,
            "The copy source changed or is not a regular online file"
        );
        require_default_stream(&source_file)?;
        leaf_name(to.file_name().context("Missing destination name")?)?;
        Ok(Self {
            source: source_file,
            destination,
        })
    }

    /// Must be called after the Host has durably recorded the staging name.
    /// Any failure after starting leaves the staging name for recovery.
    pub fn publish(
        mut self,
        staged: &OsStr,
        target: &OsStr,
        mut cancelled: impl FnMut() -> bool,
    ) -> Result<FileIdentity, PublishError> {
        let (output, id) = self
            .stage(staged, &mut cancelled)
            .map_err(PublishError::Staging)?;
        if cancelled() {
            return Err(PublishError::Staging(anyhow::anyhow!(
                "Copy cancelled before publication"
            )));
        }
        rename_relative(&output, &self.destination, target)
            .context("Publish without replacing the destination")
            .map_err(|error| {
                if error.chain().any(|cause| {
                    cause
                        .downcast_ref::<io::Error>()
                        .is_some_and(|error| error.kind() == io::ErrorKind::AlreadyExists)
                }) {
                    PublishError::TargetOccupied(error)
                } else {
                    PublishError::Unconfirmed(error)
                }
            })?;
        Ok(id)
    }

    fn stage(
        &mut self,
        name: &OsStr,
        cancelled: &mut impl FnMut() -> bool,
    ) -> anyhow::Result<(File, FileIdentity)> {
        let mut output = open_relative(
            &self.destination,
            name,
            FILE_GENERIC_WRITE | FILE_READ_ATTRIBUTES | DELETE,
            0,
            FILE_CREATE,
        )
        .context("Create the staging file without replacement")?;
        let mut buffer = vec![0; 128 * 1024];
        loop {
            ensure!(!cancelled(), "Copy cancelled while staging data");
            let n = self
                .source
                .read(&mut buffer)
                .context("Read approved source")?;
            if n == 0 {
                break;
            }
            output
                .write_all(&buffer[..n])
                .context("Write staged copy")?;
        }
        let metadata = self.source.metadata()?;
        output.set_times(
            FileTimes::new()
                .set_created(metadata.created()?)
                .set_modified(metadata.modified()?)
                .set_accessed(metadata.accessed()?),
        )?;
        output.sync_all().context("Flush staged copy")?;
        let id = identity(&output)?;
        Ok((output, id))
    }
}

fn identity(file: &File) -> anyhow::Result<FileIdentity> {
    crate::identity::capture_handle_identity(HANDLE(file.as_raw_handle()))
}

fn leaf_name(name: &OsStr) -> anyhow::Result<Vec<u16>> {
    let wide: Vec<_> = name.encode_wide().collect();
    ensure!(
        !wide.is_empty()
            && wide.len() <= 255
            && !wide.iter().any(|&c| matches!(c, 0 | 47 | 58 | 92))
            && name != "."
            && name != "..",
        "Expected a single ordinary file name"
    );
    Ok(wide)
}

fn open_relative(
    parent: &File,
    name: &OsStr,
    access: u32,
    share: u32,
    disposition: NTCREATEFILE_CREATE_DISPOSITION,
) -> anyhow::Result<File> {
    let mut name = leaf_name(name)?;
    let bytes = (name.len() * size_of::<u16>()) as u16;
    let value = UNICODE_STRING {
        Length: bytes,
        MaximumLength: bytes,
        Buffer: name.as_mut_ptr(),
    };
    let attributes = OBJECT_ATTRIBUTES {
        Length: size_of::<OBJECT_ATTRIBUTES>() as u32,
        RootDirectory: parent.as_raw_handle(),
        ObjectName: &value,
        Attributes: OBJ_CASE_INSENSITIVE | OBJ_DONT_REPARSE,
        ..Default::default()
    };
    let mut io = IO_STATUS_BLOCK::default();
    let mut handle = null_mut();
    let status = unsafe {
        NtCreateFile(
            &mut handle,
            access,
            &attributes,
            &mut io,
            null(),
            FILE_ATTRIBUTE_NORMAL,
            share,
            disposition,
            FILE_NON_DIRECTORY_FILE | FILE_SYNCHRONOUS_IO_NONALERT | FILE_OPEN_REPARSE_POINT,
            null(),
            0,
        )
    };
    let file = (!handle.is_null()).then(|| unsafe { File::from_raw_handle(handle) });
    check_status(status, &io)?;
    file.context("Windows returned no file handle")
}

fn rename_relative(file: &File, parent: &File, target: &OsStr) -> anyhow::Result<()> {
    let wide = leaf_name(target)?;
    let base = offset_of!(FILE_RENAME_INFORMATION, FileName);
    let length = (base + wide.len() * size_of::<u16>()).max(size_of::<FILE_RENAME_INFORMATION>());
    let mut buffer = vec![0usize; length.div_ceil(size_of::<usize>())];
    let information = buffer.as_mut_ptr().cast::<FILE_RENAME_INFORMATION>();
    let mut io = IO_STATUS_BLOCK::default();
    let status = unsafe {
        (*information).RootDirectory = parent.as_raw_handle();
        (*information).FileNameLength = (wide.len() * size_of::<u16>()) as u32;
        std::ptr::copy_nonoverlapping(
            wide.as_ptr(),
            buffer.as_mut_ptr().cast::<u8>().add(base).cast(),
            wide.len(),
        );
        NtSetInformationFile(
            file.as_raw_handle(),
            &mut io,
            information.cast(),
            length as u32,
            FileRenameInformation,
        )
    };
    check_status(status, &io)
}

fn check_status(status: NTSTATUS, io: &IO_STATUS_BLOCK) -> anyhow::Result<()> {
    if status < 0 {
        return Err(io::Error::from_raw_os_error(
            unsafe { RtlNtStatusToDosErrorNoTeb(status) } as i32
        )
        .into());
    }
    ensure!(
        status == 0 && unsafe { io.Anonymous.Status } == 0,
        "Windows did not confirm a completed file operation"
    );
    Ok(())
}

fn require_default_stream(source: &File) -> anyhow::Result<()> {
    use windows::Win32::System::SystemServices::FILE_NAMED_STREAMS;

    let mut flags = 0;
    if unsafe {
        GetVolumeInformationByHandleW(
            source.as_raw_handle(),
            null_mut(),
            0,
            null_mut(),
            null_mut(),
            &mut flags,
            null_mut(),
            0,
        )
    } == 0
    {
        return Err(io::Error::last_os_error()).context("Inspect copy source volume");
    }
    if flags & FILE_NAMED_STREAMS == 0 {
        return Ok(());
    }
    let mut buffer = [0u64; 64];
    if unsafe {
        GetFileInformationByHandleEx(
            source.as_raw_handle(),
            FileStreamInfo,
            buffer.as_mut_ptr().cast(),
            size_of::<[u64; 64]>() as u32,
        )
    } == 0
    {
        return Err(io::Error::last_os_error()).context("Inspect copy source streams");
    }
    let info = buffer.as_ptr().cast::<FILE_STREAM_INFO>();
    let first = unsafe { &*info };
    let expected = [58, 58, 36, 68, 65, 84, 65]; // ::$DATA
    ensure!(
        first.NextEntryOffset == 0 && first.StreamNameLength as usize == size_of::<[u16; 7]>(),
        "The copy source has additional data streams"
    );
    let stream = unsafe {
        std::slice::from_raw_parts(
            info.cast::<u8>()
                .add(offset_of!(FILE_STREAM_INFO, StreamName))
                .cast::<u16>(),
            expected.len(),
        )
    };
    ensure!(
        stream == expected,
        "The copy source has a non-default stream"
    );
    Ok(())
}
