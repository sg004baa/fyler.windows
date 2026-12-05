//! Filesystem evidence captured before the transfer confirmation is shown.

use std::path::{Path, PathBuf};

use anyhow::{Context, ensure};
use fyler_core::transfer::{ImportPlan, TransferPlan};
use fyler_core::tree::EntryKind;
use fyler_core::undo::{FileIdentity, Fingerprint};
use fyler_fsops::identity::{capture_fingerprint, capture_identity};

#[derive(Debug)]
pub(super) struct TransferApproval {
    items: Vec<Result<Item, String>>,
}

#[derive(Debug, PartialEq, Eq)]
struct Item {
    source_path: PathBuf,
    source: Evidence,
    source_parent: FileIdentity,
    target_path: PathBuf,
    target_parent: FileIdentity,
    overwritten: Option<Evidence>,
}

#[derive(Debug, PartialEq, Eq)]
struct Evidence {
    identity: FileIdentity,
    attributes: Option<Fingerprint>,
}

impl Evidence {
    fn capture(path: &Path) -> anyhow::Result<Self> {
        let identity = capture_identity(path)?;
        let attributes = capture_fingerprint(path)?;
        ensure!(
            capture_identity(path)? == identity,
            "Transfer entry changed during inspection"
        );
        Ok(Self {
            identity,
            // A directory operation includes its contents at execution time.
            attributes: (attributes.kind != EntryKind::Dir).then_some(attributes),
        })
    }
}

impl Item {
    fn capture(source: PathBuf, target: PathBuf, overwrite: bool) -> anyhow::Result<Self> {
        let parent = |path: &Path| {
            let path = path
                .parent()
                .context("Transfer entry has no parent directory")?;
            super::save_recovery::capture_root(path)
        };
        Ok(Self {
            source: Evidence::capture(&source)?,
            source_parent: parent(&source)?,
            target_parent: parent(&target)?,
            overwritten: overwrite.then(|| Evidence::capture(&target)).transpose()?,
            source_path: source,
            target_path: target,
        })
    }
}

impl TransferApproval {
    pub(super) fn for_import(plan: &ImportPlan, overwrites: &[PathBuf]) -> Self {
        Self::capture(
            plan.ops
                .iter()
                .map(|op| (op.source.clone(), op.target.clone())),
            overwrites,
        )
    }

    pub(super) fn for_transfer(plan: &TransferPlan, overwrites: &[PathBuf]) -> Self {
        Self::capture(
            plan.ops.iter().map(|op| {
                (
                    op.from.to_fs_path(&plan.from_root),
                    op.to.to_fs_path(&plan.to_root),
                )
            }),
            overwrites,
        )
    }

    fn capture(
        paths: impl IntoIterator<Item = (PathBuf, PathBuf)>,
        overwrites: &[PathBuf],
    ) -> Self {
        let items = paths
            .into_iter()
            .map(|(source, target)| {
                let overwrite = overwrites.contains(&target);
                Item::capture(source, target, overwrite).map_err(|error| format!("{error:#}"))
            })
            .collect();
        Self { items }
    }

    pub(super) fn verify(&self, index: usize) -> anyhow::Result<()> {
        let approved = self.items[index].as_ref().map_err(|error| {
            anyhow::anyhow!("Transfer could not verify the original selection: {error}")
        })?;
        let current = Item::capture(
            approved.source_path.clone(),
            approved.target_path.clone(),
            approved.overwritten.is_some(),
        )?;
        ensure!(
            &current == approved,
            "A transfer entry or its parent changed after confirmation"
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::fs;
    use std::sync::atomic::AtomicBool;

    use fyler_core::report::OpOutcome;
    use fyler_core::transfer::DropEffect;

    use super::*;

    #[test]
    fn replacement_of_an_approved_overwrite_preserves_both_files() {
        let fixture = tempfile::tempdir().unwrap();
        let from = fixture.path().join("from");
        let to = fixture.path().join("to");
        fs::create_dir(&from).unwrap();
        fs::create_dir(&to).unwrap();
        let source = from.join("item");
        let target = to.join("item");
        fs::write(&source, b"source").unwrap();
        fs::write(&target, b"approved").unwrap();
        let plan = ImportPlan::build([source.clone()], to.clone(), DropEffect::Move);
        let approval = TransferApproval::for_import(&plan, std::slice::from_ref(&target));
        fs::rename(&target, to.join("previous")).unwrap();
        fs::write(&target, b"external").unwrap();

        let report = fyler_fsops::apply::apply_import_plan_guarded(
            &plan,
            &HashSet::from([target.clone()]),
            &AtomicBool::new(false),
            &mut |_| {},
            |index| approval.verify(index),
        );
        assert!(matches!(
            report.results[0].outcome,
            OpOutcome::Failed { .. }
        ));
        assert_eq!(fs::read(&source).unwrap(), b"source");
        assert_eq!(fs::read(&target).unwrap(), b"external");
        assert_eq!(fs::read(to.join("previous")).unwrap(), b"approved");
    }
}
