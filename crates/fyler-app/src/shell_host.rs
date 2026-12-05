//! Runs modal Windows Shell dialogs outside the application process.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, ensure};

pub(crate) const ARGUMENT: &str = "--internal-shell-dialog";

#[derive(Clone, Copy)]
pub(super) enum Dialog {
    OpenWith,
    Properties,
}

impl Dialog {
    fn argument(self) -> &'static str {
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

pub(crate) fn run() -> anyhow::Result<()> {
    let mut args = std::env::args_os().skip(2);
    let dialog = match args.next().as_deref().and_then(OsStr::to_str) {
        Some("open-with") => Dialog::OpenWith,
        Some("properties") => Dialog::Properties,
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
