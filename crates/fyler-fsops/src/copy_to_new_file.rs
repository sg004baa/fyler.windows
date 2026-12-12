//! Transfer a regular file with handle-relative staging and publication.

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
use fyler_core::tree::EntryKind;
use fyler_core::undo::{FileIdentity, Fingerprint, MediaFile, MediaTransferUndo};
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
        DELETE, FILE_ATTRIBUTE_ARCHIVE, FILE_ATTRIBUTE_ENCRYPTED, FILE_ATTRIBUTE_HIDDEN,
        FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_NOT_CONTENT_INDEXED, FILE_ATTRIBUTE_OFFLINE,
        FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS, FILE_ATTRIBUTE_REPARSE_POINT, FILE_ATTRIBUTE_SYSTEM,
        FILE_BASIC_INFO, FILE_DISPOSITION_INFO, FILE_FLAG_BACKUP_SEMANTICS,
        FILE_FLAG_OPEN_REPARSE_POINT, FILE_GENERIC_WRITE, FILE_READ_ATTRIBUTES, FILE_SHARE_READ,
        FILE_SHARE_WRITE, FILE_STREAM_INFO, FILE_TRAVERSE, FileBasicInfo, FileDispositionInfo,
        FileStreamInfo, GetFileInformationByHandleEx, GetVolumeInformationByHandleW, SYNCHRONIZE,
        SetFileInformationByHandle,
    },
    System::IO::IO_STATUS_BLOCK,
};

const TRANSFER_ATTRIBUTES: u32 = FILE_ATTRIBUTE_ARCHIVE
    | FILE_ATTRIBUTE_HIDDEN
    | FILE_ATTRIBUTE_NOT_CONTENT_INDEXED
    | FILE_ATTRIBUTE_SYSTEM;

/// Opens both parents and the source before doing anything that can modify disk.
pub struct CopyToNewFile {
    source: File,
    source_attributes: u32,
    source_parent: File,
    destination: File,
    previous: Option<File>,
}

pub struct TransferNames<'a> {
    pub staging: &'a OsStr,
    pub target: &'a OsStr,
    pub previous_target: Option<&'a OsStr>,
    pub previous_source: Option<&'a OsStr>,
}

pub enum TransferEvent {
    Poll,
    Recorded(TransferMilestone),
}

pub enum TransferMilestone {
    Staged(FileIdentity),
    PreviousTargetRetained,
    Published(FileIdentity),
    SourceRetained,
}

pub struct ApprovedFile<'a> {
    pub parent: &'a FileIdentity,
    pub identity: &'a FileIdentity,
    pub attributes: &'a Fingerprint,
}

pub enum PublishError {
    Staging(anyhow::Error),
    TargetOccupied(anyhow::Error),
    Unconfirmed(anyhow::Error),
    Recording(anyhow::Error),
}

impl CopyToNewFile {
    pub fn prepare(
        from: &Path,
        to: &Path,
        source: ApprovedFile<'_>,
        target_parent: &FileIdentity,
        overwrite: Option<(&FileIdentity, &Fingerprint)>,
        moving: bool,
    ) -> anyhow::Result<Self> {
        let from_directory = open_parent(from).context("Open approved source parent")?;
        let destination = open_parent(to).context("Open approved destination parent")?;
        ensure!(
            identity(&from_directory)? == *source.parent
                && identity(&destination)? == *target_parent,
            "An approved directory changed"
        );
        let source_file = open_approved_file(
            &from_directory,
            from.file_name().context("Missing source name")?,
            (source.identity, source.attributes),
            moving,
            FILE_SHARE_READ,
        )
        .context("Open approved transfer source")?;
        let source_attributes = source_file.metadata()?.file_attributes();
        let unsupported = source_attributes & !(TRANSFER_ATTRIBUTES | FILE_ATTRIBUTE_NORMAL);
        // Read-only copies would also prevent the existing handle-based Undo deletion.
        ensure!(
            unsupported == 0,
            "Transfer cannot preserve these source file attributes: 0x{unsupported:08x}"
        );
        require_default_stream(&source_file)?;
        let name = to.file_name().context("Missing destination name")?;
        leaf_name(name)?;
        let previous = overwrite
            .map(|evidence| {
                ensure!(
                    source.identity != evidence.0,
                    "Source and destination are the same file"
                );
                open_approved_file(&destination, name, evidence, true, FILE_SHARE_READ)
                    .context("Open the approved replacement target")
            })
            .transpose()?;
        Ok(Self {
            source: source_file,
            source_attributes,
            source_parent: from_directory,
            destination,
            previous,
        })
    }

    /// The Host records every name before creating anything. Once namespace
    /// changes begin, the Host preserves each retained object on failure.
    pub fn publish(
        mut self,
        names: TransferNames<'_>,
        mut event: impl FnMut(TransferEvent) -> anyhow::Result<()>,
    ) -> Result<(FileIdentity, Fingerprint), PublishError> {
        let (output, id) = self
            .stage(names.staging, &mut || event(TransferEvent::Poll).is_err())
            .map_err(PublishError::Staging)?;
        let attributes = regular_fingerprint(&output).map_err(PublishError::Staging)?;
        event(TransferEvent::Recorded(TransferMilestone::Staged(
            id.clone(),
        )))
        .map_err(PublishError::Recording)?;
        if let Some(previous) = self.previous {
            let retention = names
                .previous_target
                .context("Replacement requires a recorded retention name")
                .map_err(PublishError::Staging)?;
            rename_relative(&previous, &self.destination, retention)
                .context("Retain the approved replacement target")
                .map_err(PublishError::Unconfirmed)?;
            event(TransferEvent::Recorded(
                TransferMilestone::PreviousTargetRetained,
            ))
            .map_err(PublishError::Recording)?;
        }
        rename_relative(&output, &self.destination, names.target)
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
        event(TransferEvent::Recorded(TransferMilestone::Published(
            id.clone(),
        )))
        .map_err(PublishError::Recording)?;
        if let Some(retention) = names.previous_source {
            rename_relative(&self.source, &self.source_parent, retention)
                .context("Retain the approved move source")
                .map_err(PublishError::Unconfirmed)?;
            event(TransferEvent::Recorded(TransferMilestone::SourceRetained))
                .map_err(PublishError::Recording)?;
        }
        Ok((id, attributes))
    }

    fn stage(
        &mut self,
        name: &OsStr,
        cancelled: &mut impl FnMut() -> bool,
    ) -> anyhow::Result<(File, FileIdentity)> {
        let mut output = create_for_publish(&self.destination, name)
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
        let attributes = FILE_BASIC_INFO {
            FileAttributes: self.source_attributes,
            ..Default::default()
        };
        if unsafe {
            SetFileInformationByHandle(
                output.as_raw_handle(),
                FileBasicInfo,
                (&raw const attributes).cast(),
                size_of::<FILE_BASIC_INFO>() as u32,
            )
        } == 0
        {
            return Err(io::Error::last_os_error()).context("Set the staged file attributes");
        }
        output.sync_all().context("Flush staged copy")?;
        ensure!(
            output.metadata()?.file_attributes() == self.source_attributes,
            "The destination filesystem did not preserve the source file attributes"
        );
        let id = identity(&output)?;
        Ok((output, id))
    }
}

fn open_parent(path: &Path) -> anyhow::Result<File> {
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
}

pub(crate) fn regular_fingerprint(file: &File) -> anyhow::Result<Fingerprint> {
    let metadata = file.metadata()?;
    Ok(Fingerprint {
        kind: EntryKind::File,
        size: Some(metadata.len()),
        mtime: Some(metadata.modified()?),
        link_target: None,
    })
}
struct ReverseTransfer {
    destination_parent: File,
    published: File,
    retained_target: Option<File>,
    retained_source: Option<(File, File)>,
}

pub fn check_transfer_undo(receipt: &MediaTransferUndo) -> anyhow::Result<()> {
    prepare_transfer_undo(receipt).map(|_| ())
}

pub fn execute_transfer_undo(receipt: &MediaTransferUndo) -> anyhow::Result<()> {
    let undo = prepare_transfer_undo(receipt)?;
    if let Some((parent, retained)) = undo.retained_source {
        rename_relative(&retained, &parent, name(&receipt.source)?)
            .context("Restore the retained source without replacement")?;
    }
    let information = FILE_DISPOSITION_INFO { DeleteFile: true };
    if unsafe {
        SetFileInformationByHandle(
            undo.published.as_raw_handle(),
            FileDispositionInfo,
            (&raw const information).cast(),
            size_of::<FILE_DISPOSITION_INFO>() as u32,
        )
    } == 0
    {
        return Err(io::Error::last_os_error()).context("Remove the verified published copy");
    }
    drop(undo.published);
    let destination_name = name(&receipt.published.path)?;
    require_vacant(&undo.destination_parent, destination_name)?;
    if let Some(retained) = undo.retained_target {
        rename_relative(&retained, &undo.destination_parent, destination_name)
            .context("Restore the retained destination without replacement")?;
    }
    Ok(())
}

fn prepare_transfer_undo(receipt: &MediaTransferUndo) -> anyhow::Result<ReverseTransfer> {
    let destination_parent = open_parent(&receipt.published.path)?;
    let published = lock_receipt(&destination_parent, &receipt.published)?;
    require_default_stream(&published)?;
    let retained_target = receipt
        .previous_target
        .as_ref()
        .map(|retained| {
            ensure!(
                retained.path.parent() == receipt.published.path.parent(),
                "Retained target changed scope"
            );
            lock_receipt(&destination_parent, retained)
        })
        .transpose()?;
    let retained_source = receipt
        .previous_source
        .as_ref()
        .map(|retained| {
            ensure!(
                retained.path.parent() == receipt.source.parent(),
                "Retained source changed scope"
            );
            let parent = open_parent(&retained.path)?;
            let file = lock_receipt(&parent, retained)?;
            require_vacant(&parent, name(&receipt.source)?)?;
            Ok::<_, anyhow::Error>((parent, file))
        })
        .transpose()?;
    Ok(ReverseTransfer {
        destination_parent,
        published,
        retained_target,
        retained_source,
    })
}

fn lock_receipt(parent: &File, receipt: &MediaFile) -> anyhow::Result<File> {
    ensure!(
        identity(parent)? == receipt.parent,
        "The recorded transfer parent changed"
    );
    open_approved_file(
        parent,
        name(&receipt.path)?,
        (&receipt.identity, &receipt.attributes),
        true,
        0,
    )
}

fn name(path: &Path) -> anyhow::Result<&OsStr> {
    path.file_name()
        .context("The recorded transfer path has no file name")
}

pub(crate) fn require_vacant(parent: &File, name: &OsStr) -> anyhow::Result<()> {
    match open_relative(
        parent,
        name,
        FILE_READ_ATTRIBUTES | SYNCHRONIZE,
        FILE_SHARE_READ | FILE_SHARE_WRITE,
        FILE_OPEN,
    ) {
        Ok(_) => anyhow::bail!("The restore name is occupied"),
        Err(error)
            if error
                .downcast_ref::<io::Error>()
                .is_some_and(|cause| cause.raw_os_error() == Some(2)) =>
        {
            Ok(())
        }
        Err(error) => Err(error).context("Could not confirm that the restore name is vacant"),
    }
}

pub(crate) fn open_approved_file(
    parent: &File,
    name: &OsStr,
    evidence: (&FileIdentity, &Fingerprint),
    rename: bool,
    share: u32,
) -> anyhow::Result<File> {
    let access = GENERIC_READ | SYNCHRONIZE | if rename { DELETE } else { 0 };
    let file = open_relative(parent, name, access, share, FILE_OPEN)?;
    let metadata = file.metadata()?;
    ensure!(
        metadata.is_file()
            && metadata.file_attributes()
                & (FILE_ATTRIBUTE_REPARSE_POINT
                    | FILE_ATTRIBUTE_OFFLINE
                    | FILE_ATTRIBUTE_ENCRYPTED
                    | FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS)
                == 0
            && evidence.1.kind == EntryKind::File
            && evidence.1.link_target.is_none()
            && identity(&file)? == *evidence.0
            && Some(metadata.len()) == evidence.1.size
            && metadata.modified().ok() == evidence.1.mtime,
        "The approved item changed or is not a regular online file"
    );
    Ok(file)
}

pub(crate) fn identity(file: &File) -> anyhow::Result<FileIdentity> {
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
pub(crate) fn validate_publish_name(name: &OsStr) -> anyhow::Result<()> {
    leaf_name(name).map(|_| ())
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

pub(crate) fn create_for_publish(parent: &File, name: &OsStr) -> anyhow::Result<File> {
    open_relative(
        parent,
        name,
        FILE_GENERIC_WRITE | FILE_READ_ATTRIBUTES | DELETE,
        0,
        FILE_CREATE,
    )
}

pub(crate) fn rename_relative(file: &File, parent: &File, target: &OsStr) -> anyhow::Result<()> {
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
pub(crate) fn discard_owned(file: &File) -> anyhow::Result<()> {
    let information = FILE_DISPOSITION_INFO { DeleteFile: true };
    if unsafe {
        SetFileInformationByHandle(
            file.as_raw_handle(),
            FileDispositionInfo,
            (&raw const information).cast(),
            size_of::<FILE_DISPOSITION_INFO>() as u32,
        )
    } == 0
    {
        return Err(io::Error::last_os_error()).context("Delete owned staging file");
    }
    Ok(())
}

pub(crate) fn require_default_stream(source: &File) -> anyhow::Result<()> {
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
