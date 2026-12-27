//! ZIP extraction admission and recovery journaling.

use std::path::{Component, Path, PathBuf};
use std::sync::atomic::AtomicBool;

use anyhow::{Context, ensure};
use fyler_core::path::TreePath;
use fyler_core::plan::{FsOperation, OperationPlan};
use fyler_core::report::{ApplyProgress, CommitReport, OpOutcome, OpResult};
use fyler_core::tree::EntryKind;
use fyler_core::undo::UndoTransaction;
use fyler_fsops::extract::{ExtractOp, ExtractPlan};

use crate::save_recovery::{self, ItemLog};
use crate::undo_journal::{self, UndoJournal};

#[derive(Debug)]
pub(crate) struct ExtractRun {
    pub report: CommitReport<ExtractOp>,
    pub recovery: Option<String>,
}

pub(crate) enum ExtractEvent<'a> {
    Accepted(&'a str),
    Progress(ApplyProgress<ExtractOp>),
}

pub(crate) fn run(
    journal: Option<&UndoJournal>,
    plan: &ExtractPlan,
    cancel: &AtomicBool,
    detached: bool,
    mut on_event: impl FnMut(ExtractEvent<'_>) -> bool,
) -> ExtractRun {
    let Some(journal) = journal else {
        return failure(
            plan,
            "Undo journal is unavailable; ZIP extraction was not started".into(),
        );
    };

    let id = undo_journal::new_transaction_id();
    let lock = match journal.lock_save_host() {
        Ok(lock) => lock,
        Err(error) => return failure(plan, format!("ZIP extraction was not started: {error:#}")),
    };
    match journal.has_pending_recovery() {
        Ok(false) => {}
        Ok(true) => {
            let message =
                "Review the existing recovery records before starting ZIP extraction".to_owned();
            return ExtractRun {
                report: failure(plan, message.clone()).report,
                recovery: Some(message),
            };
        }
        Err(error) => {
            let message = format!("ZIP extraction was not started: {error:#}");
            return ExtractRun {
                report: failure(plan, message.clone()).report,
                recovery: Some(format!(
                    "{message}. Existing recovery records require review."
                )),
            };
        }
    }
    let admitted = (|| -> anyhow::Result<(PathBuf, OperationPlan)> {
        let parent = plan
            .dest_dir
            .parent()
            .context("ZIP destination has no parent directory")?
            .to_path_buf();
        let expected = plan
            .parent_identity
            .as_ref()
            .context("ZIP destination parent was not approved")?;
        ensure!(
            save_recovery::capture_root(&parent)? == *expected,
            "ZIP destination parent changed since review"
        );
        let operation_plan = item_plan(plan, &parent)?;
        Ok((parent, operation_plan))
    })();
    let (parent, operation_plan) = match admitted {
        Ok(value) => value,
        Err(error) => return failure(plan, format!("ZIP extraction was not started: {error:#}")),
    };
    let dir = match journal.begin(&id, &parent) {
        Ok(dir) => dir,
        Err(error) => match journal.has_pending_recovery() {
            Ok(false) => {
                return failure(plan, format!("ZIP extraction was not started: {error:#}"));
            }
            Ok(true) => {
                let message =
                    format!("ZIP extraction was not started: {error:#}; recovery requires review.");
                return ExtractRun {
                    report: failure(plan, message.clone()).report,
                    recovery: Some(message),
                };
            }
            Err(check_error) => {
                let message = format!(
                    "ZIP extraction was not started: {error:#}; could not determine recovery state: {check_error:#}. Recovery requires review."
                );
                return ExtractRun {
                    report: failure(plan, message.clone()).report,
                    recovery: Some(message),
                };
            }
        },
    };
    let _lock = lock;

    let identity = plan
        .parent_identity
        .as_ref()
        .expect("admission checked identity");
    let mut log = match ItemLog::create(&dir, &parent, identity, &operation_plan) {
        Ok(log) => log,
        Err(error) => {
            return discard_or_recover(
                journal,
                &id,
                plan,
                format!("Could not create ZIP recovery log: {error:#}"),
            );
        }
    };
    if !on_event(ExtractEvent::Accepted(&id)) {
        drop(log);
        return discard_or_recover(
            journal,
            &id,
            plan,
            "Extraction Host did not accept the approved job".into(),
        );
    }

    let mut recording_error: Option<String> = None;
    use fyler_fsops::extract::ExtractRecord;
    let mut record_event = |record: ExtractRecord<'_>| -> anyhow::Result<()> {
        let result = (|| -> anyhow::Result<()> {
            match record {
                ExtractRecord::Starting { index, staged } => {
                    let operation = operation_plan
                        .ops
                        .get(index)
                        .context("ZIP operation index is outside the approved plan")?;
                    let staged = staged.map(|path| tree_path(path, &parent)).transpose()?;
                    log.start(index, &parent, operation, false, staged)
                }
                ExtractRecord::Finished { index, outcome } => log.finish(index, outcome, &[]),
            }
        })();
        if let Err(error) = result {
            recording_error = Some(format!(
                "Could not record ZIP extraction progress: {error:#}"
            ));
            Err(anyhow::anyhow!("ZIP recovery recording failed"))
        } else {
            Ok(())
        }
    };
    let report = fyler_fsops::extract::apply_extract_cancellable(
        plan,
        cancel,
        &mut |progress| {
            if !on_event(ExtractEvent::Progress(progress)) {
                cancel.store(true, std::sync::atomic::Ordering::Relaxed);
            }
        },
        &mut record_event,
    );
    drop(log);

    if let Some(error) = recording_error {
        return stopped(
            journal,
            &id,
            detached,
            ExtractRun {
                report,
                recovery: Some(format!(
                    "{error}. Recovery transaction {id} remains available for review."
                )),
            },
        );
    }
    if report.results.iter().any(|result| {
        matches!(
            result.outcome,
            OpOutcome::Failed {
                progress: Some(_),
                ..
            }
        )
    }) {
        return stopped(
            journal,
            &id,
            detached,
            ExtractRun {
                report,
                recovery: Some(format!(
                    "ZIP output publication or cleanup is uncertain. Recovery transaction {id} remains available for review."
                )),
            },
        );
    }

    let transaction = UndoTransaction {
        id: id.clone(),
        root: parent,
        steps: Vec::new(),
        backup_dir: None,
    };
    if let Err(error) = journal.commit(&transaction) {
        return stopped(
            journal,
            &id,
            detached,
            ExtractRun {
                report,
                recovery: Some(format!(
                    "Could not publish ZIP extraction transaction {id}: {error:#}. Keep this record for recovery review."
                )),
            },
        );
    }
    stopped(
        journal,
        &id,
        detached,
        ExtractRun {
            report,
            recovery: None,
        },
    )
}

fn stopped(journal: &UndoJournal, id: &str, detached: bool, mut run: ExtractRun) -> ExtractRun {
    if detached && let Err(error) = journal.record_host_stopped(id, run.recovery.is_some()) {
        let marker_error = format!(
            "Could not record extraction Host completion for {id}: {error:#}. Keep the recovery record."
        );
        run.recovery = Some(match run.recovery {
            Some(recovery) => format!("{recovery} {marker_error}"),
            None => marker_error,
        });
    }
    run
}

pub(crate) fn failure(plan: &ExtractPlan, message: String) -> ExtractRun {
    let report = CommitReport {
        results: plan
            .ops
            .iter()
            .cloned()
            .map(|op| OpResult {
                op,
                outcome: OpOutcome::Failed {
                    error: message.clone(),
                    progress: None,
                },
            })
            .collect(),
        permission_denied: false,
    };
    ExtractRun {
        report,
        recovery: None,
    }
}

fn discard_or_recover(
    journal: &UndoJournal,
    id: &str,
    plan: &ExtractPlan,
    message: String,
) -> ExtractRun {
    match journal.discard(id) {
        Ok(()) => failure(plan, message),
        Err(error) => ExtractRun {
            report: failure(plan, message.clone()).report,
            recovery: Some(format!(
                "{message}; transaction {id} could not be removed: {error:#}"
            )),
        },
    }
}

fn item_plan(plan: &ExtractPlan, parent: &Path) -> anyhow::Result<OperationPlan> {
    let mut ops = Vec::with_capacity(plan.ops.len());
    for output in &plan.ops {
        let path = tree_path(&output.target, parent)?;
        ops.push(FsOperation::Create {
            path,
            kind: if output.is_dir {
                EntryKind::Dir
            } else {
                EntryKind::File
            },
        });
    }
    Ok(OperationPlan { ops })
}

fn tree_path(path: &Path, root: &Path) -> anyhow::Result<TreePath> {
    let relative = path.strip_prefix(root).with_context(|| {
        format!(
            "ZIP path {} is outside approved parent {}",
            path.display(),
            root.display()
        )
    })?;
    let mut components = Vec::new();
    for component in relative.components() {
        match component {
            Component::Normal(part) => components.push(
                part.to_str()
                    .context("ZIP output path is not UTF-8")?
                    .to_owned(),
            ),
            Component::CurDir => components.push(".".to_owned()),
            Component::ParentDir => components.push("..".to_owned()),
            Component::RootDir | Component::Prefix(_) => {
                anyhow::bail!("ZIP path is not relative to approved parent")
            }
        }
    }
    let path = TreePath::from_components(components);
    save_recovery::validate_path(&path)?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::io::Write;
    use std::sync::atomic::AtomicBool;

    use tempfile::tempdir;
    use zip::ZipWriter;
    use zip::write::SimpleFileOptions;

    use super::*;

    fn two_file_plan(root: &Path) -> ExtractPlan {
        let archive = root.join("archive.zip");
        let mut writer = ZipWriter::new(fs::File::create(&archive).unwrap());
        for (name, payload) in [
            ("first.txt", b"first".as_slice()),
            ("second.txt", b"second".as_slice()),
        ] {
            writer
                .start_file(name, SimpleFileOptions::default())
                .unwrap();
            writer.write_all(payload).unwrap();
        }
        writer.finish().unwrap();
        fyler_fsops::extract::preflight_extract(&archive, &root.join("out")).unwrap()
    }

    fn journal(root: &Path) -> UndoJournal {
        let dir = root.join("journal");
        fs::create_dir_all(&dir).unwrap();
        UndoJournal::at_dir(dir)
    }

    #[test]
    fn extraction_commits_and_records_item_outcomes() {
        let temp = tempdir().unwrap();
        let plan = two_file_plan(temp.path());
        let journal = journal(temp.path());
        let prior = undo_journal::new_transaction_id();
        let existing = temp.path().join("existing.txt");
        fs::write(&existing, b"prior").unwrap();
        journal.begin(&prior, temp.path()).unwrap();
        journal
            .commit(&UndoTransaction {
                id: prior.clone(),
                root: temp.path().to_path_buf(),
                steps: vec![fyler_core::undo::UndoStep::RemoveCreated {
                    identity: Some(fyler_fsops::identity::capture_identity(&existing).unwrap()),
                    post: fyler_fsops::identity::capture_fingerprint(&existing).unwrap(),
                    path: existing,
                }],
                backup_dir: None,
            })
            .unwrap();

        let result = run(
            Some(&journal),
            &plan,
            &AtomicBool::new(false),
            false,
            |_| true,
        );
        assert!(result.report.all_succeeded());
        assert!(result.recovery.is_none());
        assert_eq!(fs::read(plan.dest_dir.join("first.txt")).unwrap(), b"first");
        assert!(journal.scan_on_startup().unwrap().is_empty());
        let latest = journal.latest_for_root(temp.path()).unwrap().unwrap();
        assert_eq!(latest.id, prior);
        assert_eq!(latest.steps.len(), 1);

        let transaction_dir = fs::read_dir(temp.path().join("journal"))
            .unwrap()
            .map(Result::unwrap)
            .map(|entry| entry.path())
            .find(|path| path.join("save-items.jsonl").exists())
            .unwrap();
        let descriptions = save_recovery::recovery_descriptions(
            transaction_dir.file_name().unwrap().to_str().unwrap(),
            &transaction_dir,
        );
        assert!(
            descriptions
                .iter()
                .any(|line| line == "Recorded success; check the files: Create out/first.txt")
        );
    }

    #[test]
    fn cancelled_extraction_records_unstarted_items() {
        let temp = tempdir().unwrap();
        let plan = two_file_plan(temp.path());
        let journal = journal(temp.path());
        let result = run(Some(&journal), &plan, &AtomicBool::new(true), false, |_| {
            true
        });
        assert!(matches!(
            result.report.results[0].outcome,
            OpOutcome::Skipped { .. }
        ));
        assert!(!plan.dest_dir.exists());
        let transaction_dir = fs::read_dir(temp.path().join("journal"))
            .unwrap()
            .map(Result::unwrap)
            .map(|entry| entry.path())
            .find(|path| path.join("save-items.jsonl").exists())
            .unwrap();
        let descriptions = save_recovery::recovery_descriptions(
            transaction_dir.file_name().unwrap().to_str().unwrap(),
            &transaction_dir,
        );
        assert!(
            descriptions
                .iter()
                .any(|line| line.starts_with("Unstarted:"))
        );
    }

    #[test]
    fn pending_recovery_blocks_extraction_without_writes() {
        let temp = tempdir().unwrap();
        let plan = two_file_plan(temp.path());
        let journal = journal(temp.path());
        let pending = undo_journal::new_transaction_id();
        journal.begin(&pending, temp.path()).unwrap();

        let result = run(
            Some(&journal),
            &plan,
            &AtomicBool::new(false),
            false,
            |_| true,
        );
        assert!(result.report.all_failed());
        assert!(!plan.dest_dir.exists());
        let entries = journal.scan_on_startup().unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].id, pending);
        assert_eq!(
            entries[0].state,
            super::super::undo_journal::JournalState::Preparing
        );
    }
    #[test]
    #[ignore = "requires FYLER_TEST_FULL_SAVE_JOURNAL=result in the test process"]
    fn extraction_preserves_recovery_after_item_result_write_failure() {
        assert_eq!(
            std::env::var("FYLER_TEST_FULL_SAVE_JOURNAL").as_deref(),
            Ok("result")
        );
        let temp = tempdir().unwrap();
        let plan = two_file_plan(temp.path());
        let journal = journal(temp.path());

        let result = run(
            Some(&journal),
            &plan,
            &AtomicBool::new(false),
            false,
            |_| true,
        );
        assert!(result.recovery.is_some());
        assert_eq!(fs::read(plan.dest_dir.join("first.txt")).unwrap(), b"first");
        assert!(!plan.dest_dir.join("second.txt").exists());
        let entries = journal.scan_on_startup().unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(
            entries[0].state,
            super::super::undo_journal::JournalState::Preparing
        );
        let descriptions = save_recovery::recovery_descriptions(
            &entries[0].id,
            &temp.path().join("journal").join(&entries[0].id),
        );
        assert!(
            descriptions.contains(&"Result unknown; check the files: Create out/first.txt".into())
        );
        assert!(descriptions.contains(&"Unstarted: Create out/second.txt".into()));

        let retry = run(
            Some(&journal),
            &plan,
            &AtomicBool::new(false),
            false,
            |_| true,
        );
        assert!(retry.report.all_failed());
        assert!(matches!(&retry.report.results[0].outcome,
            OpOutcome::Failed { error, .. } if error.contains("existing recovery records")));
        assert!(!plan.dest_dir.join("second.txt").exists());
    }
}
