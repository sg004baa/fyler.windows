//! Runs modal Windows Shell dialogs outside the application process.

use std::ffi::{OsStr, OsString};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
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
    pub identity: FileIdentity,
    pub entries: Vec<ShellMenuEntry>,
}

pub(super) fn list_menu(path: &Path) -> anyhow::Result<MenuSnapshot> {
    let bytes = query_shell([OsString::from("list-menu"), path.as_os_str().to_owned()])?;
    Ok(serde_json::from_slice(&bytes)?)
}

pub(super) fn render_icon(key: &fyler_core::shell_menu::ShellIcon) -> anyhow::Result<Vec<u8>> {
    let bytes = query_shell([
        OsString::from("render-icon"),
        serde_json::to_string(key)?.into(),
    ])?;
    ensure!(
        bytes.len() == fyler_core::shell_menu::SHELL_ICON_EDGE.pow(2) * 4,
        "Invalid Windows icon size"
    );
    Ok(bytes)
}

fn query_shell(args: impl IntoIterator<Item = OsString>) -> anyhow::Result<Vec<u8>> {
    let mut child = Command::new(std::env::current_exe()?)
        .arg(ARGUMENT)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .context("Start Windows Shell query process")?;
    let stdout = child.stdout.take().context("Missing Shell menu output")?;
    let reader = match thread::Builder::new()
        .name("fyler-shell-menu-reader".into())
        .spawn(move || {
            let mut bytes = Vec::new();
            stdout
                .take(256 * 1024 + 1)
                .read_to_end(&mut bytes)
                .map(|_| bytes)
        }) {
        Ok(reader) => reader,
        Err(error) => {
            let _ = child.kill();
            let _ = child.wait();
            return Err(error.into());
        }
    };
    let expires = Instant::now() + Duration::from_secs(4);
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if Instant::now() >= expires {
            let _ = child.kill();
            let _ = child.wait();
            anyhow::bail!("Windows Shell did not respond to the menu request");
        }
        thread::sleep(Duration::from_millis(25));
    };
    ensure!(
        status.success(),
        "Windows Shell menu query failed ({status})"
    );
    // The Shell may have spawned another process with the output handle. A
    // completed Host still cannot extend the interactive menu timeout.
    while !reader.is_finished() && Instant::now() < expires {
        thread::sleep(Duration::from_millis(25));
    }
    ensure!(
        reader.is_finished(),
        "Windows Shell menu output did not close"
    );
    let bytes = reader
        .join()
        .map_err(|_| anyhow::anyhow!("Windows Shell menu reader failed"))??;
    ensure!(
        bytes.len() <= 256 * 1024,
        "Windows Shell menu response is too large"
    );
    Ok(bytes)
}

pub(super) fn invoke_menu(
    path: &Path,
    identity: &FileIdentity,
    item: &ShellMenuEntry,
) -> anyhow::Result<()> {
    let status = Command::new(std::env::current_exe()?)
        .args([ARGUMENT, "invoke-menu"])
        .arg(serde_json::to_string(identity)?)
        .arg(&item.verb)
        .arg(&item.label)
        .arg(path)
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

fn menu_path(value: Option<OsString>) -> anyhow::Result<PathBuf> {
    let path = PathBuf::from(value.context("Missing Windows Shell path")?);
    ensure!(path.is_absolute(), "Shell targets must be absolute");
    Ok(path)
}

pub(crate) fn run() -> anyhow::Result<()> {
    let mut args = std::env::args_os().skip(2);
    let dialog = match args.next().as_deref().and_then(OsStr::to_str) {
        Some("open-with") => Dialog::OpenWith,
        Some("properties") => Dialog::Properties,
        Some("render-icon") => {
            use std::io::Write;
            let key = serde_json::from_str(&required_text(args.next())?)?;
            ensure!(args.next().is_none(), "Unexpected Windows icon arguments");
            std::io::stdout()
                .lock()
                .write_all(&fyler_fsops::shell_icon::render(&key)?)?;
            return Ok(());
        }
        Some("list-menu") => {
            let path = menu_path(args.next())?;
            ensure!(
                args.next().is_none(),
                "Unexpected Windows Shell menu arguments"
            );
            let identity = capture_identity(&path)?;
            let entries = fyler_fsops::shell_menu::list(&path)?;
            ensure!(
                capture_identity(&path)? == identity,
                "Shell menu target changed during query"
            );
            serde_json::to_writer(
                std::io::stdout().lock(),
                &MenuSnapshot { identity, entries },
            )?;
            return Ok(());
        }
        Some("invoke-menu") => {
            let identity: FileIdentity = serde_json::from_str(&required_text(args.next())?)?;
            let verb = required_text(args.next())?;
            let label = required_text(args.next())?;
            let path = menu_path(args.next())?;
            ensure!(
                args.next().is_none(),
                "Unexpected Windows Shell menu arguments"
            );
            ensure!(
                capture_identity(&path)? == identity,
                "Shell menu target changed after query"
            );
            return fyler_fsops::shell_menu::invoke(&path, &verb, &label);
        }
        _ => anyhow::bail!("Unknown Windows Shell dialog"),
    };
    let paths = args.map(PathBuf::from).collect::<Vec<_>>();
    ensure!(
        !paths.is_empty() && paths.len() <= dialog.max_targets(),
        "Invalid Shell selection"
    );
    ensure!(
        paths.iter().all(|path| Path::is_absolute(path)),
        "Shell targets must be absolute"
    );
    match dialog {
        Dialog::OpenWith => fyler_fsops::openwith::open_with_system_dialog(&paths[0]),
        Dialog::Properties => fyler_fsops::openwith::show_properties(&paths),
    }
}
