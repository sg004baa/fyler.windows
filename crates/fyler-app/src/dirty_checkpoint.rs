//! Local checkpoints of editor state. Recovery only restores editable text.

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, mpsc};

use anyhow::{Context, ensure};
use fyler_core::editor::EditorLine;
use fyler_core::grammar::{PrefixParse, format_id_prefix, split_id_prefix};
use fyler_core::id::EntryId;
use fyler_core::path::TreePath;
use fyler_core::tree::EntryKind;
use fyler_core::undo::{FileIdentity, Fingerprint};
use fyler_fsops::identity::{capture_fingerprint, capture_identity};
use serde::{Deserialize, Serialize};

const VERSION: u32 = 1;
const LOCK: &str = "owner.lock";

pub(super) type Row = (EntryId, TreePath, EntryKind);
type Evidence = (FileIdentity, Fingerprint);

pub(super) struct Snapshot {
    pub root: PathBuf,
    pub rows: Vec<Row>,
    pub expanded: Vec<TreePath>,
    pub lines: Arc<[EditorLine]>,
}

#[derive(Serialize, Deserialize)]
pub(super) struct Checkpoint {
    version: u32,
    root: PathBuf,
    root_identity: FileIdentity,
    rows: Vec<(u64, TreePath, Evidence)>,
    pub expanded: Vec<TreePath>,
    lines: Vec<String>,
}

impl Checkpoint {
    fn capture(snapshot: Snapshot) -> anyhow::Result<Self> {
        let root_identity = super::save_recovery::capture_root(&snapshot.root)?;
        let rows = snapshot
            .rows
            .into_iter()
            .map(|(id, path, kind)| {
                let evidence = observe(&path.to_fs_path(&snapshot.root))?;
                ensure!(
                    evidence.1.kind == kind,
                    "The folder changed while recording the edit"
                );
                Ok((id.0, path, evidence))
            })
            .collect::<anyhow::Result<_>>()?;
        ensure!(
            super::save_recovery::capture_root(&snapshot.root)? == root_identity,
            "The folder changed while recording the edit"
        );
        let lines = snapshot
            .lines
            .iter()
            .map(|line| line.text.to_string())
            .collect();
        Ok(Self {
            version: VERSION,
            root: snapshot.root,
            root_identity,
            rows,
            expanded: snapshot.expanded,
            lines,
        })
    }

    pub(super) fn restore(&self, root: &Path, current: &[Row]) -> anyhow::Result<Vec<EditorLine>> {
        ensure!(
            self.version == VERSION && self.root == root,
            "This edit checkpoint belongs to another folder or format"
        );
        ensure!(
            super::save_recovery::capture_root(root)? == self.root_identity,
            "The checkpoint folder was replaced"
        );
        ensure!(
            current.len() == self.rows.len(),
            "The visible folder changed since the checkpoint"
        );
        let current: HashMap<_, _> = current
            .iter()
            .map(|(id, path, kind)| (path, (*id, *kind)))
            .collect();
        let mut ids = HashMap::new();
        for (old_id, path, expected) in &self.rows {
            let (id, kind) = current
                .get(path)
                .context("The visible folder changed since the checkpoint")?;
            ensure!(
                *kind == expected.1.kind && observe(&path.to_fs_path(root))? == *expected,
                "The checkpoint entry changed: {path}"
            );
            ensure!(
                ids.insert(*old_id, *id).is_none(),
                "Duplicate checkpoint row identity"
            );
        }
        self.lines
            .iter()
            .map(|line| {
                Ok(match split_id_prefix(line) {
                    PrefixParse::WithId { id, rest } => {
                        let id = ids
                            .get(&id.0)
                            .context("The checkpoint references an unknown row")?;
                        EditorLine::new(format!("{}{rest}", format_id_prefix(*id)))
                    }
                    PrefixParse::NoId { .. } | PrefixParse::Broken => {
                        EditorLine::new(line.as_str())
                    }
                })
            })
            .collect()
    }
}

fn observe(path: &Path) -> anyhow::Result<Evidence> {
    let identity = capture_identity(path)?;
    let attributes = capture_fingerprint(path)?;
    ensure!(
        capture_identity(path)? == identity,
        "An entry changed while reading its identity"
    );
    Ok((identity, attributes))
}

pub(super) struct Recovery {
    pub checkpoint: Checkpoint,
    path: PathBuf,
    _claim: File,
}

pub(super) struct Store {
    base: PathBuf,
    run: PathBuf,
    _owner: Arc<File>,
    jobs: mpsc::SyncSender<(u64, u64, Snapshot)>,
    generations: Arc<Mutex<HashMap<u64, u64>>>,
    pub errors: mpsc::Receiver<(u64, anyhow::Error)>,
}

impl Store {
    pub(super) fn open(base: PathBuf) -> anyhow::Result<Self> {
        let run = base.join(super::undo_journal::new_transaction_id());
        fs::create_dir_all(&base)?;
        fs::create_dir(&run)?;
        let owner = Arc::new(
            OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .open(run.join(LOCK))?,
        );
        owner.try_lock()?;
        let (jobs, queue) = mpsc::sync_channel::<(u64, u64, Snapshot)>(4);
        let (report, errors) = mpsc::channel();
        let worker_dir = run.clone();
        let worker_owner = Arc::clone(&owner);
        let generations = Arc::new(Mutex::new(HashMap::new()));
        let worker_generations = Arc::clone(&generations);
        std::thread::Builder::new()
            .name("fyler-edit-checkpoint".into())
            .spawn(move || {
                let _owner = worker_owner;
                while let Ok((pane, generation, snapshot)) = queue.recv() {
                    if let Err(error) =
                        write_checkpoint(&worker_dir, pane, snapshot, |temporary, target| {
                            let generations = worker_generations.lock().map_err(|_| {
                                io::Error::other("Edit checkpoint lock was poisoned")
                            })?;
                            if generations.get(&pane) == Some(&generation) {
                                fs::rename(temporary, target)
                            } else {
                                fs::remove_file(temporary)
                            }
                        })
                    {
                        let _ = report.send((pane, error));
                    }
                }
            })?;
        Ok(Self {
            base,
            run,
            _owner: owner,
            jobs,
            generations,
            errors,
        })
    }

    pub(super) fn enqueue(&self, pane: u64, snapshot: Snapshot) -> bool {
        let Ok(mut generations) = self.generations.lock() else {
            return false;
        };
        let slot = generations.entry(pane).or_default();
        let generation = *slot + 1;
        if self.jobs.try_send((pane, generation, snapshot)).is_ok() {
            *slot = generation;
            true
        } else {
            false
        }
    }

    pub(super) fn retire(&self, pane: u64) -> anyhow::Result<()> {
        let mut generations = self
            .generations
            .lock()
            .map_err(|_| anyhow::anyhow!("Edit checkpoint lock was poisoned"))?;
        *generations.entry(pane).or_default() += 1;
        match fs::remove_file(record_path(&self.run, pane)) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error.into()),
        }
    }

    pub(super) fn find(&self, root: &Path) -> anyhow::Result<Option<Recovery>> {
        let mut latest = None;
        for item in fs::read_dir(&self.base)? {
            let item = item?;
            let directory = item.path();
            if directory == self.run || !item.file_type()?.is_dir() {
                continue;
            }
            let Ok(owner) = OpenOptions::new()
                .read(true)
                .write(true)
                .open(directory.join(LOCK))
            else {
                continue;
            };
            if owner.try_lock().is_err() {
                continue;
            }
            let mut candidate = None;
            for item in fs::read_dir(directory)? {
                let item = item?;
                let path = item.path();
                if path.extension().is_none_or(|ext| ext != "json") || !item.file_type()?.is_file()
                {
                    continue;
                }
                let Ok(checkpoint) = serde_json::from_reader::<_, Checkpoint>(File::open(&path)?)
                else {
                    continue;
                };
                if checkpoint.root != root {
                    continue;
                }
                let key = (item.metadata()?.modified()?, path.clone());
                if candidate
                    .as_ref()
                    .is_none_or(|(previous, _)| key > *previous)
                {
                    candidate = Some((key, checkpoint));
                }
            }
            if let Some((key, checkpoint)) = candidate
                && latest.as_ref().is_none_or(|(previous, _)| key > *previous)
            {
                let recovery = Recovery {
                    path: key.1.clone(),
                    checkpoint,
                    _claim: owner,
                };
                latest = Some((key, recovery));
            }
        }
        Ok(latest.map(|(_, recovery)| recovery))
    }

    pub(super) fn adopt(&self, pane: u64, recovery: &Recovery) -> anyhow::Result<()> {
        let target = record_path(&self.run, pane);
        ensure!(
            !target.try_exists()?,
            "This pane already has an edit checkpoint"
        );
        fs::rename(&recovery.path, target).context("Move the checkpoint to this session")
    }
}

fn record_path(directory: &Path, pane: u64) -> PathBuf {
    directory.join(format!("{pane}.json"))
}

fn write_checkpoint(
    directory: &Path,
    pane: u64,
    snapshot: Snapshot,
    publish: impl FnOnce(&Path, &Path) -> io::Result<()>,
) -> anyhow::Result<()> {
    let target = record_path(directory, pane);
    let checkpoint = Checkpoint::capture(snapshot)?;
    let temp = target.with_extension("tmp");
    let mut file = File::create(&temp)?;
    serde_json::to_writer(&mut file, &checkpoint)?;
    file.flush()?;
    file.sync_all()?;
    drop(file);
    publish(&temp, &target)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checkpoint_rebinds_ids_and_refuses_replacement_or_additional_rows() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("files");
        fs::create_dir(&root).unwrap();
        let original = root.join("a.txt");
        fs::write(&original, b"original").unwrap();
        let path = TreePath::parse("a.txt");
        let checkpoint = Checkpoint::capture(Snapshot {
            root: root.clone(),
            rows: vec![(EntryId(5), path.clone(), EntryKind::File)],
            expanded: Vec::new(),
            lines: Arc::from([EditorLine::new("/005 b.txt"), EditorLine::new("c.txt")]),
        })
        .unwrap();
        let mut current = vec![(EntryId(42), path, EntryKind::File)];
        assert_eq!(
            checkpoint.restore(&root, &current).unwrap(),
            [EditorLine::new("/042 b.txt"), EditorLine::new("c.txt")]
        );
        current.push((EntryId(43), TreePath::parse("new.txt"), EntryKind::File));
        assert!(checkpoint.restore(&root, &current).is_err());
        current.pop();
        fs::rename(&original, temp.path().join("original.txt")).unwrap();
        fs::write(&original, b"original").unwrap();
        assert!(checkpoint.restore(&root, &current).is_err());
    }

    #[test]
    fn recovery_skips_live_sessions_and_claims_a_checkpoint_once() {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().join("state");
        let root = temp.path().join("files");
        fs::create_dir(&root).unwrap();
        let original = Store::open(base.clone()).unwrap();
        write_checkpoint(
            &original.run,
            1,
            Snapshot {
                root: root.clone(),
                rows: Vec::new(),
                expanded: Vec::new(),
                lines: Arc::from([EditorLine::new("new.txt")]),
            },
            |from, to| fs::rename(from, to),
        )
        .unwrap();
        let reopened = Store::open(base.clone()).unwrap();
        assert!(reopened.find(&root).unwrap().is_none());
        let original_run = original.run.clone();
        drop(original);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        let record = loop {
            if let Some(record) = reopened.find(&root).unwrap() {
                break record;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "writer did not release the checkpoint"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        };
        let other = Store::open(base).unwrap();
        assert!(other.find(&root).unwrap().is_none());
        reopened.adopt(2, &record).unwrap();
        assert!(!record_path(&original_run, 1).exists());
        assert!(record_path(&reopened.run, 2).exists());
        assert!(reopened.enqueue(
            2,
            Snapshot {
                root,
                rows: Vec::new(),
                expanded: Vec::new(),
                lines: Arc::from([EditorLine::new("new.txt")]),
            }
        ));
        reopened.retire(2).unwrap();
        assert!(!record_path(&reopened.run, 2).exists());
    }
}
