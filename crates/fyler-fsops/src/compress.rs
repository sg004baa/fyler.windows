//! Validated ZIP compression plans and staged archive generation.

use std::{
    collections::HashSet,
    ffi::OsString,
    fs::File,
    io::{Seek, SeekFrom, Write},
    path::{Component, Path},
    time::SystemTime,
};

use anyhow::{Context, ensure};
use fyler_core::undo::FileIdentity;
use zip::{CompressionMethod, ZipWriter, write::SimpleFileOptions};

mod source;
use source::SourceTree;

const COPY_BUFFER_SIZE: usize = 128 * 1024;
const ZIP32_LIMIT: u64 = u32::MAX as u64;

#[derive(Debug, Clone, PartialEq, Eq)]
struct InputEntry {
    name: String,
    identity: FileIdentity,
    kind: InputKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum InputKind {
    Directory,
    File { size: u64, modified: SystemTime },
}

/// An immutable approval snapshot for the selected ZIP inputs.
#[derive(Debug, Clone)]
pub struct ZipPlan {
    root: std::path::PathBuf,
    root_identity: FileIdentity,
    selected: Vec<String>,
    entries: Vec<InputEntry>,
    total_bytes: u64,
    total_files: u64,
}

impl ZipPlan {
    pub fn total_bytes(&self) -> u64 {
        self.total_bytes
    }
    pub fn total_files(&self) -> u64 {
        self.total_files
    }
}

/// Progress after a write step; completed counts include regular files only.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ZipProgress {
    pub completed_bytes: u64,
    pub completed_files: u64,
    pub total_bytes: u64,
    pub total_files: u64,
}

/// Validate selected names and snapshot their complete directory trees.
pub fn preflight_zip(root: &Path, selected: &[OsString]) -> anyhow::Result<ZipPlan> {
    ensure!(root.is_absolute(), "ZIP source root must be absolute");
    ensure!(
        root.components()
            .all(|component| !matches!(component, Component::ParentDir)),
        "ZIP source root must not contain parent traversal"
    );
    ensure!(!selected.is_empty(), "ZIP selection is empty");
    let mut seen = HashSet::with_capacity(selected.len());
    let mut names = Vec::with_capacity(selected.len());
    for item in selected {
        let name = item.to_str().context("ZIP selection name is not UTF-8")?;
        let mut components = Path::new(name).components();
        let single_component =
            matches!(components.next(), Some(Component::Normal(component)) if component == item);
        ensure!(
            single_component && components.next().is_none(),
            "ZIP selections must be ordinary single path components"
        );
        ensure!(
            seen.insert(name.to_uppercase()),
            "Duplicate ZIP selection: {name}"
        );
        names.push(name.to_owned());
    }

    let tree = SourceTree::open(root)?;
    let root_identity = tree.identity()?;
    let entries = tree.snapshot(&names)?;
    ensure!(!entries.is_empty(), "ZIP selection contains no entries");
    let mut seen_paths = HashSet::with_capacity(entries.len());
    let mut total_bytes = 0u64;
    let mut total_files = 0u64;
    for entry in &entries {
        let directory = matches!(&entry.kind, InputKind::Directory);
        let name_len = entry.name.len() + usize::from(directory);
        ensure!(name_len <= u16::MAX as usize, "ZIP entry name is too long");
        ensure!(
            seen_paths.insert(entry.name.to_uppercase()),
            "Case-colliding ZIP path: {}",
            entry.name
        );
        if let InputKind::File { size, .. } = &entry.kind {
            total_bytes = total_bytes
                .checked_add(*size)
                .context("ZIP input byte count overflow")?;
            total_files = total_files
                .checked_add(1)
                .context("ZIP file count overflow")?;
        }
    }
    Ok(ZipPlan {
        root: root.to_owned(),
        root_identity,
        selected: names,
        entries,
        total_bytes,
        total_files,
    })
}

fn deflate_bound(size: u64) -> Option<u64> {
    size.checked_add(size / 16)?.checked_add(64 * 1024)
}

/// Stream a previously approved snapshot to an empty caller-owned regular file.
///
/// The callback may stop the write by returning an error. Discard the stage
/// on any error, even if it contains a readable ZIP.
pub fn write_zip(
    plan: &ZipPlan,
    stage: &mut File,
    mut on_progress: impl FnMut(ZipProgress) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let metadata = stage.metadata()?;
    ensure!(metadata.is_file(), "ZIP stage must be a regular file");
    ensure!(metadata.len() == 0, "ZIP stage must be empty");
    let stage_identity = source::file_identity(stage)?;
    ensure!(
        plan.entries
            .iter()
            .all(|entry| entry.identity != stage_identity),
        "ZIP stage aliases an approved input"
    );
    stage.seek(SeekFrom::Start(0))?;

    let tree = SourceTree::open(&plan.root)?;
    ensure!(
        tree.identity()? == plan.root_identity,
        "ZIP source root changed since preflight"
    );
    ensure!(
        tree.snapshot(&plan.selected)? == plan.entries,
        "ZIP source changed since preflight"
    );

    let mut progress = ZipProgress {
        completed_bytes: 0,
        completed_files: 0,
        total_bytes: plan.total_bytes,
        total_files: plan.total_files,
    };
    on_progress(progress)?;
    let mut writer = ZipWriter::new(stage).set_auto_large_file();
    let options = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
    let mut buffer = vec![0; COPY_BUFFER_SIZE];
    for entry in &plan.entries {
        on_progress(progress)?;
        match &entry.kind {
            InputKind::Directory => {
                writer.add_directory(&entry.name, options)?;
            }
            InputKind::File { size, .. } => {
                let large_file = deflate_bound(*size).unwrap_or(u64::MAX) > ZIP32_LIMIT;
                writer.start_file(&entry.name, options.large_file(large_file))?;
                let mut input = tree.open_file(entry)?;
                let mut remaining = *size;
                while remaining > 0 {
                    on_progress(progress)?;
                    let limit = usize::try_from(remaining.min(buffer.len() as u64)).unwrap();
                    let read = std::io::Read::read(&mut input, &mut buffer[..limit])?;
                    ensure!(read != 0, "ZIP input ended early: {}", entry.name);
                    writer.write_all(&buffer[..read])?;
                    remaining -= read as u64;
                    progress.completed_bytes = progress
                        .completed_bytes
                        .checked_add(read as u64)
                        .context("ZIP progress overflow")?;
                }
                source::verify_file(&input, entry)?;
                progress.completed_files += 1;
            }
        }
        on_progress(progress)?;
    }
    let stage = writer.finish()?;
    let final_tree = SourceTree::open(&plan.root)?;
    ensure!(
        final_tree.identity()? == plan.root_identity,
        "ZIP source root changed while compressing"
    );
    ensure!(
        final_tree.snapshot(&plan.selected)? == plan.entries,
        "ZIP source changed while compressing"
    );
    stage.sync_all()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, io::Read};
    use tempfile::tempdir;
    use zip::ZipArchive;

    fn make_plan(root: &Path, selection: &[&str]) -> ZipPlan {
        preflight_zip(
            root,
            &selection.iter().map(OsString::from).collect::<Vec<_>>(),
        )
        .unwrap()
    }

    #[test]
    fn rejects_traversal_duplicate_selection_and_case_colliding_archive_paths() {
        let dir = tempdir().unwrap();
        fs::write(dir.path().join("one"), b"1").unwrap();
        assert!(preflight_zip(dir.path(), &[OsString::from("../one")]).is_err());
        assert!(preflight_zip(dir.path(), &[OsString::from("one/two")]).is_err());
        assert!(
            preflight_zip(dir.path(), &[OsString::from("one"), OsString::from("ONE")]).is_err()
        );
        #[cfg(unix)]
        {
            fs::write(dir.path().join("A"), b"a").unwrap();
            fs::write(dir.path().join("a"), b"a").unwrap();
            assert!(
                preflight_zip(dir.path(), &[OsString::from("A"), OsString::from("a")]).is_err()
            );
        }
        let traversing_root = dir.path().join("..").join("escape");
        assert!(preflight_zip(&traversing_root, &[OsString::from("one")]).is_err());
    }

    #[test]
    fn writes_unicode_files_and_empty_directories() {
        let dir = tempdir().unwrap();
        fs::create_dir(dir.path().join("資料")).unwrap();
        fs::create_dir(dir.path().join("資料/空")).unwrap();
        fs::write(dir.path().join("資料/日本語.txt"), b"hello zip").unwrap();
        let plan = make_plan(dir.path(), &["資料"]);
        let mut stage = tempfile::tempfile().unwrap();
        write_zip(&plan, &mut stage, |_| Ok(())).unwrap();
        stage.seek(SeekFrom::Start(0)).unwrap();
        let mut archive = ZipArchive::new(stage).unwrap();
        let mut content = String::new();
        archive
            .by_name("資料/日本語.txt")
            .unwrap()
            .read_to_string(&mut content)
            .unwrap();
        assert_eq!(content, "hello zip");
        assert!(archive.by_name("資料/空/").unwrap().is_dir());
    }

    #[test]
    fn rejects_stage_alias_and_source_replacement_or_addition() {
        let dir = tempdir().unwrap();
        let source_path = dir.path().join("a.txt");
        fs::write(&source_path, b"").unwrap();
        let approved = make_plan(dir.path(), &["a.txt"]);
        let mut source = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&source_path)
            .unwrap();
        assert!(write_zip(&approved, &mut source, |_| Ok(())).is_err());
        drop(source);
        fs::rename(&source_path, dir.path().join("old.txt")).unwrap();
        fs::write(&source_path, b"").unwrap();
        assert!(write_zip(&approved, &mut tempfile::tempfile().unwrap(), |_| Ok(())).is_err());
        fs::remove_file(&source_path).unwrap();
        fs::create_dir(dir.path().join("selected")).unwrap();
        fs::write(dir.path().join("selected/child.txt"), b"old").unwrap();
        let approved = make_plan(dir.path(), &["selected"]);
        fs::write(dir.path().join("selected/new.txt"), b"new").unwrap();
        assert!(write_zip(&approved, &mut tempfile::tempfile().unwrap(), |_| Ok(())).is_err());
        let approved = make_plan(dir.path(), &["selected"]);
        fs::write(dir.path().join("unselected.txt"), b"new").unwrap();
        assert!(write_zip(&approved, &mut tempfile::tempfile().unwrap(), |_| Ok(())).is_ok());
    }

    #[test]
    fn cancellation_and_symlinks_fail_without_changing_sources() {
        let dir = tempdir().unwrap();
        fs::write(dir.path().join("a.txt"), vec![7; COPY_BUFFER_SIZE * 2]).unwrap();
        let plan = make_plan(dir.path(), &["a.txt"]);
        let source = fs::read(dir.path().join("a.txt")).unwrap();
        let mut stage = tempfile::tempfile().unwrap();
        let mut calls = 0;
        assert!(
            write_zip(&plan, &mut stage, |_| {
                calls += 1;
                if calls > 3 {
                    anyhow::bail!("cancel")
                }
                Ok(())
            })
            .is_err()
        );
        assert_eq!(fs::read(dir.path().join("a.txt")).unwrap(), source);
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            symlink(dir.path().join("a.txt"), dir.path().join("link")).unwrap();
            assert!(preflight_zip(dir.path(), &[OsString::from("link")]).is_err());
        }
    }
    #[cfg(unix)]
    #[test]
    fn rejects_intermediate_directory_symlink() {
        let dir = tempdir().unwrap();
        let outside = tempdir().unwrap();
        fs::create_dir(dir.path().join("selected")).unwrap();
        fs::write(dir.path().join("selected/file.txt"), b"inside").unwrap();
        let approved = make_plan(dir.path(), &["selected"]);
        let mut stage = tempfile::tempfile().unwrap();
        let mut calls = 0;
        assert!(
            write_zip(&approved, &mut stage, |_| {
                calls += 1;
                if calls == 2 {
                    fs::remove_dir_all(dir.path().join("selected"))?;
                    std::os::unix::fs::symlink(outside.path(), dir.path().join("selected"))?;
                }
                Ok(())
            })
            .is_err()
        );
    }
}
