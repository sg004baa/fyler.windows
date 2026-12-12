//! Publish an approved ZIP through the Operation Host journal.

use std::cell::Cell;
use std::ffi::OsStr;
use std::fs::{File, OpenOptions};
use std::io::{BufRead, Write};
use std::path::{Component, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, ensure};
use fyler_core::report::{ApplyProgress, OpOutcome};
use fyler_core::undo::{
    FileIdentity, Fingerprint, MediaFile, MediaTransferUndo, UndoStep, UndoTransaction,
};
use fyler_fsops::compress::{ZipPlan, ZipProgress};
use fyler_fsops::copy_to_new_file::{PublishError, TransferMilestone};
use serde::{Deserialize, Serialize};

use super::{ProgressLink, Reply, read_request, send};
use crate::save_host::media_copy::{self, Milestone, Record};
use crate::undo_journal::{self, UndoJournal};

#[cfg(windows)]
pub(super) const ARGUMENT: &str = "--internal-compress-host";
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Request {
    pub(crate) plan: ZipPlan,
    pub(crate) target: PathBuf,
    pub(crate) owner: PathBuf,
    pub(crate) parent: FileIdentity,
    pub(crate) previous: Option<(FileIdentity, Fingerprint)>,
}

impl Request {
    pub(crate) fn new(
        plan: ZipPlan,
        target: PathBuf,
        owner: PathBuf,
        parent: FileIdentity,
        previous: Option<(FileIdentity, Fingerprint)>,
    ) -> Self {
        Self {
            plan,
            target,
            owner,
            parent,
            previous,
        }
    }

    pub(crate) fn apply(
        self,
        cancel: &std::sync::atomic::AtomicBool,
        mut on_progress: impl FnMut(ApplyProgress<ZipProgress>) -> bool,
    ) -> crate::compress_flow::CompressionOutcome {
        use crate::compress_flow::CompressionOutcome;
        let target_parent = self.target.parent().map(PathBuf::from);
        let mut request = match serde_json::to_vec(&self) {
            Ok(request) => request,
            Err(error) => return CompressionOutcome::Stopped(error.to_string()),
        };
        request.push(b'\n');
        if request.len() > super::MAX_REQUEST_BYTES {
            return CompressionOutcome::Stopped(
                "The approved ZIP request exceeds the Operation Host request limit".into(),
            );
        }
        let (result, _) =
            match super::transport::exchange(ARGUMENT, &request, cancel, &mut on_progress) {
                Ok(exchange) => exchange,
                Err(error) => return CompressionOutcome::Stopped(format!("{error:#}")),
            };
        match result {
            Ok(ZipReply::Compressed(transaction))
                if target_parent.as_deref() == Some(transaction.root.as_path())
                    && matches!(transaction.steps.as_slice(), [UndoStep::RestoreMediaTransfer(receipt)] if receipt.published.path == self.target && receipt.published.parent == self.parent) =>
            {
                CompressionOutcome::Published
            }
            Ok(ZipReply::Rejected(message)) => CompressionOutcome::Stopped(message),
            Ok(ZipReply::RecoveryRequired(message)) => {
                CompressionOutcome::RecoveryRequired(message)
            }
            Ok(reply) => CompressionOutcome::RecoveryRequired(format!(
                "Unexpected ZIP Operation Host reply: {reply:?}"
            )),
            Err(error) => CompressionOutcome::RecoveryRequired(format!(
                "ZIP publication outcome is unknown: {error:#}"
            )),
        }
    }
}

type ZipReply = Reply<ZipProgress>;

pub(super) fn serve(
    mut input: impl BufRead,
    output: &mut impl Write,
    detached: bool,
) -> anyhow::Result<()> {
    let mut frame = String::new();
    read_request(&mut input, &mut frame)?;
    let prepared = (|| -> anyhow::Result<_> {
        let request: Request = serde_json::from_str(&frame)?;
        let first_source = request.plan.first_source()?;
        ensure!(request.owner.is_absolute(), "ZIP owner must be absolute");
        ensure!(
            request
                .owner
                .components()
                .all(|part| !matches!(part, Component::ParentDir)),
            "ZIP owner must not contain parent traversal"
        );
        ensure!(
            request.plan.root().starts_with(&request.owner),
            "ZIP source root must be within the pane owner"
        );
        ensure!(request.target.is_absolute(), "ZIP target must be absolute");
        let target_parent = request
            .target
            .parent()
            .context("ZIP target has no parent")?;
        ensure!(
            target_parent.is_absolute(),
            "ZIP target parent must be absolute"
        );
        let journal = UndoJournal::open()?;
        let lock = journal.lock_save_host()?;
        ensure!(
            !journal.has_pending_recovery()?,
            "Review the existing recovery records before publishing a ZIP"
        );
        let prepared = fyler_fsops::compress::prepare_output(
            &request.plan,
            &request.target,
            &request.parent,
            request.previous.as_ref(),
        )?;
        let id = undo_journal::new_transaction_id();
        let dir = journal.begin(&id, target_parent)?;
        let mut log = match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(dir.join(media_copy::LOG))
        {
            Ok(log) => log,
            Err(error) => {
                journal
                    .discard(&id)
                    .context("Clean up ZIP publication intent")?;
                return Err(error.into());
            }
        };
        if let Err(error) = media_copy::append(
            &mut log,
            &Record::Plan {
                version: media_copy::VERSION,
                items: vec![(first_source.clone(), request.target.clone())],
            },
        ) {
            drop(log);
            journal
                .discard(&id)
                .context("Clean up unrecorded ZIP intent")?;
            return Err(error);
        }
        let transaction_root = target_parent.to_owned();
        Ok((
            request,
            first_source,
            prepared,
            journal,
            lock,
            id,
            transaction_root,
            log,
        ))
    })();
    let (request, source, prepared, journal, lock, id, transaction_root, mut log) = match prepared {
        Ok(prepared) => prepared,
        Err(error) => {
            return send(output, &ZipReply::Rejected(format!("{error:#}")));
        }
    };

    let stage = format!(".fyler-{id}-0.partial");
    let previous_name = request
        .previous
        .as_ref()
        .map(|_| format!(".fyler-{id}-0.previous"));
    let stage_path = request.target.with_file_name(&stage);
    let previous_path = previous_name
        .as_ref()
        .map(|name| request.target.with_file_name(name));
    let mut link = ProgressLink::new(&mut input, output, detached);
    if let Err(error) = media_copy::append(
        &mut log,
        &Record::Started {
            index: 0,
            staging: stage_path,
            previous_target: previous_path.clone(),
            previous_source: None,
        },
    ) {
        return link.reply(&ZipReply::RecoveryRequired(format!(
            "Could not record ZIP staging intent {id}: {error:#}"
        )));
    }

    link.accept::<ZipProgress>(&id)?;

    let last_progress = Cell::new(Instant::now() - Duration::from_secs(1));
    let published_milestone = Cell::new(None::<FileIdentity>);
    let staged = Cell::new(false);
    let staged_boundary_permitted = Cell::new(false);
    let publication = prepared.publish(
        &request.plan,
        OsStr::new(&stage),
        previous_name.as_deref().map(OsStr::new),
        |progress| {
            let final_boundary = staged.get()
                && progress.completed_files == progress.total_files
                && progress.completed_bytes == progress.total_bytes
                && !staged_boundary_permitted.get();
            if !final_boundary && last_progress.get().elapsed() < Duration::from_millis(150) {
                return Ok(());
            }
            last_progress.set(Instant::now());
            if final_boundary {
                staged_boundary_permitted.set(true);
            }
            ensure!(
                link.progress(zip_progress(progress))?,
                "ZIP publication cancelled"
            );
            Ok(())
        },
        |milestone| {
            let operation = match &milestone {
                TransferMilestone::Staged(identity) => Milestone::Staged(identity.clone()),
                TransferMilestone::PreviousTargetRetained => Milestone::PreviousTargetRetained,
                TransferMilestone::Published(identity) => {
                    published_milestone.set(Some(identity.clone()));
                    Milestone::Published(identity.clone())
                }
                TransferMilestone::SourceRetained => {
                    anyhow::bail!("Unexpected ZIP source retention")
                }
            };
            media_copy::append(
                &mut log,
                &Record::Progress {
                    index: 0,
                    operation,
                },
            )?;
            if matches!(milestone, TransferMilestone::Staged(_)) {
                staged.set(true);
            }
            #[cfg(test)]
            if matches!(milestone, TransferMilestone::PreviousTargetRetained) {
                pause_after_milestone("retained");
            }
            #[cfg(test)]
            if matches!(milestone, TransferMilestone::Published(_)) {
                pause_after_milestone("published");
            }
            Ok(())
        },
    );
    let (published, attributes) = match publication {
        Ok(published) => published,
        Err(PublishError::Staging(error)) => {
            if let Err(clear_error) = clear_unpublished(&journal, &id, log) {
                return link.reply(&ZipReply::RecoveryRequired(format!("ZIP staging failed ({error:#}) and its intent could not be cleared: {clear_error:#}")));
            }
            drop(lock);
            return link.reply(&ZipReply::Rejected(format!(
                "ZIP generation stopped before publication: {error:#}"
            )));
        }
        Err(error) => {
            let (detail, uncertain) = match error {
                PublishError::Staging(error) => (
                    format!("ZIP staging stopped after the stage was recorded: {error:#}"),
                    false,
                ),
                PublishError::TargetOccupied(error) => {
                    (format!("ZIP publication target changed: {error:#}"), true)
                }
                PublishError::Unconfirmed(error) => {
                    (format!("ZIP publication is unconfirmed: {error:#}"), true)
                }
                PublishError::Recording(error) => (
                    format!("ZIP publication journal recording failed: {error:#}"),
                    true,
                ),
            };
            let result = OpOutcome::Failed {
                error: detail.clone(),
                progress: Some(if uncertain {
                    "ZIP publication outcome unknown".into()
                } else {
                    "Staged ZIP requires review".into()
                }),
            };
            if let Err(record_error) = media_copy::append(
                &mut log,
                &Record::Finished {
                    index: 0,
                    result,
                    published: published_milestone.take(),
                    publication_uncertain: uncertain,
                    undo: None,
                },
            ) {
                return link.reply(&ZipReply::RecoveryRequired(format!(
                    "{detail}; could not record ZIP result: {record_error:#}"
                )));
            }
            let transaction = UndoTransaction {
                id: id.clone(),
                root: transaction_root,
                steps: Vec::new(),
                backup_dir: None,
            };
            if let Err(record_error) = journal.checkpoint(&transaction) {
                return link.reply(&ZipReply::RecoveryRequired(format!(
                    "{detail}; could not checkpoint ZIP recovery: {record_error:#}"
                )));
            }
            if detached {
                journal.record_host_stopped(&id, true)?;
            }
            drop(lock);
            return link.reply(&ZipReply::RecoveryRequired(format!(
                "ZIP {id} needs review before retrying. {detail}"
            )));
        }
    };

    let receipt = UndoStep::RestoreMediaTransfer(Box::new(MediaTransferUndo {
        source,
        published: MediaFile {
            path: request.target.clone(),
            parent: request.parent.clone(),
            identity: published.clone(),
            attributes: attributes.clone(),
        },
        previous_source: None,
        previous_target: previous_path.as_ref().zip(request.previous.as_ref()).map(
            |(path, (identity, attributes))| MediaFile {
                path: path.clone(),
                parent: request.parent.clone(),
                identity: identity.clone(),
                attributes: attributes.clone(),
            },
        ),
    }));
    if let Err(error) = media_copy::append(
        &mut log,
        &Record::Finished {
            index: 0,
            result: OpOutcome::Success,
            published: Some(published),
            publication_uncertain: false,
            undo: Some(receipt.clone()),
        },
    ) {
        return link.reply(&ZipReply::RecoveryRequired(format!(
            "ZIP publication completed but its receipt failed to record: {error:#}"
        )));
    }
    let transaction = UndoTransaction {
        id: id.clone(),
        root: transaction_root,
        steps: vec![receipt],
        backup_dir: None,
    };
    if let Err(error) = journal.commit_for_root(&transaction, &request.owner) {
        return link.reply(&ZipReply::RecoveryRequired(format!(
            "ZIP publication completed but its undo journal could not commit: {error:#}"
        )));
    }
    if detached {
        journal.record_host_stopped(&id, false)?;
    }
    drop(lock);
    link.reply(&ZipReply::Compressed(transaction))
}

fn zip_progress(progress: ZipProgress) -> ApplyProgress<ZipProgress> {
    ApplyProgress {
        completed: usize::try_from(progress.completed_files).unwrap_or(usize::MAX),
        total: usize::try_from(progress.total_files).unwrap_or(usize::MAX),
        current: Some(progress),
    }
}

fn clear_unpublished(journal: &UndoJournal, id: &str, log: File) -> anyhow::Result<()> {
    drop(log);
    journal.discard(id)
}

#[cfg(test)]
fn pause_after_milestone(milestone: &str) {
    use std::fs;
    let expected = std::env::var("FYLER_TEST_ZIP_PAUSE").ok();
    let matched = matches!(
        (expected.as_deref(), milestone),
        (Some("retained"), "retained") | (Some("published"), "published")
    );
    if matched && let Some(path) = std::env::var_os("FYLER_TEST_ZIP_READY") {
        fs::write(path, b"synced ZIP publication milestone").unwrap();
        loop {
            std::thread::park();
        }
    }
}
