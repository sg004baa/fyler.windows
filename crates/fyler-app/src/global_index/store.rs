//! Disposable index storage. An on-disk generation never proves freshness:
//! only the live caller can promote a completed build to a session token.
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, ensure};
use fyler_core::{tree::EntryKind, undo::FileIdentity};
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};

pub(super) const CHUNK: usize = 256;
const APP_ID: i64 = 0x46594958; // FYIX; distinct from the generated prototype.
const VERSION: i64 = 1;
const CACHE_FILE: &str = "filename-v1.sqlite3";
const SCHEMA: &str = "
CREATE TABLE scope (
    generation INTEGER PRIMARY KEY AUTOINCREMENT,
    root TEXT NOT NULL,
    identity BLOB NOT NULL,
    done INTEGER NOT NULL CHECK(done IN(0,1))
) STRICT;
CREATE TABLE leaf (
    generation INTEGER NOT NULL,
    relative TEXT NOT NULL COLLATE BINARY,
    directory INTEGER NOT NULL CHECK(directory IN(0,1)),
    identity BLOB NOT NULL,
    PRIMARY KEY(generation,relative)
) STRICT, WITHOUT ROWID;";

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Scope {
    pub(super) path: PathBuf,
    pub(super) id: FileIdentity,
}
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Leaf {
    pub(super) relative: String,
    pub(super) kind: EntryKind,
    pub(super) id: FileIdentity,
}
#[derive(Clone)]
pub(super) struct Stamp {
    owner: Arc<()>,
    generation: i64,
    pub(super) scope: Scope,
}
pub(super) struct Build(Stamp);
pub(super) struct Store {
    db: Connection,
    session: Arc<()>,
}

impl Store {
    /// The caller prepares a dedicated directory under the user's local cache
    /// and verifies its ancestry. Never open tables in a settings/Undo file.
    pub(super) fn open(cache: &Path) -> Result<Self> {
        ensure!(
            cache.is_absolute() && fyler_fsops::catalog::current_root_identity(cache).is_some(),
            "Index cache directory unavailable"
        );
        let db_path = cache.join(CACHE_FILE);
        for name in [
            CACHE_FILE,
            "filename-v1.sqlite3-journal",
            "filename-v1.sqlite3-wal",
            "filename-v1.sqlite3-shm",
        ] {
            let path = cache.join(name);
            match std::fs::symlink_metadata(&path) {
                Ok(meta) => {
                    ensure!(plain_file(&meta), "Index cache file is not a regular file");
                    #[cfg(windows)]
                    ensure!(
                        fyler_fsops::index_io::single_cache_file(&path)?,
                        "Index cache file is linked"
                    );
                }
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => (),
                Err(err) => return Err(err.into()),
            }
        }
        let mut db = Connection::open_with_flags(
            db_path,
            OpenFlags::SQLITE_OPEN_READ_WRITE
                | OpenFlags::SQLITE_OPEN_CREATE
                | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?;
        db.busy_timeout(std::time::Duration::ZERO)?;
        db.execute_batch(
            "PRAGMA trusted_schema=OFF; PRAGMA temp_store=MEMORY; PRAGMA cache_size=-4096;",
        )?;
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let id: i64 = tx.pragma_query_value(None, "application_id", |r| r.get(0))?;
        let version: i64 = tx.pragma_query_value(None, "user_version", |r| r.get(0))?;
        if id == 0 && version == 0 {
            let objects: i64 =
                tx.query_row("SELECT count(*) FROM sqlite_schema", [], |r| r.get(0))?;
            ensure!(objects == 0, "The index slot holds an unrelated database");
            tx.execute_batch(SCHEMA)?;
            tx.pragma_update(None, "application_id", APP_ID)?;
            tx.pragma_update(None, "user_version", VERSION)?;
        } else {
            ensure!(
                id == APP_ID && version == VERSION,
                "Unsupported index cache format"
            );
        }
        tx.commit()?;
        Ok(Self {
            db,
            session: Arc::new(()),
        })
    }

    /// Drop at most one chunk of discarded rows per call. Only the cache is
    /// affected. The owner controls when to yield, stop or run maintenance.
    pub(super) fn trim_one(&mut self, keep: &[&Stamp]) -> Result<bool> {
        let tx = self
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let dead = {
            let mut q = tx.prepare("SELECT generation FROM scope ORDER BY generation")?;
            let mut rows = q.query([])?;
            let mut dead = None;
            while let Some(row) = rows.next()? {
                let generation: i64 = row.get(0)?;
                if !keep
                    .iter()
                    .any(|s| Arc::ptr_eq(&self.session, &s.owner) && s.generation == generation)
                {
                    dead = Some(generation);
                    break;
                }
            }
            dead
        };
        let Some(id) = dead else { return Ok(false) };
        let n = tx.execute(
            "DELETE FROM leaf WHERE generation=?1 AND relative IN
             (SELECT relative FROM leaf WHERE generation=?1 ORDER BY relative LIMIT ?2)",
            params![id, i64::try_from(CHUNK)?],
        )?;
        if n == 0 {
            tx.execute("DELETE FROM scope WHERE generation=?", [id])?;
        }
        tx.commit()?;
        Ok(true)
    }

    pub(super) fn start(&mut self, scope: Scope) -> Result<Build> {
        ensure!(scope.path.is_absolute(), "Index scope must be absolute");
        let root = scope
            .path
            .to_str()
            .context("Index source path is not Unicode")?;
        self.db.execute(
            "INSERT INTO scope(root,identity,done) VALUES(?,?,0)",
            params![root, id_bytes(&scope.id)],
        )?;
        Ok(Build(Stamp {
            owner: self.session.clone(),
            generation: self.db.last_insert_rowid(),
            scope,
        }))
    }

    pub(super) fn append(&mut self, build: &Build, batch: &[Leaf]) -> Result<()> {
        self.check(&build.0, false)?;
        ensure!(batch.len() <= CHUNK, "Index chunk exceeds its bound");
        let tx = self
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        {
            let mut q = tx.prepare_cached("INSERT INTO leaf VALUES(?,?,?,?)")?;
            for leaf in batch {
                ensure!(
                    safe_relative(&leaf.relative),
                    "Unusable indexed relative path"
                );
                ensure!(
                    matches!(leaf.kind, EntryKind::File | EntryKind::Dir),
                    "An index cannot contain links"
                );
                q.execute(params![
                    build.0.generation,
                    leaf.relative,
                    i64::from(leaf.kind == EntryKind::Dir),
                    id_bytes(&leaf.id)
                ])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub(super) fn seal(&mut self, build: Build) -> Result<Stamp> {
        self.check(&build.0, false)?;
        ensure!(
            self.db.execute(
                "UPDATE scope SET done=1 WHERE generation=? AND done=0",
                [build.0.generation],
            )? == 1,
            "Index build not current"
        );
        Ok(build.0)
    }

    pub(super) fn page(&self, live: &Stamp, after: &str) -> Result<Vec<Leaf>> {
        self.check(live, true)?;
        let mut q = self.db.prepare_cached(
            "SELECT relative,directory,identity FROM leaf
             WHERE generation=? AND relative>? ORDER BY relative LIMIT ?",
        )?;
        let mut rows = q.query(params![live.generation, after, i64::try_from(CHUNK)?])?;
        let mut records = Vec::new();
        while let Some(row) = rows.next()? {
            let relative: String = row.get(0)?;
            ensure!(safe_relative(&relative), "Invalid path in index");
            records.push(Leaf {
                relative,
                kind: if row.get::<_, bool>(1)? {
                    EntryKind::Dir
                } else {
                    EntryKind::File
                },
                id: parse_id(&row.get::<_, Vec<u8>>(2)?)?,
            });
        }
        Ok(records)
    }

    fn check(&self, stamp: &Stamp, completed: bool) -> Result<()> {
        ensure!(
            Arc::ptr_eq(&self.session, &stamp.owner),
            "Index belongs to a previous session"
        );
        let row: Option<(String, Vec<u8>, bool)> = self
            .db
            .query_row(
                "SELECT root,identity,done FROM scope WHERE generation=?",
                [stamp.generation],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        ensure!(
            row.is_some_and(|(root, id, done)| stamp.scope.path.to_str() == Some(&root)
                && id == id_bytes(&stamp.scope.id)
                && done == completed),
            "Stale or incomplete index generation"
        );
        Ok(())
    }
}

pub(super) fn safe_relative(path: &str) -> bool {
    !path.is_empty()
        && path.len() <= 32_768
        && path.split('/').all(|part| {
            !matches!(part, "" | "." | "..")
                && !part.contains(['\\', ':', '\0'])
                && !part.ends_with(['.', ' '])
        })
}
fn id_bytes(id: &FileIdentity) -> [u8; 24] {
    let mut bytes = [0u8; 24];
    bytes[..8].copy_from_slice(&id.volume.to_le_bytes());
    bytes[8..].copy_from_slice(&id.file.to_le_bytes());
    bytes
}
fn parse_id(bytes: &[u8]) -> Result<FileIdentity> {
    ensure!(bytes.len() == 24, "Invalid index identity");
    Ok(FileIdentity {
        volume: u64::from_le_bytes(bytes[..8].try_into()?),
        file: u128::from_le_bytes(bytes[8..].try_into()?),
    })
}
fn plain_file(meta: &std::fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const REPARSE_POINT: u32 = 0x400;
        if meta.file_attributes() & REPARSE_POINT != 0 {
            return false;
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if meta.nlink() != 1 {
            return false;
        }
    }
    meta.is_file() && !meta.file_type().is_symlink()
}

#[cfg(test)]
mod tests {
    use super::*;
    fn scope() -> Result<(tempfile::TempDir, Scope)> {
        let root = tempfile::tempdir()?;
        let path = root.path().to_owned();
        let id =
            fyler_fsops::catalog::current_root_identity(&path).context("Missing generated root")?;
        Ok((root, Scope { path, id }))
    }

    #[test]
    fn reopens_disposable_cache_without_publishing_a_prior_session() -> Result<()> {
        let cache = tempfile::tempdir()?;
        let (_fixture, root) = scope()?;
        let mut store = Store::open(cache.path())?;
        let build = store.start(root.clone())?;
        let item = Leaf {
            relative: "資料.txt".into(),
            kind: EntryKind::File,
            id: root.id.clone(),
        };
        store.append(&build, &[item])?;
        assert!(store.page(&build.0, "").is_err());
        let stamp = store.seal(build)?;
        assert_eq!(store.page(&stamp, "")?[0].relative, "資料.txt");
        let mut restarted = Store::open(cache.path())?;
        assert!(restarted.page(&stamp, "").is_err());
        assert!(restarted.trim_one(&[])?);
        assert!(restarted.trim_one(&[])?);
        assert!(!restarted.trim_one(&[])?);
        assert!(store.page(&stamp, "").is_err());
        let other = restarted.start(root.clone())?;
        let stamp = restarted.seal(other)?;
        assert!(restarted.page(&stamp, "")?.is_empty());
        assert!(!restarted.trim_one(&[&stamp])?);
        Ok(())
    }

    #[test]
    fn invalid_leaf_rolls_back_whole_chunk_and_existing_database_is_not_consumed() -> Result<()> {
        let cache = tempfile::tempdir()?;
        let (_fixture, root) = scope()?;
        let mut storage = Store::open(cache.path())?;
        let build = storage.start(root.clone())?;
        let file = |name: &str| Leaf {
            relative: name.into(),
            kind: EntryKind::File,
            id: root.id.clone(),
        };
        assert!(
            storage
                .append(&build, &[file("valid.txt"), file("../other")])
                .is_err()
        );
        let complete = storage.seal(build)?;
        assert!(storage.page(&complete, "")?.is_empty());

        let other = tempfile::tempdir()?;
        let db = Connection::open(other.path().join(CACHE_FILE))?;
        db.execute("CREATE TABLE preserved(id INTEGER)", [])?;
        assert!(Store::open(other.path()).is_err());
        let existing: i64 = db.query_row(
            "SELECT count(*) FROM sqlite_schema WHERE name='preserved'",
            [],
            |r| r.get(0),
        )?;
        assert_eq!(existing, 1);
        Ok(())
    }
}
