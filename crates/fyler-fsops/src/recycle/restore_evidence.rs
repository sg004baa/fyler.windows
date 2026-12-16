//! Evidence for a possible inverse of an exact Shell restore. It grants no
//! filesystem operation; never convert this evidence to a path-based delete.
use std::path::PathBuf;

use anyhow::{Context, Result, ensure};
use fyler_core::undo::{FileIdentity, Fingerprint};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RestoreEvidence {
    original: PathBuf,
    parent_id: FileIdentity,
    file_id: FileIdentity,
    post: Fingerprint,
    volume: PathBuf,
    shell_id: Vec<u16>,
}

impl RestoreEvidence {
    pub fn names(&self, original: &std::path::Path, shell_id: &[u16]) -> bool {
        self.original == original && self.shell_id == shell_id
    }

    pub fn original(&self) -> &std::path::Path {
        &self.original
    }

    #[cfg(windows)]
    pub(super) fn admits(
        &self,
        id: &FileIdentity,
        parent: Option<&FileIdentity>,
        volume: &std::path::Path,
    ) -> bool {
        &self.file_id == id && parent == Some(&self.parent_id) && self.volume == volume
    }

    #[cfg(any(windows, test))]
    pub(super) fn capture(
        original: PathBuf,
        parent_id: FileIdentity,
        file_id: FileIdentity,
        post: Fingerprint,
        volume: PathBuf,
        shell_id: Vec<u16>,
    ) -> Result<Self> {
        ensure!(
            original.is_absolute()
                && original.parent().is_some()
                && original.file_name().is_some()
                && !original
                    .components()
                    .any(|part| matches!(part, std::path::Component::ParentDir)),
            "Restore path is not an ordinary absolute location"
        );
        ensure!(
            !shell_id.is_empty() && shell_id.len() <= 8192 && !shell_id.contains(&0),
            "Shell restore identity unproven"
        );
        ensure!(
            post.kind == fyler_core::tree::EntryKind::File
                && post.link_target.is_none()
                && post.size.is_some()
                && post.mtime.is_some()
                && file_id.volume == parent_id.volume,
            "Only ordinary restored files can be tracked"
        );
        Ok(Self {
            original,
            parent_id,
            file_id,
            post,
            volume,
            shell_id,
        })
    }

    /// Validate a *current* version of a restore receipt against the actual
    /// admitted parent and file. Merely finding the same path or size is not evidence.
    pub fn validate(&self) -> Result<()> {
        let parent = self.original.parent().context("Missing restored parent")?;
        #[cfg(windows)]
        ensure!(
            crate::drives::VolumeLocation::capture(parent)?.volume_device() == self.volume,
            "Restored volume changed"
        );
        ensure!(
            crate::identity::capture_move_parent(parent)? == self.parent_id,
            "Restored parent changed or is unavailable"
        );
        let (file, post) = crate::identity::observe_move_file(&self.original)?
            .context("Restored file is absent")?;
        ensure!(
            file == self.file_id && post == self.post,
            "Restored ordinary file was replaced or modified"
        );
        ensure!(
            crate::identity::capture_move_parent(parent)? == self.parent_id,
            "Restored parent changed during inspection"
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn evidence_rejects_replacement_changed_contents_and_the_same_inode_under_a_new_parent()
    -> Result<()> {
        let f = tempfile::tempdir()?;
        let parent = f.path().join("generated-parent");
        std::fs::create_dir(&parent)?;
        let original = parent.join("file.txt");
        std::fs::write(&original, "generated original")?;
        let parent_id = crate::identity::capture_move_parent(&parent)?;
        let (file_id, post) = crate::identity::observe_move_file(&original)?.unwrap();
        #[cfg(windows)]
        let volume = crate::drives::VolumeLocation::capture(&parent)?.volume_device();
        #[cfg(not(windows))]
        let volume = f.path().to_owned();
        assert!(
            RestoreEvidence::capture(
                original.clone(),
                parent_id.clone(),
                file_id.clone(),
                post.clone(),
                volume.clone(),
                vec![]
            )
            .is_err()
        );
        let receipt =
            RestoreEvidence::capture(original.clone(), parent_id, file_id, post, volume, vec![65])?;
        receipt.validate()?;
        std::fs::write(&original, "changed contents with another size")?;
        assert!(receipt.validate().is_err());

        let stored = parent.join("saved-original.txt");
        std::fs::rename(&original, &stored)?;
        std::fs::write(&original, "generated original")?;
        assert!(receipt.validate().is_err());

        // Take a fresh legitimate witness and preserve exactly that file ID
        // underneath a different replacement parent.
        let mut shifted = receipt.clone();
        let (id, post) = crate::identity::observe_move_file(&original)?.unwrap();
        shifted.file_id = id;
        shifted.post = post;
        shifted.validate()?;
        let moved = f.path().join("old-parent");
        std::fs::rename(&parent, &moved)?;
        std::fs::create_dir(&parent)?;
        std::fs::hard_link(moved.join("file.txt"), &original)?;
        assert!(shifted.validate().is_err());
        Ok(())
    }
}
