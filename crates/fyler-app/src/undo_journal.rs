//! undo transactionの永続journal。
//!
//! journalはfyler自身の状態ディレクトリ配下だけを書き換える。表示中ツリーへの
//! 実FS操作は行わず、undo実行そのものは`fyler-fsops`のworkerに委ねる。

use std::ffi::OsString;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Context;
use fyler_core::report::CommitReport;
use fyler_core::tree::EntryKind;
use fyler_core::undo::{
    BackupRef, FileIdentity, Fingerprint, ManifestEntry, UndoStep, UndoTransaction,
};

const MANIFEST_FILE: &str = "manifest.toml";
const PAYLOAD_DIR: &str = "payload";
const REVIEWED_DIR: &str = "reviewed";
const HOST_RESULT_FILE: &str = "host-stopped";

static TX_SEQUENCE: AtomicU64 = AtomicU64::new(1);

/// undo journal全体の保存先。
#[derive(Debug, Clone)]
pub struct UndoJournal {
    dir: PathBuf,
}

/// 起動時復旧の対象になるtransactionディレクトリ。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JournalEntry {
    pub id: String,
    pub state: JournalState,
    pub dir: PathBuf,
}

/// WAL manifestに記録するtransaction状態。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JournalState {
    Preparing,
    Committed,
    Undoing,
    Undone,
}

// A forked child may temporarily share the open file description before
// exec. Closing only our descriptor can then leave flock held even after
// this operation has stopped, spuriously blocking recovery or Undo.
pub(crate) struct SaveHostLock(fs::File);

impl Drop for SaveHostLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

impl UndoJournal {
    #[cfg(test)]
    pub(crate) fn at_dir(dir: PathBuf) -> Self {
        Self { dir }
    }

    /// undo journalを開く。存在しない場合は状態ディレクトリを作成する。
    pub fn open() -> anyhow::Result<Self> {
        let dir = undo_dir()?;
        fs::create_dir_all(&dir).with_context(|| {
            format!("Failed to create undo journal directory: {}", dir.display())
        })?;
        Ok(Self { dir })
    }

    /// apply承認直後にtransactionディレクトリとPreparing manifestを作成する。
    pub fn begin(&self, id: &str, root: &Path) -> anyhow::Result<PathBuf> {
        let root = path_string(root).with_context(|| {
            format!(
                "Root recorded in undo journal is not UTF-8: {}",
                root.display()
            )
        })?;
        let transaction_dir = self.transaction_dir(id);
        fs::create_dir(&transaction_dir).with_context(|| {
            format!(
                "Failed to create undo transaction directory: {}",
                transaction_dir.display()
            )
        })?;

        let mut table = toml::Table::new();
        table.insert("id".to_owned(), toml::Value::String(id.to_owned()));
        table.insert(
            "state".to_owned(),
            toml::Value::String(JournalState::Preparing.as_str().to_owned()),
        );
        table.insert("root".to_owned(), toml::Value::String(root));
        table.insert("backup_dir".to_owned(), toml::Value::Boolean(false));
        table.insert("steps".to_owned(), toml::Value::Array(Vec::new()));
        write_manifest(&transaction_dir, table)?;
        Ok(transaction_dir)
    }

    /// apply完了後にtransaction全体をCommitted manifestとして保存する。
    pub fn commit(&self, transaction: &UndoTransaction) -> anyhow::Result<()> {
        self.write_transaction(transaction, JournalState::Committed)
    }

    pub(crate) fn commit_for_root(
        &self,
        transaction: &UndoTransaction,
        owner: &Path,
    ) -> anyhow::Result<()> {
        if owner != transaction.root {
            let path = self
                .transaction_dir(&transaction.id)
                .join("visible-from.json");
            let bytes = serde_json::to_vec(owner)?;
            let mut file = fs::File::create(path)?;
            std::io::Write::write_all(&mut file, &bytes)?;
            file.sync_all()?;
        }
        self.commit(transaction)
    }

    pub(crate) fn checkpoint(&self, transaction: &UndoTransaction) -> anyhow::Result<()> {
        self.write_transaction(transaction, JournalState::Preparing)
    }

    fn write_transaction(
        &self,
        transaction: &UndoTransaction,
        state: JournalState,
    ) -> anyhow::Result<()> {
        let transaction_dir = self.transaction_dir(&transaction.id);
        let table = transaction_manifest_table(transaction, state)?
            .context("Undo transaction contains a path that cannot be recorded")?;
        write_manifest(&transaction_dir, table)
    }

    pub(crate) fn lock_save_host(&self) -> anyhow::Result<SaveHostLock> {
        let lock = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(self.dir.join("save-host.lock"))
            .context("Open save Host lock")?;
        lock.try_lock()
            .context("Another process owns the save Host lock")?;
        Ok(SaveHostLock(lock))
    }

    pub(crate) fn request_safe_removal<T>(
        &self,
        request: impl FnOnce() -> anyhow::Result<T>,
    ) -> anyhow::Result<T> {
        let _lock = self
            .lock_save_host()
            .context("Another window is using the Operation Host")?;
        anyhow::ensure!(
            !self.has_pending_recovery()?,
            "Review the existing recovery records before safely removing a device"
        );
        request()
    }

    /// Hold the same lock as the save Host until undo has stopped and recorded its result.
    pub(crate) fn begin_undo(&self, transaction: &UndoTransaction) -> anyhow::Result<SaveHostLock> {
        let lock = self.lock_save_host()?;
        anyhow::ensure!(
            !self.has_pending_recovery()?,
            "Review the existing recovery records before starting undo"
        );
        let recorded = self.latest_committed(&transaction.root)?;
        anyhow::ensure!(
            recorded.as_ref() == Some(transaction),
            "Undo record changed before execution"
        );
        crate::save_recovery::verify_undo_root(
            &self.transaction_dir(&transaction.id),
            &transaction.root,
        )?;
        self.update_state(&transaction.id, JournalState::Undoing)?;
        Ok(lock)
    }

    pub(crate) fn latest_for_root(&self, root: &Path) -> anyhow::Result<Option<UndoTransaction>> {
        let _lock = self.lock_save_host()?;
        anyhow::ensure!(
            !self.has_pending_recovery()?,
            "Review the existing recovery records before starting undo"
        );
        self.latest_committed(root)
    }

    fn latest_committed(&self, root: &Path) -> anyhow::Result<Option<UndoTransaction>> {
        let mut latest = None;
        for entry in fs::read_dir(&self.dir)? {
            let entry = entry?;
            if entry.file_name() == REVIEWED_DIR || !entry.file_type()?.is_dir() {
                continue;
            }
            let dir = entry.path();
            let (state, transaction) = read_transaction(&dir)?;
            if state != JournalState::Committed || transaction.steps.is_empty() {
                continue;
            }
            if transaction.root != root {
                let visible_from = match fs::read(dir.join("visible-from.json")) {
                    Ok(bytes) => serde_json::from_slice::<PathBuf>(&bytes).ok(),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                    Err(error) => return Err(error.into()),
                };
                if visible_from.as_deref() != Some(root) {
                    continue;
                }
            }
            let order = (
                fs::metadata(dir.join(MANIFEST_FILE))?.modified()?,
                transaction.id.clone(),
            );
            if latest
                .as_ref()
                .is_none_or(|(previous, _)| order > *previous)
            {
                latest = Some((order, transaction));
            }
        }
        Ok(latest.map(|(_, transaction)| transaction))
    }

    /// Keep an incomplete undo in the recovery list with all of its remaining payload.
    pub fn finish_undo(&self, id: &str, report: &CommitReport<UndoStep>) -> anyhow::Result<()> {
        if report.results.is_empty() || !report.all_succeeded() {
            return Ok(());
        }
        self.update_state(id, JournalState::Undone)?;
        let transaction_dir = self.transaction_dir(id);
        let payload = transaction_dir.join(PAYLOAD_DIR);
        if let Err(error) = fs::remove_dir_all(&payload)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            return Err(error)
                .with_context(|| format!("Failed to remove undo payload: {}", payload.display()));
        }
        remove_dir_all_if_exists(&transaction_dir)
    }

    /// slot破棄時にtransactionディレクトリを丸ごと削除する。
    pub fn discard(&self, id: &str) -> anyhow::Result<()> {
        remove_dir_all_if_exists(&self.transaction_dir(id))
    }

    pub(crate) fn discard_committed(&self, id: &str) -> anyhow::Result<()> {
        let _lock = self.lock_save_host()?;
        let dir = self.transaction_dir(id);
        if !dir.try_exists()? {
            return Ok(());
        }
        let (recorded, state) = read_manifest_state(&dir)?;
        anyhow::ensure!(
            recorded == id && state == JournalState::Committed,
            "Undo record is no longer committed"
        );
        if dir.join("media-copy.jsonl").try_exists()? {
            let archive = self.dir.join(REVIEWED_DIR);
            fs::create_dir_all(&archive)?;
            anyhow::ensure!(
                fs::symlink_metadata(&archive)?.is_dir(),
                "Reviewed path is not a directory"
            );
            let destination = archive.join(id);
            anyhow::ensure!(
                !destination.try_exists()?,
                "Reviewed transfer already exists"
            );
            fs::rename(dir, destination).context("Archive the retained media transfer record")
        } else {
            self.discard(id)
        }
    }

    /// 起動時にjournalを走査し、手動判断が必要なPreparing/Undoingだけを返す。
    pub fn scan_on_startup(&self) -> anyhow::Result<Vec<JournalEntry>> {
        let _lock = self.lock_save_host()?;
        self.scan_entries(true)
    }

    pub(crate) fn is_host_busy(error: &anyhow::Error) -> bool {
        matches!(
            error.downcast_ref::<fs::TryLockError>(),
            Some(fs::TryLockError::WouldBlock)
        )
    }

    /// Call while holding the save Host lock. Another GUI may still be using
    /// its committed receipts, so admission only inspects the records.
    pub(crate) fn has_pending_recovery(&self) -> anyhow::Result<bool> {
        Ok(!self.scan_entries(false)?.is_empty())
    }

    pub(crate) fn record_host_stopped(&self, id: &str, recovery: bool) -> anyhow::Result<()> {
        let directory = self.transaction_dir(id);
        let temp = directory.join("host-stopped.tmp");
        let mut file = fs::File::create_new(&temp)?;
        file.write_all(if recovery {
            b"recovery\n"
        } else {
            b"finished\n"
        })?;
        file.sync_all()?;
        drop(file);
        fs::rename(temp, directory.join(HOST_RESULT_FILE)).context("Publish stopped Host result")
    }

    #[cfg(any(windows, test))]
    pub(crate) fn host_status(
        &self,
        id: &str,
    ) -> anyhow::Result<Option<(JournalEntry, &'static str)>> {
        let components: Vec<_> = id.split('-').collect();
        anyhow::ensure!(
            components.len() == 3
                && components.iter().all(|part| {
                    !part.is_empty()
                        && part.len() <= 20
                        && part.bytes().all(|byte| byte.is_ascii_digit())
                }),
            "Invalid Operation Host request ID"
        );
        for (dir, archived) in [
            (self.transaction_dir(id), false),
            (self.dir.join(REVIEWED_DIR).join(id), true),
        ] {
            match fs::symlink_metadata(&dir) {
                Ok(metadata) if metadata.is_dir() => {}
                Ok(_) => anyhow::bail!("Operation Host record is not a directory"),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error.into()),
            }
            let (recorded, state) = read_manifest_state(&dir)?;
            anyhow::ensure!(recorded == id, "Operation Host request ID changed");
            let result = match fs::read_to_string(dir.join(HOST_RESULT_FILE)) {
                Ok(value) if value == "finished\n" => "finished",
                Ok(value) if value == "recovery\n" => "recovery-required",
                Ok(_) => anyhow::bail!("Invalid Operation Host result"),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => "incomplete",
                Err(error) => return Err(error.into()),
            };
            let result = if archived { "reviewed" } else { result };
            return Ok(Some((
                JournalEntry {
                    id: id.to_owned(),
                    state,
                    dir,
                },
                result,
            )));
        }
        Ok(None)
    }

    /// Move reviewed records aside without deleting any receipts or payloads.
    pub(crate) fn archive_recovery(&self, entries: &[JournalEntry]) -> anyhow::Result<()> {
        let _lock = self.lock_save_host()?;
        let archive = self.dir.join(REVIEWED_DIR);
        match fs::create_dir(&archive) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error).context("Create reviewed recovery directory"),
        }
        anyhow::ensure!(
            fs::symlink_metadata(&archive)?.is_dir(),
            "Reviewed recovery path is not a directory"
        );
        for entry in entries {
            let source = &entry.dir;
            anyhow::ensure!(
                source.parent() == Some(self.dir.as_path())
                    && source.file_name() == Some(std::ffi::OsStr::new(&entry.id))
                    && entry.id != REVIEWED_DIR,
                "Unexpected recovery record directory"
            );
            if let Ok((_, state)) = read_manifest_state(source) {
                anyhow::ensure!(
                    matches!(state, JournalState::Preparing | JournalState::Undoing)
                        || (state == JournalState::Committed && read_transaction(source).is_err()),
                    "Recovery record {} changed since it was reviewed",
                    entry.id
                );
            }
            let destination = archive.join(&entry.id);
            anyhow::ensure!(
                fs::symlink_metadata(&destination)
                    .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound),
                "A reviewed recovery record already exists for {}",
                entry.id
            );
            fs::rename(source, &destination)
                .with_context(|| format!("Archive recovery record {}", source.display()))?;
        }
        Ok(())
    }

    fn scan_entries(&self, purge_finished: bool) -> anyhow::Result<Vec<JournalEntry>> {
        let mut entries = Vec::new();
        for entry in fs::read_dir(&self.dir)
            .with_context(|| format!("Failed to scan undo journal: {}", self.dir.display()))?
        {
            let entry = entry?;
            let transaction_dir = entry.path();
            if entry.file_name() == REVIEWED_DIR || !transaction_dir.is_dir() {
                continue;
            }
            let fallback_id = entry.file_name().to_string_lossy().into_owned();
            let state = match read_manifest_state(&transaction_dir).and_then(|(id, state)| {
                anyhow::ensure!(
                    id == fallback_id,
                    "Undo journal ID does not match its directory"
                );
                Ok((id, state))
            }) {
                Ok((id, state)) => match state {
                    JournalState::Preparing | JournalState::Undoing => {
                        entries.push(JournalEntry {
                            id,
                            state,
                            dir: transaction_dir,
                        });
                        continue;
                    }
                    JournalState::Committed => {
                        if read_transaction(&transaction_dir).is_err() {
                            entries.push(JournalEntry {
                                id,
                                state: JournalState::Preparing,
                                dir: transaction_dir,
                            });
                        }
                        continue;
                    }
                    JournalState::Undone => state,
                },
                Err(error) => {
                    eprintln!(
                        "Failed to read undo journal manifest; retaining it as a recovery candidate: {}: {error:#}",
                        transaction_dir.display()
                    );
                    entries.push(JournalEntry {
                        id: fallback_id,
                        state: JournalState::Preparing,
                        dir: transaction_dir,
                    });
                    continue;
                }
            };
            if purge_finished && state == JournalState::Undone {
                remove_dir_all_if_exists(&transaction_dir)?;
            }
        }
        Ok(entries)
    }

    fn transaction_dir(&self, id: &str) -> PathBuf {
        self.dir.join(id)
    }

    fn update_state(&self, id: &str, state: JournalState) -> anyhow::Result<()> {
        let transaction_dir = self.transaction_dir(id);
        let source =
            fs::read_to_string(transaction_dir.join(MANIFEST_FILE)).with_context(|| {
                format!(
                    "Failed to read undo manifest: {}",
                    transaction_dir.join(MANIFEST_FILE).display()
                )
            })?;
        let mut table = source
            .parse::<toml::Table>()
            .context("Undo manifest contains invalid TOML")?;
        table.insert(
            "state".to_owned(),
            toml::Value::String(state.as_str().to_owned()),
        );
        write_manifest(&transaction_dir, table)
    }
}

/// 現プロセス内で一意なundo transaction IDを生成する。
pub fn new_transaction_id() -> String {
    let unix_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let sequence = TX_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    format!("{unix_ms}-{}-{sequence}", std::process::id())
}

impl JournalState {
    fn as_str(self) -> &'static str {
        match self {
            Self::Preparing => "Preparing",
            Self::Committed => "Committed",
            Self::Undoing => "Undoing",
            Self::Undone => "Undone",
        }
    }

    fn from_str(value: &str) -> anyhow::Result<Self> {
        match value {
            "Preparing" => Ok(Self::Preparing),
            "Committed" => Ok(Self::Committed),
            "Undoing" => Ok(Self::Undoing),
            "Undone" => Ok(Self::Undone),
            _ => anyhow::bail!("Unknown undo journal state: {value}"),
        }
    }
}

pub(crate) fn undo_dir() -> anyhow::Result<PathBuf> {
    if let Some(path) = nonempty_env("FYLER_UNDO_DIR") {
        return Ok(PathBuf::from(path));
    }
    Ok(crate::config::state_dir()?.join("undo"))
}

fn nonempty_env(name: &str) -> Option<OsString> {
    std::env::var_os(name).filter(|value| !value.is_empty())
}

fn write_manifest(transaction_dir: &Path, table: toml::Table) -> anyhow::Result<()> {
    fs::create_dir_all(transaction_dir).with_context(|| {
        format!(
            "Failed to create undo transaction directory: {}",
            transaction_dir.display()
        )
    })?;
    let target = transaction_dir.join(MANIFEST_FILE);
    let temporary = transaction_dir.join(format!(".{MANIFEST_FILE}.{}.tmp", std::process::id()));
    let write_result = (|| -> std::io::Result<()> {
        let mut file = fs::File::create(&temporary)?;
        file.write_all(table.to_string().as_bytes())?;
        file.sync_all()
    })();
    if let Err(error) = write_result {
        let _ = fs::remove_file(&temporary);
        return Err(error).with_context(|| {
            format!(
                "Failed to persist temporary undo manifest: {}",
                temporary.display()
            )
        });
    }
    if let Err(error) = fs::rename(&temporary, &target) {
        let _ = fs::remove_file(&temporary);
        return Err(error)
            .with_context(|| format!("Failed to replace undo manifest: {}", target.display()));
    }
    Ok(())
}

fn remove_dir_all_if_exists(path: &Path) -> anyhow::Result<()> {
    match fs::remove_dir_all(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => {
            Err(error).with_context(|| format!("Failed to remove directory: {}", path.display()))
        }
    }
}

fn transaction_manifest_table(
    transaction: &UndoTransaction,
    state: JournalState,
) -> anyhow::Result<Option<toml::Table>> {
    let Some(root) = path_string_opt(&transaction.root) else {
        return Ok(None);
    };
    let mut steps = Vec::with_capacity(transaction.steps.len());
    for step in &transaction.steps {
        let Some(table) = step_table(step)? else {
            return Ok(None);
        };
        steps.push(toml::Value::Table(table));
    }

    let mut table = toml::Table::new();
    table.insert("id".to_owned(), toml::Value::String(transaction.id.clone()));
    table.insert(
        "state".to_owned(),
        toml::Value::String(state.as_str().to_owned()),
    );
    table.insert("root".to_owned(), toml::Value::String(root));
    table.insert(
        "backup_dir".to_owned(),
        toml::Value::Boolean(transaction.backup_dir.is_some()),
    );
    table.insert("steps".to_owned(), toml::Value::Array(steps));
    Ok(Some(table))
}

fn step_table(step: &UndoStep) -> anyhow::Result<Option<toml::Table>> {
    let mut table = toml::Table::new();
    match step {
        UndoStep::RemoveCreated {
            path,
            identity,
            post,
        } => {
            let Some(path) = path_string_opt(path) else {
                return Ok(None);
            };
            let Some(post) = fingerprint_table(post)? else {
                return Ok(None);
            };
            table.insert(
                "type".to_owned(),
                toml::Value::String("remove_created".to_owned()),
            );
            table.insert("path".to_owned(), toml::Value::String(path));
            insert_identity(&mut table, identity);
            table.insert("post".to_owned(), toml::Value::Table(post));
        }
        UndoStep::RemoveCopied {
            path,
            identity,
            post,
            manifest,
        } => {
            let Some(path) = path_string_opt(path) else {
                return Ok(None);
            };
            let Some(post) = fingerprint_table(post)? else {
                return Ok(None);
            };
            table.insert(
                "type".to_owned(),
                toml::Value::String("remove_copied".to_owned()),
            );
            table.insert("path".to_owned(), toml::Value::String(path));
            insert_identity(&mut table, identity);
            table.insert("post".to_owned(), toml::Value::Table(post));
            if let Some(manifest) = manifest {
                let mut entries = Vec::with_capacity(manifest.len());
                for entry in manifest {
                    entries.push(toml::Value::Table(manifest_entry_table(entry)?));
                }
                table.insert("manifest".to_owned(), toml::Value::Array(entries));
            }
        }
        UndoStep::MoveBack {
            from,
            to,
            identity,
            post,
            case_only,
        } => {
            let (Some(from), Some(to)) = (path_string_opt(from), path_string_opt(to)) else {
                return Ok(None);
            };
            let Some(post) = fingerprint_table(post)? else {
                return Ok(None);
            };
            table.insert(
                "type".to_owned(),
                toml::Value::String("move_back".to_owned()),
            );
            table.insert("from".to_owned(), toml::Value::String(from));
            table.insert("to".to_owned(), toml::Value::String(to));
            insert_identity(&mut table, identity);
            table.insert("post".to_owned(), toml::Value::Table(post));
            table.insert("case_only".to_owned(), toml::Value::Boolean(*case_only));
        }
        UndoStep::RestoreDeleted {
            path,
            backup,
            recycled_from,
        } => {
            let Some(path) = path_string_opt(path) else {
                return Ok(None);
            };
            table.insert(
                "type".to_owned(),
                toml::Value::String("restore_deleted".to_owned()),
            );
            table.insert("path".to_owned(), toml::Value::String(path));
            if let Some(staged) = recycled_from {
                let Some(staged) = path_string_opt(staged) else {
                    return Ok(None);
                };
                table.insert("recycled_from".to_owned(), toml::Value::String(staged));
            }
            table.insert(
                "backup".to_owned(),
                toml::Value::Table(backup_table(backup)),
            );
        }
        UndoStep::RestoreMediaTransfer(receipt) => {
            table.insert(
                "type".into(),
                toml::Value::String("restore_media_transfer".into()),
            );
            table.insert(
                "receipt".into(),
                toml::Value::String(serde_json::to_string(receipt)?),
            );
        }
        UndoStep::RestoreOverwritten { path, backup } => {
            let Some(path) = path_string_opt(path) else {
                return Ok(None);
            };
            table.insert(
                "type".to_owned(),
                toml::Value::String("restore_overwritten".to_owned()),
            );
            table.insert("path".to_owned(), toml::Value::String(path));
            table.insert(
                "backup".to_owned(),
                toml::Value::Table(backup_table(backup)),
            );
        }
    }
    Ok(Some(table))
}

fn insert_identity(table: &mut toml::Table, identity: &Option<FileIdentity>) {
    if let Some(identity) = identity {
        let mut identity_table = toml::Table::new();
        identity_table.insert(
            "volume".to_owned(),
            toml::Value::String(identity.volume.to_string()),
        );
        identity_table.insert(
            "file".to_owned(),
            toml::Value::String(identity.file.to_string()),
        );
        table.insert("identity".to_owned(), toml::Value::Table(identity_table));
    }
}

fn fingerprint_table(fingerprint: &Fingerprint) -> anyhow::Result<Option<toml::Table>> {
    let mut table = toml::Table::new();
    table.insert(
        "kind".to_owned(),
        toml::Value::String(kind_to_str(fingerprint.kind).to_owned()),
    );
    if let Some(size) = fingerprint.size {
        table.insert("size".to_owned(), u64_value(size)?);
    }
    insert_time(&mut table, "mtime", fingerprint.mtime)?;
    if let Some(link_target) = &fingerprint.link_target {
        let Some(link_target) = path_string_opt(link_target) else {
            return Ok(None);
        };
        table.insert("link_target".to_owned(), toml::Value::String(link_target));
    }
    Ok(Some(table))
}

fn manifest_entry_table(entry: &ManifestEntry) -> anyhow::Result<toml::Table> {
    let mut table = toml::Table::new();
    table.insert(
        "rel_path".to_owned(),
        toml::Value::String(entry.rel_path.clone()),
    );
    table.insert(
        "kind".to_owned(),
        toml::Value::String(kind_to_str(entry.kind).to_owned()),
    );
    if let Some(size) = entry.size {
        table.insert("size".to_owned(), u64_value(size)?);
    }
    insert_time(&mut table, "mtime", entry.mtime)?;
    Ok(table)
}

fn backup_table(backup: &BackupRef) -> toml::Table {
    let mut table = toml::Table::new();
    table.insert(
        "payload_rel".to_owned(),
        toml::Value::String(backup.payload_rel.clone()),
    );
    table.insert(
        "kind".to_owned(),
        toml::Value::String(kind_to_str(backup.kind).to_owned()),
    );
    table
}

fn insert_time(
    table: &mut toml::Table,
    prefix: &str,
    time: Option<SystemTime>,
) -> anyhow::Result<()> {
    let Some(time) = time else {
        return Ok(());
    };
    let duration = time
        .duration_since(UNIX_EPOCH)
        .context("mtime before UNIX_EPOCH cannot be recorded in the journal")?;
    table.insert(
        format!("{prefix}_sec"),
        toml::Value::Integer(i64::try_from(duration.as_secs())?),
    );
    table.insert(
        format!("{prefix}_nanos"),
        toml::Value::Integer(i64::from(duration.subsec_nanos())),
    );
    Ok(())
}

fn u64_value(value: u64) -> anyhow::Result<toml::Value> {
    Ok(toml::Value::Integer(i64::try_from(value)?))
}

fn read_manifest_state(transaction_dir: &Path) -> anyhow::Result<(String, JournalState)> {
    let table = read_manifest_table(transaction_dir)?;
    let id = string_field(&table, "id")?.to_owned();
    let state = JournalState::from_str(string_field(&table, "state")?)?;
    Ok((id, state))
}

fn read_transaction(transaction_dir: &Path) -> anyhow::Result<(JournalState, UndoTransaction)> {
    let table = read_manifest_table(transaction_dir)?;
    let id = string_field(&table, "id")?.to_owned();
    let state = JournalState::from_str(string_field(&table, "state")?)?;
    let root = PathBuf::from(string_field(&table, "root")?);
    let backup_dir = bool_field(&table, "backup_dir")?.then(|| transaction_dir.to_path_buf());
    let steps = array_field(&table, "steps")?
        .iter()
        .map(parse_step)
        .collect::<anyhow::Result<Vec<_>>>()?;
    let within_root = |path: &Path| {
        path.strip_prefix(&root).is_ok_and(|relative| {
            relative.components().next().is_some()
                && relative
                    .components()
                    .all(|part| matches!(part, std::path::Component::Normal(_)))
        })
    };
    anyhow::ensure!(
        root.is_absolute()
            && steps.iter().all(|step| match step {
                UndoStep::MoveBack { from, to, .. } => within_root(from) && within_root(to),
                UndoStep::RemoveCreated { path, .. } | UndoStep::RemoveCopied { path, .. } =>
                    within_root(path),
                UndoStep::RestoreDeleted {
                    path,
                    recycled_from,
                    ..
                } =>
                    within_root(path)
                        && backup_dir.is_some()
                        && recycled_from
                            .as_ref()
                            .is_none_or(|staged| within_root(staged)),
                UndoStep::RestoreOverwritten { path, .. } =>
                    within_root(path) && backup_dir.is_some(),
                UndoStep::RestoreMediaTransfer(receipt) => {
                    let normal_absolute = |path: &Path| {
                        path.is_absolute()
                            && path.file_name().is_some()
                            && !path
                                .components()
                                .any(|part| part == std::path::Component::ParentDir)
                    };
                    let retained = |entry: &fyler_core::undo::MediaFile,
                                    original: &Path,
                                    suffix: &str| {
                        entry.path.parent() == original.parent()
                            && entry
                                .path
                                .file_name()
                                .and_then(std::ffi::OsStr::to_str)
                                .is_some_and(|name| {
                                    name.strip_prefix(&format!(".fyler-{id}-"))
                                        .and_then(|name| name.strip_suffix(suffix))
                                        .is_some_and(|number| {
                                            !number.is_empty()
                                                && number.bytes().all(|byte| byte.is_ascii_digit())
                                        })
                                })
                    };
                    within_root(&receipt.published.path)
                        && normal_absolute(&receipt.source)
                        && receipt
                            .previous_source
                            .as_ref()
                            .is_none_or(|entry| retained(entry, &receipt.source, ".source"))
                        && receipt.previous_target.as_ref().is_none_or(|entry| {
                            retained(entry, &receipt.published.path, ".previous")
                        })
                }
            }),
        "Undo record contains paths outside its recorded scope"
    );
    Ok((
        state,
        UndoTransaction {
            id,
            root,
            steps,
            backup_dir,
        },
    ))
}

fn read_manifest_table(transaction_dir: &Path) -> anyhow::Result<toml::Table> {
    let path = transaction_dir.join(MANIFEST_FILE);
    fs::read_to_string(&path)
        .with_context(|| format!("Failed to read undo manifest: {}", path.display()))?
        .parse::<toml::Table>()
        .context("Undo manifest contains invalid TOML")
}

fn parse_step(value: &toml::Value) -> anyhow::Result<UndoStep> {
    let table = value.as_table().context("Undo step must be a table")?;
    match string_field(table, "type")? {
        "remove_created" => Ok(UndoStep::RemoveCreated {
            path: PathBuf::from(string_field(table, "path")?),
            identity: parse_identity(table)?,
            post: parse_fingerprint(table_field(table, "post")?)?,
        }),
        "remove_copied" => Ok(UndoStep::RemoveCopied {
            path: PathBuf::from(string_field(table, "path")?),
            identity: parse_identity(table)?,
            post: parse_fingerprint(table_field(table, "post")?)?,
            manifest: optional_array_field(table, "manifest")?
                .map(|entries| {
                    entries
                        .iter()
                        .map(parse_manifest_entry)
                        .collect::<anyhow::Result<Vec<_>>>()
                })
                .transpose()?,
        }),
        "move_back" => Ok(UndoStep::MoveBack {
            from: PathBuf::from(string_field(table, "from")?),
            to: PathBuf::from(string_field(table, "to")?),
            identity: parse_identity(table)?,
            post: parse_fingerprint(table_field(table, "post")?)?,
            case_only: bool_field(table, "case_only")?,
        }),
        "restore_deleted" => Ok(UndoStep::RestoreDeleted {
            path: PathBuf::from(string_field(table, "path")?),
            backup: parse_backup(table_field(table, "backup")?)?,
            recycled_from: optional_string_field(table, "recycled_from")?.map(PathBuf::from),
        }),
        "restore_media_transfer" => Ok(UndoStep::RestoreMediaTransfer(serde_json::from_str(
            string_field(table, "receipt")?,
        )?)),
        "restore_overwritten" => Ok(UndoStep::RestoreOverwritten {
            path: PathBuf::from(string_field(table, "path")?),
            backup: parse_backup(table_field(table, "backup")?)?,
        }),
        kind => anyhow::bail!("Unknown undo step type: {kind}"),
    }
}

fn parse_identity(table: &toml::Table) -> anyhow::Result<Option<FileIdentity>> {
    let Some(value) = table.get("identity") else {
        return Ok(None);
    };
    let table = value.as_table().context("identity must be a table")?;
    Ok(Some(FileIdentity {
        volume: string_field(table, "volume")?.parse()?,
        file: string_field(table, "file")?.parse()?,
    }))
}

fn parse_fingerprint(table: &toml::Table) -> anyhow::Result<Fingerprint> {
    Ok(Fingerprint {
        kind: parse_kind(string_field(table, "kind")?)?,
        size: optional_u64_field(table, "size")?,
        mtime: parse_time(table, "mtime")?,
        link_target: optional_string_field(table, "link_target")?.map(PathBuf::from),
    })
}

fn parse_manifest_entry(value: &toml::Value) -> anyhow::Result<ManifestEntry> {
    let table = value.as_table().context("manifest entry must be a table")?;
    Ok(ManifestEntry {
        rel_path: string_field(table, "rel_path")?.to_owned(),
        kind: parse_kind(string_field(table, "kind")?)?,
        size: optional_u64_field(table, "size")?,
        mtime: parse_time(table, "mtime")?,
    })
}

fn parse_backup(table: &toml::Table) -> anyhow::Result<BackupRef> {
    Ok(BackupRef {
        payload_rel: string_field(table, "payload_rel")?.to_owned(),
        kind: parse_kind(string_field(table, "kind")?)?,
    })
}

fn parse_time(table: &toml::Table, prefix: &str) -> anyhow::Result<Option<SystemTime>> {
    let Some(sec) = optional_i64_field(table, &format!("{prefix}_sec"))? else {
        return Ok(None);
    };
    let nanos = optional_i64_field(table, &format!("{prefix}_nanos"))?.unwrap_or(0);
    let secs = u64::try_from(sec).context("Negative mtime seconds are not supported")?;
    let nanos = u32::try_from(nanos).context("mtime nanos is outside the u32 range")?;
    anyhow::ensure!(nanos < 1_000_000_000, "Invalid fractional mtime");
    Ok(Some(
        UNIX_EPOCH
            .checked_add(std::time::Duration::new(secs, nanos))
            .context("mtime is out of range")?,
    ))
}

fn string_field<'a>(table: &'a toml::Table, key: &str) -> anyhow::Result<&'a str> {
    table
        .get(key)
        .and_then(toml::Value::as_str)
        .with_context(|| format!("{key} must be a string"))
}

fn optional_string_field<'a>(table: &'a toml::Table, key: &str) -> anyhow::Result<Option<&'a str>> {
    table
        .get(key)
        .map(|value| {
            value
                .as_str()
                .with_context(|| format!("{key} must be a string"))
        })
        .transpose()
}

fn table_field<'a>(table: &'a toml::Table, key: &str) -> anyhow::Result<&'a toml::Table> {
    table
        .get(key)
        .and_then(toml::Value::as_table)
        .with_context(|| format!("{key} must be a table"))
}

fn array_field<'a>(table: &'a toml::Table, key: &str) -> anyhow::Result<&'a Vec<toml::Value>> {
    table
        .get(key)
        .and_then(toml::Value::as_array)
        .with_context(|| format!("{key} must be an array"))
}

fn optional_array_field<'a>(
    table: &'a toml::Table,
    key: &str,
) -> anyhow::Result<Option<&'a Vec<toml::Value>>> {
    table
        .get(key)
        .map(|value| {
            value
                .as_array()
                .with_context(|| format!("{key} must be an array"))
        })
        .transpose()
}

fn bool_field(table: &toml::Table, key: &str) -> anyhow::Result<bool> {
    table
        .get(key)
        .and_then(toml::Value::as_bool)
        .with_context(|| format!("{key} must be a boolean"))
}

fn optional_i64_field(table: &toml::Table, key: &str) -> anyhow::Result<Option<i64>> {
    table
        .get(key)
        .map(|value| {
            value
                .as_integer()
                .with_context(|| format!("{key} must be an integer"))
        })
        .transpose()
}

fn optional_u64_field(table: &toml::Table, key: &str) -> anyhow::Result<Option<u64>> {
    optional_i64_field(table, key)?
        .map(|value| u64::try_from(value).with_context(|| format!("{key} is negative")))
        .transpose()
}

fn kind_to_str(kind: EntryKind) -> &'static str {
    match kind {
        EntryKind::File => "file",
        EntryKind::Dir => "dir",
        EntryKind::Symlink => "symlink",
    }
}

fn parse_kind(value: &str) -> anyhow::Result<EntryKind> {
    match value {
        "file" => Ok(EntryKind::File),
        "dir" => Ok(EntryKind::Dir),
        "symlink" => Ok(EntryKind::Symlink),
        _ => anyhow::bail!("Unknown entry kind: {value}"),
    }
}

fn path_string(path: &Path) -> anyhow::Result<String> {
    path.to_str()
        .map(str::to_owned)
        .context("Path is not UTF-8")
}

fn path_string_opt(path: &Path) -> Option<String> {
    path.to_str().map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;
    use std::time::Duration;

    use tempfile::tempdir;

    use super::*;

    struct UndoDirEnv {
        previous: Option<OsString>,
    }

    impl UndoDirEnv {
        fn set(path: &Path) -> Self {
            let previous = std::env::var_os("FYLER_UNDO_DIR");
            // SAFETY: FYLER_UNDO_DIRを変更するテストはこの1件だけで完結する。
            unsafe {
                std::env::set_var("FYLER_UNDO_DIR", path);
            }
            Self { previous }
        }
    }

    impl Drop for UndoDirEnv {
        fn drop(&mut self) {
            // SAFETY: FYLER_UNDO_DIRを変更するテストはこの1件だけで完結する。
            unsafe {
                match self.previous.take() {
                    Some(previous) => std::env::set_var("FYLER_UNDO_DIR", previous),
                    None => std::env::remove_var("FYLER_UNDO_DIR"),
                }
            }
        }
    }

    fn test_time(offset: u64) -> SystemTime {
        UNIX_EPOCH + Duration::new(1_700_000_000 + offset, 123_000_000)
    }

    fn fingerprint(kind: EntryKind) -> Fingerprint {
        Fingerprint {
            kind,
            size: (kind == EntryKind::File).then_some(42),
            mtime: (kind == EntryKind::File).then_some(test_time(1)),
            link_target: (kind == EntryKind::Symlink).then(|| PathBuf::from("/target")),
        }
    }

    fn backup(kind: EntryKind) -> BackupRef {
        BackupRef {
            payload_rel: "payload/0/deleted.txt".to_owned(),
            kind,
        }
    }

    fn all_step_transaction(id: &str, dir: &Path, root: &Path) -> UndoTransaction {
        UndoTransaction {
            id: id.to_owned(),
            root: root.to_path_buf(),
            steps: vec![
                UndoStep::RemoveCreated {
                    path: root.join("created.txt"),
                    identity: Some(FileIdentity { volume: 1, file: 2 }),
                    post: fingerprint(EntryKind::File),
                },
                UndoStep::RemoveCopied {
                    path: root.join("copied-dir"),
                    identity: Some(FileIdentity { volume: 3, file: 4 }),
                    post: fingerprint(EntryKind::Dir),
                    manifest: Some(vec![ManifestEntry {
                        rel_path: "child.txt".to_owned(),
                        kind: EntryKind::File,
                        size: Some(7),
                        mtime: Some(test_time(2)),
                    }]),
                },
                UndoStep::MoveBack {
                    from: root.join("old.txt"),
                    to: root.join("new.txt"),
                    identity: None,
                    post: fingerprint(EntryKind::File),
                    case_only: false,
                },
                UndoStep::RestoreDeleted {
                    path: root.join("deleted.txt"),
                    backup: backup(EntryKind::File),
                    recycled_from: Some(root.join(".fyler-staged-test-0/deleted.txt")),
                },
                UndoStep::RestoreOverwritten {
                    path: root.join("overwritten.txt"),
                    backup: BackupRef {
                        payload_rel: "payload/4/overwritten.txt".to_owned(),
                        kind: EntryKind::File,
                    },
                },
            ],
            backup_dir: Some(dir.to_path_buf()),
        }
    }

    #[cfg(unix)]
    #[test]
    fn stopped_host_releases_lock_even_while_a_child_holds_an_inherited_descriptor() {
        let undo = tempdir().unwrap();
        let journal = UndoJournal::at_dir(undo.path().to_owned());
        let host = journal.lock_save_host().unwrap();
        let _inherited = host.0.try_clone().unwrap();
        assert!(journal.lock_save_host().is_err());
        drop(host);
        let _next = journal.lock_save_host().unwrap();
    }

    #[test]
    fn safe_removal_waits_for_recovery_even_after_the_host_lock_is_released() {
        let undo = tempdir().unwrap();
        let root = tempdir().unwrap();
        let journal = UndoJournal::at_dir(undo.path().to_path_buf());
        let host = journal.lock_save_host().unwrap();
        journal.begin("interrupted-transfer", root.path()).unwrap();
        let eject = || panic!("The OS removal callback must not run");
        assert!(journal.request_safe_removal::<()>(eject).is_err());
        drop(host);
        assert!(
            journal
                .request_safe_removal::<()>(eject)
                .unwrap_err()
                .to_string()
                .contains("recovery")
        );

        let pending = journal.scan_on_startup().unwrap();
        journal.archive_recovery(&pending).unwrap();
        journal
            .request_safe_removal(|| {
                assert!(journal.lock_save_host().is_err());
                Ok(())
            })
            .unwrap();
    }

    #[test]
    fn wal_lifecycle_writes_states_and_finish_removes_transaction_dir() {
        let undo = tempdir().unwrap();
        let root = tempdir().unwrap();
        let journal = UndoJournal::at_dir(undo.path().to_path_buf());

        let transaction_dir = journal.begin("tx-1", root.path()).unwrap();
        assert_eq!(
            read_manifest_state(&transaction_dir).unwrap(),
            ("tx-1".to_owned(), JournalState::Preparing)
        );

        let transaction = all_step_transaction("tx-1", &transaction_dir, root.path());
        journal.commit(&transaction).unwrap();
        assert_eq!(
            read_manifest_state(&transaction_dir).unwrap(),
            ("tx-1".to_owned(), JournalState::Committed)
        );

        let lock = journal.begin_undo(&transaction).unwrap();
        assert!(journal.lock_save_host().is_err());
        assert_eq!(
            read_manifest_state(&transaction_dir).unwrap(),
            ("tx-1".to_owned(), JournalState::Undoing)
        );

        use fyler_core::report::{OpOutcome, OpResult};
        let payload = transaction_dir.join(PAYLOAD_DIR);
        fs::create_dir_all(&payload).unwrap();
        fs::write(payload.join("retained.txt"), b"backup").unwrap();
        let complete = CommitReport {
            results: transaction
                .steps
                .iter()
                .cloned()
                .map(|op| OpResult {
                    op,
                    outcome: OpOutcome::Success,
                })
                .collect(),
            permission_denied: false,
        };
        let mut partial = complete.clone();
        partial.results[1].outcome = OpOutcome::Skipped {
            reason: "Cancelled by user".into(),
        };
        journal.finish_undo("tx-1", &partial).unwrap();
        assert_eq!(fs::read(payload.join("retained.txt")).unwrap(), b"backup");
        drop(lock);
        let recovery = journal.scan_on_startup().unwrap();
        assert_eq!(recovery.len(), 1);
        assert_eq!(recovery[0].state, JournalState::Undoing);
        journal.finish_undo("tx-1", &complete).unwrap();
        assert!(!transaction_dir.exists());
    }

    #[test]
    fn discard_removes_transaction_directory() {
        let undo = tempdir().unwrap();
        let root = tempdir().unwrap();
        let journal = UndoJournal::at_dir(undo.path().to_path_buf());
        let transaction_dir = journal.begin("tx-discard", root.path()).unwrap();

        journal.discard("tx-discard").unwrap();

        assert!(!transaction_dir.exists());
    }

    #[test]
    fn scan_on_startup_preserves_committed_and_returns_preparing() {
        let undo = tempdir().unwrap();
        let root = tempdir().unwrap();
        let journal = UndoJournal::at_dir(undo.path().to_path_buf());

        let committed_dir = journal.begin("committed", root.path()).unwrap();
        let committed = all_step_transaction("committed", &committed_dir, root.path());
        journal.commit(&committed).unwrap();
        let preparing_dir = journal.begin("preparing", root.path()).unwrap();

        let entries = journal.scan_on_startup().unwrap();

        assert!(committed_dir.exists());
        assert!(journal.latest_for_root(root.path()).is_err());
        assert_eq!(
            entries,
            vec![JournalEntry {
                id: "preparing".to_owned(),
                state: JournalState::Preparing,
                dir: preparing_dir
            }]
        );
        journal.archive_recovery(&entries).unwrap();
        let reopened = UndoJournal::at_dir(undo.path().to_path_buf());
        assert_eq!(
            reopened.latest_for_root(root.path()).unwrap(),
            Some(committed)
        );
    }

    #[test]
    fn scan_on_startup_returns_empty_for_empty_directory() {
        let undo = tempdir().unwrap();
        let journal = UndoJournal::at_dir(undo.path().to_path_buf());

        assert!(journal.scan_on_startup().unwrap().is_empty());
    }

    #[test]
    fn committed_file_move_can_be_undone_after_reopening_the_journal() {
        let temp = tempdir().unwrap();
        let root = temp.path().join("files");
        let undo = temp.path().join("undo");
        fs::create_dir(&root).unwrap();
        fs::write(root.join("before.txt"), b"original").unwrap();
        let journal = UndoJournal::at_dir(undo.clone());
        fs::create_dir(&undo).unwrap();
        let transaction_dir = journal.begin("move", &root).unwrap();
        let mut recorder =
            fyler_fsops::UndoRecorder::new("move".into(), root.clone(), transaction_dir);
        let plan = fyler_core::plan::OperationPlan {
            ops: vec![fyler_core::plan::FsOperation::Move {
                id: fyler_core::id::EntryId(1),
                from: fyler_core::path::TreePath::parse("before.txt"),
                to: fyler_core::path::TreePath::parse("after.txt"),
            }],
        };
        let cancel = std::sync::atomic::AtomicBool::new(false);
        let apply = fyler_fsops::apply::apply_plan_cancellable(
            &root,
            &plan,
            &Default::default(),
            &cancel,
            &mut |_| {},
            Some(&mut recorder),
        );
        assert!(apply.all_succeeded());
        let owner = root.join("destination-pane");
        journal
            .commit_for_root(&recorder.into_transaction(), &owner)
            .unwrap();
        drop(journal);

        let journal = UndoJournal::at_dir(undo);
        assert!(journal.scan_on_startup().unwrap().is_empty());
        let transaction = journal.latest_for_root(&owner).unwrap().unwrap();
        assert_eq!(
            journal.latest_for_root(&root).unwrap().as_ref(),
            Some(&transaction)
        );
        let _lock = journal.begin_undo(&transaction).unwrap();
        let undo = fyler_fsops::apply_undo_cancellable(&transaction, &cancel, &mut |_| {});
        assert!(undo.all_succeeded());
        journal.finish_undo(&transaction.id, &undo).unwrap();
        assert_eq!(fs::read(root.join("before.txt")).unwrap(), b"original");
        assert!(!root.join("after.txt").exists());
    }

    #[test]
    fn reviewed_recovery_is_removed_from_admission_checks_and_keeps_its_files() {
        let undo = tempdir().unwrap();
        let root = tempdir().unwrap();
        let journal = UndoJournal::at_dir(undo.path().to_path_buf());
        let dir = journal.begin("interrupted", root.path()).unwrap();
        fs::create_dir(dir.join(PAYLOAD_DIR)).unwrap();
        fs::write(dir.join(PAYLOAD_DIR).join("copy"), b"recovery data").unwrap();
        fs::write(dir.join("save-items.jsonl"), b"interrupted log").unwrap();

        let pending = journal.scan_on_startup().unwrap();
        assert_eq!(pending.len(), 1);
        journal.archive_recovery(&pending).unwrap();

        let archived = undo.path().join(REVIEWED_DIR).join("interrupted");
        assert!(archived.join(MANIFEST_FILE).is_file());
        assert_eq!(
            fs::read(archived.join(PAYLOAD_DIR).join("copy")).unwrap(),
            b"recovery data"
        );
        assert_eq!(
            fs::read(archived.join("save-items.jsonl")).unwrap(),
            b"interrupted log"
        );
        assert!(!dir.exists());
        assert!(journal.scan_on_startup().unwrap().is_empty());
    }

    #[test]
    fn manifest_roundtrips_all_undo_step_variants() {
        let undo = tempdir().unwrap();
        let root = tempdir().unwrap();
        let journal = UndoJournal::at_dir(undo.path().to_path_buf());
        let transaction_dir = undo.path().join("roundtrip");
        let transaction = all_step_transaction("roundtrip", &transaction_dir, root.path());

        journal.commit(&transaction).unwrap();

        let (state, actual) = read_transaction(&transaction_dir).unwrap();
        assert_eq!(state, JournalState::Committed);
        assert_eq!(actual, transaction);
    }

    #[test]
    fn open_uses_fyler_undo_dir_override() {
        let undo = tempdir().unwrap();
        let _env = UndoDirEnv::set(undo.path());

        let journal = UndoJournal::open().unwrap();

        assert_eq!(journal.dir, undo.path());
        assert!(undo.path().exists());
    }
}
