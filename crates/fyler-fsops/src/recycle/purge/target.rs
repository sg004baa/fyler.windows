use std::collections::HashMap;
use std::ffi::OsString;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};

use anyhow::{Context, anyhow, bail};
use fyler_core::undo::FileIdentity;
use windows::Win32::UI::Shell::{
    IShellItem, SHCreateItemFromParsingName, SIGDN_DESKTOPABSOLUTEPARSING, SIGDN_FILESYSPATH,
};
use windows::core::PCWSTR;

use crate::drives::VolumeLocation;
use crate::recycle::RecycleEntry;

/// Immutable identity captured for one user-approved Recycle Bin item.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PurgeTarget {
    shell_id: Vec<u16>,
    identity: FileIdentity,
    physical_path: PathBuf,
    volume: PathBuf,
    original: PathBuf,
    restore_parent: Option<FileIdentity>,
}

#[derive(Debug)]
pub(super) enum RestoreSkip {
    ParentMissing,
    ParentUnverifiable,
    ParentChanged,
    NameOccupied,
}

impl std::fmt::Display for RestoreSkip {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::ParentMissing => "Original directory is missing; verify the original volume, prepare the folder separately, then refresh and review this restore again",
            Self::ParentUnverifiable => "Could not verify the original directory or volume; check its identity and permissions, then refresh and review again",
            Self::ParentChanged => "The approved original directory changed; verify the current directory, then refresh and review again",
            Self::NameOccupied => "Original location already has an item; nothing was overwritten. Resolve the conflict separately, refresh, and review again",
        })
    }
}
impl std::error::Error for RestoreSkip {}

impl PurgeTarget {
    /// Bind the supplied UI entries to their current Shell rows and snapshot exact targets.
    pub fn prepare(entries: &[RecycleEntry]) -> anyhow::Result<Vec<Self>> {
        let _apartment = crate::openwith::ComApartment::initialize()?;
        let mut wanted = HashMap::with_capacity(entries.len());
        for (index, entry) in entries.iter().enumerate() {
            if wanted
                .insert(entry.identity.as_slice(), (index, entry))
                .is_some()
            {
                bail!("Duplicate Shell identity in purge selection");
            }
        }

        let rows = trash::os_limited::list().context("Failed to list the Recycle Bin")?;
        let mut found: Vec<Option<Self>> = (0..entries.len()).map(|_| None).collect();
        for row in rows {
            let id: Vec<u16> = row.id.encode_wide().collect();
            let Some(&(index, entry)) = wanted.get(id.as_slice()) else {
                continue;
            };
            anyhow::ensure!(found[index].is_none(), "Duplicate live Shell identity");
            anyhow::ensure!(
                row.name.to_string_lossy() == entry.name
                    && row.original_parent == entry.original_parent,
                "Recycle Bin row no longer matches the selected entry"
            );
            let item = shell_item(&id)?;
            let target = Self::capture(&item, entry)?;
            if let Some(snapshot) = &entry.target {
                anyhow::ensure!(
                    snapshot.identity == target.identity && snapshot.volume == target.volume,
                    "Recycle Bin item changed since enumeration"
                );
            }
            found[index] = Some(target);
        }

        found
            .into_iter()
            .enumerate()
            .map(|(index, target)| {
                target.ok_or_else(|| {
                    anyhow!("Selected Recycle Bin item is no longer present at index {index}")
                })
            })
            .collect()
    }

    pub(in crate::recycle) fn capture(
        item: &IShellItem,
        entry: &RecycleEntry,
    ) -> anyhow::Result<Self> {
        let physical_path = file_path(item)?;
        let identity = crate::identity::capture_identity(&physical_path)?;
        let volume = VolumeLocation::capture(&physical_path)?.volume_device();
        let original = entry.original_parent.join(&entry.name);
        let restore_parent = crate::identity::capture_move_parent(&entry.original_parent).ok();
        Ok(Self {
            shell_id: entry.identity.clone(),
            identity,
            physical_path,
            volume,
            original,
            restore_parent,
        })
    }

    pub fn matches(&self, entry: &RecycleEntry) -> bool {
        self.shell_id == entry.identity
            && !self.shell_id.is_empty()
            && !self.shell_id.contains(&0)
            && self.original == entry.original_parent.join(&entry.name)
            && self.physical_path.is_absolute()
            && !self
                .physical_path
                .components()
                .any(|c| matches!(c, std::path::Component::ParentDir))
    }

    pub fn attests_restore(
        &self,
        evidence: &crate::recycle::restore_evidence::RestoreEvidence,
    ) -> bool {
        evidence.names(&self.original, &self.shell_id)
            && evidence.admits(&self.identity, self.restore_parent.as_ref(), &self.volume)
    }

    pub(super) fn restore_destination(&self) -> anyhow::Result<&Path> {
        let parent = self.original.parent().context("Missing original parent")?;
        match std::fs::symlink_metadata(crate::long_path::to_fs(parent)) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err(RestoreSkip::ParentMissing.into());
            }
            Err(error) => return Err(error).context(RestoreSkip::ParentUnverifiable),
            Ok(_) => (),
        }
        let expected = self
            .restore_parent
            .as_ref()
            .ok_or(RestoreSkip::ParentUnverifiable)?;
        ensure_same_volume(&self.volume, parent).context(RestoreSkip::ParentUnverifiable)?;
        let observed = crate::identity::capture_move_parent(parent)
            .context(RestoreSkip::ParentUnverifiable)?;
        if &observed != expected {
            return Err(RestoreSkip::ParentChanged.into());
        }
        match std::fs::symlink_metadata(crate::long_path::to_fs(&self.original)) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(&self.original),
            Err(e) => Err(e.into()),
            Ok(_) => Err(RestoreSkip::NameOccupied.into()),
        }
    }

    pub(super) fn pin_restore_parent(
        &self,
    ) -> anyhow::Result<crate::apply::fixture_rename::LocalDirectory> {
        let dest = self.restore_destination()?;
        let parent = dest.parent().context("Missing original parent")?;
        let pin =
            crate::apply::fixture_rename::LocalDirectory::open(&crate::long_path::from_fs(parent))
                .context(RestoreSkip::ParentUnverifiable)?;
        if Some(pin.identity().context(RestoreSkip::ParentUnverifiable)?) != self.restore_parent {
            return Err(RestoreSkip::ParentChanged.into());
        }
        self.restore_destination()?;
        Ok(pin)
    }

    /// Optional evidence only for exact, ordinary stored files. The shell
    /// object/parent have already been rebound; no inaccessible guess.
    pub(super) fn capture_restore_evidence(
        &self,
    ) -> anyhow::Result<crate::recycle::restore_evidence::RestoreEvidence> {
        let (file, attrs) = crate::identity::observe_move_file(&self.physical_path)?
            .context("Approved Recycle Bin file not present")?;
        anyhow::ensure!(file == self.identity, "Approved Recycle Bin file changed");
        crate::recycle::restore_evidence::RestoreEvidence::capture(
            self.original.clone(),
            self.restore_parent
                .clone()
                .context("Original parent unavailable")?,
            file,
            attrs,
            self.volume.clone(),
            self.shell_id.clone(),
        )
    }

    pub(super) fn confirm_restored(&self) -> anyhow::Result<()> {
        self.confirm_removed()?;
        self.verify_root_path(&self.original)?;
        let parent = self.original.parent().context("Missing original parent")?;
        anyhow::ensure!(
            Some(crate::identity::capture_move_parent(parent)?) == self.restore_parent,
            "The admitted original directory changed during restore"
        );
        Ok(())
    }

    /// Rebind only the captured Shell parsing ID; never resolve by path/name.
    pub(super) fn rebind(&self) -> anyhow::Result<Option<IShellItem>> {
        ensure_same_volume(
            &self.volume,
            self.physical_path
                .parent()
                .context("Missing parent for Shell item path")?,
        )?;
        let rows = trash::os_limited::list().context("Failed to list the Recycle Bin")?;
        let Some(row) = rows
            .into_iter()
            .find(|row| row.id.encode_wide().eq(self.shell_id.iter().copied()))
        else {
            return Ok(None);
        };
        anyhow::ensure!(
            row.original_path() == self.original,
            "Original Shell path changed"
        );
        let item = shell_item(&self.shell_id)?;
        self.verify_item(&item)?;
        Ok(Some(item))
    }

    pub(super) fn preview(
        &self,
        page: u32,
        rotation: u8,
    ) -> anyhow::Result<crate::preview::Document> {
        self.rebind()?
            .context("Selected Recycle Bin entry is no longer present")?;
        let doc = crate::preview::read_matching(
            &self.physical_path,
            page,
            rotation,
            Some(&self.identity),
        )?;
        self.rebind()?
            .context("Selected Recycle Bin entry disappeared during preview")?;
        Ok(doc)
    }

    /// Validate the item passed to IFileOperation immediately before deletion.
    pub(super) fn verify_item(&self, item: &IShellItem) -> anyhow::Result<()> {
        anyhow::ensure!(
            parsing_id(item)? == self.shell_id,
            "Shell item parsing identity does not match the approved target"
        );
        anyhow::ensure!(
            self.is_root_callback(item)?,
            "Shell item is not the approved root"
        );
        self.verify_root_path(&self.physical_path)
    }

    /// Classify a callback path as the approved root or one of its descendants.
    pub(super) fn is_root_callback(&self, item: &IShellItem) -> anyhow::Result<bool> {
        let path = crate::long_path::to_fs(&file_path(item)?);
        match contained_path(&self.physical_path, &path)? {
            Containment::Root => Ok(true),
            Containment::Descendant => Ok(false),
        }
    }

    /// Revalidate the approved root and every physical directory leading to a child callback.
    pub(super) fn verify_descendant(&self, item: &IShellItem) -> anyhow::Result<()> {
        let path = crate::long_path::to_fs(&file_path(item)?);
        anyhow::ensure!(
            matches!(
                contained_path(&self.physical_path, &path)?,
                Containment::Descendant
            ),
            "Shell callback is not a strict descendant of the approved target"
        );
        self.verify_root_path(&self.physical_path)?;

        let root = crate::long_path::to_fs(&self.physical_path);
        let metadata =
            std::fs::symlink_metadata(&root).context("Inspect the approved directory")?;
        anyhow::ensure!(
            metadata.is_dir() && !crate::scan::is_link_or_reparse(&metadata),
            "Shell callback traverses a root that is not an ordinary directory"
        );
        let components: Vec<_> = path.strip_prefix(&root)?.components().collect();
        let mut current = root;
        for (index, component) in components.iter().enumerate() {
            let std::path::Component::Normal(name) = component else {
                bail!("Shell callback path contains a non-normal component");
            };
            current.push(name);
            let metadata = std::fs::symlink_metadata(crate::long_path::to_fs(&current))
                .context("Failed to inspect a Shell callback path component")?;
            anyhow::ensure!(
                !crate::scan::is_link_or_reparse(&metadata),
                "Shell callback path contains a reparse point"
            );
            if index + 1 < components.len() {
                anyhow::ensure!(
                    metadata.is_dir(),
                    "Shell callback path traverses a non-directory"
                );
            }
        }
        Ok(())
    }

    fn verify_root_path(&self, path: &Path) -> anyhow::Result<()> {
        ensure_same_volume(&self.volume, path)?;
        let current = crate::identity::capture_identity(path)?;
        anyhow::ensure!(current == self.identity, "Physical file identity changed");
        Ok(())
    }

    /// Confirm both the captured Shell identity and physical backing path are gone.
    pub(super) fn confirm_removed(&self) -> anyhow::Result<()> {
        let shell_absent = self.rebind()?.is_none();
        let physical_absent =
            match std::fs::symlink_metadata(crate::long_path::to_fs(&self.physical_path)) {
                Ok(_) => false,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => true,
                Err(error) => {
                    return Err(error).context("Failed to inspect the approved physical path");
                }
            };
        anyhow::ensure!(
            shell_absent && physical_absent,
            "The approved item remains in the Recycle Bin or at its physical path"
        );
        Ok(())
    }
}

fn shell_item(id: &[u16]) -> anyhow::Result<IShellItem> {
    let mut parsing = id.to_vec();
    parsing.push(0);
    // The parsing ID is a NUL-terminated string captured from Shell enumeration.
    unsafe { SHCreateItemFromParsingName(PCWSTR(parsing.as_ptr()), None) }
        .context("Failed to resolve the captured Shell item")
}

fn parsing_id(item: &IShellItem) -> anyhow::Result<Vec<u16>> {
    display_name(item, SIGDN_DESKTOPABSOLUTEPARSING)
}

fn file_path(item: &IShellItem) -> anyhow::Result<PathBuf> {
    let wide = display_name(item, SIGDN_FILESYSPATH)?;
    let path = PathBuf::from(OsString::from_wide(&wide));
    anyhow::ensure!(
        path.is_absolute()
            && !path
                .components()
                .any(|part| part == std::path::Component::ParentDir),
        "Shell returned a non-absolute or traversing physical path"
    );
    Ok(path)
}

fn display_name(
    item: &IShellItem,
    kind: windows::Win32::UI::Shell::SIGDN,
) -> anyhow::Result<Vec<u16>> {
    let value = unsafe { item.GetDisplayName(kind) }?;
    let mut len = 0;
    unsafe {
        while *value.0.add(len) != 0 {
            len += 1;
        }
        let result = std::slice::from_raw_parts(value.0, len).to_vec();
        windows::Win32::System::Com::CoTaskMemFree(Some(value.0.cast()));
        Ok(result)
    }
}

fn ensure_same_volume(captured: &Path, path: &Path) -> anyhow::Result<()> {
    let current = VolumeLocation::capture(path)?;
    anyhow::ensure!(
        current.volume_device() == captured,
        "Shell item moved to a different volume"
    );
    Ok(())
}
#[derive(Clone, Copy)]
enum Containment {
    Root,
    Descendant,
}

fn contained_path(root: &Path, path: &Path) -> anyhow::Result<Containment> {
    let root = crate::long_path::to_fs(root);
    let path = crate::long_path::to_fs(path);
    if root == path {
        return Ok(Containment::Root);
    }
    let suffix = path
        .strip_prefix(&root)
        .context("Shell callback path is outside the approved root")?;
    anyhow::ensure!(
        suffix
            .components()
            .all(|component| matches!(component, std::path::Component::Normal(_))),
        "Shell callback path contains a non-normal component"
    );
    anyhow::ensure!(
        suffix.components().next().is_some(),
        "Shell callback path is not a strict descendant"
    );
    Ok(Containment::Descendant)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "requires a disposable Windows NTFS root; does not call the Recycle Bin"]
    fn missing_parent_requires_a_fresh_review_after_separate_preparation() -> anyhow::Result<()> {
        let fixture = tempfile::tempdir()?;
        let parent = fixture.path().join("original-parent");
        let retained = fixture.path().join("retained-original-parent");
        std::fs::create_dir(&parent)?;
        let source = fixture.path().join("test-source-only");
        std::fs::write(&source, "generated fixture")?;
        let path = parent.join("original-file.txt");
        let mut frozen = PurgeTarget {
            shell_id: vec![65],
            identity: crate::identity::capture_identity(&source)?,
            physical_path: source,
            volume: VolumeLocation::capture(&parent)?.volume_device(),
            original: path.clone(),
            restore_parent: Some(crate::identity::capture_move_parent(&parent)?),
        };

        // Keep the original directory allocated so the same path cannot
        // accidentally acquire its identity again when separately prepared.
        std::fs::rename(&parent, &retained)?;
        assert!(matches!(
            frozen
                .restore_destination()
                .unwrap_err()
                .downcast_ref::<RestoreSkip>(),
            Some(RestoreSkip::ParentMissing)
        ));
        std::fs::create_dir(&parent)?;
        assert!(matches!(
            frozen
                .pin_restore_parent()
                .unwrap_err()
                .downcast_ref::<RestoreSkip>(),
            Some(RestoreSkip::ParentChanged)
        ));
        let mut unverified = frozen.clone();
        unverified.restore_parent = None;
        assert!(matches!(
            unverified
                .pin_restore_parent()
                .unwrap_err()
                .downcast_ref::<RestoreSkip>(),
            Some(RestoreSkip::ParentUnverifiable)
        ));
        assert!(!path.exists());

        // A new review can capture the newly prepared parent's actual ID;
        // the first, frozen approval was not silently updated by the Host.
        frozen.restore_parent = Some(crate::identity::capture_move_parent(&parent)?);
        let pin = frozen.pin_restore_parent()?;
        assert_eq!(frozen.restore_destination()?, path);
        std::fs::write(&path, "untouched collision")?;
        assert!(matches!(
            frozen
                .restore_destination()
                .unwrap_err()
                .downcast_ref::<RestoreSkip>(),
            Some(RestoreSkip::NameOccupied)
        ));
        drop(pin);
        assert_eq!(std::fs::read_to_string(&path)?, "untouched collision");
        Ok(())
    }
}
