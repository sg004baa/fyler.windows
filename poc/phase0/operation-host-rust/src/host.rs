use crate::{pipe, shell};
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::time::timeout;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;
const FIXTURE: &[u8] = b"fyler phase0 operation host fixture\n";
const PREFIX: &str = "fyler-phase0-host-";
const LIMIT: Duration = Duration::from_secs(5);

#[derive(Deserialize, Serialize)]
#[serde(tag = "command", rename_all = "snake_case", deny_unknown_fields)]
enum Command {
    Submit {
        id: String,
        operation: Operation,
        approved: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        shell: Option<ShellPlan>,
    },
    Status {
        id: String,
    },
    History,
    Shutdown,
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Operation {
    Copy,
    Move,
}

impl Operation {
    fn name(self) -> &'static str {
        match self {
            Self::Copy => "copy",
            Self::Move => "move",
        }
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ShellPlan {
    owner: usize,
    cancel: bool,
}

struct Host {
    root: PathBuf,
    db: Connection,
    stopping: bool,
    delay: Duration,
    _owner: File,
}

impl Host {
    fn open(root: PathBuf, delay: Duration) -> Result<Self> {
        let owner = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(root.join("owner.lock"))?;
        owner.try_lock()?;

        let db = Connection::open(root.join("journal.sqlite"))?;
        db.execute_batch(
            "PRAGMA synchronous = FULL;
             CREATE TABLE IF NOT EXISTS jobs (
                id TEXT PRIMARY KEY,
                operation TEXT NOT NULL,
                state TEXT NOT NULL,
                evidence TEXT NOT NULL DEFAULT ''
             );",
        )?;
        let mut host = Self {
            root,
            db,
            stopping: false,
            delay,
            _owner: owner,
        };
        host.recover()?;
        Ok(host)
    }

    fn recover(&mut self) -> Result<()> {
        let mut statement = self
            .db
            .prepare("SELECT id FROM jobs WHERE state IN ('accepted', 'started') ORDER BY rowid")?;
        let ids = statement
            .query_map([], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for id in ids {
            validate_id(&id)?;
            let evidence = self.evidence(&id)?;
            self.record(&id, "unresolved", &evidence.to_string())?;
        }
        Ok(())
    }

    fn evidence(&self, id: &str) -> Result<Value> {
        Ok(json!({
            "source": observation(&self.root.join("source.txt"))?,
            "destination": observation(&self.root.join(format!("{id}.txt")))?,
            "staging": observation(&self.root.join(format!("{id}.part")))?,
        }))
    }

    fn record(&self, id: &str, state: &str, evidence: &str) -> Result<()> {
        self.db.execute(
            "UPDATE jobs SET state = ?2, evidence = ?3 WHERE id = ?1",
            params![id, state, evidence],
        )?;
        println!("journal,{id},{state},{evidence}");
        Ok(())
    }

    fn status(&self, id: &str) -> Result<Value> {
        status(&self.db, id)
    }

    fn run(&mut self, command: Command, client_pid: u32) -> Result<Value> {
        match command {
            Command::Status { id } => self.status(&id),
            Command::History => history(&self.db),
            Command::Shutdown => {
                self.stopping = true;
                Ok(json!({"state":"stopping"}))
            }
            Command::Submit {
                id,
                operation,
                approved,
                shell,
            } => self.submit(&id, operation, approved, shell, client_pid),
        }
    }

    fn submit(
        &mut self,
        id: &str,
        operation: Operation,
        approved: bool,
        shell_plan: Option<ShellPlan>,
        client_pid: u32,
    ) -> Result<Value> {
        validate_id(id)?;
        if self.stopping || !approved {
            return Err(io::Error::other("host stopping or plan lacks approval").into());
        }
        let name = match shell_plan.as_ref() {
            Some(plan) => format!(
                "shell_{}{}",
                operation.name(),
                if plan.cancel { "_cancel" } else { "" }
            ),
            None => operation.name().to_owned(),
        };
        let prior = self.status(id)?;
        if prior["state"] != "not_registered" {
            if prior["operation"] != name {
                return Err(
                    io::Error::other("request ID already used for a different plan").into(),
                );
            }
            return Ok(prior);
        }
        let unresolved: bool = self.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM jobs WHERE state IN ('accepted','started','unresolved'))",
            [],
            |row| row.get(0),
        )?;
        if unresolved {
            return Err(io::Error::other("recovery required; mutation is locked").into());
        }
        let evidence = self.evidence(id)?;
        if evidence != json!({"source":"fixture", "destination":"absent", "staging":"absent"}) {
            return Err(
                io::Error::other(format!("fixture precondition changed: {evidence}")).into(),
            );
        }
        if let Some(plan) = &shell_plan {
            shell::check_owner(plan.owner, client_pid)?;
        }
        self.db.execute(
            "INSERT INTO jobs(id, operation, state) VALUES (?1, ?2, 'accepted')",
            params![id, name],
        )?;
        let accepted = Instant::now();
        println!("journal,{id},accepted");
        self.record(id, "started", "")?;

        let result = match shell_plan {
            Some(plan) => shell::transfer(
                &self.root,
                &format!("{id}.txt"),
                matches!(operation, Operation::Move),
                plan.cancel,
                plan.owner,
                client_pid,
            )
            .map_err(Into::into),
            None => self.transfer_fixture(id, operation).map(|()| false),
        };
        let after = self.evidence(id)?;
        let expected_source = if matches!(operation, Operation::Move) {
            "absent"
        } else {
            "fixture"
        };
        match result {
            Ok(false)
                if after
                    == json!({"source":expected_source,"destination":"fixture","staging":"absent"}) =>
            {
                self.record(id, "completed", &after.to_string())?;
            }
            Ok(true) if after == evidence => {
                self.record(id, "cancelled", &after.to_string())?;
            }
            other => {
                self.record(
                    id,
                    "unresolved",
                    &json!({
                        "filesystem": after, "error": other.err().map(|e| e.to_string())
                    })
                    .to_string(),
                )?;
            }
        }
        println!("operation_us,{id},{}", accepted.elapsed().as_micros());
        self.status(id)
    }

    fn transfer_fixture(&self, id: &str, operation: Operation) -> Result<()> {
        let staged_path = self.root.join(format!("{id}.part"));
        let mut staged = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&staged_path)?;
        let mut source = File::open(self.root.join("source.txt"))?;
        io::copy(&mut source, &mut staged)?;
        staged.sync_all()?;
        drop(staged);
        println!("filesystem,{id},staged");
        std::thread::sleep(self.delay);
        // hard_link publishes a new name without replacing any existing destination.
        fs::hard_link(&staged_path, self.root.join(format!("{id}.txt")))?;
        if matches!(operation, Operation::Move) {
            let source = self.root.join("source.txt");
            if observation(&source)? != "fixture" {
                return Err(io::Error::other("source changed before remove").into());
            }
            fs::remove_file(source)?;
        }
        fs::remove_file(staged_path)?;
        Ok(())
    }
}

fn status(db: &Connection, id: &str) -> Result<Value> {
    Ok(db
        .query_row(
            "SELECT id,operation,state,evidence FROM jobs WHERE id=?1",
            [id],
            row,
        )
        .optional()?
        .unwrap_or_else(|| json!({"id":id,"state":"not_registered"})))
}

fn history(db: &Connection) -> Result<Value> {
    let mut statement =
        db.prepare("SELECT id,operation,state,evidence FROM jobs ORDER BY rowid")?;
    let jobs = statement
        .query_map([], row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(json!({"jobs":jobs}))
}

fn row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Value> {
    Ok(json!({
        "id":row.get::<_, String>(0)?,
        "operation":row.get::<_, String>(1)?,
        "state":row.get::<_, String>(2)?,
        "evidence":row.get::<_, String>(3)?,
    }))
}

fn validate_id(id: &str) -> Result<()> {
    if id.is_empty()
        || id.len() > 40
        || !id
            .bytes()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c) || c == b'-')
    {
        return Err(io::Error::other("expected a hexadecimal fixture ID").into());
    }
    Ok(())
}

fn observation(path: &Path) -> io::Result<&'static str> {
    use std::os::windows::fs::MetadataExt;
    match fs::symlink_metadata(path) {
        Ok(metadata)
            if metadata.is_file()
                && metadata.file_attributes() & 0x400 == 0
                && metadata.len() == FIXTURE.len() as u64 =>
        {
            Ok(if fs::read(path)? == FIXTURE {
                "fixture"
            } else {
                "different"
            })
        }
        Ok(_) => Ok("different"),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok("absent"),
        Err(error) => Err(error),
    }
}

fn fixture(id: &str, create: bool) -> Result<PathBuf> {
    validate_id(id)?;
    let root = std::env::temp_dir()
        .canonicalize()?
        .join(format!("{PREFIX}{id}"));
    if create {
        fs::create_dir(&root)?;
        for name in ["marker", "source.txt"] {
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(root.join(name))?;
            file.write_all(FIXTURE)?;
            file.sync_all()?;
        }
    }
    if root.canonicalize()? != root || observation(&root.join("marker"))? != "fixture" {
        return Err(io::Error::other("not a generated fixture").into());
    }
    for name in [
        "owner.lock",
        "journal.sqlite",
        "journal.sqlite-journal",
        "journal.sqlite-wal",
        "journal.sqlite-shm",
    ] {
        use std::os::windows::fs::MetadataExt;
        match fs::symlink_metadata(root.join(name)) {
            Ok(metadata) if !metadata.is_file() || metadata.file_attributes() & 0x400 != 0 => {
                return Err(io::Error::other("redirected fixture control file").into());
            }
            Ok(_) => (),
            Err(e) if e.kind() == io::ErrorKind::NotFound => (),
            Err(e) => return Err(e.into()),
        }
    }
    Ok(root)
}

#[tokio::main(flavor = "multi_thread")]
pub async fn run() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.as_slice() {
        [mode, id, child_mode, argument]
            if mode == "job-child" && matches!(child_mode.as_str(), "client" | "host") =>
        {
            validate_id(id)?;
            crate::job::supervise(child_mode, id, argument)?;
        }
        [mode, id] if mode == "init" => {
            println!("{}", fixture(id, true)?.display());
        }
        [mode, id] if mode == "measure-local" || mode == "measure-pipe" => {
            let start = Instant::now();
            if mode == "measure-local" {
                measure_local(Host::open(fixture(id, false)?, Duration::ZERO)?, start)?;
            } else {
                validate_id(id)?;
                for sample in 1..=20 {
                    let start = Instant::now();
                    let mut client = pipe::client(id).await?;
                    let request = serde_json::to_vec(&sample_request())?;
                    timeout(LIMIT, pipe::write(&mut client, &request)).await??;
                    let reply: Value =
                        serde_json::from_slice(&timeout(LIMIT, pipe::read(&mut client)).await??)?;
                    validate_sample(reply)?;
                    println!("C,{sample},{}", start.elapsed().as_micros());
                }
            }
        }
        [mode, id, fault] if mode == "probe" => {
            use tokio::io::AsyncWriteExt;
            validate_id(id)?;
            let mut client = if fault == "anonymous" {
                pipe::anonymous_client(id).await?
            } else {
                pipe::client(id).await?
            };
            match fault.as_str() {
                "partial" => {
                    client.write_u32_le(100).await?;
                    client.write_all(b"{").await?;
                }
                "oversized" => {
                    client.write_u32_le(65_537).await?;
                    if timeout(LIMIT, pipe::read(&mut client)).await?.is_ok() {
                        return Err(io::Error::other(
                            "oversized frame unexpectedly received a reply",
                        )
                        .into());
                    }
                }
                "anonymous" => {
                    pipe::write(&mut client, &serde_json::to_vec(&sample_request())?).await?;
                    if timeout(LIMIT, pipe::read(&mut client)).await?.is_ok() {
                        return Err(io::Error::other(
                            "anonymous client unexpectedly received a reply",
                        )
                        .into());
                    }
                }
                _ => {
                    return Err(io::Error::other("expected partial, oversized or anonymous").into());
                }
            }
        }
        [mode, id, delay] if mode == "host" => {
            let root = fixture(id, false)?;
            let delay = Duration::from_millis(delay.parse::<u64>()?.min(10_000));
            serve(id, Host::open(root, delay)?).await?;
        }
        [mode, id, encoded]
            if matches!(mode.as_str(), "client" | "shell-client" | "shell-visible") =>
        {
            validate_id(id)?;
            let mut command: Command = serde_json::from_str(encoded)?;
            let owner = if mode == "client" {
                None
            } else {
                let Command::Submit {
                    shell: Some(plan), ..
                } = &mut command
                else {
                    return Err(
                        io::Error::other("Shell client requires a Shell submit plan").into(),
                    );
                };
                let owner = shell::Owner::create(mode == "shell-visible")?;
                plan.owner = owner.hwnd;
                Some(owner)
            };
            let start = Instant::now();
            let mut client = pipe::client(id).await?;
            timeout(
                LIMIT,
                pipe::write(&mut client, &serde_json::to_vec(&command)?),
            )
            .await??;
            let wait = if owner.is_some() {
                Duration::from_secs(60)
            } else {
                LIMIT
            };
            let response = timeout(wait, pipe::read(&mut client)).await??;
            println!("{}", String::from_utf8(response)?);
            eprintln!("round_trip_us,{}", start.elapsed().as_micros());
        }
        _ => {
            return Err(io::Error::other(
                "init ID | host ID stage-delay-ms | client ID JSON | shell-client ID JSON | shell-visible ID JSON | measure-local ID | measure-pipe ID | probe ID FAULT | job-child ID (client | host) ARG",
            )
            .into());
        }
    }
    Ok(())
}

fn sample_request() -> Command {
    Command::Status { id: "00".into() }
}

fn validate_sample(reply: Value) -> Result<()> {
    if reply["state"] != "not_registered" {
        return Err(io::Error::other("unexpected measurement fixture state").into());
    }
    Ok(())
}

fn measure_local(mut host: Host, start: Instant) -> Result<()> {
    use std::sync::mpsc::sync_channel;
    let (send, receive) = sync_channel::<Command>(0);
    let (respond, replies) = sync_channel::<Result<Value>>(0);
    let worker = std::thread::spawn(move || {
        while let Ok(command) = receive.recv() {
            if respond.send(host.run(command, 0)).is_err() {
                break;
            }
        }
    });
    println!("local_ready_us,{}", start.elapsed().as_micros());
    for sample in 1..=20 {
        let start = Instant::now();
        send.send(sample_request())?;
        validate_sample(replies.recv_timeout(LIMIT)??)?;
        println!("A,{sample},{}", start.elapsed().as_micros());
    }
    drop(send);
    worker
        .join()
        .map_err(|_| io::Error::other("local worker panicked"))?;
    Ok(())
}

async fn serve(id: &str, host: Host) -> Result<()> {
    let identity = pipe::Identity::process()?;
    let name = identity.pipe_name(id);
    let journal = Arc::new(host.root.join("journal.sqlite"));
    let state = Arc::new(Mutex::new(host));
    let mut server = pipe::server(&name, &identity, true)?;
    println!("ready,{}", std::process::id());
    let (stop_tx, mut stop_rx) = tokio::sync::watch::channel(false);
    let mut tasks = tokio::task::JoinSet::new();
    loop {
        tokio::select! {
            biased;
            _ = stop_rx.changed() => break,
            joined = tasks.join_next(), if !tasks.is_empty() => {
                if let Some(Err(error)) = joined {
                    return Err(error.into());
                }
                continue;
            }
            result = server.connect(), if tasks.len() < 8 => result?,
        }
        if tasks.len() >= 8 {
            continue;
        }
        let next = pipe::server(&name, &identity, false)?;
        let mut connected = std::mem::replace(&mut server, next);
        let identity = identity.clone();
        let state = Arc::clone(&state);
        let journal = Arc::clone(&journal);
        let stop_tx = stop_tx.clone();
        tasks.spawn(async move {
            let result = async {
                let bytes = timeout(LIMIT, pipe::read(&mut connected)).await??;
                let client_pid = identity.check_client(&connected)?;
                let command = serde_json::from_slice(&bytes)?;
                let (response, stopping) = tokio::task::spawn_blocking(move || -> Result<_> {
                    if matches!(command, Command::Status { .. } | Command::History) {
                        let db = Connection::open_with_flags(
                            journal.as_path(),
                            OpenFlags::SQLITE_OPEN_READ_ONLY,
                        )?;
                        let result = match command {
                            Command::Status { id } => status(&db, &id),
                            Command::History => history(&db),
                            _ => unreachable!(),
                        };
                        return Ok((result?, false));
                    }
                    let mut state = state
                        .lock()
                        .map_err(|_| io::Error::other("host state poisoned"))?;
                    let response = state
                        .run(command, client_pid)
                        .unwrap_or_else(|e| json!({"error":e.to_string()}));
                    Ok((response, state.stopping))
                })
                .await??;
                let write = timeout(
                    LIMIT,
                    pipe::write(&mut connected, &serde_json::to_vec(&response)?),
                )
                .await;
                if stopping {
                    let _ = stop_tx.send(true);
                }
                hresult(write)
            }
            .await;
            if let Err(error) = result {
                eprintln!("connection,{error}");
            }
        });
    }
    drop(server);
    while let Some(joined) = tasks.join_next().await {
        joined?;
    }
    println!("stopped");
    Ok(())
}

fn hresult(write: std::result::Result<io::Result<()>, tokio::time::error::Elapsed>) -> Result<()> {
    write??;
    Ok(())
}
