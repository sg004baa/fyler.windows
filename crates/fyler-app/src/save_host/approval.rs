use std::collections::{HashMap, HashSet};
use std::path::Path;

use anyhow::{Context, ensure};
use fyler_core::path::TreePath;
use fyler_core::plan::{FsOperation, OperationPlan};
use fyler_core::tree::EntryKind;
use fyler_core::undo::{FileIdentity, Fingerprint, UndoStep};
use fyler_fsops::identity::{capture_fingerprint, capture_identity};
use serde::{Deserialize, Serialize};

use crate::save_recovery::{capture_root, validate_path};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Evidence {
    identity: FileIdentity,
    attributes: Fingerprint,
}

impl Evidence {
    fn capture(path: &Path) -> anyhow::Result<Self> {
        let identity = capture_identity(path)?;
        let attributes = capture_fingerprint(path)?;
        ensure!(
            capture_identity(path)? == identity,
            "Object changed while being inspected"
        );
        Ok(Self {
            identity,
            attributes,
        })
    }
}

/// Evidence from the plan preview, before the user sees the confirmation.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Approval {
    pub(super) root_identity: Option<FileIdentity>,
    entries: Vec<(TreePath, Evidence)>,
}

impl Approval {
    pub(crate) fn capture(
        root: &Path,
        plan: &OperationPlan,
        overwrites: &HashSet<TreePath>,
    ) -> Self {
        let root_identity = capture_root(root).ok();
        let mut paths = HashSet::new();
        for op in &plan.ops {
            let (source, destination) = endpoints(op);
            for leaf in source.into_iter().chain(destination) {
                let mut parent = leaf.parent();
                while let Some(path) = parent.filter(|path| !path.is_root()) {
                    parent = path.parent();
                    paths.insert(path);
                }
            }
            paths.extend(source.cloned());
            paths.extend(
                destination
                    .filter(|path| overwrites.contains(*path))
                    .cloned(),
            );
        }
        let entries = paths
            .into_iter()
            .filter_map(|path| {
                Some((
                    path.clone(),
                    Evidence::capture(&path.to_fs_path(root)).ok()?,
                ))
            })
            .collect();
        Self {
            root_identity,
            entries,
        }
    }

    pub(super) fn validate(&self) -> anyhow::Result<()> {
        let mut paths = HashSet::new();
        for (path, _) in &self.entries {
            validate_path(path)?;
            ensure!(paths.insert(path), "Duplicate save approval for {path}");
        }
        Ok(())
    }
}

pub(super) struct Guard {
    entries: HashMap<TreePath, Evidence>,
    produced_dirs: HashMap<TreePath, Evidence>,
}

impl Guard {
    pub(super) fn new(approval: Approval) -> Self {
        Self {
            entries: approval.entries.into_iter().collect(),
            produced_dirs: HashMap::new(),
        }
    }

    pub(super) fn verify(
        &self,
        root: &Path,
        operation: &FsOperation,
        overwrites: &HashSet<TreePath>,
    ) -> anyhow::Result<()> {
        let (source, destination) = endpoints(operation);
        for leaf in source.into_iter().chain(destination) {
            let mut ancestors = Vec::new();
            let mut parent = leaf.parent();
            while let Some(path) = parent.filter(|path| !path.is_root()) {
                parent = path.parent();
                ancestors.push(path);
            }
            for path in ancestors.iter().rev() {
                self.verify_path(root, path, true)?;
            }
        }
        for path in source
            .into_iter()
            .chain(destination.filter(|path| overwrites.contains(*path)))
        {
            self.verify_path(root, path, false)?;
        }
        Ok(())
    }

    fn verify_path(&self, root: &Path, path: &TreePath, directory: bool) -> anyhow::Result<()> {
        let expected = self
            .expected(path, directory)
            .with_context(|| format!("No approved identity for {path}"))?;
        let current = Evidence::capture(&path.to_fs_path(root))
            .with_context(|| format!("Could not verify approved object {path}"))?;
        ensure!(
            &current == expected && (!directory || current.attributes.kind == EntryKind::Dir),
            "Approved object changed: {path}"
        );
        Ok(())
    }

    fn expected(&self, path: &TreePath, directory: bool) -> Option<&Evidence> {
        directory
            .then(|| self.produced_dirs.get(path))
            .flatten()
            .or_else(|| self.entries.get(path))
    }

    #[cfg(windows)]
    pub(super) fn pin_rename(
        &self,
        root: &Path,
        root_identity: &FileIdentity,
        operation: &FsOperation,
        overwrites: &HashSet<TreePath>,
    ) -> anyhow::Result<Option<fyler_fsops::apply::fixture_rename::PinnedRename>> {
        use fyler_fsops::apply::{
            fixture_rename::{LocalDirectory, PinnedRename},
            is_case_only_rename,
        };

        let FsOperation::Move { from, to, .. } = operation else {
            return Ok(None);
        };
        if overwrites.contains(to) || is_case_only_rename(from, to) {
            return Ok(None);
        }
        let source = self
            .expected(from, false)
            .context("Missing approved rename source")?;
        if !matches!(source.attributes.kind, EntryKind::File | EntryKind::Dir) {
            return Ok(None);
        }
        let parent_identity = |path: &TreePath| {
            let parent = path.parent().context("Missing approved rename parent")?;
            if parent.is_root() {
                Ok(root_identity)
            } else {
                self.expected(&parent, true)
                    .map(|evidence| &evidence.identity)
                    .with_context(|| format!("Missing approved identity for {parent}"))
            }
        };
        let parents = (parent_identity(from)?, parent_identity(to)?);
        if parents.0.volume != root_identity.volume
            || parents.1.volume != root_identity.volume
            || !LocalDirectory::supports_volume(root)?
        {
            return Ok(None);
        }
        PinnedRename::open(
            &from.to_fs_path(root),
            &to.to_fs_path(root),
            parents,
            (&source.identity, &source.attributes),
        )
        .map(Some)
    }

    pub(super) fn record(&mut self, operation: &FsOperation, receipts: &[UndoStep]) {
        // Only a successful operation can authorize a new directory for later
        // items. Use the identity from its receipt, never a fresh lookup.
        let (_, destination) = endpoints(operation);
        let Some(destination) = destination else {
            return;
        };
        for receipt in receipts {
            let (identity, post) = match receipt {
                UndoStep::RemoveCreated { identity, post, .. }
                | UndoStep::RemoveCopied { identity, post, .. }
                | UndoStep::MoveBack { identity, post, .. } => (identity, post),
                _ => continue,
            };
            if let Some(identity) = identity
                && post.kind == EntryKind::Dir
            {
                self.produced_dirs.insert(
                    destination.clone(),
                    Evidence {
                        identity: identity.clone(),
                        attributes: post.clone(),
                    },
                );
            }
        }
    }
}

fn endpoints(op: &FsOperation) -> (Option<&TreePath>, Option<&TreePath>) {
    match op {
        FsOperation::Create { path, .. } => (None, Some(path)),
        FsOperation::Move { from, to, .. } | FsOperation::Copy { from, to, .. } => {
            (Some(from), Some(to))
        }
        FsOperation::Delete { path, .. } => (Some(path), None),
    }
}
