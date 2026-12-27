//! Filesystem evidence captured before the transfer confirmation is shown.

use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::AtomicBool;

use anyhow::{Context, ensure};
use fyler_core::id::EntryId;
use fyler_core::path::TreePath;
use fyler_core::plan::{FsOperation, OperationPlan};
use fyler_core::report::{ApplyProgress, CommitReport, OpOutcome, OpResult};
use fyler_core::transfer::{DropEffect, ImportPlan, TransferKind, TransferPlan};
use fyler_core::tree::EntryKind;
use fyler_core::undo::{FileIdentity, Fingerprint, UndoTransaction};
use fyler_fsops::identity::{capture_fingerprint, capture_identity};

#[derive(Debug)]
pub(super) struct TransferApproval {
    #[cfg(any(not(windows), test))]
    items: Vec<Result<Item, String>>,
    #[cfg(windows)]
    media_copy: Box<super::save_host::media_copy::Request>,
    pub(super) managed: Option<Box<ManagedTransfer>>,
}

#[derive(Debug, PartialEq, Eq)]
struct Item {
    #[cfg(any(not(windows), test))]
    source_path: PathBuf,
    source: Evidence,
    source_parent: FileIdentity,
    #[cfg(any(not(windows), test))]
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
            #[cfg(any(not(windows), test))]
            source_path: source,
            #[cfg(any(not(windows), test))]
            target_path: target,
        })
    }
}

impl TransferApproval {
    pub(super) fn for_import(plan: &ImportPlan, overwrites: &[PathBuf]) -> Self {
        Self::capture(
            plan.ops.iter().map(|op| {
                (
                    op.source.clone(),
                    op.target.clone(),
                    plan.effect == DropEffect::Move,
                )
            }),
            overwrites,
            &plan.destination,
        )
    }

    #[cfg(windows)]
    pub(super) fn for_indexed_cut(
        plan: &ImportPlan,
        expected: &[(PathBuf, FileIdentity, FileIdentity)],
        destination: &FileIdentity,
    ) -> anyhow::Result<Self> {
        let mut approval = Self::for_import(plan, &[]);
        ensure!(
            approval.media_copy.attests_cut(expected, destination),
            "Cut source or destination changed since selection"
        );
        // Use the very evidence checked above, never a second independent
        // pathname-only snapshot captured by the managed fast path.
        approval.managed = None;
        Ok(approval)
    }

    pub(super) fn for_transfer(plan: &TransferPlan, overwrites: &[PathBuf]) -> Self {
        Self::capture(
            plan.ops.iter().map(|op| {
                (
                    op.from.to_fs_path(&plan.from_root),
                    op.to.to_fs_path(&plan.to_root),
                    op.kind == TransferKind::Move,
                )
            }),
            overwrites,
            &plan.to_root,
        )
    }

    fn capture(
        entries: impl IntoIterator<Item = (PathBuf, PathBuf, bool)>,
        overwrites: &[PathBuf],
        _target_root: &Path,
    ) -> Self {
        let entries = entries.into_iter().collect::<Vec<_>>();
        let items = entries
            .iter()
            .map(|(source, target, _)| {
                Item::capture(source.clone(), target.clone(), overwrites.contains(target))
                    .map_err(|error| format!("{error:#}"))
            })
            .collect::<Vec<_>>();
        #[cfg(windows)]
        let media_copy = {
            use super::save_host::media_copy::{CopyEvidence, CopyItem, Request};
            let copies = entries
                .iter()
                .zip(&items)
                .map(|((from, to, is_move), item)| {
                    let approval = item.as_ref().map_err(Clone::clone).and_then(|item| {
                        if item
                            .source
                            .attributes
                            .as_ref()
                            .is_none_or(|attributes| attributes.kind != EntryKind::File)
                        {
                            return Err("This transfer path supports ordinary files only".into());
                        }
                        let fingerprint = item
                            .source
                            .attributes
                            .clone()
                            .expect("file evidence was checked");
                        let previous = item
                            .overwritten
                            .as_ref()
                            .map(|previous| {
                                previous
                                    .attributes
                                    .as_ref()
                                    .filter(|attributes| attributes.kind == EntryKind::File)
                                    .cloned()
                                    .map(|attributes| (previous.identity.clone(), attributes))
                                    .ok_or_else(|| {
                                        "Replacement requires an approved ordinary file".to_owned()
                                    })
                            })
                            .transpose()?;
                        Ok(CopyEvidence {
                            source: item.source.identity.clone(),
                            fingerprint,
                            source_parent: item.source_parent.clone(),
                            target_parent: item.target_parent.clone(),
                            previous,
                        })
                    });
                    CopyItem {
                        from: from.clone(),
                        to: to.clone(),
                        moving: *is_move,
                        approval,
                    }
                })
                .collect();
            Box::new(Request::new(_target_root, copies))
        };
        Self {
            #[cfg(any(not(windows), test))]
            items,
            #[cfg(windows)]
            media_copy,
            managed: ManagedTransfer::capture(&entries, overwrites).map(Box::new),
        }
    }

    #[cfg(windows)]
    pub(super) fn apply_media_copy<O: Clone>(
        self,
        operations: &[O],
        cancel: &AtomicBool,
        mut on_progress: impl FnMut(ApplyProgress<O>) -> bool,
    ) -> (CommitReport<O>, Option<Receipt>) {
        use super::save_host::media_copy::Outcome;
        let outcome = self.media_copy.apply(cancel, |progress| {
            on_progress(ApplyProgress {
                completed: progress.completed,
                total: progress.total,
                current: progress
                    .current
                    .and_then(|index| operations.get(index).cloned()),
            })
        });
        let adapt = |report: CommitReport<usize>| CommitReport {
            permission_denied: report.permission_denied,
            results: operations
                .iter()
                .cloned()
                .zip(report.results)
                .map(|(op, result)| OpResult {
                    op,
                    outcome: result.outcome,
                })
                .collect(),
        };
        match outcome {
            Outcome::Completed(report, transaction) => {
                (adapt(report), Some(Receipt::Applied(transaction)))
            }
            Outcome::Interrupted(reason, report) => (
                report.map_or_else(|| unavailable(operations, &reason), adapt),
                Some(Receipt::RecoveryRequired(reason)),
            ),
            Outcome::Rejected(reason) => (unavailable(operations, &reason), None),
        }
    }

    #[cfg(any(not(windows), test))]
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

/// An approved transfer that can use the same guarded executor and recovery
/// records as a list save.
#[derive(Debug)]
pub(super) struct ManagedTransfer {
    root: PathBuf,
    plan: OperationPlan,
    overwrites: HashSet<TreePath>,
    approval: crate::save_host::Approval,
}

#[derive(Debug)]
pub(super) enum Receipt {
    Applied(UndoTransaction),
    RecoveryRequired(String),
}

impl ManagedTransfer {
    fn capture(entries: &[(PathBuf, PathBuf, bool)], overwrites: &[PathBuf]) -> Option<Self> {
        let (source, _, _) = entries.first()?;
        let root = source.parent()?.ancestors().find(|root| {
            root.is_absolute()
                && entries.iter().all(|(from, to, _)| {
                    from.parent().is_some_and(|parent| parent.starts_with(root))
                        && to.parent().is_some_and(|parent| parent.starts_with(root))
                })
        })?;
        let volume = fyler_fsops::identity::capture_move_parent(root)
            .ok()?
            .volume;
        for (source, destination, _) in entries {
            for path in [source, destination] {
                let parent = fyler_fsops::identity::capture_move_parent(path.parent()?).ok()?;
                if parent.volume != volume {
                    return None;
                }
            }
        }
        let relative = |path: &Path| -> Option<TreePath> {
            let names = path
                .strip_prefix(root)
                .ok()?
                .components()
                .map(|part| match part {
                    Component::Normal(name) => name.to_str(),
                    _ => None,
                })
                .collect::<Option<Vec<_>>>()?;
            Some(TreePath::from_components(names))
        };
        let ops = entries
            .iter()
            .enumerate()
            .map(|(index, (source, target, move_file))| {
                let id = EntryId(index as u64 + 1);
                let from = relative(source)?;
                let to = relative(target)?;
                Some(if *move_file {
                    FsOperation::Move { id, from, to }
                } else {
                    FsOperation::Copy { src: id, from, to }
                })
            })
            .collect::<Option<Vec<_>>>()?;
        let plan = OperationPlan { ops };
        let overwrites = overwrites
            .iter()
            .map(|path| relative(path))
            .collect::<Option<HashSet<_>>>()?;
        let approval = crate::save_host::Approval::capture(root, &plan, &overwrites);
        Some(Self {
            root: root.to_owned(),
            plan,
            overwrites,
            approval,
        })
    }

    pub(super) fn cleanup(root: &Path, paths: &[TreePath]) -> Self {
        let plan = OperationPlan {
            ops: paths
                .iter()
                .enumerate()
                .map(|(index, path)| FsOperation::Delete {
                    id: EntryId(index as u64 + 1),
                    path: path.clone(),
                })
                .collect(),
        };
        let overwrites = HashSet::new();
        let approval = crate::save_host::Approval::capture(root, &plan, &overwrites);
        Self {
            root: root.to_owned(),
            plan,
            overwrites,
            approval,
        }
    }

    pub(super) fn apply_cleanup(
        mut self,
        existing: &[PathBuf],
    ) -> (CommitReport<FsOperation>, Option<Receipt>) {
        self.plan.ops.retain(|op| {
            matches!(op, FsOperation::Delete { path, .. } if existing.contains(&path.to_fs_path(&self.root)))
        });
        let ops = self.plan.ops.clone();
        self.apply(&ops, &AtomicBool::new(false), |_| true)
    }

    pub(super) fn apply<O: Clone>(
        self,
        operations: &[O],
        cancel: &AtomicBool,
        mut on_progress: impl FnMut(ApplyProgress<O>) -> bool,
    ) -> (CommitReport<O>, Option<Receipt>) {
        use crate::save_host::{self, Outcome};
        let result = save_host::apply(
            &self.root,
            &self.plan,
            self.overwrites,
            self.approval,
            cancel,
            |progress| {
                on_progress(ApplyProgress {
                    completed: progress.completed,
                    total: progress.total,
                    current: progress
                        .current
                        .and_then(|_| operations.get(progress.completed).cloned()),
                })
            },
        );
        match result {
            Outcome::Finished(report, transaction) if report.results.len() == operations.len() => {
                let report = CommitReport {
                    permission_denied: report.permission_denied,
                    results: operations
                        .iter()
                        .cloned()
                        .zip(report.results)
                        .map(|(op, result)| OpResult {
                            op,
                            outcome: result.outcome,
                        })
                        .collect(),
                };
                (report, Some(Receipt::Applied(transaction)))
            }
            Outcome::Rejected(reason) => (unavailable(operations, &reason), None),
            other => {
                let reason = match other {
                    Outcome::RecoveryRequired(reason) => reason,
                    _ => "Operation Host returned an incomplete transfer report".into(),
                };
                (
                    unavailable(operations, &reason),
                    Some(Receipt::RecoveryRequired(reason)),
                )
            }
        }
    }
}

fn unavailable<O: Clone>(operations: &[O], reason: &str) -> CommitReport<O> {
    CommitReport {
        permission_denied: false,
        results: operations
            .iter()
            .cloned()
            .map(|op| OpResult {
                op,
                outcome: OpOutcome::Skipped {
                    reason: reason.to_owned(),
                },
            })
            .collect(),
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
    fn cross_pane_copy_uses_the_common_journal_root() {
        let fixture = tempfile::tempdir().unwrap();
        let source = fixture.path().join("src");
        let destination = fixture.path().join("dst");
        fs::create_dir(&source).unwrap();
        fs::create_dir(&destination).unwrap();
        fs::write(source.join("item.txt"), b"copy").unwrap();

        let import = ImportPlan::build([source.join("item.txt")], destination, DropEffect::Copy);
        let approval = TransferApproval::for_import(&import, &[]);
        let managed = approval
            .managed
            .expect("ordinary paths on the same test volume");
        assert_eq!(managed.root, fixture.path());
        assert_eq!(
            managed.plan.ops,
            vec![FsOperation::Copy {
                src: EntryId(1),
                from: TreePath::parse("src/item.txt"),
                to: TreePath::parse("dst/item.txt"),
            }]
        );
    }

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
