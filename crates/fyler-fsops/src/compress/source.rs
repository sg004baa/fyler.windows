#[cfg(not(any(unix, windows)))]
compile_error!("ZIP source resolution requires Unix or Windows handle-relative APIs");

use std::fs::File;
#[cfg(windows)]
use std::os::windows::fs::MetadataExt;
use std::path::Path;
#[cfg(windows)]
use std::path::PathBuf;

use anyhow::{Context, ensure};
use fyler_core::undo::FileIdentity;

use super::{InputEntry, InputKind};

struct Directory {
    file: File,
    #[cfg(windows)]
    path: PathBuf,
}

pub(super) struct SourceTree {
    root_file: File,
    _ancestor_handles: Vec<File>,
    #[cfg(windows)]
    root_path: PathBuf,
}

impl SourceTree {
    pub(super) fn open(root: &Path) -> anyhow::Result<Self> {
        ensure!(root.is_absolute(), "ZIP input root must be absolute");
        let ancestor_handles = open_directory_chain(root)?;
        let root_file = ancestor_handles
            .last()
            .context("Missing ZIP root handle")?
            .try_clone()?;
        Ok(Self {
            root_file,
            _ancestor_handles: ancestor_handles,
            #[cfg(windows)]
            root_path: root.to_path_buf(),
        })
    }

    pub(super) fn identity(&self) -> anyhow::Result<FileIdentity> {
        file_identity(&self.root_file)
    }

    pub(super) fn snapshot(&self, selected: &[String]) -> anyhow::Result<Vec<InputEntry>> {
        let root = Directory {
            file: self.root_file.try_clone()?,
            #[cfg(windows)]
            path: self.root_path.clone(),
        };
        let mut entries = Vec::new();
        for selection in selected {
            validate_component(selection)?;
            visit(&root, selection, &mut entries)?;
        }
        entries.sort_by(|a, b| a.name.cmp(&b.name));
        ensure!(
            entries.windows(2).all(|pair| pair[0].name != pair[1].name),
            "Selected ZIP inputs overlap"
        );
        Ok(entries)
    }

    pub(super) fn open_file(&self, entry: &InputEntry) -> anyhow::Result<File> {
        ensure!(
            matches!(&entry.kind, InputKind::File { .. }),
            "ZIP entry is not a file"
        );
        let components = checked_components(&entry.name)?;
        let mut parent = Directory {
            file: self.root_file.try_clone()?,
            #[cfg(windows)]
            path: self.root_path.clone(),
        };
        let mut parents = Vec::with_capacity(components.len());
        for component in &components[..components.len() - 1] {
            let next = open_child_directory(&parent, component)?;
            parents.push(parent);
            parent = next;
        }
        let leaf = components.last().context("Missing ZIP filename")?;
        let file = open_child_file(&parent, leaf)
            .with_context(|| format!("Open ZIP input {}", entry.name))?;
        verify_file(&file, entry)?;
        Ok(file)
    }
}

pub(super) fn verify_file(file: &File, entry: &InputEntry) -> anyhow::Result<()> {
    let InputKind::File { size, modified } = &entry.kind else {
        anyhow::bail!("Expected a file input");
    };
    let metadata = file.metadata()?;
    ensure!(metadata.is_file(), "ZIP input is not an ordinary file");
    #[cfg(windows)]
    ensure!(
        metadata.file_attributes() & windows_attributes::FORBIDDEN == 0,
        "ZIP input became a link or cloud placeholder"
    );
    ensure!(
        file_identity(file)? == entry.identity,
        "ZIP input identity changed: {}",
        entry.name
    );
    ensure!(
        metadata.len() == *size && metadata.modified()? == *modified,
        "ZIP input changed: {}",
        entry.name
    );
    Ok(())
}

pub(super) fn file_identity(file: &File) -> anyhow::Result<FileIdentity> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let metadata = file.metadata()?;
        Ok(FileIdentity {
            volume: metadata.dev(),
            file: u128::from(metadata.ino()),
        })
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        crate::identity::capture_handle_identity(windows::Win32::Foundation::HANDLE(
            file.as_raw_handle(),
        ))
    }
}

pub(super) fn checked_components(name: &str) -> anyhow::Result<Vec<&str>> {
    ensure!(
        !name.is_empty() && !name.starts_with('/') && !name.contains('\\'),
        "Unsafe ZIP input name"
    );
    let components = name.split('/').collect::<Vec<_>>();
    for component in &components {
        validate_component(component)?;
    }
    Ok(components)
}

pub(super) fn validate_component(component: &str) -> anyhow::Result<()> {
    ensure!(
        !component.is_empty() && component != "." && component != "..",
        "Unsafe ZIP path component"
    );
    ensure!(
        !component.contains(['/', '\\', '\0']),
        "Unsafe ZIP path component"
    );
    ensure!(
        fyler_core::win_naming::find_reserved_char(component).is_none()
            && !fyler_core::win_naming::has_invalid_trailing(component)
            && !fyler_core::win_naming::is_reserved_name(component),
        "Unsafe Windows ZIP component: {component}"
    );
    Ok(())
}

struct DirectoryWalk {
    directory: Directory,
    relative: String,
    children: Vec<String>,
    next: usize,
}

fn visit(parent: &Directory, selection: &str, output: &mut Vec<InputEntry>) -> anyhow::Result<()> {
    let mut stack = Vec::new();
    if let Some(walk) = add_entry(parent, selection, selection.to_owned(), output)? {
        stack.push(walk);
    }
    while let Some(mut frame) = stack.pop() {
        if frame.next == frame.children.len() {
            continue;
        }
        let name = frame.children[frame.next].clone();
        frame.next += 1;
        validate_component(&name)?;
        let relative = format!("{}/{name}", frame.relative);
        let child = add_entry(&frame.directory, &name, relative, output)?;
        stack.push(frame);
        if let Some(walk) = child {
            stack.push(walk);
        }
    }
    Ok(())
}

fn add_entry(
    parent: &Directory,
    component: &str,
    relative: String,
    output: &mut Vec<InputEntry>,
) -> anyhow::Result<Option<DirectoryWalk>> {
    let child =
        open_child(parent, component).with_context(|| format!("Open ZIP input {relative}"))?;
    let metadata = child
        .metadata()
        .with_context(|| format!("Read ZIP input metadata {relative}"))?;
    if metadata.is_dir() {
        let directory = Directory {
            file: child,
            #[cfg(windows)]
            path: child_path(parent, component),
        };
        output.push(InputEntry {
            name: relative.clone(),
            identity: file_identity(&directory.file)?,
            kind: InputKind::Directory,
        });
        let children = directory_names(&directory)
            .with_context(|| format!("Enumerate ZIP input {relative}"))?;
        Ok(Some(DirectoryWalk {
            directory,
            relative,
            children,
            next: 0,
        }))
    } else {
        ensure!(
            metadata.is_file(),
            "ZIP input is not an ordinary file: {relative}"
        );
        #[cfg(windows)]
        ensure!(
            metadata.file_attributes() & windows_attributes::FORBIDDEN == 0,
            "ZIP input is a link or cloud placeholder: {relative}"
        );
        let modified = metadata.modified()?;
        output.push(InputEntry {
            name: relative,
            identity: file_identity(&child)?,
            kind: InputKind::File {
                size: metadata.len(),
                modified,
            },
        });
        Ok(None)
    }
}

#[cfg(unix)]
fn open_directory_chain(path: &Path) -> anyhow::Result<Vec<File>> {
    use rustix::fs::{Mode, OFlags};
    use std::os::fd::AsFd;
    let mut handles = vec![File::open("/")?];
    for component in path.components().filter_map(|c| match c {
        std::path::Component::Normal(s) => Some(s),
        _ => None,
    }) {
        let parent = handles.last().context("Missing ZIP ancestor handle")?;
        let fd = rustix::fs::openat(
            parent.as_fd(),
            component,
            OFlags::RDONLY
                | OFlags::DIRECTORY
                | OFlags::NOFOLLOW
                | OFlags::CLOEXEC
                | OFlags::NONBLOCK,
            Mode::empty(),
        )?;
        handles.push(File::from(fd));
    }
    ensure!(
        handles
            .last()
            .context("Missing ZIP root handle")?
            .metadata()?
            .is_dir(),
        "ZIP input root is not an ordinary directory"
    );
    Ok(handles)
}
#[cfg(windows)]
fn open_directory_chain(path: &Path) -> anyhow::Result<Vec<File>> {
    open_directory_chain_with(path, false)
}

#[cfg(windows)]
pub(super) fn open_directory_chain_with(path: &Path, publish: bool) -> anyhow::Result<Vec<File>> {
    let mut current = PathBuf::new();
    let mut handles = Vec::new();
    let mut components = path.components().peekable();
    while let Some(component) = components.next() {
        current.push(component.as_os_str());
        if !matches!(component, std::path::Component::Prefix(_)) {
            handles.push(open_directory_with(
                &current,
                publish && components.peek().is_none(),
            )?);
        }
    }
    ensure!(!handles.is_empty(), "Missing ZIP root handle");
    Ok(handles)
}

#[cfg(unix)]
fn open_child(parent: &Directory, component: &str) -> anyhow::Result<File> {
    use rustix::fs::{AtFlags, FileType, Mode, OFlags};
    use std::os::fd::AsFd;
    let stat = rustix::fs::statat(parent.file.as_fd(), component, AtFlags::SYMLINK_NOFOLLOW)?;
    ensure!(
        matches!(
            FileType::from_raw_mode(stat.st_mode),
            FileType::RegularFile | FileType::Directory
        ),
        "ZIP input is not an ordinary file or directory"
    );
    let fd = rustix::fs::openat(
        parent.file.as_fd(),
        component,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::empty(),
    )?;
    Ok(File::from(fd))
}

#[cfg(windows)]
fn open_child(parent: &Directory, component: &str) -> anyhow::Result<File> {
    let path = child_path(parent, component);
    let metadata = std::fs::symlink_metadata(crate::long_path::to_fs(&path))?;
    ensure!(!metadata.file_type().is_symlink(), "ZIP input is a link");
    ensure!(
        metadata.file_attributes() & windows_attributes::FORBIDDEN == 0,
        "ZIP input is a link or cloud placeholder"
    );
    if metadata.is_dir() {
        Ok(open_directory(&path)?)
    } else {
        open_regular(&path)
    }
}

fn open_child_directory(parent: &Directory, component: &str) -> anyhow::Result<Directory> {
    let file = open_child(parent, component)?;
    ensure!(
        file.metadata()?.is_dir(),
        "ZIP input is not an ordinary directory"
    );
    Ok(Directory {
        file,
        #[cfg(windows)]
        path: child_path(parent, component),
    })
}

fn open_child_file(parent: &Directory, component: &str) -> anyhow::Result<File> {
    let file = open_child(parent, component)?;
    ensure!(
        file.metadata()?.is_file(),
        "ZIP input is not an ordinary file"
    );
    Ok(file)
}

#[cfg(windows)]
fn child_path(parent: &Directory, component: &str) -> PathBuf {
    parent.path.join(component)
}

#[cfg(unix)]
fn directory_names(directory: &Directory) -> anyhow::Result<Vec<String>> {
    let mut names = Vec::new();
    for entry in rustix::fs::Dir::read_from(&directory.file)? {
        let entry = entry?;
        let name = entry
            .file_name()
            .to_str()
            .context("ZIP input name is not Unicode")?
            .to_owned();
        if name != "." && name != ".." {
            names.push(name);
        }
    }
    names.sort();
    Ok(names)
}

#[cfg(windows)]
fn directory_names(directory: &Directory) -> anyhow::Result<Vec<String>> {
    let mut names = std::fs::read_dir(crate::long_path::to_fs(&directory.path))?
        .map(|entry| {
            entry?.file_name().into_string().map_err(|_| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "ZIP input name is not Unicode",
                )
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    names.sort();
    Ok(names)
}

#[cfg(windows)]
mod windows_attributes {
    pub const FORBIDDEN: u32 = windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT.0
        | crate::onedrive::FILE_ATTRIBUTE_OFFLINE
        | crate::onedrive::FILE_ATTRIBUTE_RECALL_ON_OPEN
        | crate::onedrive::FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS;
}

#[cfg(windows)]
fn open_directory(path: &Path) -> anyhow::Result<File> {
    open_directory_with(path, false)
}

#[cfg(windows)]
fn open_directory_with(path: &Path, publish: bool) -> anyhow::Result<File> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_NO_RECALL, FILE_FLAG_OPEN_REPARSE_POINT,
        FILE_READ_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_TRAVERSE,
    };
    let share = if publish {
        FILE_SHARE_READ | FILE_SHARE_WRITE
    } else {
        FILE_SHARE_READ
    };
    let file = std::fs::OpenOptions::new()
        .access_mode((FILE_READ_ATTRIBUTES | FILE_TRAVERSE).0)
        .share_mode(share.0)
        .custom_flags(
            (FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_NO_RECALL)
                .0,
        )
        .open(crate::long_path::to_fs(path))?;
    let metadata = file.metadata()?;
    ensure!(
        metadata.is_dir() && metadata.file_attributes() & windows_attributes::FORBIDDEN == 0,
        "ZIP input is not an ordinary local directory"
    );
    Ok(file)
}

#[cfg(windows)]
fn open_regular(path: &Path) -> anyhow::Result<File> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows::Win32::Storage::FileSystem::{
        FILE_FLAG_OPEN_NO_RECALL, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ,
    };
    let file = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ.0)
        .custom_flags((FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_OPEN_NO_RECALL).0)
        .open(crate::long_path::to_fs(path))?;
    let metadata = file.metadata()?;
    ensure!(
        metadata.is_file() && metadata.file_attributes() & windows_attributes::FORBIDDEN == 0,
        "ZIP input is a link or cloud placeholder"
    );
    Ok(file)
}
