//! Observations for actions delegated to Windows Shell extensions.

use std::fs::{self, OpenOptions};
use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use fyler_core::undo::{FileIdentity, Fingerprint};
use fyler_fsops::identity::{capture_fingerprint, capture_identity};
use serde::Serialize;

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum Observation {
    Changed,
    NoChangeObserved,
    Unknown,
}

#[derive(Serialize)]
struct Record<'a> {
    unix_seconds: u64,
    action: &'a str,
    shell_returned_success: bool,
    targets: &'a [PathBuf],
    observation: Observation,
}

/// Track what fyler can observe independently of the Shell's return status.
/// External applications may continue running after the Shell call returns.
pub(super) fn record(
    action: &str,
    paths: &[PathBuf],
    run: impl FnOnce() -> anyhow::Result<()>,
) -> (anyhow::Result<()>, Option<String>) {
    let before = paths.iter().map(|path| observe(path)).collect::<Vec<_>>();
    let result = run();
    let mut changed = false;
    let mut unknown = result.is_err();
    for (before, path) in before.iter().zip(paths) {
        match (before, observe(path)) {
            (Some(before), Some(after)) => changed |= *before != after,
            _ => unknown = true,
        }
    }
    let observation = if changed {
        Observation::Changed
    } else if unknown {
        Observation::Unknown
    } else {
        Observation::NoChangeObserved
    };
    let record = Record {
        unix_seconds: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs(),
        action,
        shell_returned_success: result.is_ok(),
        targets: paths,
        observation,
    };
    let error = append(&record)
        .err()
        .map(|error| format!("Could not record the Windows Shell action: {error:#}"));
    (result, error)
}

fn observe(path: &Path) -> Option<(FileIdentity, Fingerprint)> {
    let id = capture_identity(path).ok()?;
    let attributes = capture_fingerprint(path).ok()?;
    (capture_identity(path).ok()? == id).then_some((id, attributes))
}

fn append(record: &Record<'_>) -> anyhow::Result<()> {
    let dir = super::config::state_dir()?;
    fs::create_dir_all(&dir)?;
    let mut file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(dir.join("shell-history.jsonl"))?;
    file.try_lock()?;
    let mut line = serde_json::to_vec(record)?;
    line.push(b'\n');
    anyhow::ensure!(
        file.metadata()?.len().saturating_add(line.len() as u64) <= 4 * 1024 * 1024,
        "The Windows Shell history reached its 4 MiB limit"
    );
    file.seek(SeekFrom::End(0))?;
    file.write_all(&line)?;
    file.sync_data()?;
    Ok(())
}
