//! Runs modal Windows Shell dialogs outside the application process.

use std::ffi::{OsStr, OsString};
use std::io::Read;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, ensure};
use fyler_core::shell_menu::ShellMenuEntry;
use fyler_core::undo::FileIdentity;
use fyler_fsops::identity::capture_identity;
use serde::{Deserialize, Serialize};

pub(crate) const ARGUMENT: &str = "--internal-shell-dialog";

#[derive(Clone, Copy)]
pub(super) enum Dialog {
    OpenWith,
    Properties,
}

impl Dialog {
    pub(super) fn argument(self) -> &'static str {
        match self {
            Self::OpenWith => "open-with",
            Self::Properties => "properties",
        }
    }

    pub(super) fn max_targets(self) -> usize {
        match self {
            Self::OpenWith => 1,
            Self::Properties => 128,
        }
    }
}

pub(super) fn show(dialog: Dialog, paths: &[PathBuf]) -> anyhow::Result<()> {
    let status = Command::new(std::env::current_exe()?)
        .arg(ARGUMENT)
        .arg(dialog.argument())
        .args(paths)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .context("Start Windows Shell dialog process")?;
    ensure!(
        status.success(),
        "Windows Shell dialog failed or exited unexpectedly ({status})"
    );
    Ok(())
}

#[derive(Deserialize, Serialize)]
pub(super) struct MenuSnapshot {
    pub identities: Vec<FileIdentity>,
    pub entries: Vec<ShellMenuEntry>,
}

pub(super) fn list_menu(paths: &[PathBuf], background: bool) -> anyhow::Result<MenuSnapshot> {
    let mode = if background { "background" } else { "items" };
    let bytes = query_shell(
        [OsString::from("list-menu"), OsString::from(mode)]
            .into_iter()
            .chain(paths.iter().map(|path| path.as_os_str().to_owned())),
        "menu",
        256 * 1024,
        Duration::from_secs(4),
    )?;
    Ok(serde_json::from_slice(&bytes)?)
}

#[cfg(all(windows, target_env = "msvc"))]
pub(super) fn list_recycle_bin(
    drive: Option<char>,
    cancel: &std::sync::atomic::AtomicBool,
) -> anyhow::Result<Vec<fyler_fsops::recycle::RecycleEntry>> {
    let args = [OsString::from("list-recycle-bin")]
        .into_iter()
        .chain(drive.map(|drive| OsString::from(drive.to_string())));
    let bytes = query_cancellable(
        args,
        "recycle-bin",
        16 * 1024 * 1024,
        Duration::from_secs(30),
        Some(cancel),
    )?;
    Ok(serde_json::from_slice(&bytes)?)
}

pub(super) fn render_icon(
    key: &fyler_core::shell_menu::ShellIcon,
    path: Option<&std::path::Path>,
) -> anyhow::Result<Vec<u8>> {
    let args = [
        OsString::from("render-icon"),
        serde_json::to_string(key)?.into(),
    ];
    let bytes = query_shell(
        args.into_iter()
            .chain(path.map(|path| path.as_os_str().to_owned())),
        "icon",
        256 * 1024,
        Duration::from_secs(4),
    )?;
    ensure!(
        bytes.len() == fyler_core::shell_menu::SHELL_ICON_EDGE.pow(2) * 4,
        "Invalid Windows icon size"
    );
    Ok(bytes)
}

// An idle preview process has not seen a path or decoder input. It
// reads exactly one bounded request, renders it, then exits. This removes
// CreateProcess/DLL startup from normal Space/j/k without reusing a process
// after running untrusted codecs. EOF or parent shutdown closes an idle host.
const PREVIEW_REQUEST_LIMIT: usize = 512 * 1024;

#[derive(Serialize, Deserialize)]
struct WarmPreviewRequest {
    path: PathBuf,
    root: PathBuf,
    identity: FileIdentity,
    page: u32,
    rotation: u8,
    previous: Option<fyler_fsops::preview::Stamp>,
}

#[cfg(all(windows, target_env = "msvc"))]
mod warm_preview {
    use super::*;
    use std::sync::Mutex;

    struct State {
        enabled: bool,
        starting: bool,
        idle: Option<Child>,
    }
    static STATE: Mutex<State> = Mutex::new(State {
        enabled: false,
        starting: false,
        idle: None,
    });

    pub(super) struct Guard;
    pub(super) fn start() -> Guard {
        if let Ok(mut state) = STATE.lock() {
            state.enabled = true;
        }
        warm();
        Guard
    }
    impl Drop for Guard {
        fn drop(&mut self) {
            let child = if let Ok(mut state) = STATE.lock() {
                state.enabled = false;
                state.idle.take()
            } else {
                None
            };
            if let Some(mut child) = child {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }

    pub(super) fn warm() {
        let Ok(mut state) = STATE.lock() else { return };
        if !state.enabled || state.starting || state.idle.is_some() {
            return;
        }
        state.starting = true;
        drop(state);
        if thread::Builder::new()
            .name("fyler-preview-warm".into())
            .spawn(|| {
                let child = std::env::current_exe().ok().and_then(|exe| {
                    Command::new(exe)
                        .args([ARGUMENT, "preview-ready"])
                        .stdin(Stdio::piped())
                        .stdout(Stdio::piped())
                        .stderr(Stdio::null())
                        .spawn()
                        .ok()
                });
                let mut child = child;
                if let Ok(mut state) = STATE.lock() {
                    state.starting = false;
                    if state.enabled && state.idle.is_none() {
                        state.idle = child.take();
                    }
                }
                // A process may have started while the main window was closing.
                if let Some(mut child) = child {
                    let _ = child.kill();
                    let _ = child.wait();
                }
            })
            .is_err()
        {
            if let Ok(mut state) = STATE.lock() {
                state.starting = false;
            }
        }
    }

    pub(super) fn take() -> Option<Child> {
        let mut child = STATE.lock().ok()?.idle.take()?;
        match child.try_wait() {
            Ok(None) => Some(child),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                None
            }
        }
    }
}

#[cfg(all(windows, target_env = "msvc"))]
pub(super) fn start_preview_warm() -> impl Drop {
    warm_preview::start()
}

#[cfg(all(windows, target_env = "msvc"))]
pub(super) fn preview(
    source: fyler_gui::app::PreviewAddress,
    page: u32,
    rotation: u8,
    previous: Option<fyler_fsops::preview::Stamp>,
    cancel: &std::sync::atomic::AtomicBool,
) -> anyhow::Result<fyler_fsops::preview::Update> {
    use fyler_fsops::preview::{MAX_RESPONSE, Stamp, Update};
    let request = WarmPreviewRequest {
        path: source.path,
        root: source.root,
        identity: source.identity,
        page,
        rotation,
        previous,
    };
    ensure!(
        !cancel.load(std::sync::atomic::Ordering::Acquire),
        "Superseded preview"
    );
    // Native path names that cannot be serialized as Unicode use the
    // original argv route, preserving their exact OS representation.
    let ready = serde_json::to_vec(&request)
        .ok()
        .filter(|payload| payload.len() <= PREVIEW_REQUEST_LIMIT)
        .and_then(|payload| warm_preview::take().map(|child| (child, payload)));
    // Start the next isolated (unbound) worker in parallel with this read.
    warm_preview::warm();
    let mut bytes = if let Some((child, payload)) = ready {
        collect_query(
            child,
            "preview",
            MAX_RESPONSE + 256,
            Duration::from_secs(4),
            Some(cancel),
            Some(payload),
        )?
    } else {
        query_cancellable(
            [
                "preview-rooted-update".into(),
                page.to_string().into(),
                rotation.to_string().into(),
                request.path.into_os_string(),
                request.root.into_os_string(),
                serde_json::to_string(&request.identity)?.into(),
                serde_json::to_string(&previous)?.into(),
            ],
            "preview",
            MAX_RESPONSE + 256,
            Duration::from_secs(4),
            Some(cancel),
        )?
    };
    let split = bytes
        .iter()
        .take(256)
        .position(|b| *b == b'\n')
        .context("Missing preview stamp")?;
    let stamp: Stamp = serde_json::from_slice(&bytes[..split])?;
    bytes.drain(..=split);
    let document = if bytes.is_empty() {
        ensure!(previous == Some(stamp), "Unsolicited unchanged preview");
        None
    } else {
        Some(decode_preview_document(bytes)?)
    };
    Ok(Update { stamp, document })
}

#[cfg(all(windows, target_env = "msvc"))]
pub(super) fn preview_indexed(
    source: &fyler_fsops::preview::IndexedSource,
    page: u32,
    cancel: &std::sync::atomic::AtomicBool,
) -> anyhow::Result<fyler_fsops::preview::Document> {
    let payload = serde_json::to_string(source)?;
    ensure!(
        payload.encode_utf16().count() <= 8192,
        "Indexed preview ticket too long"
    );
    decode_preview("preview-indexed", payload.into(), page, 0, cancel, [])
}

#[cfg(all(windows, target_env = "msvc"))]
pub(super) fn preview_recycle(
    target: &fyler_fsops::recycle::purge::PurgeTarget,
    cancel: &std::sync::atomic::AtomicBool,
) -> anyhow::Result<fyler_fsops::preview::Document> {
    let payload = serde_json::to_string(target)?;
    ensure!(
        payload.encode_utf16().count() <= 8192,
        "Recycle Bin identity is too large to preview"
    );
    decode_preview("preview-recycle", payload.into(), 0, 0, cancel, [])
}

#[cfg(all(windows, target_env = "msvc"))]
fn decode_preview(
    kind: &'static str,
    target: OsString,
    page: u32,
    rotation: u8,
    cancel: &std::sync::atomic::AtomicBool,
    extra: impl IntoIterator<Item = OsString>,
) -> anyhow::Result<fyler_fsops::preview::Document> {
    use fyler_fsops::preview::MAX_RESPONSE;
    let args = [
        kind.into(),
        page.to_string().into(),
        rotation.to_string().into(),
        target,
    ];
    let bytes = query_cancellable(
        args.into_iter().chain(extra),
        "preview",
        MAX_RESPONSE,
        Duration::from_secs(4),
        Some(cancel),
    )?;
    decode_preview_document(bytes)
}

#[cfg(all(windows, target_env = "msvc"))]
fn decode_preview_document(mut bytes: Vec<u8>) -> anyhow::Result<fyler_fsops::preview::Document> {
    use fyler_fsops::preview::Document;
    let split = bytes
        .iter()
        .take(256)
        .position(|b| *b == b'\n')
        .context("No preview header")?;
    let header = serde_json::from_slice(&bytes[..split])?;
    // Keep the response buffer instead of cloning every decoded pixel.
    bytes.drain(..=split);
    let doc = Document {
        header,
        data: bytes,
    };
    doc.validate()?;
    Ok(doc)
}

fn query_shell(
    args: impl IntoIterator<Item = OsString>,
    kind: &str,
    response_limit: usize,
    timeout: Duration,
) -> anyhow::Result<Vec<u8>> {
    query_cancellable(args, kind, response_limit, timeout, None)
}

fn query_cancellable(
    args: impl IntoIterator<Item = OsString>,
    kind: &str,
    response_limit: usize,
    timeout: Duration,
    cancel: Option<&std::sync::atomic::AtomicBool>,
) -> anyhow::Result<Vec<u8>> {
    let cancelled = || cancel.is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Acquire));
    ensure!(!cancelled(), "Superseded query");
    let child = Command::new(std::env::current_exe()?)
        .arg(ARGUMENT)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .with_context(|| format!("Start Windows Shell {kind} query process"))?;
    collect_query(child, kind, response_limit, timeout, cancel, None)
}

fn collect_query(
    child: Child,
    kind: &str,
    response_limit: usize,
    timeout: Duration,
    cancel: Option<&std::sync::atomic::AtomicBool>,
    request: Option<Vec<u8>>,
) -> anyhow::Result<Vec<u8>> {
    use std::io::Write;
    // Every error/timeout/cancellation path must reap the dispatched
    // process. An idle prewarmed host is never included in this guard.
    struct Running(Child, bool);
    impl Drop for Running {
        fn drop(&mut self) {
            if !self.1 {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
    }
    let cancelled = || cancel.is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Acquire));
    let mut running = Running(child, false);
    let child = &mut running.0;
    ensure!(!cancelled(), "Superseded query");
    let expires = Instant::now() + timeout;
    let writer = if let Some(request) = request {
        let mut input = child.stdin.take().context("Missing preview request pipe")?;
        // A slow or stalled process must not block cancellation while writing
        // a long bounded path request into its pipe.
        Some(
            thread::Builder::new()
                .name("fyler-preview-writer".into())
                .spawn(move || input.write_all(&request))?,
        )
    } else {
        None
    };
    let stdout = child.stdout.take().context("Missing Shell query output")?;
    let reader_limit = response_limit.saturating_add(1);
    let (output_tx, output_rx) = std::sync::mpsc::sync_channel(1);
    thread::Builder::new()
        .name(format!("fyler-shell-{kind}-reader"))
        .spawn(move || {
            let mut bytes = Vec::new();
            let output = stdout
                .take(reader_limit as u64)
                .read_to_end(&mut bytes)
                .map(|_| bytes);
            let _ = output_tx.send(output);
        })?;
    // Wake immediately on the bounded stdout reader's completion rather
    // than adding a polling interval to every fast text/image request.
    // Still require process exit; EOF alone is not a trust signal.
    let poll = Duration::from_millis(if kind == "preview" { 5 } else { 25 });
    let mut output = None;
    let mut output_at = None;
    let receive = |output: &mut Option<Vec<u8>>| -> anyhow::Result<()> {
        use std::sync::mpsc::RecvTimeoutError;
        match output_rx.recv_timeout(poll.min(expires.saturating_duration_since(Instant::now()))) {
            Ok(bytes) => {
                let bytes = bytes?;
                ensure!(
                    bytes.len() <= response_limit,
                    "Windows Shell {kind} response is too large"
                );
                *output = Some(bytes);
            }
            Err(RecvTimeoutError::Timeout) => (),
            Err(RecvTimeoutError::Disconnected) => {
                anyhow::bail!("Windows Shell {kind} reader failed")
            }
        }
        Ok(())
    };
    let status = loop {
        if cancelled() || Instant::now() >= expires {
            anyhow::bail!("Windows Shell did not respond to the {kind} request");
        }
        if let Some(status) = child.try_wait()? {
            running.1 = true;
            break status;
        }
        if output.is_none() {
            receive(&mut output)?;
            if output.is_some() {
                output_at = Some(Instant::now());
            }
        } else if output_at.is_some_and(|at| at.elapsed() < Duration::from_millis(1)) {
            // The pipe may close just before the process handle signals.
            // Bound the yield window; a misbehaving child still times out.
            thread::yield_now();
        } else {
            thread::sleep(poll);
        }
    };
    ensure!(
        status.success(),
        "Windows Shell {kind} query failed ({status})"
    );
    while output.is_none() {
        ensure!(
            !cancelled() && Instant::now() < expires,
            "Windows Shell {kind} output did not close"
        );
        receive(&mut output)?;
    }
    if let Some(writer) = writer {
        while !writer.is_finished() {
            ensure!(
                !cancelled() && Instant::now() < expires,
                "Preview request did not close"
            );
            thread::sleep(poll);
        }
        writer
            .join()
            .map_err(|_| anyhow::anyhow!("Preview request writer failed"))??;
    }
    ensure!(!cancelled(), "Superseded query");
    let bytes = output.context("Missing Shell query output")?;
    Ok(bytes)
}

pub(super) fn invoke_menu(
    paths: &[PathBuf],
    background: bool,
    identities: &[FileIdentity],
    item: &ShellMenuEntry,
) -> anyhow::Result<()> {
    let mode = if background { "background" } else { "items" };
    let status = Command::new(std::env::current_exe()?)
        .args([ARGUMENT, "invoke-menu", mode])
        .arg(serde_json::to_string(identities)?)
        .arg(&item.verb)
        .arg(&item.label)
        .args(paths)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .context("Start Windows Shell action process")?;
    ensure!(
        status.success(),
        "Windows Shell action failed or closed unexpectedly ({status})"
    );
    Ok(())
}

fn required_text(value: Option<OsString>) -> anyhow::Result<String> {
    value
        .and_then(|value| value.into_string().ok())
        .context("Missing Windows Shell menu argument")
}

fn background_mode(value: Option<OsString>) -> anyhow::Result<bool> {
    match value.as_deref().and_then(OsStr::to_str) {
        Some("background") => Ok(true),
        Some("items") => Ok(false),
        _ => anyhow::bail!("Missing Windows Shell selection mode"),
    }
}

fn menu_paths(args: impl Iterator<Item = OsString>) -> anyhow::Result<Vec<PathBuf>> {
    let paths = args.map(PathBuf::from).collect::<Vec<_>>();
    ensure!(
        !paths.is_empty()
            && paths.len() <= Dialog::Properties.max_targets()
            && paths.iter().all(|path| path.is_absolute()),
        "Invalid Windows Shell selection"
    );
    Ok(paths)
}

fn identities(paths: &[PathBuf]) -> anyhow::Result<Vec<FileIdentity>> {
    paths.iter().map(|path| capture_identity(path)).collect()
}

fn write_preview(doc: &fyler_fsops::preview::Document) -> anyhow::Result<()> {
    use std::io::Write;
    let mut out = std::io::stdout().lock();
    serde_json::to_writer(&mut out, &doc.header)?;
    out.write_all(b"\n")?;
    out.write_all(&doc.data)?;
    Ok(())
}

fn write_preview_update(update: fyler_fsops::preview::Update) -> anyhow::Result<()> {
    use std::io::Write;
    let mut out = std::io::stdout().lock();
    serde_json::to_writer(&mut out, &update.stamp)?;
    out.write_all(b"\n")?;
    if let Some(doc) = update.document {
        serde_json::to_writer(&mut out, &doc.header)?;
        out.write_all(b"\n")?;
        out.write_all(&doc.data)?;
    }
    Ok(())
}

pub(crate) fn run() -> anyhow::Result<()> {
    let mut args = std::env::args_os().skip(2);
    let dialog = match args.next().as_deref().and_then(OsStr::to_str) {
        Some("open-with") => Dialog::OpenWith,
        Some("properties") => Dialog::Properties,
        Some("preview") => {
            let page = required_text(args.next())?.parse()?;
            let rotation = required_text(args.next())?.parse()?;
            let path = PathBuf::from(args.next().context("Missing preview target")?);
            ensure!(args.next().is_none(), "Unexpected preview arguments");
            return write_preview(&fyler_fsops::preview::read(&path, page, rotation)?);
        }
        Some("preview-rooted") => {
            let page = required_text(args.next())?.parse()?;
            let rotation = required_text(args.next())?.parse()?;
            let path = PathBuf::from(args.next().context("Missing preview target")?);
            let root = PathBuf::from(args.next().context("Missing preview root")?);
            let identity = serde_json::from_str(&required_text(args.next())?)?;
            ensure!(args.next().is_none(), "Unexpected preview binding");
            return write_preview(&fyler_fsops::preview::read_in_root(
                &root, &identity, &path, page, rotation,
            )?);
        }
        Some("preview-ready") => {
            ensure!(args.next().is_none(), "Unexpected warm preview arguments");
            let mut bytes = Vec::new();
            std::io::stdin()
                .lock()
                .take((PREVIEW_REQUEST_LIMIT + 1) as u64)
                .read_to_end(&mut bytes)?;
            ensure!(
                !bytes.is_empty() && bytes.len() <= PREVIEW_REQUEST_LIMIT,
                "Invalid preview request length"
            );
            let request: WarmPreviewRequest = serde_json::from_slice(&bytes)?;
            return write_preview_update(fyler_fsops::preview::read_in_root_update(
                &request.root,
                &request.identity,
                &request.path,
                request.page,
                request.rotation,
                request.previous,
            )?);
        }
        Some("preview-rooted-update") => {
            let page = required_text(args.next())?.parse()?;
            let rotation = required_text(args.next())?.parse()?;
            let path = PathBuf::from(args.next().context("Missing preview target")?);
            let root = PathBuf::from(args.next().context("Missing preview root")?);
            let identity = serde_json::from_str(&required_text(args.next())?)?;
            let previous = serde_json::from_str(&required_text(args.next())?)?;
            ensure!(args.next().is_none(), "Unexpected preview binding");
            let update = fyler_fsops::preview::read_in_root_update(
                &root, &identity, &path, page, rotation, previous,
            )?;
            return write_preview_update(update);
        }
        #[cfg(windows)]
        Some("preview-indexed") => {
            let page = required_text(args.next())?.parse()?;
            let rotation = required_text(args.next())?.parse()?;
            let payload = required_text(args.next())?;
            ensure!(
                payload.encode_utf16().count() <= 8192 && args.next().is_none(),
                "Unexpected indexed preview arguments"
            );
            let checked = serde_json::from_str(&payload)?;
            return write_preview(&fyler_fsops::preview::read_indexed(
                &checked, page, rotation,
            )?);
        }
        #[cfg(windows)]
        Some("preview-recycle") => {
            let page = required_text(args.next())?.parse()?;
            let rotation = required_text(args.next())?.parse()?;
            let payload = required_text(args.next())?;
            ensure!(
                payload.encode_utf16().count() <= 8192 && args.next().is_none(),
                "Unexpected Recycle Bin preview arguments"
            );
            let target = serde_json::from_str(&payload)?;
            return write_preview(&fyler_fsops::recycle::purge::preview_approved(
                &target, page, rotation,
            )?);
        }
        Some("render-icon") => {
            use std::io::Write;
            let key = serde_json::from_str(&required_text(args.next())?)?;
            let path = args.next().map(PathBuf::from);
            ensure!(args.next().is_none(), "Unexpected Windows icon arguments");
            std::io::stdout()
                .lock()
                .write_all(&fyler_fsops::shell_icon::render(&key, path.as_deref())?)?;
            return Ok(());
        }
        Some("list-menu") => {
            let background = background_mode(args.next())?;
            let paths = menu_paths(args)?;
            let before = identities(&paths)?;
            let entries = fyler_fsops::shell_menu::list(&paths, background)?;
            ensure!(
                identities(&paths)? == before,
                "Shell menu targets changed during query"
            );
            serde_json::to_writer(
                std::io::stdout().lock(),
                &MenuSnapshot {
                    identities: before,
                    entries,
                },
            )?;
            return Ok(());
        }
        Some("list-recycle-bin") => {
            let drive = match args.next() {
                None => None,
                Some(value) => {
                    let text = value
                        .to_str()
                        .context("Recycle-bin drive must be an uppercase ASCII letter")?;
                    ensure!(
                        text.len() == 1 && text.as_bytes()[0].is_ascii_uppercase(),
                        "Recycle-bin drive must be an uppercase ASCII letter"
                    );
                    Some(text.as_bytes()[0] as char)
                }
            };
            ensure!(args.next().is_none(), "Unexpected recycle-bin arguments");
            let entries = fyler_fsops::recycle::list_recycle_bin(drive)?;
            serde_json::to_writer(std::io::stdout().lock(), &entries)?;
            return Ok(());
        }
        Some("invoke-menu") => {
            let background = background_mode(args.next())?;
            let before: Vec<FileIdentity> = serde_json::from_str(&required_text(args.next())?)?;
            let verb = required_text(args.next())?;
            let label = required_text(args.next())?;
            let paths = menu_paths(args)?;
            ensure!(
                identities(&paths)? == before,
                "Shell menu targets changed after query"
            );
            return fyler_fsops::shell_menu::invoke(&paths, background, &verb, &label);
        }
        _ => anyhow::bail!("Unknown Windows Shell dialog"),
    };
    let paths = args.map(PathBuf::from).collect::<Vec<_>>();
    ensure!(
        !paths.is_empty() && paths.len() <= dialog.max_targets(),
        "Invalid Shell selection"
    );
    ensure!(
        paths.iter().all(|path| path.is_absolute()),
        "Shell targets must be absolute"
    );
    match dialog {
        Dialog::OpenWith => fyler_fsops::openwith::open_with_system_dialog(&paths[0]),
        Dialog::Properties => fyler_fsops::openwith::show_properties(&paths),
    }
}
