use std::path::{Path, PathBuf};

use fyler_core::plan::FsOperation;
use fyler_core::tree::EntryKind;
use fyler_core::undo::{FileIdentity, Fingerprint};
use fyler_fsops::apply::is_case_only_rename;
use fyler_fsops::classify::{MoveClass, classify_move};
use fyler_fsops::identity::{capture_move_parent, observe_move_file};
use serde::{Deserialize, Serialize};

use super::validate_path;

/// Evidence collected before a no-overwrite move begins. It describes the file
/// observed after a crash without claiming that the interrupted Host moved it.
#[derive(Serialize, Deserialize)]
pub(super) struct MoveEvidence {
    parent_from: FileIdentity,
    parent_to: FileIdentity,
    file: FileIdentity,
    attributes: Fingerprint,
}

impl MoveEvidence {
    pub(super) fn capture(root: &Path, operation: &FsOperation) -> Option<Self> {
        let (from, to) = endpoints(root, operation)?;
        let (parent_from, parent_to) = parents(&from, &to)?;
        let (file, attributes) = observe_move_file(&from).ok()??;
        if observe_move_file(&to).ok()?.is_some()
            || file.volume != parent_from.volume
            || file.volume != parent_to.volume
            || classify_move(&from, &to, EntryKind::File).ok()? != MoveClass::SameVolumeRename
        {
            return None;
        }
        Some(Self {
            parent_from,
            parent_to,
            file,
            attributes,
        })
    }

    pub(super) fn interrupted_label(
        &self,
        root: &Path,
        operation: &FsOperation,
    ) -> Option<&'static str> {
        let (from, to) = endpoints(root, operation)?;
        let (parent_from, parent_to) = parents(&from, &to)?;
        if parent_from != self.parent_from || parent_to != self.parent_to {
            return None;
        }
        let observed_from = observe_move_file(&from).ok()?;
        let observed_to = observe_move_file(&to).ok()?;
        let matches = |(file, attributes): &(FileIdentity, Fingerprint)| {
            *file == self.file && *attributes == self.attributes
        };
        match (observed_from, observed_to) {
            (Some(file), None) if matches(&file) => {
                Some("Original file at source; result not recorded")
            }
            (None, Some(file)) if matches(&file) => {
                Some("Original file at destination; result not recorded")
            }
            _ => None,
        }
    }
}

fn endpoints(root: &Path, operation: &FsOperation) -> Option<(PathBuf, PathBuf)> {
    let FsOperation::Move { from, to, .. } = operation else {
        return None;
    };
    if from == to || is_case_only_rename(from, to) {
        return None;
    }
    validate_path(from).ok()?;
    validate_path(to).ok()?;
    Some((from.to_fs_path(root), to.to_fs_path(root)))
}

fn parents(from: &Path, to: &Path) -> Option<(FileIdentity, FileIdentity)> {
    let (from, to) = (from.parent()?, to.parent()?);
    let from_parent = capture_move_parent(from).ok()?;
    let to_parent = if from == to {
        from_parent.clone()
    } else {
        capture_move_parent(to).ok()?
    };
    Some((from_parent, to_parent))
}

#[cfg(test)]
mod tests {
    use super::*;
    use fyler_core::id::EntryId;
    use fyler_core::path::TreePath;
    use std::fs;

    fn movement(from: &str, to: &str) -> FsOperation {
        FsOperation::Move {
            id: EntryId(1),
            from: TreePath::parse(from),
            to: TreePath::parse(to),
        }
    }

    #[test]
    fn interrupted_move_evidence_requires_the_original_parent() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path();
        fs::create_dir(root.join("to")).unwrap();
        fs::write(root.join("old.txt"), b"test data").unwrap();
        let op = movement("old.txt", "to/new.txt");
        let evidence = MoveEvidence::capture(root, &op).expect("ordinary same-volume file move");
        fs::rename(root.join("to"), root.join("original-to")).unwrap();
        fs::create_dir(root.join("to")).unwrap();
        assert_eq!(evidence.interrupted_label(root, &op), None);
    }

    #[test]
    fn case_only_and_occupied_destination_do_not_create_evidence() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path();
        fs::write(root.join("old.txt"), b"original").unwrap();
        fs::write(root.join("occupied.txt"), b"existing destination").unwrap();
        assert!(MoveEvidence::capture(root, &movement("old.txt", "OLD.txt")).is_none());
        assert!(MoveEvidence::capture(root, &movement("old.txt", "occupied.txt")).is_none());
    }
}
