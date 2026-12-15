//! Approved list saves and media transfers executed by the Operation Host.

use std::collections::HashSet;
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
#[cfg(all(windows, test))]
use std::process::Command;
#[cfg(not(windows))]
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context, ensure};
use fyler_core::path::TreePath;
use fyler_core::plan::{FsOperation, OperationPlan};
use fyler_core::report::{ApplyProgress, CommitReport, OpOutcome};
use fyler_core::undo::UndoTransaction;
use fyler_fsops::apply::{ApplyEvent, apply_plan_guarded};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

use crate::save_recovery::{ItemLog, capture_root, validate_path};
use crate::undo_journal::{self, UndoJournal};

pub(crate) const ARGUMENT: &str = "--internal-save-host";
const VERSION: u32 = 2;
const MAX_REQUEST_BYTES: usize = 8 * 1024 * 1024;

mod approval;
pub(crate) mod extract;
#[cfg(any(windows, test))]
pub(crate) mod recycle;
pub(crate) use approval::Approval;
#[cfg(windows)]
pub(crate) mod compress;
#[cfg(windows)]
pub(crate) mod media_copy;
#[cfg(windows)]
pub(crate) mod transport;
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    version: u32,
    root: PathBuf,
    approval: Approval,
    plan: OperationPlan,
    overwrites: HashSet<TreePath>,
}

#[derive(Debug, Serialize, Deserialize)]
enum Reply<O = FsOperation> {
    Rejected(String),
    Accepted(String),
    Progress(ApplyProgress<O>),
    Finished {
        report: CommitReport<O>,
        transaction: UndoTransaction,
    },
    RecoveryRequired(String),
    ExtractFinished {
        report: CommitReport<O>,
        recovery: Option<String>,
    },
    #[cfg(windows)]
    TransferInterrupted {
        report: CommitReport<O>,
        reason: String,
    },
    #[cfg(windows)]
    Compressed(UndoTransaction),
    #[cfg(windows)]
    RecycleFinished(recycle::Report),
}

pub(crate) enum Outcome {
    Rejected(String),
    Finished(CommitReport, UndoTransaction),
    RecoveryRequired(String),
}

pub(crate) fn apply(
    root: &Path,
    plan: &OperationPlan,
    overwrites: HashSet<TreePath>,
    approval: Approval,
    cancel: &AtomicBool,
    on_progress: impl FnMut(ApplyProgress) -> bool,
) -> Outcome {
    let prepared = (|| -> anyhow::Result<_> {
        let root = std::path::absolute(root)?;
        let request = Request {
            version: VERSION,
            approval,
            root,
            plan: plan.clone(),
            overwrites,
        };
        let mut bytes = serde_json::to_vec(&request)?;
        bytes.push(b'\n');
        Ok((request.root, bytes))
    })();
    let (root, bytes) = match prepared {
        Ok(prepared) => prepared,
        Err(error) => return Outcome::Rejected(format!("Could not prepare save Host: {error:#}")),
    };
    let (result, status) = match exchange(ARGUMENT, &bytes, cancel, on_progress) {
        Ok(pair) => pair,
        Err(error) => return Outcome::Rejected(format!("Could not start save Host: {error:#}")),
    };
    match (result, status) {
        (Ok(Reply::Rejected(reason)), Ok(true)) => Outcome::Rejected(reason),
        (Ok(Reply::RecoveryRequired(reason)), Ok(true)) => Outcome::RecoveryRequired(reason),
        (
            Ok(Reply::Finished {
                report,
                transaction,
            }),
            Ok(true),
        ) if transaction.root == root
            && report.results.len() == plan.ops.len()
            && report
                .results
                .iter()
                .zip(&plan.ops)
                .all(|(result, op)| result.op == *op) =>
        {
            Outcome::Finished(report, transaction)
        }
        (Err(error), _) => Outcome::RecoveryRequired(format!("Save Host reply lost: {error:#}")),
        (_, Err(error)) => {
            Outcome::RecoveryRequired(format!("Could not confirm save Host exit: {error}"))
        }
        _ => Outcome::RecoveryRequired("Save Host stopped without a verified result".into()),
    }
}

type ChildExchange<O> = (anyhow::Result<Reply<O>>, io::Result<bool>);

fn exchange<O: DeserializeOwned>(
    argument: &str,
    request: &[u8],
    cancel: &AtomicBool,
    on_progress: impl FnMut(ApplyProgress<O>) -> bool,
) -> anyhow::Result<ChildExchange<O>> {
    #[cfg(windows)]
    return transport::exchange(argument, request, cancel, on_progress);
    #[cfg(not(windows))]
    exchange_stdio(argument, request, cancel, on_progress)
}

#[cfg(not(windows))]
fn exchange_stdio<O: DeserializeOwned>(
    argument: &str,
    request: &[u8],
    cancel: &AtomicBool,
    on_progress: impl FnMut(ApplyProgress<O>) -> bool,
) -> anyhow::Result<ChildExchange<O>> {
    let mut command = Command::new(std::env::current_exe()?);
    command
        .arg(argument)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
    let mut child = command.spawn()?;
    let mut input = child.stdin.take().expect("save Host stdin is piped");
    let output = child.stdout.take().expect("save Host stdout is piped");

    let result = (|| -> anyhow::Result<Reply<O>> {
        input
            .write_all(request)
            .context("Send approved save plan")?;
        read_result(BufReader::new(output), &mut input, cancel, on_progress)
    })();
    drop(input);
    // EOF/cancellation is requested before waiting. Status is released only
    // after the child has really stopped, including any in-flight operation.
    Ok((result, child.wait().map(|status| status.success())))
}

fn read_result<O: DeserializeOwned>(
    mut input: impl BufRead,
    output: &mut impl Write,
    cancel: &AtomicBool,
    mut on_progress: impl FnMut(ApplyProgress<O>) -> bool,
) -> anyhow::Result<Reply<O>> {
    let mut line = String::new();
    let mut accepted = None;
    loop {
        let result =
            read_line(&mut input, &mut line).and_then(|()| Ok(serde_json::from_str(&line)?));
        let reply = match &accepted {
            Some(id) => result.with_context(|| format!("Operation Host request {id}"))?,
            None => result?,
        };
        match reply {
            Reply::Accepted(id) => accepted = Some(id),
            Reply::Progress(progress) => {
                let awaiting_permission = progress.current.is_some();
                let attached = on_progress(progress);
                if awaiting_permission {
                    let decision = if attached && !cancel.load(Ordering::Relaxed) {
                        b"R"
                    } else {
                        b"C"
                    };
                    output
                        .write_all(decision)
                        .context("Reply to save Host progress")?;
                }
            }
            reply => return Ok(reply),
        }
    }
}

fn read_request(input: &mut impl BufRead, line: &mut String) -> anyhow::Result<()> {
    let mut limited = std::io::Read::take(input, MAX_REQUEST_BYTES as u64);
    read_line(&mut limited, line).context("Invalid or oversized Operation Host request")
}

fn read_line(input: &mut impl BufRead, line: &mut String) -> anyhow::Result<()> {
    line.clear();
    input.read_line(line)?;
    ensure!(
        line.ends_with('\n'),
        "Missing or incomplete save Host frame"
    );
    Ok(())
}

fn send<O: Serialize>(output: &mut impl Write, reply: &Reply<O>) -> anyhow::Result<()> {
    let mut bytes = serde_json::to_vec(reply)?;
    bytes.push(b'\n');
    output.write_all(&bytes)?;
    output.flush()?;
    Ok(())
}

struct ProgressLink<'a, I, O> {
    input: &'a mut I,
    output: &'a mut O,
    detached: bool,
    connected: bool,
}

impl<'a, I: BufRead, O: Write> ProgressLink<'a, I, O> {
    fn new(input: &'a mut I, output: &'a mut O, detached: bool) -> Self {
        Self {
            input,
            output,
            detached,
            connected: true,
        }
    }

    fn accept<T: Serialize>(&mut self, id: &str) -> anyhow::Result<()> {
        if self.detached {
            self.reply(&Reply::<T>::Accepted(id.to_owned()))?;
        }
        Ok(())
    }

    fn progress<T: Serialize>(&mut self, progress: ApplyProgress<T>) -> anyhow::Result<bool> {
        let waiting = progress.current.is_some();
        self.reply(&Reply::Progress(progress))?;
        if !waiting || !self.connected {
            return Ok(true);
        }
        let mut decision = [0];
        match self.input.read_exact(&mut decision) {
            Ok(()) => Ok(decision == *b"R"),
            Err(error) if self.detached && lost_peer(&error) => {
                self.connected = false;
                Ok(true)
            }
            Err(error) => Err(error.into()),
        }
    }

    fn reply<T: Serialize>(&mut self, reply: &Reply<T>) -> anyhow::Result<()> {
        if !self.connected {
            return Ok(());
        }
        match send(self.output, reply) {
            Err(error)
                if self.detached
                    && error
                        .chain()
                        .any(|cause| cause.downcast_ref::<io::Error>().is_some_and(lost_peer)) =>
            {
                self.connected = false;
                Ok(())
            }
            result => result,
        }
    }
}

fn lost_peer(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset | io::ErrorKind::UnexpectedEof
    ) || cfg!(windows) && matches!(error.raw_os_error(), Some(109 | 232 | 233))
}

pub(crate) fn run() -> anyhow::Result<()> {
    serve(BufReader::new(io::stdin()), &mut io::stdout().lock(), false)
}

fn serve(mut input: impl BufRead, output: &mut impl Write, detached: bool) -> anyhow::Result<()> {
    let mut line = String::new();
    read_request(&mut input, &mut line)?;
    let prepared = (|| -> anyhow::Result<_> {
        let request: Request = serde_json::from_str(&line)?;
        request.validate()?;
        let journal = UndoJournal::open()?;
        let lock = journal.lock_save_host()?;
        ensure!(
            !journal.has_pending_recovery()?,
            "Review the existing recovery records before starting another save"
        );
        let root_identity = capture_root(&request.root)?;
        ensure!(
            request.approval.root_identity.as_ref() == Some(&root_identity),
            "Save root changed before execution"
        );
        let id = undo_journal::new_transaction_id();
        let dir = journal.begin(&id, &request.root)?;
        let log = ItemLog::create(&dir, &request.root, &root_identity, &request.plan);
        let log = match log {
            Ok(log) => log,
            Err(error) => {
                // No operation has started, so this transaction has no payload.
                journal
                    .discard(&id)
                    .context("Clean up the save that failed to prepare")?;
                return Err(error);
            }
        };
        Ok((request, root_identity, journal, lock, id, dir, log))
    })();
    let (request, root_identity, journal, lock, id, dir, mut log) = match prepared {
        Ok(prepared) => prepared,
        Err(error) => {
            return send(
                output,
                &Reply::<FsOperation>::Rejected(format!("{error:#}")),
            );
        }
    };

    let mut link = ProgressLink::new(&mut input, output, detached);
    link.accept::<FsOperation>(&id)?;

    let cancel = AtomicBool::new(false);
    let mut recorder = fyler_fsops::UndoRecorder::new(id.clone(), request.root.clone(), dir);
    let mut recovery_problem = None;
    let mut guard = approval::Guard::new(request.approval);
    let report = apply_plan_guarded(
        &request.root,
        &request.plan,
        &request.overwrites,
        &cancel,
        &mut |event| {
            let recorded = match event {
                ApplyEvent::Progress(progress) => {
                    let index = progress.completed;
                    let awaiting_permission = progress.current.is_some();
                    if !link
                        .progress(progress)
                        .map_err(|error| format!("Save Host disconnected: {error:#}"))?
                    {
                        return Err("Cancelled by user".into());
                    }
                    if !awaiting_permission {
                        return Ok(());
                    }
                    if capture_root(&request.root).ok().as_ref() != Some(&root_identity) {
                        let error = format!("The save root changed during {id}");
                        recovery_problem = Some(error.clone());
                        return Err(error);
                    }
                    let operation = &request.plan.ops[index];
                    let capture_move_evidence = matches!(operation, FsOperation::Move { to, .. }
                        if !request.overwrites.contains(to))
                        && guard
                            .verify(&request.root, operation, &request.overwrites)
                            .is_ok();
                    #[cfg(windows)]
                    let stage = approval::staging_path(operation, &request.overwrites, &id, index);
                    #[cfg(not(windows))]
                    let stage = None;
                    log.start(
                        index,
                        &request.root,
                        operation,
                        capture_move_evidence,
                        stage,
                    )
                }
                ApplyEvent::BeforeChange {
                    index,
                    #[cfg(windows)]
                    protection,
                } => {
                    if capture_root(&request.root).ok().as_ref() != Some(&root_identity) {
                        let error = format!("The save root changed during {id}");
                        recovery_problem = Some(error.clone());
                        return Err(error);
                    }
                    let operation = &request.plan.ops[index];
                    let skipped = |error| format!("Item {} was skipped: {error:#}", index + 1);
                    guard
                        .verify(&request.root, operation, &request.overwrites)
                        .map_err(skipped)?;
                    #[cfg(windows)]
                    {
                        let stage =
                            approval::staging_path(operation, &request.overwrites, &id, index);
                        *protection = guard
                            .protect(
                                &request.root,
                                &root_identity,
                                operation,
                                &request.overwrites,
                                stage.as_ref(),
                            )
                            .map_err(skipped)?;
                    }
                    return Ok(());
                }
                ApplyEvent::Result {
                    index,
                    result,
                    undo_steps,
                } => {
                    #[cfg(test)]
                    tests::pause_after_change(&result.outcome);
                    if matches!(result.outcome, OpOutcome::Success) {
                        guard.record(&result.op, undo_steps);
                    }
                    let recorded = log.finish(index, &result.outcome, undo_steps);
                    if recorded.is_ok()
                        && let Some(problem) = &recovery_problem
                    {
                        return Err(problem.clone());
                    }
                    match recorded {
                        Ok(())
                            if matches!(
                                result.outcome,
                                OpOutcome::Failed {
                                    progress: Some(_),
                                    ..
                                }
                            ) =>
                        {
                            let error = format!("Save {id} stopped inside a file operation");
                            recovery_problem = Some(error.clone());
                            return Err(error);
                        }
                        recorded => recorded,
                    }
                }
            };
            if let Err(error) = recorded {
                let error = format!("Could not record an item in save {id}: {error:#}");
                recovery_problem = Some(error.clone());
                return Err(error);
            }
            Ok(())
        },
        Some(&mut recorder),
    );
    let transaction = recorder.into_transaction();
    // A disconnected GUI must still find these receipts as a recovery
    // candidate. Only the GUI commits the acknowledged result.
    if let Err(error) = journal.checkpoint(&transaction) {
        return link.reply(&Reply::<FsOperation>::RecoveryRequired(format!(
            "Could not record result for save {id}: {error:#}"
        )));
    }
    if detached {
        journal.record_host_stopped(&id, recovery_problem.is_some())?;
    }
    drop(lock);
    if let Some(problem) = recovery_problem {
        return link.reply(&Reply::<FsOperation>::RecoveryRequired(format!(
            "{problem}. Its recovery data was preserved."
        )));
    }
    link.reply(&Reply::Finished {
        report,
        transaction,
    })
}

impl Request {
    fn validate(&self) -> anyhow::Result<()> {
        ensure!(self.version == VERSION, "Unsupported save Host version");
        ensure!(self.root.is_absolute(), "Save Host root must be absolute");
        ensure!(!self.plan.is_empty(), "Save Host requires an approved plan");
        for operation in &self.plan.ops {
            match operation {
                FsOperation::Create { path, .. } | FsOperation::Delete { path, .. } => {
                    validate_path(path)?;
                }
                FsOperation::Move { from, to, .. } | FsOperation::Copy { from, to, .. } => {
                    validate_path(from)?;
                    validate_path(to)?;
                }
            }
        }
        for path in &self.overwrites {
            validate_path(path)?;
        }
        self.approval.validate()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::save_recovery::recovery_descriptions;
    use fyler_core::id::EntryId;
    use fyler_fsops::identity::capture_identity;
    use std::fs;
    use std::io::Cursor;
    use std::process::Child;
    use std::time::{Duration, Instant};

    const PAUSE_MARKER: &str = "FYLER_TEST_SAVE_CHANGE_MARKER";
    const REQUEST_PATH: &str = "FYLER_TEST_SAVE_REQUEST_PATH";
    const REPLY_PATH: &str = "FYLER_TEST_SAVE_REPLY_PATH";

    pub(super) fn pause_after_change(outcome: &OpOutcome) {
        if matches!(outcome, OpOutcome::Success)
            && let Some(path) = std::env::var_os(PAUSE_MARKER)
        {
            fs::write(path, b"changed before recording result").unwrap();
            loop {
                std::thread::park();
            }
        }
    }

    #[test]
    #[ignore = "child entry point for interrupted_move_evidence_survives_host_death"]
    fn interrupted_move_child() {
        let request = fs::read(std::env::var_os(REQUEST_PATH).unwrap()).unwrap();
        if let Some(path) = std::env::var_os(REPLY_PATH) {
            serve(
                Cursor::new(request),
                &mut fs::File::create(path).unwrap(),
                false,
            )
            .unwrap();
        } else {
            serve(Cursor::new(request), &mut io::sink(), false).unwrap();
        }
    }

    #[test]
    fn full_journal_prevents_new_changes_and_preserves_unrecorded_results() {
        for stage in ["plan", "start", "result"] {
            let fixture = tempfile::tempdir().unwrap();
            let root = fixture.path().join("files");
            let journal = fixture.path().join("undo");
            fs::create_dir(&root).unwrap();
            let request_path = fixture.path().join("request");
            let reply_path = fixture.path().join("reply");
            let plan = OperationPlan {
                ops: ["first.txt", "second.txt"]
                    .into_iter()
                    .map(|name| FsOperation::Create {
                        path: TreePath::parse(name),
                        kind: fyler_core::tree::EntryKind::File,
                    })
                    .collect(),
            };
            let request = Request {
                version: VERSION,
                approval: Approval::capture(&root, &plan, &HashSet::new()),
                root: root.clone(),
                plan,
                overwrites: HashSet::new(),
            };
            let mut bytes = serde_json::to_vec(&request).unwrap();
            bytes.extend_from_slice(b"\nRR");
            fs::write(&request_path, bytes).unwrap();
            let child = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "save_host::tests::interrupted_move_child",
                    "--ignored",
                ])
                .env("FYLER_UNDO_DIR", &journal)
                .env("FYLER_TEST_FULL_SAVE_JOURNAL", stage)
                .env(REQUEST_PATH, &request_path)
                .env(REPLY_PATH, &reply_path)
                .output()
                .unwrap();
            assert!(
                child.status.success(),
                "child failed at {stage}: {:?}",
                child.stderr
            );
            let replies = fs::read_to_string(&reply_path).unwrap();
            let last: Reply = serde_json::from_str(replies.lines().last().unwrap()).unwrap();
            assert_eq!(root.join("first.txt").exists(), stage == "result");
            assert!(!root.join("second.txt").exists());
            if stage == "plan" {
                assert!(matches!(last, Reply::Rejected(_)));
                continue;
            }
            assert!(matches!(last, Reply::RecoveryRequired(_)));
            let entry = fs::read_dir(&journal)
                .unwrap()
                .map(Result::unwrap)
                .find(|entry| entry.file_type().unwrap().is_dir())
                .unwrap();
            let log = fs::read_to_string(entry.path().join("save-items.jsonl")).unwrap();
            assert_eq!(log.lines().count(), if stage == "start" { 1 } else { 2 });
            let child = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "save_host::tests::interrupted_move_child",
                    "--ignored",
                ])
                .env("FYLER_UNDO_DIR", &journal)
                .env(REQUEST_PATH, &request_path)
                .env(REPLY_PATH, &reply_path)
                .output()
                .unwrap();
            assert!(child.status.success());
            let reply: Reply = serde_json::from_slice(&fs::read(&reply_path).unwrap()).unwrap();
            assert!(matches!(reply, Reply::Rejected(message) if message.contains("recovery")));
            assert!(!root.join("second.txt").exists());
        }
    }

    struct ChildProcess(Child);

    impl Drop for ChildProcess {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    #[test]
    fn interrupted_move_evidence_survives_host_death() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().join("files");
        let journal = fixture.path().join("undo");
        let marker = fixture.path().join("changed");
        let request_path = fixture.path().join("request");
        let source = root.join("old.txt");
        let destination = root.join("sub").join("new.txt");
        fs::create_dir_all(root.join("sub")).unwrap();
        fs::write(&source, b"generated move test").unwrap();
        let original_identity = capture_identity(&source).unwrap();
        let plan = OperationPlan {
            ops: vec![FsOperation::Move {
                id: EntryId(1),
                from: TreePath::parse("old.txt"),
                to: TreePath::parse("sub/new.txt"),
            }],
        };
        let request = Request {
            version: VERSION,
            approval: Approval::capture(&root, &plan, &HashSet::new()),
            root: root.clone(),
            plan,
            overwrites: HashSet::new(),
        };
        let mut bytes = serde_json::to_vec(&request).unwrap();
        bytes.extend_from_slice(b"\nR");
        fs::write(&request_path, bytes).unwrap();

        let mut child = ChildProcess(
            Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "save_host::tests::interrupted_move_child",
                    "--ignored",
                ])
                .env("FYLER_UNDO_DIR", &journal)
                .env(PAUSE_MARKER, &marker)
                .env(REQUEST_PATH, &request_path)
                .spawn()
                .unwrap(),
        );
        let deadline = Instant::now() + Duration::from_secs(10);
        while !marker.is_file() {
            assert!(
                child.0.try_wait().unwrap().is_none(),
                "save Host exited before the crash point"
            );
            assert!(
                Instant::now() < deadline,
                "save Host never reached the crash point"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        child.0.kill().unwrap();
        assert!(!child.0.wait().unwrap().success());
        assert!(!source.exists());
        assert_eq!(capture_identity(&destination).unwrap(), original_identity);

        let dir = fs::read_dir(journal)
            .unwrap()
            .map(Result::unwrap)
            .find(|entry| entry.file_type().unwrap().is_dir())
            .unwrap()
            .path();
        let status = |label: &str| {
            recovery_descriptions("test", &dir)
                .iter()
                .any(|line| line == &format!("{label}: Move old.txt → sub/new.txt"))
        };
        assert!(status("Original file at destination; result not recorded"));
        assert!(
            !fs::read_to_string(dir.join("save-items.jsonl"))
                .unwrap()
                .contains("\"Finished\"")
        );

        fs::rename(&destination, &source).unwrap();
        assert!(status("Original file at source; result not recorded"));
        fs::rename(&source, root.join("unrelated.txt")).unwrap();
        fs::write(&destination, b"generated move test").unwrap();
        assert_ne!(capture_identity(&destination).unwrap(), original_identity);
        assert!(status("Result unknown; check the files"));
    }
}
