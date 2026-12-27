//! Handle-bound file transfers across media, using the save Host lock and recovery UI.

use std::ffi::OsStr;
use std::fs::{File, OpenOptions};
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use anyhow::{Context, ensure};
use fyler_core::report::{ApplyProgress, CommitReport, OpOutcome, OpResult};
use fyler_core::undo::{
    FileIdentity, Fingerprint, MediaFile, MediaTransferUndo, UndoStep, UndoTransaction,
};
use fyler_fsops::copy_to_new_file::{
    ApprovedFile, CopyToNewFile, PublishError, TransferEvent, TransferMilestone, TransferNames,
};
use serde::{Deserialize, Serialize};

use super::{ProgressLink, Reply, exchange, read_line, read_request, send};
use crate::undo_journal::{UndoJournal, new_transaction_id};

pub(crate) const ARGUMENT: &str = "--internal-media-copy-host";
pub(super) const LOG: &str = "media-copy.jsonl";
pub(super) const VERSION: u32 = 1;

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct Request {
    version: u32,
    root: PathBuf,
    items: Vec<CopyItem>,
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct CopyItem {
    pub from: PathBuf,
    pub to: PathBuf,
    #[serde(default)]
    pub moving: bool,
    pub approval: Result<CopyEvidence, String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct CopyEvidence {
    pub source_parent: FileIdentity,
    pub target_parent: FileIdentity,
    pub source: FileIdentity,
    pub fingerprint: Fingerprint,
    #[serde(default)]
    pub previous: Option<(FileIdentity, Fingerprint)>,
}

#[derive(Serialize, Deserialize)]
pub(super) enum Record {
    Plan {
        version: u32,
        items: Vec<(PathBuf, PathBuf)>,
    },
    Started {
        index: usize,
        staging: PathBuf,
        #[serde(default)]
        previous_target: Option<PathBuf>,
        #[serde(default)]
        previous_source: Option<PathBuf>,
    },
    Progress {
        index: usize,
        operation: Milestone,
    },
    Finished {
        index: usize,
        result: OpOutcome,
        published: Option<FileIdentity>,
        #[serde(default)]
        publication_uncertain: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        undo: Option<UndoStep>,
    },
}

#[derive(Serialize, Deserialize)]
pub(super) enum Milestone {
    Staged(FileIdentity),
    PreviousTargetRetained,
    Published(FileIdentity),
    SourceRetained,
}

pub(crate) enum Outcome {
    Rejected(String),
    Interrupted(String, Option<CommitReport<usize>>),
    Completed(CommitReport<usize>, UndoTransaction),
}

impl Request {
    pub(crate) fn attests_cut(
        &self,
        expected: &[(PathBuf, FileIdentity, FileIdentity)],
        destination: &FileIdentity,
    ) -> bool {
        self.items.len() == expected.len()
            && expected.iter().all(|(path, item_id, parent_id)| {
                self.items
                    .iter()
                    .filter(|item| {
                        item.moving
                            && &item.from == path
                            && item.approval.as_ref().is_ok_and(|proof| {
                                proof.previous.is_none()
                                    && &proof.target_parent == destination
                                    && item_id == &proof.source
                                    && parent_id == &proof.source_parent
                            })
                    })
                    .count()
                    == 1
            })
    }

    pub(crate) fn new(root: &Path, items: Vec<CopyItem>) -> Self {
        Self {
            version: VERSION,
            root: root.to_owned(),
            items,
        }
    }

    fn validate(&self) -> anyhow::Result<()> {
        ensure!(
            self.version == VERSION && self.root.is_absolute() && !self.items.is_empty(),
            "Invalid media copy request"
        );
        for item in &self.items {
            let target = item
                .to
                .strip_prefix(&self.root)
                .context("Copy destination escaped its root")?;
            ensure!(
                item.from.is_absolute()
                    && item.to.is_absolute()
                    && item
                        .from
                        .components()
                        .all(|part| part != Component::ParentDir)
                    && target.file_name().is_some()
                    && target
                        .components()
                        .all(|part| matches!(part, Component::Normal(_))),
                "Invalid path in media copy request"
            );
        }
        Ok(())
    }

    pub(crate) fn apply(
        self,
        cancel: &AtomicBool,
        on_progress: impl FnMut(ApplyProgress<usize>) -> bool,
    ) -> Outcome {
        let mut bytes = match serde_json::to_vec(&self) {
            Ok(bytes) => bytes,
            Err(error) => {
                return Outcome::Rejected(format!(
                    "Could not record the approved transfer: {error}"
                ));
            }
        };
        bytes.push(b'\n');
        let (reply, status) = match exchange(ARGUMENT, &bytes, cancel, on_progress) {
            Ok(pair) => pair,
            Err(error) => {
                return Outcome::Rejected(format!("Could not start the transfer Host: {error:#}"));
            }
        };
        let report_matches = |report: &CommitReport<usize>| {
            report.results.len() == self.items.len()
                && report
                    .results
                    .iter()
                    .enumerate()
                    .all(|(index, entry)| entry.op == index)
        };
        match (reply, status) {
            (Ok(Reply::Rejected(reason)), Ok(true)) => Outcome::Rejected(reason),
            (Ok(Reply::TransferInterrupted { report, reason }), Ok(true))
                if report_matches(&report) =>
            {
                Outcome::Interrupted(reason, Some(report))
            }
            (
                Ok(Reply::Finished {
                    report,
                    transaction,
                }),
                Ok(true),
            ) if report_matches(&report) && transaction.root == self.root => {
                Outcome::Completed(report, transaction)
            }
            (Ok(Reply::RecoveryRequired(reason)), Ok(true)) => Outcome::Interrupted(reason, None),
            (Err(error), _) => {
                Outcome::Interrupted(format!("Transfer Host reply lost: {error:#}"), None)
            }
            _ => Outcome::Interrupted(
                "Transfer Host stopped without a verified result".into(),
                None,
            ),
        }
    }
}

pub(crate) fn run() -> anyhow::Result<()> {
    serve(BufReader::new(io::stdin()), &mut io::stdout().lock(), false)
}

pub(super) fn serve(
    mut input: impl BufRead,
    output: &mut impl Write,
    detached: bool,
) -> anyhow::Result<()> {
    let mut frame = String::new();
    read_request(&mut input, &mut frame)?;
    let prepared = (|| {
        let request: Request = serde_json::from_str(&frame)?;
        request.validate()?;
        let journal = UndoJournal::open()?;
        let lock = journal.lock_save_host()?;
        ensure!(
            !journal.has_pending_recovery()?,
            "Review the existing recovery records before transferring files"
        );
        let id = new_transaction_id();
        let dir = journal.begin(&id, &request.root)?;
        let begin_log = || {
            let mut log = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(dir.join(LOG))?;
            append(
                &mut log,
                &Record::Plan {
                    version: VERSION,
                    items: request
                        .items
                        .iter()
                        .map(|item| (item.from.clone(), item.to.clone()))
                        .collect(),
                },
            )?;
            Ok::<_, anyhow::Error>(log)
        };
        let log = match begin_log() {
            Ok(log) => log,
            Err(error) => {
                journal
                    .discard(&id)
                    .context("Clean up the transfer that failed to prepare")?;
                return Err(error);
            }
        };
        Ok((request, journal, lock, id, log))
    })();
    let (request, journal, lock, id, mut log) = match prepared {
        Ok(prepared) => prepared,
        Err(error) => return send(output, &Reply::<usize>::Rejected(format!("{error:#}"))),
    };
    let mut link = ProgressLink::new(&mut input, output, detached);
    link.accept::<usize>(&id)?;
    let mut report = CommitReport {
        results: Vec::with_capacity(request.items.len()),
        permission_denied: false,
    };
    let mut steps = Vec::new();
    let mut stop: Option<String> = None;
    let mut recovery = None;
    for (index, item) in request.items.iter().enumerate() {
        let mut published = None;
        let mut undo = None;
        let mut publication_uncertain = false;
        let result = if let Some(reason) = &stop {
            OpOutcome::Skipped {
                reason: reason.clone(),
            }
        } else {
            if !link.progress(item_progress(index, request.items.len()))? {
                let reason = "Cancelled by user".to_owned();
                stop = Some(reason.clone());
                OpOutcome::Skipped { reason }
            } else {
                match prepare(item) {
                    Err(error) => OpOutcome::Skipped {
                        reason: format!("{error:#}"),
                    },
                    Ok(copy) => {
                        let stage = format!(".fyler-{id}-{index}.partial");
                        let previous_target = item
                            .approval
                            .as_ref()
                            .ok()
                            .and_then(|approved| approved.previous.as_ref())
                            .map(|_| format!(".fyler-{id}-{index}.previous"));
                        let previous_source =
                            item.moving.then(|| format!(".fyler-{id}-{index}.source"));
                        append(
                            &mut log,
                            &Record::Started {
                                index,
                                staging: item.to.with_file_name(&stage),
                                previous_target: previous_target
                                    .as_ref()
                                    .map(|name| item.to.with_file_name(name)),
                                previous_source: previous_source
                                    .as_ref()
                                    .map(|name| item.from.with_file_name(name)),
                            },
                        )?;
                        let target = item
                            .to
                            .file_name()
                            .context("Missing approved target name")?;
                        let mut last_checked = Instant::now();
                        let names = TransferNames {
                            staging: OsStr::new(&stage),
                            target,
                            previous_target: previous_target.as_deref().map(OsStr::new),
                            previous_source: previous_source.as_deref().map(OsStr::new),
                        };
                        match copy.publish(names, |event| {
                            let TransferEvent::Recorded(step) = event else {
                                if last_checked.elapsed() >= Duration::from_millis(250) {
                                    last_checked = Instant::now();
                                    ensure!(
                                        link.progress(item_progress(index, request.items.len()))?,
                                        "Transfer cancelled while staging"
                                    );
                                }
                                return Ok(());
                            };
                            let operation = match step {
                                TransferMilestone::Staged(identity) => Milestone::Staged(identity),
                                TransferMilestone::PreviousTargetRetained => {
                                    Milestone::PreviousTargetRetained
                                }
                                TransferMilestone::Published(identity) => {
                                    published = Some(identity.clone());
                                    Milestone::Published(identity)
                                }
                                TransferMilestone::SourceRetained => Milestone::SourceRetained,
                            };
                            let has_more_changes = match &operation {
                                Milestone::Staged(_) | Milestone::PreviousTargetRetained => true,
                                Milestone::Published(_) => item.moving,
                                Milestone::SourceRetained => false,
                            };
                            append(&mut log, &Record::Progress { index, operation })?;
                            if has_more_changes {
                                ensure!(
                                    link.progress(item_progress(index, request.items.len()))?,
                                    "Transfer cancelled before the next change"
                                );
                            }
                            Ok(())
                        }) {
                            Ok((identity, attributes)) => {
                                let evidence = item
                                    .approval
                                    .as_ref()
                                    .expect("prepared transfer has evidence");
                                undo = Some(UndoStep::RestoreMediaTransfer(Box::new(
                                    MediaTransferUndo {
                                        source: item.from.clone(),
                                        published: MediaFile {
                                            path: item.to.clone(),
                                            parent: evidence.target_parent.clone(),
                                            identity: identity.clone(),
                                            attributes,
                                        },
                                        previous_source: previous_source.as_ref().map(|name| {
                                            MediaFile {
                                                path: item.from.with_file_name(name),
                                                parent: evidence.source_parent.clone(),
                                                identity: evidence.source.clone(),
                                                attributes: evidence.fingerprint.clone(),
                                            }
                                        }),
                                        previous_target: previous_target
                                            .as_ref()
                                            .zip(evidence.previous.as_ref())
                                            .map(|(name, (identity, attributes))| MediaFile {
                                                path: item.to.with_file_name(name),
                                                parent: evidence.target_parent.clone(),
                                                identity: identity.clone(),
                                                attributes: attributes.clone(),
                                            }),
                                    },
                                )));
                                published = Some(identity);
                                OpOutcome::Success
                            }
                            Err(failure) => {
                                let (detail, error) = match failure {
                                    PublishError::Staging(error) => {
                                        ("Copy stopped before publication", error)
                                    }
                                    PublishError::TargetOccupied(error) => {
                                        ("The existing destination was kept", error)
                                    }
                                    PublishError::Unconfirmed(error) => {
                                        publication_uncertain = true;
                                        ("Windows did not confirm the last transfer step", error)
                                    }
                                    PublishError::Recording(error) => {
                                        publication_uncertain = true;
                                        ("The Host could not record the last transfer step", error)
                                    }
                                };
                                recovery = Some(format!(
                                    "Transfer {id} needs review before retrying. {detail}."
                                ));
                                stop = Some("Stopped so the staged copy can be reviewed".into());
                                OpOutcome::Failed {
                                    error: format!("{error:#}"),
                                    progress: Some(format!("{detail}. Staging path: {stage}")),
                                }
                            }
                        }
                    }
                }
            }
        };
        append(
            &mut log,
            &Record::Finished {
                index,
                result: result.clone(),
                published,
                publication_uncertain,
                undo: undo.clone(),
            },
        )?;
        steps.extend(undo);
        report.results.push(OpResult {
            op: index,
            outcome: result,
        });
    }
    let transaction = UndoTransaction {
        id,
        root: request.root,
        steps,
        backup_dir: None,
    };
    if let Err(error) = journal.checkpoint(&transaction) {
        return link.reply(&Reply::TransferInterrupted {
            report,
            reason: format!("Could not finalize the transfer record: {error:#}"),
        });
    }
    if detached {
        journal.record_host_stopped(&transaction.id, recovery.is_some())?;
    }
    drop(lock);
    if let Some(reason) = recovery {
        return link.reply(&Reply::TransferInterrupted { report, reason });
    }
    link.reply(&Reply::Finished {
        report,
        transaction,
    })
}

fn item_progress(index: usize, total: usize) -> ApplyProgress<usize> {
    ApplyProgress {
        completed: index,
        total,
        current: Some(index),
    }
}

fn prepare(item: &CopyItem) -> anyhow::Result<CopyToNewFile> {
    let evidence = item
        .approval
        .as_ref()
        .map_err(|error| anyhow::anyhow!("{error}"))?;
    CopyToNewFile::prepare(
        &item.from,
        &item.to,
        ApprovedFile {
            parent: &evidence.source_parent,
            identity: &evidence.source,
            attributes: &evidence.fingerprint,
        },
        &evidence.target_parent,
        evidence
            .previous
            .as_ref()
            .map(|(identity, fingerprint)| (identity, fingerprint)),
        item.moving,
    )
}

pub(super) fn append(file: &mut File, record: &Record) -> anyhow::Result<()> {
    let mut bytes = serde_json::to_vec(record)?;
    bytes.push(b'\n');
    file.write_all(&bytes).context("Write media copy record")?;
    file.sync_all().context("Sync media copy record")
}

pub(crate) fn recovery_descriptions(dir: &Path) -> Vec<String> {
    match File::open(dir.join(LOG)) {
        Ok(file) => describe_log(BufReader::new(file))
            .unwrap_or_else(|error| vec![format!("Could not read media copy record: {error:#}")]),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Vec::new(),
        Err(error) => vec![format!("Could not open media copy record: {error}")],
    }
}

fn describe_log(mut input: impl BufRead) -> anyhow::Result<Vec<String>> {
    let mut line = String::new();
    read_line(&mut input, &mut line)?;
    let Record::Plan {
        version: VERSION,
        items,
    } = serde_json::from_str(&line)?
    else {
        anyhow::bail!("Unsupported media copy record");
    };
    let mut state: Vec<_> = items
        .into_iter()
        .map(|(from, to)| {
            (
                format!("{} → {}", from.display(), to.display()),
                "Not started".to_owned(),
                None,
            )
        })
        .collect();
    let mut next = 0;
    loop {
        line.clear();
        if input.read_line(&mut line)? == 0 {
            break;
        }
        let valid = line.ends_with('\n')
            && match serde_json::from_str::<Record>(&line) {
                Ok(Record::Started {
                    index,
                    staging,
                    previous_target,
                    previous_source,
                }) if index == next && index < state.len() && state[index].2.is_none() => {
                    state[index].1 = "Outcome unknown".into();
                    state[index].2 = Some(
                        [Some(staging), previous_target, previous_source]
                            .into_iter()
                            .flatten()
                            .collect(),
                    );
                    true
                }
                Ok(Record::Progress { index, operation })
                    if index == next && index < state.len() && state[index].2.is_some() =>
                {
                    let milestone = match operation {
                        Milestone::Staged(_) => "Staging completed",
                        Milestone::PreviousTargetRetained => "Previous target retained",
                        Milestone::Published(_) => "Destination published",
                        Milestone::SourceRetained => "Move source retained",
                    };
                    state[index].1 = format!("Outcome unknown. {milestone}");
                    true
                }
                Ok(Record::Finished {
                    index,
                    result,
                    published,
                    publication_uncertain,
                    ..
                }) if index == next
                    && index < state.len()
                    && (!matches!(&result, OpOutcome::Success) || published.is_some())
                    && (!matches!(&result, OpOutcome::Success) || state[index].2.is_some()) =>
                {
                    state[index].1 = match result {
                        OpOutcome::Success => "Forward transfer completed".into(),
                        OpOutcome::Skipped { reason } => format!("Not started ({reason})"),
                        OpOutcome::Failed { error, progress } => format!(
                            "{} ({error})",
                            if publication_uncertain {
                                "Outcome unknown"
                            } else if progress.is_some() {
                                "Staged copy requires review"
                            } else {
                                "Failed"
                            }
                        ),
                    };
                    next += 1;
                    true
                }
                _ => false,
            };
        if !valid {
            let mut result = format_descriptions(state);
            result.push("The media copy record ends with an incomplete or invalid entry".into());
            return Ok(result);
        }
    }
    Ok(format_descriptions(state))
}

fn format_descriptions(items: Vec<(String, String, Option<Vec<PathBuf>>)>) -> Vec<String> {
    items
        .into_iter()
        .map(|(item, outcome, stage)| {
            if let Some(paths) = stage.filter(|_| {
                outcome.starts_with("Outcome unknown")
                    || outcome.starts_with("Staged copy requires review")
                    || outcome == "Forward transfer completed"
            }) {
                format!(
                    "{item}: {outcome}. Retained paths: {}",
                    paths
                        .iter()
                        .filter(|path| outcome != "Forward transfer completed"
                            || path
                                .extension()
                                .is_some_and(|extension| extension != "partial"))
                        .map(|path| path.display().to_string())
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            } else {
                format!("{item}: {outcome}")
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disconnect_during_publication_is_unknown_and_remaining_items_are_unstarted() {
        let root = tempfile::tempdir().unwrap();
        let first = root.path().join("first");
        let second = root.path().join("second");
        let dir = root.path().join("journal");
        std::fs::create_dir(&dir).unwrap();
        let mut file = File::create(dir.join(LOG)).unwrap();
        append(
            &mut file,
            &Record::Plan {
                version: VERSION,
                items: vec![(first.clone(), first), (second.clone(), second)],
            },
        )
        .unwrap();
        let stage = root.path().join(".first.partial");
        append(
            &mut file,
            &Record::Started {
                index: 0,
                staging: stage.clone(),
                previous_target: None,
                previous_source: None,
            },
        )
        .unwrap();
        file.write_all(br#"{"Finished":"#).unwrap();
        file.sync_all().unwrap();
        let lines = recovery_descriptions(&dir);
        assert!(lines[0].contains("Outcome unknown") && lines[0].contains(".first.partial"));
        assert!(lines[1].contains("Not started"));
        assert!(lines[2].contains("incomplete"));
        assert!(!stage.exists());
    }
}
