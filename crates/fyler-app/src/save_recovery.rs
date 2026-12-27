//! Per-item save records kept alongside the existing undo manifest.

use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, ensure};
use fyler_core::path::TreePath;
use fyler_core::plan::{FsOperation, OperationPlan};
use fyler_core::report::OpOutcome;
use fyler_core::tree::EntryKind;
use fyler_core::undo::{FileIdentity, UndoStep, UndoStepStatus, UndoTransaction};
use serde::{Deserialize, Serialize};

mod move_evidence;

use move_evidence::MoveEvidence;

const FILE_NAME: &str = "save-items.jsonl";
const VERSION: u32 = 1;

#[derive(Serialize, Deserialize)]
enum Record {
    Plan {
        version: u32,
        root: PathBuf,
        identity: FileIdentity,
        operations: Vec<FsOperation>,
    },
    Started {
        index: usize,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        move_evidence: Option<MoveEvidence>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        staged: Option<TreePath>,
    },
    Finished {
        index: usize,
        outcome: OpOutcome,
        undo_steps: Vec<UndoStep>,
    },
}

pub(super) struct ItemLog(File);

impl ItemLog {
    pub(super) fn create(
        dir: &Path,
        root: &Path,
        identity: &FileIdentity,
        plan: &OperationPlan,
    ) -> anyhow::Result<Self> {
        let mut log = Self(
            OpenOptions::new()
                .create_new(true)
                .write(true)
                .open(dir.join(FILE_NAME))
                .context("Create save item log")?,
        );
        log.append(&Record::Plan {
            version: VERSION,
            root: root.to_path_buf(),
            identity: identity.clone(),
            operations: plan.ops.clone(),
        })?;
        Ok(log)
    }

    pub(super) fn start(
        &mut self,
        index: usize,
        root: &Path,
        operation: &FsOperation,
        capture_move_evidence: bool,
        staged: Option<TreePath>,
    ) -> anyhow::Result<()> {
        let move_evidence = capture_move_evidence
            .then(|| MoveEvidence::capture(root, operation))
            .flatten();
        self.append(&Record::Started {
            index,
            move_evidence,
            staged,
        })
    }

    pub(super) fn finish(
        &mut self,
        index: usize,
        outcome: &OpOutcome,
        undo_steps: &[UndoStep],
    ) -> anyhow::Result<()> {
        self.append(&Record::Finished {
            index,
            outcome: outcome.clone(),
            undo_steps: undo_steps.to_vec(),
        })
    }

    fn append(&mut self, record: &Record) -> anyhow::Result<()> {
        #[cfg(test)]
        if let Ok(stage) = std::env::var("FYLER_TEST_FULL_SAVE_JOURNAL")
            && matches!(
                (stage.as_str(), record),
                ("plan", Record::Plan { .. })
                    | ("start", Record::Started { index: 0, .. })
                    | ("result", Record::Finished { index: 0, .. })
            )
        {
            return Err(io::Error::from(io::ErrorKind::StorageFull))
                .context("Write save item record");
        }
        let mut bytes = serde_json::to_vec(record).context("Encode save item record")?;
        bytes.push(b'\n');
        self.0.write_all(&bytes).context("Write save item record")?;
        self.0.sync_all().context("Sync save item record")?;
        Ok(())
    }
}

struct History {
    root: PathBuf,
    identity: FileIdentity,
    items: Vec<(FsOperation, ItemState)>,
    damaged: bool,
}

enum ItemState {
    NotStarted,
    Started {
        move_evidence: Option<MoveEvidence>,
        staged: Option<TreePath>,
    },
    Finished {
        outcome: OpOutcome,
        undo_steps: Vec<UndoStep>,
    },
}

impl History {
    fn read(input: impl BufRead) -> anyhow::Result<Self> {
        let mut input = input;
        let mut line = String::new();
        let Some(Record::Plan {
            version,
            root,
            identity,
            operations,
        }) = read_record(&mut input, &mut line)?
        else {
            anyhow::bail!("Save item log header is missing");
        };
        ensure!(
            version == VERSION && root.is_absolute(),
            "Unsupported save item log"
        );
        let mut items: Vec<_> = operations
            .into_iter()
            .map(|operation| (operation, ItemState::NotStarted))
            .collect();
        let mut next = 0;
        let mut damaged = false;
        loop {
            match read_record(&mut input, &mut line) {
                Ok(None) => break,
                Ok(Some(Record::Started {
                    index,
                    move_evidence,
                    staged,
                })) if index == next
                    && items
                        .get(next)
                        .is_some_and(|(_, state)| matches!(state, ItemState::NotStarted)) =>
                {
                    items[next].1 = ItemState::Started {
                        move_evidence,
                        staged,
                    };
                }
                Ok(Some(Record::Finished {
                    index,
                    outcome,
                    undo_steps,
                })) if index == next
                    && items
                        .get(next)
                        .is_some_and(|(_, state)| matches!(state, ItemState::Started { .. })) =>
                {
                    items[next].1 = ItemState::Finished {
                        outcome,
                        undo_steps,
                    };
                    next += 1;
                }
                _ => {
                    damaged = true;
                    break;
                }
            }
        }
        Ok(Self {
            root,
            identity,
            items,
            damaged,
        })
    }

    fn descriptions(self, id: &str, dir: &Path) -> Vec<String> {
        let root_matches = capture_root(&self.root).ok().as_ref() == Some(&self.identity);
        let mut lines = vec![format!("Operation root: {}", self.root.display())];
        if !root_matches {
            lines.push("The original root could not be verified.".into());
        }
        if self.damaged {
            lines.push("The item log has an incomplete or invalid record.".into());
        }
        for (op, state) in self.items {
            let detail = match &state {
                ItemState::Started {
                    staged: Some(path), ..
                } if root_matches && validate_path(path).is_ok() => Some(format!(
                    "Recorded staging location: {}",
                    path.to_fs_path(&self.root).display()
                )),
                ItemState::Finished {
                    outcome: OpOutcome::Failed { error, progress },
                    ..
                } => progress
                    .as_deref()
                    .or(Some(error.as_str()))
                    .map(str::to_owned),
                _ => None,
            };
            let label = match state {
                ItemState::NotStarted if self.damaged => "Unverified",
                ItemState::NotStarted => "Unstarted",
                ItemState::Started { move_evidence, .. } => move_evidence
                    .filter(|_| root_matches)
                    .and_then(|evidence| evidence.interrupted_label(&self.root, &op))
                    .unwrap_or("Result unknown; check the files"),
                ItemState::Finished {
                    outcome: OpOutcome::Success,
                    undo_steps,
                } if root_matches && check_receipts(id, dir, &self.root, undo_steps.as_slice()) => {
                    "Recorded success; file evidence matches"
                }
                ItemState::Finished {
                    outcome: OpOutcome::Success,
                    ..
                } => "Recorded success; check the files",
                ItemState::Finished {
                    outcome:
                        OpOutcome::Failed {
                            progress: Some(_), ..
                        },
                    ..
                } => "Partial change reported; check the files",
                ItemState::Finished {
                    outcome: OpOutcome::Failed { .. },
                    ..
                } => "Recorded failure",
                ItemState::Finished {
                    outcome: OpOutcome::Skipped { .. },
                    ..
                } => "Skipped",
            };
            lines.push(format!("{label}: {}", operation_label(&op)));
            if let Some(detail) = detail {
                lines.push(detail);
            }
        }
        lines
    }
}

fn read_record(input: &mut impl BufRead, line: &mut String) -> anyhow::Result<Option<Record>> {
    line.clear();
    if input.read_line(line)? == 0 {
        return Ok(None);
    }
    ensure!(line.ends_with('\n'), "Incomplete save item record");
    Ok(Some(serde_json::from_str(line)?))
}

pub(super) fn recovery_descriptions(id: &str, dir: &Path) -> Vec<String> {
    match File::open(dir.join(FILE_NAME)) {
        Ok(file) => match History::read(BufReader::new(file)) {
            Ok(history) => history.descriptions(id, dir),
            Err(error) => vec![format!("Could not read save item log: {error:#}")],
        },
        Err(error) if error.kind() == io::ErrorKind::NotFound => Vec::new(),
        Err(error) => vec![format!("Could not open save item log: {error}")],
    }
}

fn check_receipts(id: &str, dir: &Path, root: &Path, steps: &[UndoStep]) -> bool {
    if steps.is_empty() || !steps.iter().all(|step| checkable_file_step(root, step)) {
        return false;
    }
    let transaction = UndoTransaction {
        id: id.into(),
        root: root.to_path_buf(),
        steps: steps.to_vec(),
        backup_dir: Some(dir.to_path_buf()),
    };
    fyler_fsops::preflight_undo(&transaction)
        .iter()
        .all(|status| matches!(status, UndoStepStatus::Ready))
}

fn checkable_file_step(root: &Path, step: &UndoStep) -> bool {
    use std::path::Component;

    let within = |path: &Path| {
        path.strip_prefix(root).is_ok_and(|relative| {
            !relative.as_os_str().is_empty()
                && relative
                    .components()
                    .all(|part| matches!(part, Component::Normal(_)))
        })
    };
    match step {
        UndoStep::MoveBack {
            from,
            to,
            post,
            identity,
            ..
        } => post.kind == EntryKind::File && identity.is_some() && within(from) && within(to),
        UndoStep::RemoveCreated {
            path,
            post,
            identity,
        }
        | UndoStep::RemoveCopied {
            path,
            post,
            identity,
            ..
        } => post.kind == EntryKind::File && identity.is_some() && within(path),
        UndoStep::RestoreMediaTransfer(_) => false,
        UndoStep::RestoreDeleted { path, backup, .. }
        | UndoStep::RestoreOverwritten { path, backup } => {
            let mut components = Path::new(&backup.payload_rel).components();
            backup.kind == EntryKind::File
                && within(path)
                && components.next() == Some(Component::Normal(std::ffi::OsStr::new("payload")))
                && components.all(|part| matches!(part, Component::Normal(_)))
        }
    }
}

fn operation_label(op: &FsOperation) -> String {
    match op {
        FsOperation::Create { path, .. } => format!("Create {path}"),
        FsOperation::Delete { path, .. } => format!("Delete {path}"),
        FsOperation::Copy { from, to, .. } => format!("Copy {from} → {to}"),
        FsOperation::Move { from, to, .. } => format!("Move {from} → {to}"),
    }
}

pub(super) fn capture_root(root: &Path) -> anyhow::Result<FileIdentity> {
    let root = fs::canonicalize(fyler_fsops::long_path::to_fs(root))?;
    fyler_fsops::identity::capture_identity(&root)
}

pub(super) fn verify_undo_root(dir: &Path, root: &Path) -> anyhow::Result<()> {
    let file = match File::open(dir.join(FILE_NAME)) {
        Ok(file) => file,
        // Older committed manifests predate the item log and still use the
        // per-step identity and attribute checks in the undo executor.
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    let Some(Record::Plan {
        version,
        root: recorded,
        identity,
        ..
    }) = read_record(&mut BufReader::new(file), &mut String::new())?
    else {
        anyhow::bail!("Undo item log header is missing");
    };
    ensure!(
        version == VERSION && recorded == root && capture_root(root)? == identity,
        "The original undo root could not be verified"
    );
    Ok(())
}

pub(super) fn validate_path(path: &TreePath) -> anyhow::Result<()> {
    use std::path::Component;

    ensure!(!path.is_root(), "Save Host cannot operate on the root");
    for name in path.components() {
        let mut components = Path::new(name).components();
        ensure!(
            matches!(components.next(), Some(Component::Normal(part)) if part == name.as_str())
                && components.next().is_none()
                && !name.contains('\0'),
            "Invalid save Host path component"
        );
        #[cfg(windows)]
        {
            use fyler_core::win_naming::{
                find_reserved_char, has_invalid_trailing, is_reserved_name,
            };
            ensure!(
                find_reserved_char(name).is_none()
                    && !has_invalid_trailing(name)
                    && !is_reserved_name(name),
                "Invalid Windows save Host path component"
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use fyler_fsops::identity::{capture_fingerprint, capture_identity};

    #[test]
    fn torn_item_keeps_earlier_evidence_and_does_not_confirm_the_suffix() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("files");
        let dir = temp.path().join("journal");
        fs::create_dir(&root).unwrap();
        fs::create_dir(&dir).unwrap();
        let plan = OperationPlan {
            ops: ["first", "interrupted", "last"]
                .into_iter()
                .map(|name| FsOperation::Create {
                    path: TreePath::parse(name),
                    kind: EntryKind::File,
                })
                .collect(),
        };
        let mut log = ItemLog::create(&dir, &root, &capture_root(&root).unwrap(), &plan).unwrap();
        log.start(0, &root, &plan.ops[0], false, None).unwrap();
        let first = root.join("first");
        fs::write(&first, b"original").unwrap();
        log.finish(
            0,
            &OpOutcome::Success,
            &[UndoStep::RemoveCreated {
                path: first.clone(),
                identity: Some(capture_identity(&first).unwrap()),
                post: capture_fingerprint(&first).unwrap(),
            }],
        )
        .unwrap();
        log.start(1, &root, &plan.ops[1], false, None).unwrap();
        log.0.write_all(b"{\"Finished\":{\"index\":1").unwrap();
        drop(log);

        let descriptions = recovery_descriptions("test", &dir);
        assert!(
            descriptions.contains(&"Recorded success; file evidence matches: Create first".into())
        );
        assert!(
            descriptions.contains(&"Result unknown; check the files: Create interrupted".into())
        );
        assert!(descriptions.contains(&"Unverified: Create last".into()));
        fs::write(&first, b"changed size").unwrap();
        let descriptions = recovery_descriptions("test", &dir);
        assert!(descriptions.contains(&"Recorded success; check the files: Create first".into()));
    }
}
