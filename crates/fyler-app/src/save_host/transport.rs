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
    Compress,
    Recycle,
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
                        Request::Recycle => super::recycle::serve(BufReader::new(reader), &mut writer),
                        Request::Compress => super::compress::serve(BufReader::new(reader), &mut writer, true),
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
        super::compress::ARGUMENT => Request::Compress,
        super::recycle::ARGUMENT => Request::Recycle,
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
    #[test]
    fn compress_operation_host_child() {
        if std::env::var_os("FYLER_COMPRESS_TRANSPORT_TEST_CHILD").is_some() {
            runtime().unwrap().block_on(serve()).unwrap();
        }
    }

    fn spawn_compress_host(journal: &Path) -> (OwnedChild, String) {
        let name = pipe_name_for(&Identity::process().unwrap(), journal).unwrap();
        let child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "save_host::transport::tests::compress_operation_host_child",
            ])
            .env("FYLER_COMPRESS_TRANSPORT_TEST_CHILD", "1")
            .env("FYLER_UNDO_DIR", journal)
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        (OwnedChild(Some(child)), name)
    }

    fn zip_request(root: &Path, target: &Path) -> super::super::compress::Request {
        use fyler_fsops::compress::preflight_zip;
        use fyler_fsops::identity::{capture_move_parent, observe_move_file};
        use std::ffi::OsString;

        let plan = preflight_zip(root, &[OsString::from("source.txt")]).unwrap();
        super::super::compress::Request {
            plan,
            target: target.to_owned(),
            owner: root.to_owned(),
            parent: capture_move_parent(target.parent().unwrap()).unwrap(),
            previous: observe_move_file(target).unwrap(),
        }
    }

    async fn publish_zip(
        name: &str,
        request: &super::super::compress::Request,
        cancel_last_permit: bool,
    ) -> Reply<fyler_fsops::compress::ZipProgress> {
        let mut pipe = connect_test_host(name).await;
        host_pipe::write(&mut pipe, &serde_json::to_vec(&Request::Compress).unwrap())
            .await
            .unwrap();
        let mut frame = serde_json::to_vec(request).unwrap();
        frame.push(b'\n');
        pipe.write_all(&frame).await.unwrap();
        let mut incoming = tokio::io::BufReader::new(pipe);
        loop {
            let line = read_test_line(&mut incoming).await;
            match serde_json::from_str(&line).unwrap() {
                Reply::Accepted(_) => {}
                Reply::Progress(progress) => {
                    if progress.current.is_some() {
                        let decision = if cancel_last_permit && progress.completed == progress.total
                        {
                            b"C"
                        } else {
                            b"R"
                        };
                        incoming.get_mut().write_all(decision).await.unwrap();
                    }
                }
                reply => return reply,
            }
        }
    }

    #[test]
    fn compressed_zip_publishes_overwrite_and_undo_restores_exact_old_bytes() {
        use std::sync::atomic::AtomicBool;

        let temp = tempfile::tempdir().unwrap();
        let journal_dir = temp.path().join("undo");
        let root = temp.path().join("inputs");
        fs::create_dir(&root).unwrap();
        fs::write(root.join("source.txt"), b"approved ZIP bytes").unwrap();
        let target = temp.path().join("output.zip");
        let (mut child, name) = spawn_compress_host(&journal_dir);
        let first_target = temp.path().join("first.zip");
        let first_reply = runtime().unwrap().block_on(async {
            publish_zip(&name, &zip_request(&root, &first_target), false).await
        });
        assert!(
            matches!(first_reply, Reply::Compressed(_)),
            "{first_reply:?}"
        );
        let first_archive = zip::ZipArchive::new(fs::File::open(&first_target).unwrap()).unwrap();
        assert_eq!(first_archive.len(), 1);

        let old_bytes = b"exact old target bytes";
        fs::write(&target, old_bytes).unwrap();
        let transaction = runtime().unwrap().block_on(async {
            let reply = publish_zip(&name, &zip_request(&root, &target), false).await;
            let Reply::Compressed(transaction) = reply else {
                panic!("Expected compressed ZIP publication, got {reply:?}");
            };
            assert_ne!(fs::read(&target).unwrap(), old_bytes);
            let archive = zip::ZipArchive::new(fs::File::open(&target).unwrap()).unwrap();
            assert_eq!(archive.len(), 1);
            transaction
        });
        child.kill_and_wait().unwrap();

        let journal = UndoJournal::at_dir(journal_dir);
        assert_eq!(
            journal.latest_for_root(&root).unwrap().as_ref(),
            Some(&transaction)
        );
        let _lock = journal.begin_undo(&transaction).unwrap();
        let report =
            fyler_fsops::apply_undo_cancellable(&transaction, &AtomicBool::new(false), &mut |_| {});
        assert!(report.all_succeeded(), "{report:?}");
        assert_eq!(fs::read(&target).unwrap(), old_bytes);
        journal.finish_undo(&transaction.id, &report).unwrap();
    }

    #[test]
    fn cancelling_final_zip_permit_leaves_old_target_and_no_journal_record() {
        let temp = tempfile::tempdir().unwrap();
        let journal_dir = temp.path().join("undo");
        let root = temp.path().join("inputs");
        fs::create_dir(&root).unwrap();
        fs::write(root.join("source.txt"), b"approved ZIP bytes").unwrap();
        let target = temp.path().join("output.zip");
        let old_bytes = b"unchanged after cancellation";
        fs::write(&target, old_bytes).unwrap();
        let (mut child, name) = spawn_compress_host(&journal_dir);
        let reply = runtime()
            .unwrap()
            .block_on(async { publish_zip(&name, &zip_request(&root, &target), true).await });
        child.kill_and_wait().unwrap();
        assert!(matches!(reply, Reply::Rejected(_)), "{reply:?}");
        assert_eq!(fs::read(&target).unwrap(), old_bytes);
        let records = fs::read_dir(&journal_dir)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| entry.file_type().unwrap().is_dir())
            .count();
        assert_eq!(records, 0);
        assert_eq!(
            fs::read_dir(temp.path())
                .unwrap()
                .filter_map(Result::ok)
                .filter(|entry| entry.file_name().to_string_lossy().starts_with(".fyler-"))
                .count(),
            0
        );
    }

    fn spawn_paused_compress_host(
        journal: &Path,
        pause: &str,
        marker: &Path,
    ) -> (OwnedChild, String) {
        let name = pipe_name_for(&Identity::process().unwrap(), journal).unwrap();
        let child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "save_host::transport::tests::compress_operation_host_child",
            ])
            .env("FYLER_COMPRESS_TRANSPORT_TEST_CHILD", "1")
            .env("FYLER_UNDO_DIR", journal)
            .env("FYLER_TEST_ZIP_PAUSE", pause)
            .env("FYLER_TEST_ZIP_READY", marker)
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        (OwnedChild(Some(child)), name)
    }

    fn assert_crash_recovery(pause: &str) {
        let temp = tempfile::tempdir().unwrap();
        let journal_dir = temp.path().join("undo");
        let root = temp.path().join("inputs");
        fs::create_dir(&root).unwrap();
        fs::write(root.join("source.txt"), b"approved ZIP bytes").unwrap();
        let target = temp.path().join("output.zip");
        let old = b"old bytes retained for recovery";
        fs::write(&target, old).unwrap();
        let marker = temp.path().join("ready");
        let (mut child, name) = spawn_paused_compress_host(&journal_dir, pause, &marker);

        let id = runtime().unwrap().block_on(async {
            let mut pipe = connect_test_host(&name).await;
            host_pipe::write(&mut pipe, &serde_json::to_vec(&Request::Compress).unwrap())
                .await
                .unwrap();
            let mut frame = serde_json::to_vec(&zip_request(&root, &target)).unwrap();
            frame.push(b'\n');
            pipe.write_all(&frame).await.unwrap();
            let mut incoming = tokio::io::BufReader::new(pipe);
            tokio::time::timeout(Duration::from_secs(5), async {
                let mut id = None;
                let mut line = Vec::new();
                loop {
                    if marker.exists() {
                        child.kill_and_wait().unwrap();
                        return id.expect("Host accepted the ZIP before pausing");
                    }
                    tokio::select! {
                        result = incoming.read_until(b'\n', &mut line) => {
                            let count = result.unwrap();
                            assert_ne!(count, 0, "Host disconnected before publication marker");
                            let reply: Reply<fyler_fsops::compress::ZipProgress> =
                                serde_json::from_slice(&line).unwrap();
                            line.clear();
                            match reply {
                                Reply::Accepted(accepted) => id = Some(accepted),
                                Reply::Progress(progress) if progress.current.is_some() => {
                                    incoming.get_mut().write_all(b"R").await.unwrap();
                                }
                                Reply::Progress(_) => {}
                                other => panic!("Unexpected reply before pause: {other:?}"),
                            }
                        }
                        _ = tokio::time::sleep(Duration::from_millis(10)) => {}
                    }
                }
            })
            .await
            .expect("ZIP publication marker timed out")
        });

        let expected_published = pause == "published";
        assert_eq!(target.exists(), expected_published);
        if expected_published {
            assert_ne!(fs::read(&target).unwrap(), old);
        } else {
            assert!(!target.exists());
        }
        assert_eq!(
            fs::read(target.with_file_name(format!(".fyler-{id}-0.previous"))).unwrap(),
            old
        );
        let retained = fs::read_dir(temp.path())
            .unwrap()
            .filter_map(Result::ok)
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        assert!(
            retained.iter().any(|name| name.ends_with(".previous")),
            "{retained:?}"
        );
        assert_eq!(
            retained.iter().any(|name| name.ends_with(".partial")),
            !expected_published,
            "{retained:?}"
        );

        let journal = UndoJournal::at_dir(journal_dir.clone());
        let (entry, state) = journal.host_status(&id).unwrap().unwrap();
        assert_eq!(state, "incomplete");
        let descriptions = media_copy::recovery_descriptions(&entry.dir);
        assert!(
            descriptions.iter().any(|line| {
                line.contains("Outcome unknown")
                    && line.contains(".partial")
                    && line.contains(".previous")
            }),
            "{descriptions:?}"
        );

        let (mut retry_child, retry_name) = spawn_compress_host(&journal_dir);
        runtime().unwrap().block_on(async {
            let mut pipe = connect_test_host(&retry_name).await;
            host_pipe::write(&mut pipe, &serde_json::to_vec(&Request::Compress).unwrap())
                .await
                .unwrap();
            let mut frame = serde_json::to_vec(&zip_request(&root, &target)).unwrap();
            frame.push(b'\n');
            pipe.write_all(&frame).await.unwrap();
            let mut incoming = tokio::io::BufReader::new(pipe);
            let line = read_test_line(&mut incoming).await;
            assert!(
                matches!(
                    serde_json::from_str::<Reply<fyler_fsops::compress::ZipProgress>>(&line)
                        .unwrap(),
                    Reply::Rejected(_)
                ),
                "{line}"
            );
        });
        retry_child.kill_and_wait().unwrap();
    }

    #[test]
    fn killed_compress_host_after_retaining_old_target_leaves_recovery_paths() {
        assert_crash_recovery("retained");
    }

    #[test]
    fn zip_rejects_destination_replaced_after_approval_without_modifying_it() {
        let temp = tempfile::tempdir().unwrap();
        let journal_dir = temp.path().join("undo");
        let root = temp.path().join("inputs");
        fs::create_dir(&root).unwrap();
        fs::write(root.join("source.txt"), b"approved ZIP bytes").unwrap();
        let target = temp.path().join("output.zip");
        fs::write(&target, b"approved old file").unwrap();
        let request = zip_request(&root, &target);
        fs::rename(&target, temp.path().join("moved-after-approval")).unwrap();
        let replacement = b"replacement created after approval";
        fs::write(&target, replacement).unwrap();
        let (mut child, name) = spawn_compress_host(&journal_dir);
        let reply = runtime()
            .unwrap()
            .block_on(async { publish_zip(&name, &request, false).await });
        child.kill_and_wait().unwrap();
        assert!(matches!(reply, Reply::Rejected(_)));
        assert_eq!(fs::read(&target).unwrap(), replacement);
        let records = fs::read_dir(&journal_dir)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| entry.file_type().unwrap().is_dir())
            .count();
        assert_eq!(records, 0);
    }

    #[test]
    fn killed_compress_host_after_publication_leaves_recovery_paths() {
        assert_crash_recovery("published");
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
