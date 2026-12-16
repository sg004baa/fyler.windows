//! Single ordinary desktop per user and interactive logon. Reuse the Host's
//! authenticated Windows transport, **not** its mutation protocol. The only
//! input is a list of absolute paths; an empty list requests activation.
use crate::{AppEvent, queue_stats::CountingSender, resident};
use anyhow::{Context, Result, ensure};
use fyler_fsops::host_pipe::{self, Identity};
use std::{
    ffi::OsString,
    hash::{DefaultHasher, Hash, Hasher},
    path::{Component, Path, Prefix},
    sync::Arc,
    time::Duration,
};
use tokio::sync::OwnedSemaphorePermit;
use tokio::{
    net::windows::named_pipe::NamedPipeServer, runtime::Runtime, sync::Semaphore, time::timeout,
};

const DEADLINE: Duration = Duration::from_secs(4);
const CAP: usize = 8;
const STOP_IDLE: &[u8] = b"stop-dormant-desktop-v1";
pub const SHELL_OPEN: &str = "--internal-shell-open";
pub const EXPLORER_REVEAL: &str = "--internal-explorer-reveal";
pub const START_RESIDENT: &str = "--start-resident";
pub const EXIT_RESIDENT: &str = "--exit-resident";

pub struct Incoming {
    pub request: Result<crate::launch::Request, String>,
    foreground_monitor: Option<u64>,
    permit: OwnedSemaphorePermit,
}

pub struct Broker {
    _runtime: Runtime,
    inbox: resident::Inbox<Incoming>,
    permits: Arc<Semaphore>,
}

impl Broker {
    pub fn attach(&self, events: CountingSender<AppEvent>) -> Result<resident::Desktop<Incoming>> {
        self.inbox.attach(move |incoming| {
            let event = AppEvent::ExternalLaunch {
                request: incoming.request,
                foreground_monitor: incoming.foreground_monitor,
                permit: incoming.permit,
            };
            events.send(event).map_err(|error| {
                let AppEvent::ExternalLaunch {
                    request,
                    foreground_monitor,
                    permit,
                } = error.0
                else {
                    unreachable!("this delivery sends only external launch requests")
                };
                Incoming {
                    request,
                    foreground_monitor,
                    permit,
                }
            })
        })
    }

    pub fn next(&self, win_e: bool) -> Result<Option<Incoming>> {
        let _temporary_hotkey = if win_e {
            let inbox = self.inbox.clone();
            let permits = self.permits.clone();
            fyler_fsops::win_e::RunningWinE::start(move || {
                let Ok(permit) = permits.clone().try_acquire_owned() else {
                    return false;
                };
                inbox.try_accept_idle(Incoming {
                    request: Ok(crate::launch::Request {
                        locations: Vec::new(),
                        warnings: Vec::new(),
                    }),
                    foreground_monitor: None,
                    permit,
                })
            })
            .ok()
        } else {
            None
        };
        self.inbox.next()
    }
}

pub enum Instance {
    Forwarded,
    Owner(Broker),
}

fn encode(paths: impl Iterator<Item = OsString>) -> Result<Vec<u8>> {
    let mut values = Vec::new();
    for path in paths {
        ensure!(!path.is_empty(), "Empty launch path");
        let absolute = std::path::absolute(path)?;
        values.push(
            absolute
                .to_str()
                .context("Path cannot be forwarded losslessly")?
                .to_string(),
        );
    }
    let message = serde_json::to_vec(&values)?;
    check(&message)?;
    Ok(message)
}

fn check(bytes: &[u8]) -> Result<Vec<OsString>> {
    ensure!(bytes.len() <= 65536, "Launch request too large");
    let paths: Vec<String> = serde_json::from_slice(bytes)?;
    ensure!(paths.len() <= 256, "Too many paths");
    let mut result = Vec::new();
    for value in paths {
        let p = Path::new(&value);
        ensure!(
            p.is_absolute() && !value.chars().any(char::is_control),
            "Expected an absolute path"
        );
        ensure!(
            matches!(p.components().next(),Some(Component::Prefix(prefix)) if matches!(prefix.kind(),Prefix::Disk(_)|Prefix::UNC(_,_)|Prefix::VerbatimDisk(_)|Prefix::VerbatimUNC(_,_))),
            "Unsupported Windows namespace"
        );
        ensure!(
            !p.components()
                .any(|c| matches!(c, Component::ParentDir | Component::CurDir)
                    || matches!(c,Component::Normal(s) if s.to_string_lossy().contains(':'))),
            "Expected a file or directory, not a stream"
        );
        result.push(value.into());
    }
    Ok(result)
}

async fn forward(name: &str, bytes: &[u8], before_write: impl FnOnce()) -> Result<()> {
    let mut client = host_pipe::client(name).await?;
    // Even a partial first write makes delivery ambiguous.
    before_write();
    host_pipe::write(&mut client, bytes).await?;
    // No retry after sending: a dropped reply cannot authorize a second
    // process, an automatic replay or opening an unrelated Explorer folder.
    ensure!(
        host_pipe::read(&mut client).await? == b"queued",
        "Launch request refused"
    );
    Ok(())
}

fn endpoint(identity: &Identity) -> Result<String> {
    let mut hash = DefaultHasher::new();
    crate::config::config_dir()?.hash(&mut hash);
    Ok(identity.scoped_pipe_name(&format!("gui-v1-{:016x}", hash.finish())))
}

fn runtime() -> Result<Runtime> {
    Ok(tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()?)
}

pub fn exit_resident() -> Result<()> {
    let name = endpoint(&Identity::process()?)?;
    runtime()?.block_on(async {
        timeout(DEADLINE, forward(&name, STOP_IDLE, || {}))
            .await
            .context("No dormant desktop accepted the exit request")?
    })
}

pub fn start(paths: &[OsString], resident_only: bool, from_shell: bool) -> Result<Instance> {
    let identity = Identity::process()?;
    let name = endpoint(&identity)?;
    let runtime = runtime()?;
    let inbox = resident::Inbox::new(CAP);
    let permits = Arc::new(Semaphore::new(CAP));
    let listener = {
        let _entered = runtime.enter();
        host_pipe::server(&name, &identity, true)
    };
    match listener {
        Ok(listener) => {
            runtime.spawn(serve(
                listener,
                name,
                identity,
                inbox.clone(),
                permits.clone(),
            ));
            Ok(Instance::Owner(Broker {
                _runtime: runtime,
                inbox,
                permits,
            }))
        }
        Err(error) => {
            if resident_only {
                // Autostart should neither foreground an existing instance nor spawn
                // a second owner when ownership is uncertain.
                return Ok(Instance::Forwarded);
            }
            let bytes = encode(paths.iter().cloned())?;
            let phase = std::cell::Cell::new(crate::launch::Handoff::Unsent);
            let result = runtime
                .block_on(async {
                    timeout(
                        DEADLINE,
                        forward(&name, &bytes, || phase.set(crate::launch::Handoff::Started)),
                    )
                    .await
                    .context("Existing window did not respond; request not retried")?
                })
                .with_context(|| {
                    format!("Could not start or contact the current desktop ({error})")
                });
            if result.is_err() && phase.get().can_reveal(from_shell) {
                reveal_later(paths)?;
            } else {
                result?;
            }
            Ok(Instance::Forwarded)
        }
    }
}

pub fn checked_shell_paths(paths: &[OsString]) -> Result<Vec<OsString>> {
    ensure!(!paths.is_empty(), "No selected file or folder");
    check(&encode(paths.iter().cloned())?)
}

pub fn reveal_later(paths: &[OsString]) -> Result<()> {
    let paths = checked_shell_paths(paths)?;
    std::process::Command::new(std::env::current_exe()?)
        .arg(EXPLORER_REVEAL)
        .args(paths)
        .spawn()?;
    Ok(())
}

pub fn reveal_here(paths: &[OsString]) -> Result<()> {
    let paths = checked_shell_paths(paths)?;
    fyler_fsops::explorer_reveal::selected(
        &paths
            .into_iter()
            .map(std::path::PathBuf::from)
            .collect::<Vec<_>>(),
    )
}

async fn serve(
    mut listener: NamedPipeServer,
    name: String,
    identity: Identity,
    inbox: resident::Inbox<Incoming>,
    permits: Arc<Semaphore>,
) {
    loop {
        if listener.connect().await.is_err() {
            let _ = listener.disconnect();
            tokio::time::sleep(Duration::from_millis(25)).await;
            continue;
        }
        // Maintain an uninterrupted first-instance claim, even under load.
        let Ok(next) = host_pipe::server(&name, &identity, false) else {
            let _ = listener.disconnect();
            continue;
        };
        let mut pipe = std::mem::replace(&mut listener, next);
        let Ok(permit) = permits.clone().try_acquire_owned() else {
            continue;
        };
        let identity = identity.clone();
        let target = inbox.clone();
        let permits = permits.clone();
        tokio::spawn(async move {
            let _ = timeout(DEADLINE, async {
                let bytes = host_pipe::read(&mut pipe).await?;
                identity.check_client(&pipe)?;
                if bytes == STOP_IDLE {
                    // Don't abandon previously admitted work, including an
                    // in-flight filesystem resolution that hasn't queued yet.
                    ensure!(
                        permits.available_permits() == CAP - 1,
                        "The desktop has pending work"
                    );
                    let _shutdown = target
                        .begin_stop_idle()
                        .context("The desktop is active or has queued work")?;
                    // Keep shutdown bounded even if the requester vanished.
                    let result = timeout(
                        Duration::from_millis(250),
                        host_pipe::write(&mut pipe, b"queued"),
                    )
                    .await;
                    return result
                        .context("Could not acknowledge dormant exit")?
                        .map_err(Into::into);
                }
                ensure!(target.accepting(), "The desktop is stopping");
                let paths = check(&bytes)?;
                let foreground_monitor = fyler_fsops::display::foreground_monitor();
                // Resolve relative to the caller, outside GPUI and outside the
                // manager. The permit covers slow media *and* the queued event.
                std::thread::Builder::new()
                    .name("fyler-open-paths".into())
                    .spawn(move || {
                        let request = crate::launch::Request::resolve(
                            paths,
                            crate::session::MAX_SESSION_PANES,
                        )
                        .map_err(|e| format!("{e:#}"));
                        let _ = target.accept(Incoming {
                            request,
                            foreground_monitor,
                            permit,
                        });
                    })?;
                host_pipe::write(&mut pipe, b"queued").await?;
                Ok::<_, anyhow::Error>(())
            })
            .await;
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn activation_and_paths_are_the_entire_protocol() {
        assert!(check(b"[]").unwrap().is_empty());
        for value in [
            "relative",
            "--internal-operation-host",
            r"\\.\pipe\other",
            r"C:\file:stream",
            r"C:\a\..\b",
        ] {
            assert!(check(&serde_json::to_vec(&[value]).unwrap()).is_err());
        }
        let paths = vec![
            OsString::from(r"C:\日本語\file one.txt"),
            OsString::from(r"\\server\share\folder"),
        ];
        assert_eq!(
            check(&encode(paths.clone().into_iter()).unwrap()).unwrap(),
            paths
        );
        assert!(check(&vec![b' '; 65537]).is_err());
        assert!(check(br#"{"action":"open"}"#).is_err());
    }

    #[test]
    fn exclusive_pipe_accepts_one_path_request_without_starting_a_second_manager() -> Result<()> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()?;
        let profile = tempfile::tempdir()?;
        let dir = profile.path().join("test folder");
        std::fs::create_dir(&dir)?;
        let (tx, rx) = std::sync::mpsc::channel();
        let sender = CountingSender::new(tx, Arc::new(crate::queue_stats::QueueGauge::default()));
        let inbox = resident::Inbox::<Incoming>::new(CAP);
        let desktop = inbox.attach(move |request| {
            sender
                .send(AppEvent::ExternalLaunch {
                    request: request.request,
                    foreground_monitor: request.foreground_monitor,
                    permit: request.permit,
                })
                .expect("test desktop receiving");
            Ok(())
        })?;
        runtime.block_on(async {
            let identity = Identity::process()?;
            let name = identity.scoped_pipe_name(&format!("test-open-{}", std::process::id()));
            let first = host_pipe::server(&name, &identity, true)?;
            assert!(host_pipe::server(&name, &identity, true).is_err());
            tokio::spawn(serve(
                first,
                name.clone(),
                identity,
                inbox,
                Arc::new(Semaphore::new(CAP)),
            ));
            let bytes = encode(std::iter::once(dir.as_os_str().to_owned()))?;
            timeout(DEADLINE, forward(&name, &bytes, || {})).await??;
            let AppEvent::ExternalLaunch { request: Ok(r), .. } = rx.recv_timeout(DEADLINE)? else {
                anyhow::bail!("missing request")
            };
            assert_eq!(r.locations[0].root, dir);
            assert!(rx.try_recv().is_err());
            drop(desktop);
            Ok(())
        })
    }
}
