//! Single ordinary desktop per user and interactive logon. Reuse the Host's
//! authenticated Windows transport, **not** its mutation protocol. The only
//! input is a list of absolute paths; an empty list requests activation.
use crate::{AppEvent, queue_stats::CountingSender};
use anyhow::{Context, Result, ensure};
use fyler_fsops::host_pipe::{self, Identity};
use std::{
    ffi::OsString,
    hash::{DefaultHasher, Hash, Hasher},
    path::{Component, Path, Prefix},
    sync::Arc,
    time::Duration,
};
use tokio::{
    net::windows::named_pipe::NamedPipeServer, runtime::Runtime, sync::Semaphore, time::timeout,
};

const DEADLINE: Duration = Duration::from_secs(4);
const CAP: usize = 8;

pub enum Instance {
    Forwarded,
    Owner(Runtime),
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

async fn forward(name: &str, bytes: &[u8]) -> Result<()> {
    let mut client = host_pipe::client(name).await?;
    host_pipe::write(&mut client, bytes).await?;
    // No retry after sending: a dropped reply cannot authorize a second
    // process, an automatic replay or opening an unrelated Explorer folder.
    ensure!(
        host_pipe::read(&mut client).await? == b"queued",
        "Launch request refused"
    );
    Ok(())
}

pub fn start(events: CountingSender<AppEvent>) -> Result<Instance> {
    let identity = Identity::process()?;
    let mut hash = DefaultHasher::new();
    crate::config::config_dir()?.hash(&mut hash);
    let name = identity.scoped_pipe_name(&format!("gui-v1-{:016x}", hash.finish()));
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()?;
    let listener = {
        let _entered = runtime.enter();
        host_pipe::server(&name, &identity, true)
    };
    match listener {
        Ok(listener) => {
            runtime.spawn(serve(listener, name, identity, events));
            Ok(Instance::Owner(runtime))
        }
        Err(error) => {
            let bytes = encode(std::env::args_os().skip(1))?;
            runtime
                .block_on(async {
                    timeout(DEADLINE, forward(&name, &bytes))
                        .await
                        .context("Existing window did not respond; request not retried")?
                })
                .with_context(|| {
                    format!("Could not start or contact the current desktop ({error})")
                })?;
            Ok(Instance::Forwarded)
        }
    }
}

async fn serve(
    mut listener: NamedPipeServer,
    name: String,
    identity: Identity,
    events: CountingSender<AppEvent>,
) {
    let permits = Arc::new(Semaphore::new(CAP));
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
        let target = events.clone();
        tokio::spawn(async move {
            let _ = timeout(DEADLINE, async {
                let bytes = host_pipe::read(&mut pipe).await?;
                identity.check_client(&pipe)?;
                let paths = check(&bytes)?;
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
                        let _ = target.send(AppEvent::ExternalLaunch { request, permit });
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
        runtime.block_on(async {
            let identity = Identity::process()?;
            let name = identity.scoped_pipe_name(&format!("test-open-{}", std::process::id()));
            let first = host_pipe::server(&name, &identity, true)?;
            assert!(host_pipe::server(&name, &identity, true).is_err());
            tokio::spawn(serve(first, name.clone(), identity, sender));
            let bytes = encode(std::iter::once(dir.as_os_str().to_owned()))?;
            timeout(DEADLINE, forward(&name, &bytes)).await??;
            let AppEvent::ExternalLaunch { request: Ok(r), .. } = rx.recv_timeout(DEADLINE)? else {
                anyhow::bail!("missing request")
            };
            assert_eq!(r.locations[0].root, dir);
            assert!(rx.try_recv().is_err());
            Ok(())
        })
    }
}
