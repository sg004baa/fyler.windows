//! Standalone Host for the first, generated Windows fixture.

use std::{
    fs::{self, File},
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::{Context, bail, ensure};
use fyler_core::operation_host::{
    Action, ApprovedRequest, FixtureIdentity, FixtureName, Job, JobState, Observation, Reply,
    Request, VERSION,
};
use fyler_fsops::{apply::fixture_rename::LocalDirectory, host_pipe, known_folders, long_path};
use tokio::sync::watch;

const TIMEOUT: Duration = Duration::from_secs(5);
const MAX_REQUESTS: usize = 64;
const MAX_JOURNAL_BYTES: u64 = 1024 * 1024;

pub(super) fn fixture_root() -> anyhow::Result<PathBuf> {
    Ok(known_folders::local_app_data()
        .context("Local AppData is unavailable")?
        .join("fyler-issue104-fixture-v1"))
}

struct Journal {
    file: File,
    identity: FixtureIdentity,
    jobs: Vec<Job>,
    recovery_issue: Option<String>,
}

impl Journal {
    fn open(directory: &LocalDirectory, initialize: bool) -> anyhow::Result<Self> {
        let mut file = directory.open_journal(initialize)?;
        file.try_lock()
            .context("another fixture Host owns the journal")?;
        let (identity, jobs, recovery_issue) = if initialize {
            let identity = directory.create_fixture()?;
            append(&mut file, &identity)?;
            (identity, Vec::new(), None)
        } else {
            let bytes = file.metadata()?.len();
            ensure!(
                bytes > 0 && bytes <= MAX_JOURNAL_BYTES,
                "invalid fixture journal size"
            );
            let mut reader = BufReader::new(&file);
            let mut line = String::new();
            read_record(&mut reader, &mut line)?;
            let identity = serde_json::from_str(&line).context("read fixture identity")?;
            let mut jobs = Vec::new();
            let result = (|| -> anyhow::Result<()> {
                while read_record(&mut reader, &mut line)? {
                    let job: Job = serde_json::from_str(&line).context("read fixture job")?;
                    validate_record(&identity, &jobs, &job)?;
                    update_jobs(&mut jobs, job);
                }
                Ok(())
            })();
            (
                identity,
                jobs,
                result.err().map(|error| {
                    let detail: String = error.to_string().chars().take(160).collect();
                    format!("Fixture journal needs recovery: {detail}")
                }),
            )
        };
        ensure!(
            directory.identity()? == identity.parent,
            "fixture directory was replaced"
        );

        Ok(Self {
            file,
            identity,
            jobs,
            recovery_issue,
        })
    }

    fn record(&mut self, job: Job) -> anyhow::Result<()> {
        if let Some(reason) = &self.recovery_issue {
            bail!("{reason}");
        }
        validate_record(&self.identity, &self.jobs, &job)?;
        if let Err(error) = append(&mut self.file, &job) {
            self.recovery_issue =
                Some("Fixture journal write failed. Existing data was preserved.".into());
            return Err(error.context("persist fixture job"));
        }
        update_jobs(&mut self.jobs, job);
        Ok(())
    }

    fn pending(&self) -> bool {
        self.jobs
            .iter()
            .any(|job| matches!(job.state, JobState::Accepted | JobState::Running))
    }
}

fn append(file: &mut File, record: &impl serde::Serialize) -> anyhow::Result<()> {
    let mut bytes = serde_json::to_vec(record)?;
    bytes.push(b'\n');
    file.write_all(&bytes)?;
    file.sync_all()?;
    Ok(())
}

fn read_record(reader: &mut impl BufRead, line: &mut String) -> anyhow::Result<bool> {
    line.clear();
    if reader.read_line(line)? == 0 {
        return Ok(false);
    }
    ensure!(line.ends_with('\n'), "incomplete fixture journal record");
    Ok(true)
}

fn validate_record(identity: &FixtureIdentity, jobs: &[Job], job: &Job) -> anyhow::Result<()> {
    let request = &job.request;
    ensure!(
        request.plan.version == VERSION && request.plan.identity == *identity,
        "fixture plan version or identity changed"
    );
    if let Some(previous) = jobs
        .iter()
        .find(|previous| previous.request.id == request.id)
    {
        ensure!(
            previous.request == *request,
            "request ID already identifies a different plan"
        );
        ensure!(
            matches!(
                (previous.state, job.state),
                (
                    JobState::Accepted,
                    JobState::Running
                        | JobState::Cancelled
                        | JobState::Unapplied
                        | JobState::Unresolved
                ) | (
                    JobState::Running,
                    JobState::Completed | JobState::Unapplied | JobState::Unresolved
                )
            ),
            "invalid fixture job transition"
        );
    } else {
        ensure!(
            job.state == JobState::Accepted
                && jobs.len() < MAX_REQUESTS
                && request.id == jobs.len() as u64 + 1,
            "invalid fixture request ID or fixture journal is full"
        );
    }
    Ok(())
}

fn update_jobs(jobs: &mut Vec<Job>, job: Job) {
    let index = job.request.id as usize - 1;
    if index == jobs.len() {
        jobs.push(job);
    } else {
        jobs[index] = job;
    }
}

struct Host {
    directory: Arc<LocalDirectory>,
    journal: Mutex<Journal>,
    stop: watch::Sender<bool>,
}

impl Host {
    fn open_at(root: &Path, stop: watch::Sender<bool>) -> anyhow::Result<Self> {
        let _parent = LocalDirectory::open(root.parent().context("fixture parent is missing")?)?;
        let initialize = match fs::create_dir(long_path::to_fs(root)) {
            Ok(()) => true,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => false,
            Err(error) => return Err(error).context("create private fixture directory"),
        };
        let directory = Arc::new(LocalDirectory::open(root)?);
        let mut journal = Journal::open(&directory, initialize)?;
        for mut job in journal.jobs.clone() {
            if matches!(job.state, JobState::Accepted | JobState::Running) {
                if let Some(reason) = &journal.recovery_issue {
                    job.state = JobState::Unresolved;
                    job.detail = reason.clone();
                    update_jobs(&mut journal.jobs, job);
                    continue;
                }
                job.state = if source_intact(&directory, &job.request).unwrap_or(false) {
                    JobState::Unapplied
                } else {
                    JobState::Unresolved
                };
                job.detail = "Recovered after Host stopped; the request was not replayed".into();
                journal.record(job)?;
            }
        }
        Ok(Self {
            directory,
            journal: Mutex::new(journal),
            stop,
        })
    }

    fn handle(self: &Arc<Self>, request: Request) -> anyhow::Result<Reply> {
        let mut journal = self.journal.lock().expect("fixture journal mutex poisoned");
        match request {
            Request::Inspect => {
                let identity = journal.identity.clone();
                let recovery_issue = journal.recovery_issue.clone();
                let mut history = journal.jobs.clone();
                if let Some((_, older_jobs)) = history.split_last_mut() {
                    for job in older_jobs {
                        job.detail.clear();
                    }
                }
                // Avoid touching paths while the executor holds its exclusive file handle.
                ensure!(
                    !journal.pending(),
                    "fixture operation is active; query its status"
                );
                drop(journal);
                Ok(Reply::Fixture {
                    original: self.directory.observe(FixtureName::Original, &identity)?,
                    renamed: self.directory.observe(FixtureName::Renamed, &identity)?,
                    identity,
                    history,
                    recovery_issue,
                })
            }
            Request::Status(id) => Ok(Reply::Status(find_job(&journal, id).cloned())),
            Request::Cancel(id) => {
                if let Some(mut job) = find_job(&journal, id).cloned()
                    && job.state == JobState::Accepted
                {
                    job.state = JobState::Cancelled;
                    job.detail = "Cancelled before execution".into();
                    journal.record(job)?;
                }
                Ok(Reply::Status(find_job(&journal, id).cloned()))
            }
            Request::Withdraw(request) => {
                let id = request.id;
                let mut job = if let Some(job) = find_job(&journal, id) {
                    ensure!(
                        job.request == request,
                        "request ID already identifies a different plan"
                    );
                    job.clone()
                } else {
                    let job = Job {
                        request,
                        state: JobState::Accepted,
                        detail: String::new(),
                    };
                    journal.record(job.clone())?;
                    job
                };
                if job.state == JobState::Accepted {
                    job.state = JobState::Cancelled;
                    job.detail = "Uncertain submission withdrawn before execution".into();
                    journal.record(job.clone())?;
                }
                Ok(Reply::Status(Some(job)))
            }
            Request::Shutdown => {
                ensure!(!journal.pending(), "fixture operation has not stopped");
                self.stop.send_replace(true);
                Ok(Reply::Stopping)
            }
            Request::Submit(request) => {
                if let Some(job) = find_job(&journal, request.id) {
                    ensure!(
                        job.request == request,
                        "request ID already identifies a different plan"
                    );
                    return Ok(Reply::Status(Some(job.clone())));
                }
                ensure!(!*self.stop.borrow(), "fixture Host is stopping");
                ensure!(
                    !journal.pending()
                        && !journal
                            .jobs
                            .iter()
                            .any(|job| job.state == JobState::Unresolved),
                    "fixture operation or recovery is active"
                );
                let latest = journal
                    .jobs
                    .iter()
                    .rev()
                    .find(|job| job.state == JobState::Completed);
                let baseline_version = journal
                    .jobs
                    .iter()
                    .filter(|job| job.state == JobState::Completed)
                    .count() as u64
                    + 1;
                ensure!(
                    request.plan.baseline_version == baseline_version
                        && request.plan.pane == 1
                        && request.plan.entry == 1
                        && request.plan.engine_generation > 0,
                    "fixture baseline or pane changed"
                );
                match (
                    request.plan.action,
                    latest.map(|job| (job.request.id, job.request.plan.action)),
                ) {
                    (Action::Rename, None | Some((_, Action::Undo { .. }))) => {}
                    (Action::Undo { rename_id }, Some((id, Action::Rename))) if id == rename_id => {
                    }
                    _ => bail!("requested action does not match the last confirmed fixture state"),
                }
                let job = Job {
                    request,
                    state: JobState::Accepted,
                    detail: String::new(),
                };
                journal.record(job.clone())?;
                let host = self.clone();
                let worker_job = job.clone();
                tokio::task::spawn_blocking(move || host.execute(worker_job));
                Ok(Reply::Status(Some(job)))
            }
        }
    }

    fn execute(&self, mut job: Job) {
        let mut journal = self.journal.lock().expect("fixture journal mutex poisoned");
        if find_job(&journal, job.request.id).is_some_and(|job| job.state != JobState::Accepted) {
            return;
        }
        job.state = JobState::Running;
        if journal.record(job.clone()).is_err() {
            job.state = JobState::Unapplied;
            job.detail = "Journal write failed before the operation started".into();
            update_jobs(&mut journal.jobs, job);
            return;
        }
        drop(journal);

        let result = self.directory.rename(&job.request);
        #[cfg(test)]
        if result.is_ok() && std::env::var_os("FYLER_TEST_PAUSE_AFTER_RENAME").is_some() {
            loop {
                std::thread::park();
            }
        }
        let (source, destination) = job.request.plan.action.names();
        let identity = &job.request.plan.identity;
        let evidence = self
            .directory
            .observe(source, identity)
            .and_then(|source| Ok((source, self.directory.observe(destination, identity)?)));
        job.state = match (&result, &evidence) {
            (Ok(()), Ok((Observation::Missing, Observation::Fixture))) => JobState::Completed,
            (Err(_), Ok((Observation::Fixture, Observation::Missing | Observation::Other))) => {
                JobState::Unapplied
            }
            _ => JobState::Unresolved,
        };
        job.detail = match (result, evidence) {
            (Err(error), _) | (_, Err(error)) => error.to_string().chars().take(100).collect(),
            _ => String::new(),
        };
        let mut journal = self.journal.lock().expect("fixture journal mutex poisoned");
        if journal.record(job.clone()).is_err() {
            // The worker stopped, but the durable record still needs recovery.
            job.state = JobState::Unresolved;
            job.detail = "Could not record the result".into();
            update_jobs(&mut journal.jobs, job);
        }
    }
}

fn source_intact(directory: &LocalDirectory, request: &ApprovedRequest) -> anyhow::Result<bool> {
    let (source, destination) = request.plan.action.names();
    Ok(
        directory.observe(source, &request.plan.identity)? == Observation::Fixture
            && directory.observe(destination, &request.plan.identity)? != Observation::Fixture,
    )
}

fn find_job(journal: &Journal, id: u64) -> Option<&Job> {
    journal.jobs.iter().find(|job| job.request.id == id)
}

pub(super) fn run() -> anyhow::Result<()> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(serve())
}

async fn serve() -> anyhow::Result<()> {
    serve_at(&fixture_root()?, "").await
}

async fn serve_at(root: &Path, pipe_suffix: &str) -> anyhow::Result<()> {
    let identity = Arc::new(host_pipe::Identity::process()?);
    let name = format!("{}{pipe_suffix}", identity.pipe_name());
    let mut listener = host_pipe::server(&name, &identity, true)?;
    let (stop, mut stopped) = watch::channel(false);
    let host = Arc::new(Host::open_at(root, stop)?);
    let mut connections = tokio::task::JoinSet::new();
    loop {
        tokio::select! {
            _ = stopped.changed() => break,
            _ = connections.join_next(), if !connections.is_empty() => {}
            result = listener.connect(), if connections.len() < 8 => {
                result?;
                let mut pipe = listener;
                listener = host_pipe::server(&name, &identity, false)?;
                let host = host.clone();
                let identity = identity.clone();
                connections.spawn(async move {
                    let _ = tokio::time::timeout(TIMEOUT, async {
                        let bytes = host_pipe::read(&mut pipe).await?;
                        identity.check_client(&pipe)?;
                        let request = serde_json::from_slice(&bytes)?;
                        let reply = tokio::task::spawn_blocking(move || host.handle(request))
                            .await?
                            .unwrap_or_else(|error| Reply::Rejected(error.to_string()));
                        host_pipe::write(&mut pipe, &serde_json::to_vec(&reply)?).await?;
                        Ok::<_, anyhow::Error>(())
                    }).await;
                });
            }
        }
    }
    drop(listener);
    while connections.join_next().await.is_some() {}
    Ok(())
}

pub(super) async fn request(request: Request) -> anyhow::Result<Reply> {
    let name = host_pipe::Identity::process()?.pipe_name();
    request_at(&name, request).await
}

async fn request_at(name: &str, request: Request) -> anyhow::Result<Reply> {
    tokio::time::timeout(TIMEOUT, async {
        let mut pipe = host_pipe::client(name).await?;
        host_pipe::write(&mut pipe, &serde_json::to_vec(&request)?).await?;
        let bytes = host_pipe::read(&mut pipe).await?;
        Ok(serde_json::from_slice(&bytes)?)
    })
    .await
    .context("fixture Host did not answer in time")?
}

#[cfg(test)]
mod tests {
    use std::process::{Child, Command};

    use fyler_core::operation_host::Plan;
    use tokio::io::AsyncWriteExt;

    use super::*;

    fn host(root: &Path) -> Arc<Host> {
        let (stop, _) = watch::channel(false);
        Arc::new(Host::open_at(root, stop).unwrap())
    }

    fn approval(host: &Host) -> ApprovedRequest {
        ApprovedRequest {
            id: 1,
            plan: Plan {
                version: VERSION,
                pane: 1,
                engine_generation: 1,
                baseline_version: 1,
                changedtick: 4,
                entry: 1,
                identity: host.journal.lock().unwrap().identity.clone(),
                action: Action::Rename,
            },
        }
    }

    fn prepare(host: &Host, approval: ApprovedRequest, state: JobState) {
        let mut job = Job {
            request: approval,
            state: JobState::Accepted,
            detail: String::new(),
        };
        let mut journal = host.journal.lock().unwrap();
        journal.record(job.clone()).unwrap();
        if state == JobState::Running {
            job.state = state;
            journal.record(job).unwrap();
        }
    }

    #[test]
    fn committed_receipt_survives_reconnect_and_rejects_reused_id() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("fixture");
        let first = host(&root);
        let approval = approval(&first);
        prepare(&first, approval.clone(), JobState::Accepted);
        first.execute(Job {
            request: approval.clone(),
            state: JobState::Accepted,
            detail: String::new(),
        });
        drop(first);

        let restarted = host(&root);
        assert!(matches!(
            restarted.handle(Request::Submit(approval.clone())).unwrap(),
            Reply::Status(Some(Job {
                state: JobState::Completed,
                ..
            }))
        ));
        assert_eq!(
            fs::read(root.join("b.txt")).unwrap(),
            fyler_core::operation_host::CONTENT
        );
        let mut changed = approval;
        changed.plan.changedtick += 1;
        assert!(restarted.handle(Request::Submit(changed)).is_err());
    }

    #[test]
    fn restart_only_reconciles_interrupted_requests() {
        for published in [false, true] {
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path().join("fixture");
            let first = host(&root);
            let approval = approval(&first);
            prepare(&first, approval.clone(), JobState::Running);
            if published {
                first.directory.rename(&approval).unwrap();
            }
            drop(first);

            let restarted = host(&root);
            let expected = if published {
                JobState::Unresolved
            } else {
                JobState::Unapplied
            };
            let Reply::Status(Some(job)) = restarted.handle(Request::Status(1)).unwrap() else {
                panic!("missing recovered job");
            };
            assert_eq!(job.state, expected);
            assert_eq!(root.join("b.txt").exists(), published);
            assert_eq!(root.join("a.txt").exists(), !published);
        }
    }

    #[test]
    fn queued_request_cancels_before_mutation() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("fixture");
        let host = host(&root);
        let approval = approval(&host);
        prepare(&host, approval.clone(), JobState::Accepted);
        assert!(host.handle(Request::Shutdown).is_err());
        assert!(matches!(
            host.handle(Request::Cancel(1)).unwrap(),
            Reply::Status(Some(Job {
                state: JobState::Cancelled,
                ..
            }))
        ));
        host.execute(Job {
            request: approval,
            state: JobState::Accepted,
            detail: String::new(),
        });
        assert!(root.join("a.txt").exists());
        assert!(!root.join("b.txt").exists());
    }

    #[tokio::test]
    async fn cannot_accept_a_request_when_receipt_cannot_be_written() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("fixture");
        let host = host(&root);
        let approval = approval(&host);
        let read_only = File::open(root.join("fixture-v1.log")).unwrap();
        host.journal.lock().unwrap().file = read_only;
        assert!(host.handle(Request::Submit(approval)).is_err());
        assert_eq!(
            host.handle(Request::Status(1)).unwrap(),
            Reply::Status(None)
        );
        assert!(root.join("a.txt").exists());
        assert!(!root.join("b.txt").exists());
    }

    #[test]
    fn torn_result_opens_read_only_and_preserves_published_file() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("fixture");
        let first = host(&root);
        let plan = approval(&first);
        prepare(&first, plan.clone(), JobState::Running);
        first.directory.rename(&plan).unwrap();
        drop(first);
        let path = root.join("fixture-v1.log");
        fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(b"{\"request\":")
            .unwrap();
        let original_journal = fs::read(&path).unwrap();
        let restarted = host(&root);
        assert!(matches!(
            restarted.handle(Request::Inspect).unwrap(),
            Reply::Fixture {
                recovery_issue: Some(_),
                original: Observation::Missing,
                renamed: Observation::Fixture,
                ..
            }
        ));
        assert!(matches!(
            restarted.handle(Request::Submit(plan)).unwrap(),
            Reply::Status(Some(Job {
                state: JobState::Unresolved,
                ..
            }))
        ));
        drop(restarted);
        assert_eq!(fs::read(path).unwrap(), original_journal);
        assert_eq!(
            fs::read(root.join("b.txt")).unwrap(),
            fyler_core::operation_host::CONTENT
        );
    }

    #[test]
    fn late_submission_cannot_run_after_withdrawal() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("fixture");
        let host = host(&root);
        let approval = approval(&host);
        host.handle(Request::Withdraw(approval.clone())).unwrap();
        assert!(matches!(
            host.handle(Request::Submit(approval)).unwrap(),
            Reply::Status(Some(Job {
                state: JobState::Cancelled,
                ..
            }))
        ));
        assert!(root.join("a.txt").exists());
        assert!(!root.join("b.txt").exists());
    }

    #[test]
    #[ignore = "child entry point for the process recovery test"]
    fn recovery_test_child() {
        let root = PathBuf::from(std::env::var_os("FYLER_TEST_FIXTURE_ROOT").unwrap());
        let suffix = std::env::var("FYLER_TEST_PIPE_SUFFIX").unwrap();
        tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(serve_at(&root, &suffix))
            .unwrap();
    }

    struct ChildHost(Child);

    impl ChildHost {
        fn spawn(root: &Path, suffix: &str, pause: bool) -> Self {
            let mut command = Command::new(std::env::current_exe().unwrap());
            command
                .args([
                    "--exact",
                    "operation_host::tests::recovery_test_child",
                    "--ignored",
                ])
                .env("FYLER_TEST_FIXTURE_ROOT", root)
                .env("FYLER_TEST_PIPE_SUFFIX", suffix);
            if pause {
                command.env("FYLER_TEST_PAUSE_AFTER_RENAME", "1");
            }
            Self(command.spawn().unwrap())
        }
    }

    impl Drop for ChildHost {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    async fn wait_for_inspect(name: &str) -> Reply {
        for _ in 0..100 {
            if let Ok(reply @ Reply::Fixture { .. }) = request_at(name, Request::Inspect).await {
                return reply;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        panic!("fixture Host did not start");
    }

    #[tokio::test]
    async fn broken_pipe_then_host_death_after_publication() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("fixture");
        let suffix = format!("-test-{}", std::process::id());
        let name = format!(
            "{}{suffix}",
            host_pipe::Identity::process().unwrap().pipe_name()
        );
        let child = ChildHost::spawn(&root, &suffix, true);
        let Reply::Fixture { identity, .. } = wait_for_inspect(&name).await else {
            unreachable!()
        };
        let approval = ApprovedRequest {
            id: 1,
            plan: Plan {
                version: VERSION,
                pane: 1,
                engine_generation: 1,
                baseline_version: 1,
                changedtick: 4,
                entry: 1,
                identity,
                action: Action::Rename,
            },
        };
        let payload = serde_json::to_vec(&Request::Submit(approval.clone())).unwrap();

        // Disconnection before the full request can be read must leave no durable receipt.
        let mut interrupted = host_pipe::client(&name).await.unwrap();
        interrupted
            .write_u32_le(payload.len() as u32)
            .await
            .unwrap();
        interrupted
            .write_all(&payload[..payload.len() / 2])
            .await
            .unwrap();
        drop(interrupted);
        assert_eq!(
            request_at(&name, Request::Status(1)).await.unwrap(),
            Reply::Status(None)
        );

        // The client never consumes its acceptance reply. Reconnect on another pipe.
        let mut ignored_ack = host_pipe::client(&name).await.unwrap();
        host_pipe::write(&mut ignored_ack, &payload).await.unwrap();
        for _ in 0..100 {
            if root.join("b.txt").exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(root.join("b.txt").exists());
        drop(ignored_ack);
        assert!(matches!(
            request_at(&name, Request::Status(1)).await.unwrap(),
            Reply::Status(Some(Job {
                state: JobState::Running,
                ..
            }))
        ));
        assert!(matches!(
            request_at(&name, Request::Shutdown).await.unwrap(),
            Reply::Rejected(_)
        ));
        drop(child);

        let mut restarted = ChildHost::spawn(&root, &suffix, false);
        let Reply::Fixture {
            original, renamed, ..
        } = wait_for_inspect(&name).await
        else {
            unreachable!()
        };
        assert_eq!(
            (original, renamed),
            (Observation::Missing, Observation::Fixture)
        );
        assert!(matches!(
            request_at(&name, Request::Submit(approval)).await.unwrap(),
            Reply::Status(Some(Job {
                state: JobState::Unresolved,
                ..
            }))
        ));
        assert_eq!(
            request_at(&name, Request::Shutdown).await.unwrap(),
            Reply::Stopping
        );
        assert!(restarted.0.wait().unwrap().success());
    }
}
