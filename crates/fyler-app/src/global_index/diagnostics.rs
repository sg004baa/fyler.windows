//! Local, debug-build-only diagnostics. Never log candidate names, queries, or
//! notification paths. Failure to create/write a log does not affect indexing.
use std::{
    fmt,
    fs::{File, OpenOptions},
    io::Write,
    path::Path,
    time::{Instant, SystemTime, UNIX_EPOCH},
};

pub(super) struct IndexDiagnostics {
    file: Option<File>,
    started: Instant,
}

impl IndexDiagnostics {
    pub(super) fn open(cache: &Path) -> Self {
        Self::open_enabled(cache, cfg!(debug_assertions))
    }

    fn open_enabled(cache: &Path, enabled: bool) -> Self {
        let file = enabled
            .then(|| {
                let millis = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .ok()?
                    .as_millis();
                let name = format!(
                    "filename-index-diagnostics-{}-{millis}.log",
                    std::process::id()
                );
                // The caller already verified the private cache; never follow
                // or overwrite an existing log.
                OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(cache.join(name))
                    .ok()
            })
            .flatten();
        Self {
            file,
            started: Instant::now(),
        }
    }

    pub(super) fn record(&mut self, message: fmt::Arguments<'_>) {
        if let Some(file) = &mut self.file
            && writeln!(file, "[{}ms] {message}", self.started.elapsed().as_millis()).is_err()
        {
            self.file = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_diagnostics_are_local_and_disabled_mode_writes_nothing() {
        let cache = tempfile::tempdir().unwrap();
        let mut disabled = IndexDiagnostics::open_enabled(cache.path(), false);
        disabled.record(format_args!("do not save"));
        assert_eq!(cache.path().read_dir().unwrap().count(), 0);
        let mut diagnostic = IndexDiagnostics::open_enabled(cache.path(), true);
        diagnostic.record(format_args!("build failed: {}", "notification gap"));
        drop(diagnostic);
        let files = cache
            .path()
            .read_dir()
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(files.len(), 1);
        let content = std::fs::read_to_string(files[0].path()).unwrap();
        assert!(content.contains("build failed: notification gap"));
    }
}
