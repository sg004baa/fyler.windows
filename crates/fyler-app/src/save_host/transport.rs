//! Logon-scoped transport for the ordinary save and media Operation Host.

use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::{self, BufReader, Read, Write};
use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use anyhow::{Context, ensure};
use fyler_core::report::ApplyProgress;
use fyler_fsops::host_pipe::{self, Identity};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::windows::named_pipe::NamedPipeClient;
use tokio::runtime::{Handle, Runtime};

use super::{ChildExchange, media_copy, read_result};
use crate::undo_journal::UndoJournal;

const DAEMON: &str = "--internal-operation-host";
const STATUS: &str = "--operation-status";
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
const IDLE: Duration = Duration::from_secs(30);
const MAX_CLIENTS: usize = 8;

#[derive(Serialize, Deserialize)]
enum Request {
    Save,
    Transfer,
    Extract,
    Status { id: String, offset: usize },
}

#[derive(Serialize, Deserialize)]
enum Status {
    Unknown,
    Error(String),
    Recorded {
        state: String,
        items: Vec<String>,
        next: Option<usize>,
    },
}

pub(crate) fn handle_command_line() -> bool {
    let mut args = std::env::args_os().skip(1);
    let mode = args.next();
    let result = match mode.as_deref().and_then(|arg| arg.to_str()) {
        Some(DAEMON) => runtime()
            .map_err(anyhow::Error::from)
            .and_then(|runtime| runtime.block_on(serve())),
        Some(STATUS) => (|| -> anyhow::Result<()> {
            let id = args.next().context("Supply an Operation Host request ID")?;
            let id = id.to_str().context("Invalid Operation Host request ID")?;
            let offset = args
                .next()
                .map(|value| value.to_string_lossy().parse())
                .transpose()?
                .unwrap_or(0);
            let status = runtime()?.block_on(query(id.to_owned(), offset))?;
            let mut stdout = io::stdout().lock();
            serde_json::to_writer(&mut stdout, &status)?;
            writeln!(stdout)?;
            Ok(())
        })(),
        _ => return false,
    };
    if let Err(error) = result {
        eprintln!("fyler Operation Host: {error:#}");
        std::process::exit(1);
    }
    true
}

fn runtime() -> io::Result<Runtime> {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .max_blocking_threads(MAX_CLIENTS)
        .enable_all()
        .build()
}

fn pipe_name(identity: &Identity) -> anyhow::Result<String> {
    pipe_name_for(identity, &crate::undo_journal::undo_dir()?)
}

fn pipe_name_for(identity: &Identity, journal: &Path) -> anyhow::Result<String> {
    let mut hash = DefaultHasher::new();
    std::env::current_exe()?.hash(&mut hash);
    journal.hash(&mut hash);
    Ok(identity.scoped_pipe_name(&format!("operation-v1-{:016x}", hash.finish())))
}

async fn connect() -> anyhow::Result<NamedPipeClient> {
    let name = pipe_name(&Identity::process()?)?;
    match host_pipe::client(&name).await {
        Ok(pipe) => return Ok(pipe),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    // Concurrent launchers can both start a process. The first pipe instance
    // elects one listener before any filesystem request is admitted.
    Command::new(std::env::current_exe()?)
        .arg(DAEMON)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
        .spawn()?;
    tokio::time::timeout(HANDSHAKE_TIMEOUT, async {
        loop {
            match host_pipe::client(&name).await {
                Ok(pipe) => return Ok(pipe),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .context("The Operation Host did not start")?
    .map_err(Into::into)
}

async fn serve() -> anyhow::Result<()> {
    let identity = Identity::process()?;
    let name = pipe_name(&identity)?;
    let mut listener = host_pipe::server(&name, &identity, true)?;
    let mut clients = tokio::task::JoinSet::new();
    loop {
        tokio::select! {
            _ = tokio::time::sleep(IDLE), if clients.is_empty() => break,
            _ = clients.join_next(), if !clients.is_empty() => {}
            result = listener.connect(), if clients.len() < MAX_CLIENTS => {
                result?;
                let mut pipe = listener;
                listener = host_pipe::server(&name, &identity, false)?;
                let identity = identity.clone();
                clients.spawn(async move {
                    let bytes = tokio::time::timeout(HANDSHAKE_TIMEOUT, host_pipe::read(&mut pipe)).await??;
                    identity.check_client(&pipe)?;
                    let request: Request = serde_json::from_slice(&bytes)?;
                    if let Request::Status { id, offset } = request {
                        let result = tokio::task::spawn_blocking(move || status(&id, offset)).await?;
                        let reply = result.unwrap_or_else(|error| Status::Error(format!("{error:#}")));
                        host_pipe::write(&mut pipe, &serde_json::to_vec(&reply)?).await?;
                        return Ok::<_, anyhow::Error>(());
                    }
                    let (reader, writer) = tokio::io::split(pipe);
                    let (reader, mut writer) = (Blocking::new(reader), Blocking::new(writer));
                    tokio::task::spawn_blocking(move || match request {
                        Request::Save => super::serve(BufReader::new(reader), &mut writer, true),
                        Request::Transfer => media_copy::serve(BufReader::new(reader), &mut writer, true),
                        Request::Extract => super::extract::serve(BufReader::new(reader), &mut writer, true),
                        Request::Status { .. } => unreachable!(),
                    }).await?
                });
            }
        }
    }
    Ok(())
}

async fn query(id: String, offset: usize) -> anyhow::Result<Status> {
    let mut pipe = connect().await?;
    host_pipe::write(
        &mut pipe,
        &serde_json::to_vec(&Request::Status { id, offset })?,
    )
    .await?;
    let bytes = tokio::time::timeout(HANDSHAKE_TIMEOUT, host_pipe::read(&mut pipe)).await??;
    Ok(serde_json::from_slice(&bytes)?)
}

fn status(id: &str, offset: usize) -> anyhow::Result<Status> {
    let journal = UndoJournal::open()?;
    let Some((entry, state)) = journal.host_status(id)? else {
        return Ok(Status::Unknown);
    };
    const PAGE_SIZE: usize = 32;
    let descriptions = crate::undo_format::recovery_descriptions(&[entry]);
    let next = offset
        .checked_add(PAGE_SIZE)
        .filter(|&end| end < descriptions.len());
    let items = descriptions
        .into_iter()
        .skip(offset)
        .take(PAGE_SIZE)
        .map(|item| item.chars().take(400).collect())
        .collect();
    Ok(Status::Recorded {
        state: state.into(),
        items,
        next,
    })
}

pub(super) fn exchange<O: DeserializeOwned>(
    argument: &str,
    request: &[u8],
    cancel: &AtomicBool,
    on_progress: impl FnMut(ApplyProgress<O>) -> bool,
) -> anyhow::Result<ChildExchange<O>> {
    let mode = match argument {
        super::ARGUMENT => Request::Save,
        media_copy::ARGUMENT => Request::Transfer,
        super::extract::ARGUMENT => Request::Extract,
        _ => anyhow::bail!("Invalid Operation Host operation"),
    };
    ensure!(
        request.len() <= super::MAX_REQUEST_BYTES,
        "The approved plan exceeds the Operation Host request limit"
    );
    let runtime = runtime()?;
    let pipe = runtime.block_on(async {
        let mut pipe = connect().await?;
        host_pipe::write(&mut pipe, &serde_json::to_vec(&mode)?).await?;
        Ok::<_, anyhow::Error>(pipe)
    })?;
    let (reader, writer) = tokio::io::split(pipe);
    let reader = Blocking {
        io: reader,
        runtime: runtime.handle().clone(),
    };
    let mut writer = Blocking {
        io: writer,
        runtime: runtime.handle().clone(),
    };
    let result = writer
        .write_all(request)
        .context("Send approved Operation Host request")
        .and_then(|()| read_result(BufReader::new(reader), &mut writer, cancel, on_progress));
    Ok((result, Ok(true)))
}

struct Blocking<T> {
    io: T,
    runtime: Handle,
}

impl<T> Blocking<T> {
    fn new(io: T) -> Self {
        Self {
            io,
            runtime: Handle::current(),
        }
    }
}

impl<T: AsyncRead + Unpin> Read for Blocking<T> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.runtime.block_on(self.io.read(buffer))
    }
}

impl<T: AsyncWrite + Unpin> Write for Blocking<T> {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        self.runtime.block_on(self.io.write(buffer))
    }

    fn flush(&mut self) -> io::Result<()> {
        self.runtime.block_on(self.io.flush())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::save_host::{Approval, Reply, VERSION};
    use fyler_core::path::TreePath;
    use fyler_core::plan::{FsOperation, OperationPlan};
    use fyler_core::tree::EntryKind;
    use std::fs;
    use std::io::BufRead;
    use tokio::io::AsyncBufReadExt;

    #[test]
    fn operation_host_child() {
        if std::env::var_os("FYLER_TRANSPORT_TEST_CHILD").is_some() {
            runtime().unwrap().block_on(serve()).unwrap();
        }
    }

    #[test]
    fn reconnecting_to_an_accepted_save_reports_the_same_job_after_client_loss() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("files");
        let journal = temp.path().join("undo");
        fs::create_dir(&root).unwrap();
        let plan = OperationPlan {
            ops: vec![FsOperation::Create {
                path: TreePath::parse("created.txt"),
                kind: EntryKind::File,
            }],
        };
        let request = super::super::Request {
            version: VERSION,
            root: root.clone(),
            approval: Approval::capture(&root, &plan, &Default::default()),
            plan,
            overwrites: Default::default(),
        };
        let name = pipe_name_for(&Identity::process().unwrap(), &journal).unwrap();
        let process = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "save_host::transport::tests::operation_host_child",
            ])
            .env("FYLER_TRANSPORT_TEST_CHILD", "1")
            .env("FYLER_UNDO_DIR", &journal)
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        struct KillOnDrop(std::process::Child);
        impl Drop for KillOnDrop {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        let _process = KillOnDrop(process);
        runtime().unwrap().block_on(async {
            tokio::time::timeout(HANDSHAKE_TIMEOUT, async {
                let mut pipe = loop {
                    match host_pipe::client(&name).await {
                        Ok(pipe) => break pipe,
                        Err(error) if error.kind() == io::ErrorKind::NotFound => {
                            tokio::time::sleep(Duration::from_millis(25)).await
                        }
                        Err(error) => panic!("{error}"),
                    }
                };
                host_pipe::write(&mut pipe, &serde_json::to_vec(&Request::Save).unwrap())
                    .await
                    .unwrap();
                let mut bytes = serde_json::to_vec(&request).unwrap();
                bytes.push(b'\n');
                pipe.write_all(&bytes).await.unwrap();
                let mut incoming = tokio::io::BufReader::new(pipe);
                let mut line = String::new();
                incoming.read_line(&mut line).await.unwrap();
                let Reply::Accepted(id) = serde_json::from_str::<Reply>(&line).unwrap() else {
                    panic!("Expected durable acceptance: {line}");
                };
                drop(incoming);
                loop {
                    let mut reconnect = host_pipe::client(&name).await.unwrap();
                    let status_request = Request::Status {
                        id: id.clone(),
                        offset: 0,
                    };
                    host_pipe::write(
                        &mut reconnect,
                        &serde_json::to_vec(&status_request).unwrap(),
                    )
                    .await
                    .unwrap();
                    let reply = host_pipe::read(&mut reconnect).await.unwrap();
                    match serde_json::from_slice(&reply).unwrap() {
                        Status::Recorded { state, items, .. } if state == "finished" => {
                            assert!(
                                items.iter().any(|line| line.contains("Recorded success")
                                    && line.contains("created.txt")),
                                "{items:?}"
                            );
                            break;
                        }
                        Status::Recorded { state, .. } if state == "incomplete" => {}
                        _ => panic!("Unexpected status: {}", String::from_utf8_lossy(&reply)),
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                assert!(root.join("created.txt").exists());
                let transactions = fs::read_dir(&journal)
                    .unwrap()
                    .filter_map(Result::ok)
                    .filter(|entry| entry.file_type().unwrap().is_dir())
                    .count();
                assert_eq!(transactions, 1);
                let events = fs::File::open(journal.join(id).join("save-items.jsonl")).unwrap();
                assert_eq!(BufReader::new(events).lines().count(), 3);
            })
            .await
            .unwrap();
        });
    }
    #[test]
    fn extract_operation_host_child() {
        if std::env::var_os("FYLER_EXTRACT_TRANSPORT_TEST_CHILD").is_some() {
            runtime().unwrap().block_on(serve()).unwrap();
        }
    }

    struct OwnedChild(Option<std::process::Child>);

    impl OwnedChild {
        fn kill_and_wait(&mut self) -> io::Result<()> {
            if let Some(mut child) = self.0.take() {
                child.kill()?;
                child.wait()?;
            }
            Ok(())
        }
    }

    impl Drop for OwnedChild {
        fn drop(&mut self) {
            if let Some(mut child) = self.0.take() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }

    fn spawn_extract_host(journal: &Path) -> (OwnedChild, String) {
        let name = pipe_name_for(&Identity::process().unwrap(), journal).unwrap();
        let child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "save_host::transport::tests::extract_operation_host_child",
            ])
            .env("FYLER_EXTRACT_TRANSPORT_TEST_CHILD", "1")
            .env("FYLER_UNDO_DIR", journal)
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        (OwnedChild(Some(child)), name)
    }

    fn write_test_zip(path: &Path) {
        use std::io::Write as _;
        use zip::write::SimpleFileOptions;

        let file = fs::File::create(path).unwrap();
        let mut writer = zip::ZipWriter::new(file);
        let options =
            SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
        writer.start_file("first.txt", options).unwrap();
        writer.write_all(b"recorded first").unwrap();
        writer.start_file("second.txt", options).unwrap();
        writer.write_all(b"not started second").unwrap();
        writer.finish().unwrap();
    }

    async fn connect_test_host(name: &str) -> NamedPipeClient {
        tokio::time::timeout(HANDSHAKE_TIMEOUT, async {
            loop {
                match host_pipe::client(name).await {
                    Ok(pipe) => return Ok(pipe),
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {
                        tokio::time::sleep(Duration::from_millis(25)).await;
                    }
                    Err(error) => return Err(error),
                }
            }
        })
        .await
        .expect("Operation Host connection timed out")
        .expect("Could not connect to Operation Host")
    }

    async fn read_test_line(reader: &mut tokio::io::BufReader<NamedPipeClient>) -> String {
        let mut line = String::new();
        tokio::time::timeout(HANDSHAKE_TIMEOUT, reader.read_line(&mut line))
            .await
            .expect("Operation Host reply timed out")
            .unwrap();
        assert!(line.ends_with('\n'), "incomplete Operation Host reply");
        line
    }

    fn extraction_plan(archive: &Path, destination: &Path) -> fyler_fsops::extract::ExtractPlan {
        fyler_fsops::extract::preflight_extract(archive, destination).unwrap()
    }

    async fn start_extract_at_second_entry(
        name: &str,
        plan: &fyler_fsops::extract::ExtractPlan,
        destination: &Path,
    ) -> (tokio::io::BufReader<NamedPipeClient>, String) {
        use fyler_fsops::extract::ExtractOp;

        let mut pipe = connect_test_host(name).await;
        host_pipe::write(&mut pipe, &serde_json::to_vec(&Request::Extract).unwrap())
            .await
            .unwrap();
        let mut bytes = serde_json::to_vec(plan).unwrap();
        bytes.push(b'\n');
        pipe.write_all(&bytes).await.unwrap();
        let mut incoming = tokio::io::BufReader::new(pipe);
        let mut id = None;
        loop {
            let line = read_test_line(&mut incoming).await;
            match serde_json::from_str::<Reply<ExtractOp>>(&line).unwrap() {
                Reply::Accepted(accepted) => id = Some(accepted),
                Reply::Progress(progress) => {
                    let Some(current) = progress.current.as_ref() else {
                        continue;
                    };
                    if current.name == "first.txt" {
                        incoming.get_mut().write_all(b"R").await.unwrap();
                        continue;
                    }
                    assert_eq!(current.name, "second.txt", "{line}");
                    assert_eq!(progress.completed, 1, "{line}");
                    assert_eq!(
                        fs::read(destination.join("first.txt")).unwrap(),
                        b"recorded first"
                    );
                    assert!(!destination.join("second.txt").exists());
                    return (incoming, id.expect("Accepted request ID"));
                }
                _ => panic!("Unexpected extraction host reply: {line}"),
            }
        }
    }

    #[test]
    fn killed_extract_host_preserves_recorded_and_unstarted_items_without_replay() {
        let temp = tempfile::tempdir().unwrap();
        let journal_dir = temp.path().join("undo");
        let archive = temp.path().join("two-files.zip");
        let destination = temp.path().join("first-output");
        write_test_zip(&archive);
        let plan = extraction_plan(&archive, &destination);
        let (mut child, name) = spawn_extract_host(&journal_dir);
        let request_id = runtime().unwrap().block_on(async {
            let (incoming, id) = start_extract_at_second_entry(&name, &plan, &destination).await;
            child.kill_and_wait().unwrap();
            drop(incoming);
            id
        });

        let journal = UndoJournal::at_dir(journal_dir.clone());
        let (entry, state) = journal.host_status(&request_id).unwrap().unwrap();
        assert_eq!(state, "incomplete");
        let descriptions = crate::undo_format::recovery_descriptions(&[entry]);
        assert!(
            descriptions
                .iter()
                .any(|line| { line.contains("Recorded success") && line.contains("first.txt") }),
            "{descriptions:?}"
        );
        assert!(
            descriptions
                .iter()
                .any(|line| line.contains("Unstarted") && line.contains("second.txt")),
            "{descriptions:?}"
        );

        let second_archive = temp.path().join("retry.zip");
        let second_destination = temp.path().join("retry-output");
        write_test_zip(&second_archive);
        let retry_plan = extraction_plan(&second_archive, &second_destination);
        let (mut retry_child, retry_name) = spawn_extract_host(&journal_dir);
        runtime().unwrap().block_on(async {
            use fyler_fsops::extract::ExtractOp;

            let mut pipe = connect_test_host(&retry_name).await;
            host_pipe::write(&mut pipe, &serde_json::to_vec(&Request::Extract).unwrap())
                .await
                .unwrap();
            let mut bytes = serde_json::to_vec(&retry_plan).unwrap();
            bytes.push(b'\n');
            pipe.write_all(&bytes).await.unwrap();
            let mut incoming = tokio::io::BufReader::new(pipe);
            let line = read_test_line(&mut incoming).await;
            match serde_json::from_str::<Reply<ExtractOp>>(&line).unwrap() {
                Reply::Rejected(reason) | Reply::RecoveryRequired(reason) => {
                    assert!(reason.to_lowercase().contains("recover"), "{reason}");
                }
                Reply::ExtractFinished {
                    recovery: Some(reason),
                    ..
                } => {
                    assert!(reason.to_lowercase().contains("recover"), "{reason}");
                }
                _ => panic!("expected unresolved recovery rejection, received {line}"),
            }
        });
        retry_child.kill_and_wait().unwrap();
        assert!(!second_destination.exists(), "retry must not replay");
    }

    #[test]
    fn cancelling_extract_at_second_entry_finishes_with_first_recorded() {
        let temp = tempfile::tempdir().unwrap();
        let journal_dir = temp.path().join("undo");
        let archive = temp.path().join("two-files.zip");
        let destination = temp.path().join("output");
        write_test_zip(&archive);
        let plan = extraction_plan(&archive, &destination);
        let (mut child, name) = spawn_extract_host(&journal_dir);
        let request_id = runtime().unwrap().block_on(async {
            use fyler_fsops::extract::ExtractOp;

            let (mut incoming, id) =
                start_extract_at_second_entry(&name, &plan, &destination).await;
            incoming.get_mut().write_all(b"C").await.unwrap();
            loop {
                let line = read_test_line(&mut incoming).await;
                match serde_json::from_str::<Reply<ExtractOp>>(&line).unwrap() {
                    Reply::ExtractFinished { .. } => return id,
                    Reply::Progress(_) => {}
                    _ => panic!("Unexpected extraction host reply: {line}"),
                }
            }
        });
        child.kill_and_wait().unwrap();

        let journal = UndoJournal::at_dir(journal_dir);
        let (entry, state) = journal.host_status(&request_id).unwrap().unwrap();
        assert_eq!(state, "finished");
        let descriptions = crate::undo_format::recovery_descriptions(&[entry]);
        assert!(
            descriptions
                .iter()
                .any(|line| { line.contains("Recorded success") && line.contains("first.txt") }),
            "{descriptions:?}"
        );
        assert!(
            descriptions
                .iter()
                .any(|line| line.contains("Unstarted") && line.contains("second.txt")),
            "{descriptions:?}"
        );
        assert_eq!(
            fs::read(destination.join("first.txt")).unwrap(),
            b"recorded first"
        );
        assert!(!destination.join("second.txt").exists());
    }
}
