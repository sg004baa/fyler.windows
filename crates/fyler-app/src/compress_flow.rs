//! ZIP compression preflight, confirmation, and Operation Host execution.

use std::path::{Component, Path, PathBuf};
use std::sync::atomic::AtomicBool;

use anyhow::{Context, ensure};
use fyler_core::path::TreePath;
use fyler_core::tree::EntryKind;
use fyler_fsops::compress::{ZipPlan, ZipProgress, preflight_zip, prepare_output};
use fyler_fsops::identity::{capture_move_parent, observe_move_file};

use crate::save_host::compress::Request;

#[derive(Debug)]
pub(super) struct PreparedCompression {
    plan: ZipPlan,
    target: PathBuf,
    owner: PathBuf,
    parent: fyler_core::undo::FileIdentity,
    previous: Option<(
        fyler_core::undo::FileIdentity,
        fyler_core::undo::Fingerprint,
    )>,
    names: Vec<String>,
}

#[derive(Debug)]
pub(super) struct CompressionRun {
    pub target: PathBuf,
    pub outcome: CompressionOutcome,
}

#[derive(Debug)]
pub(super) enum CompressionOutcome {
    Published,
    Stopped(String),
    RecoveryRequired(String),
}

impl PreparedCompression {
    pub(super) fn target(&self) -> &Path {
        &self.target
    }
    pub(super) fn confirm_lines(&self) -> Vec<String> {
        let bytes = self.plan.total_bytes();
        let mut lines = vec![
            format!("Create ZIP at {}", self.target.display()),
            format!(
                "{} selected item(s), {} file(s), {bytes} bytes",
                self.names.len(),
                self.plan.total_files()
            ),
        ];
        let shown = self.names.iter().take(8).cloned().collect::<Vec<_>>();
        lines.extend(shown);
        if self.names.len() > 8 {
            lines.push(format!("… and {} more", self.names.len() - 8));
        }
        if self.overwrites() {
            lines.push("Replace the existing file".into());
        }
        lines
    }

    pub(super) fn overwrites(&self) -> bool {
        self.previous.is_some()
    }

    /// Reuse the frozen source plan for a different vacant destination.
    /// This is only preflight. The user must approve the new path explicitly.
    pub(super) fn keep_both(mut self) -> anyhow::Result<Self> {
        ensure!(
            self.overwrites(),
            "ZIP target does not require another name"
        );
        let name = self
            .target
            .file_stem()
            .and_then(|s| s.to_str())
            .context("Invalid ZIP name")?;
        for n in 2..=100 {
            let candidate = self.target.with_file_name(format!("{name} ({n}).zip"));
            match std::fs::symlink_metadata(&candidate) {
                Ok(_) => continue,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error).context("Check an alternate ZIP filename"),
            }
            let guards = prepare_output(&self.plan, &candidate, &self.parent, None)?;
            drop(guards);
            self.target = candidate;
            self.previous = None;
            return Ok(self);
        }
        anyhow::bail!("No available alternative ZIP name; choose a new name in :FylerCompress")
    }

    pub(super) fn apply(
        self,
        cancel: &AtomicBool,
        mut on_progress: impl FnMut(fyler_core::report::ApplyProgress<String>) -> bool,
    ) -> CompressionRun {
        let target = self.target.clone();
        let mut progress = |progress: fyler_core::report::ApplyProgress<ZipProgress>| {
            let current = progress
                .current
                .map(|p| format!("{} / {} bytes", p.completed_bytes, p.total_bytes));
            on_progress(fyler_core::report::ApplyProgress {
                completed: progress.completed,
                total: progress.total,
                current,
            })
        };
        let request = Request::new(
            self.plan,
            self.target,
            self.owner,
            self.parent,
            self.previous,
        );
        CompressionRun {
            target,
            outcome: request.apply(cancel, &mut progress),
        }
    }
}

pub(super) fn prepare(
    root: &Path,
    items: Vec<(TreePath, EntryKind)>,
    destination: Option<String>,
) -> anyhow::Result<PreparedCompression> {
    ensure!(!items.is_empty(), "No items selected for ZIP compression");
    let parent = items[0]
        .0
        .parent()
        .context("The selected root cannot be compressed")?;
    ensure!(
        items
            .iter()
            .all(|(path, kind)| path.parent().as_ref() == Some(&parent)
                && matches!(kind, EntryKind::File | EntryKind::Dir)),
        "ZIP selections must be regular files or directories from the same parent"
    );
    let names = items
        .iter()
        .map(|(path, _)| path.name().unwrap().to_owned())
        .collect::<Vec<_>>();
    let parent_path = parent.to_fs_path(root);
    let selected = names
        .iter()
        .map(std::ffi::OsString::from)
        .collect::<Vec<_>>();
    let plan = preflight_zip(&parent_path, &selected)?;

    let default_name = if names.len() == 1 {
        let (path, kind) = &items[0];
        let name = path.name().unwrap();
        if *kind == EntryKind::File {
            Path::new(name)
                .file_stem()
                .and_then(|s| s.to_str())
                .filter(|s| !s.is_empty())
                .unwrap_or(name)
                .to_owned()
        } else {
            name.to_owned()
        }
    } else {
        parent_path
            .file_name()
            .and_then(|name| name.to_str())
            .context("Cannot infer a ZIP filename for selections at the volume root")?
            .to_owned()
    };
    let output = match destination {
        Some(destination) => {
            ensure!(
                !destination.ends_with(['/', '\\']) && !destination.ends_with([' ', '.']),
                "ZIP destination must end with a filename"
            );
            let supplied = PathBuf::from(&destination);
            ensure!(
                supplied
                    .components()
                    .all(|part| !matches!(part, Component::ParentDir)),
                "ZIP destination must not contain parent traversal"
            );
            ensure!(
                supplied.file_name().is_some(),
                "ZIP destination must not end with a path separator"
            );
            if !supplied.is_absolute() {
                ensure!(
                    supplied
                        .components()
                        .all(|part| !matches!(part, Component::Prefix(_) | Component::RootDir)),
                    "Relative ZIP destination must not be rooted or drive-prefixed"
                );
            }
            let resolved = if supplied.is_absolute() {
                supplied
            } else {
                parent_path.join(supplied)
            };
            ensure!(
                resolved
                    .extension()
                    .and_then(|ext| ext.to_str())
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("zip")),
                "Explicit ZIP filename must end in .zip"
            );
            resolved
        }
        None => parent_path.join(format!("{default_name}.zip")),
    };
    ensure!(
        output
            .file_name()
            .is_some_and(|name| name.to_string_lossy().to_lowercase().ends_with(".zip")),
        "ZIP destination must end in .zip"
    );
    ensure!(
        items
            .iter()
            .all(|(path, _)| path.to_fs_path(root) != output),
        "ZIP destination is one of the selected inputs"
    );
    let target_parent = output.parent().context("ZIP destination has no parent")?;
    ensure!(
        target_parent.is_dir(),
        "ZIP destination parent does not exist"
    );
    let parent_identity = capture_move_parent(target_parent)?;
    let previous = observe_move_file(&output)?;
    drop(prepare_output(
        &plan,
        &output,
        &parent_identity,
        previous.as_ref(),
    )?);
    Ok(PreparedCompression {
        plan,
        target: output,
        owner: root.to_owned(),
        parent: parent_identity,
        previous,
        names,
    })
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alternate_zip_does_not_touch_the_original_existing_or_next_occupied_name() {
        let (_tmp, root) = fixture();
        let requested = root.join("one.zip");
        let occupied = root.join("one (2).zip");
        std::fs::write(&requested, b"original").unwrap();
        std::fs::write(&occupied, b"occupied").unwrap();
        let original = prepare(
            &root,
            vec![(TreePath::parse("one.txt"), EntryKind::File)],
            None,
        )
        .unwrap();
        assert!(original.overwrites());
        let plan = original.keep_both().unwrap();
        assert_eq!(plan.target(), root.join("one (3).zip"));
        assert!(!plan.overwrites());
        assert!(!plan.target().exists());
        assert_eq!(std::fs::read(&requested).unwrap(), b"original");
        assert_eq!(std::fs::read(&occupied).unwrap(), b"occupied");
        assert!(plan.keep_both().is_err());
    }

    fn fixture() -> (tempfile::TempDir, PathBuf) {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        std::fs::create_dir(&root).unwrap();
        std::fs::create_dir(root.join("folder")).unwrap();
        std::fs::write(root.join("one.txt"), b"one").unwrap();
        std::fs::write(root.join("two.txt"), b"two").unwrap();
        (temp, root)
    }

    #[test]
    fn defaults_and_explicit_destination_are_parent_relative() {
        let (_temp, root) = fixture();
        let prepared = prepare(
            &root,
            vec![(TreePath::parse("one.txt"), EntryKind::File)],
            None,
        )
        .unwrap();
        assert_eq!(prepared.target, root.join("one.zip"));
        let prepared = prepare(
            &root,
            vec![(TreePath::parse("one.txt"), EntryKind::File)],
            Some("custom.zip".into()),
        )
        .unwrap();
        assert_eq!(prepared.target, root.join("custom.zip"));
    }

    #[test]
    fn multi_selection_requires_same_parent_and_defaults_to_parent_name() {
        let (_temp, root) = fixture();
        let prepared = prepare(
            &root,
            vec![
                (TreePath::parse("one.txt"), EntryKind::File),
                (TreePath::parse("two.txt"), EntryKind::File),
            ],
            None,
        )
        .unwrap();
        assert_eq!(prepared.target, root.join("root.zip"));
        assert!(
            prepare(
                &root,
                vec![
                    (TreePath::parse("one.txt"), EntryKind::File),
                    (TreePath::parse("folder/child.txt"), EntryKind::File),
                ],
                None
            )
            .is_err()
        );
    }

    #[test]
    fn collisions_and_self_output_are_rejected_or_authorized() {
        let (_temp, root) = fixture();
        std::fs::write(root.join("existing.zip"), b"old").unwrap();
        let prepared = prepare(
            &root,
            vec![(TreePath::parse("one.txt"), EntryKind::File)],
            Some("existing.zip".into()),
        )
        .unwrap();
        assert!(prepared.overwrites());
        assert!(
            prepare(
                &root,
                vec![(TreePath::parse("existing.zip"), EntryKind::File)],
                Some("existing.zip".into())
            )
            .is_err()
        );
    }
    #[test]
    fn nested_multi_selection_uses_its_real_directory_and_leaf_name() {
        let (_temp, root) = fixture();
        let nested = root.join("nested");
        std::fs::create_dir(&nested).unwrap();
        std::fs::write(root.join("child.txt"), b"pane-root sibling").unwrap();
        std::fs::write(nested.join("child.txt"), b"nested source").unwrap();
        std::fs::write(nested.join("other.txt"), b"nested other").unwrap();
        let prepared = prepare(
            &root,
            vec![
                (TreePath::parse("nested/child.txt"), EntryKind::File),
                (TreePath::parse("nested/other.txt"), EntryKind::File),
            ],
            None,
        )
        .unwrap();
        assert_eq!(prepared.plan.root(), nested);
        assert_eq!(prepared.target, nested.join("nested.zip"));
    }
}
