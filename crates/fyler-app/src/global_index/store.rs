//! Disposable index storage. An on-disk generation never proves freshness:
//! only the live caller can promote a completed build to a session token.
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, ensure};
use fyler_core::{tree::EntryKind, undo::FileIdentity};
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};

pub(super) const CHUNK: usize = 256;
const LEGACY_ID: i64 = 0x46594958; // FYIX, former combined store.
const LEGACY: &str = "filename-v1.sqlite3";
const POLICY_ID: i64 = 0x46594950; // FYIP
const POLICY: &str = "filename-policy-v1.sqlite3";
const POLICY_ESTABLISHED: &str = "filename-policy-established-v1";
const CANDIDATE_ID: i64 = 0x46594943; // FYIC
const CANDIDATES: [&str; 3] = [
    "filename-candidates-v3.sqlite3",
    "filename-candidates-v3-rebuild-1.sqlite3",
    "filename-candidates-v3-rebuild-2.sqlite3",
];
const EXCLUSION_SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS exclusion (
    path TEXT PRIMARY KEY,
    root TEXT NOT NULL,
    identity BLOB NOT NULL,
    volume TEXT
) STRICT, WITHOUT ROWID;";
const REGISTRATION_SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS registered_scope (
    root TEXT PRIMARY KEY,
    identity BLOB NOT NULL,
    volume TEXT
) STRICT, WITHOUT ROWID;";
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
    name_key TEXT NOT NULL COLLATE BINARY,
    directory INTEGER NOT NULL CHECK(directory IN(0,1)),
    identity BLOB NOT NULL,
    PRIMARY KEY(generation,relative)
) STRICT, WITHOUT ROWID;
CREATE INDEX leaf_name ON leaf(generation,name_key,relative);";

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
impl Stamp {
    pub(super) fn generation(&self) -> i64 {
        self.generation
    }
}
pub(super) struct Build(Stamp);
pub(super) struct Store {
    db: Connection,
    policy: Connection,
    session: Arc<()>,
}

impl Store {
    /// Candidate contents are disposable. Privacy policy cannot be invented
    /// from a missing/broken table or stale fallback. Neither file is a
    /// credential, a preview, or the authority for live candidate freshness.
    pub(super) fn open(cache: &Path) -> Result<Self> {
        ensure!(
            cache.is_absolute() && fyler_fsops::catalog::current_root_identity(cache).is_some(),
            "Index cache directory unavailable"
        );
        let slots = CANDIDATES
            .iter()
            .map(|name| checked_db_path(cache, name))
            .collect::<Result<Vec<_>>>()?;
        let current = slots.iter().rposition(|(_, exists)| *exists);
        let policy = open_policy(cache, current.is_some())?;
        let first = current.unwrap_or(0);
        for (path, exists) in &slots[first..] {
            match open_candidates(cache, path, *exists) {
                Ok(db) => {
                    return Ok(Self {
                        db,
                        policy,
                        session: Arc::new(()),
                    });
                }
                Err(error) if *exists && candidate_corruption(&error) => (),
                Err(error) => return Err(error),
            }
        }
        anyhow::bail!(
            "All bounded filename-index recovery slots are unavailable; private policy was preserved"
        )
    }

    /// Per-session circuit breaker, not a signed-off disk budget.
    pub(super) fn limit_growth(&self, bytes: u64) -> Result<()> {
        let page: u64 = u64::try_from(self.db.pragma_query_value::<i64, _>(
            None,
            "page_size",
            |r| r.get(0),
        )?)?;
        ensure!(page != 0, "Invalid index page size");
        self.db
            .pragma_update(None, "max_page_count", i64::try_from(bytes / page)?)?;
        Ok(())
    }

    pub(super) fn register(&mut self, root: &fyler_fsops::index_io::IndexRoot) -> Result<()> {
        let key = root
            .path
            .to_str()
            .context("Registered scope path is not Unicode")?;
        let volume = root.volume.as_ref().and_then(|v| v.to_str());
        let tx = self
            .policy
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let count: i64 = tx.query_row(
            "SELECT count(*) FROM registered_scope WHERE root<>?",
            [key],
            |r| r.get(0),
        )?;
        ensure!(count < 16, "Index registration slots are full");
        tx.execute(
            "INSERT INTO registered_scope VALUES(?,?,?) ON CONFLICT(root) DO
             UPDATE SET identity=excluded.identity,volume=excluded.volume",
            params![key, id_bytes(&root.identity), volume],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub(super) fn unregister(&mut self, path: &str) -> Result<bool> {
        Ok(self
            .policy
            .execute("DELETE FROM registered_scope WHERE root=?", [path])?
            != 0)
    }

    pub(super) fn registrations(&self) -> Result<Vec<fyler_fsops::index_io::IndexRoot>> {
        read_registrations(&self.policy)
    }

    pub(super) fn exclude(&mut self, rule: &super::exclusion::Rule) -> Result<()> {
        let key = rule
            .path
            .to_str()
            .context("Exclusion path is not Unicode")?;
        let root = rule
            .scope
            .path
            .to_str()
            .context("Exclusion scope is not Unicode")?;
        let volume = rule.scope.volume.as_ref().and_then(|v| v.to_str());
        let tx = self
            .policy
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let count: i64 =
            tx.query_row("SELECT count(*) FROM exclusion WHERE path<>?", [key], |r| {
                r.get(0)
            })?;
        ensure!(count < 128, "Exclusion list is full");
        tx.execute(
            "INSERT INTO exclusion VALUES(?,?,?,?) ON CONFLICT(path) DO
            UPDATE SET root=excluded.root,identity=excluded.identity,volume=excluded.volume",
            params![key, root, id_bytes(&rule.scope.identity), volume],
        )?;
        tx.commit()?;
        Ok(())
    }
    pub(super) fn include(&mut self, path: &Path) -> Result<bool> {
        let key = path.to_str().context("Exclusion path is not Unicode")?;
        Ok(self
            .policy
            .execute("DELETE FROM exclusion WHERE path=?", [key])?
            != 0)
    }
    pub(super) fn exclusions(&self) -> Result<Vec<super::exclusion::Rule>> {
        read_exclusions(&self.policy)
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
            let mut q = tx.prepare_cached("INSERT INTO leaf VALUES(?,?,?,?,?)")?;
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
                    leaf.relative
                        .rsplit('/')
                        .next()
                        .unwrap_or_default()
                        .to_lowercase(),
                    i64::from(leaf.kind == EntryKind::Dir),
                    id_bytes(&leaf.id)
                ])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub(super) fn leaf(&self, stamp: &Stamp, relative: &str) -> Result<Option<Leaf>> {
        self.check(stamp, true)?;
        let found: Option<(bool, Vec<u8>)> = self
            .db
            .query_row(
                "SELECT directory,identity FROM leaf WHERE generation=? AND relative=?",
                params![stamp.generation, relative],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        found
            .map(|(directory, bytes)| {
                Ok(Leaf {
                    relative: relative.to_owned(),
                    kind: if directory {
                        EntryKind::Dir
                    } else {
                        EntryKind::File
                    },
                    id: parse_id(&bytes)?,
                })
            })
            .transpose()
    }

    pub(super) fn reconcile(
        &mut self,
        stamp: &Stamp,
        changes: &[(String, Option<FileIdentity>)],
        verify: impl FnOnce() -> Result<()>,
    ) -> Result<()> {
        self.check(stamp, true)?;
        ensure!(
            changes.len() <= 128,
            "Too many unverified index notifications"
        );
        let tx = self
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        {
            let mut remove = tx.prepare_cached(
                "DELETE FROM leaf WHERE generation=? AND relative=? AND directory=0",
            )?;
            let mut add = tx.prepare_cached("INSERT INTO leaf VALUES(?,?,?,0,?)")?;
            for (relative, id) in changes {
                ensure!(safe_relative(relative), "Invalid incremental path");
                let directory: Option<bool> = tx
                    .query_row(
                        "SELECT directory FROM leaf WHERE generation=? AND relative=?",
                        params![stamp.generation, relative],
                        |r| r.get(0),
                    )
                    .optional()?;
                ensure!(
                    directory != Some(true),
                    "Directory notification requires a full rebuild"
                );
                remove.execute(params![stamp.generation, relative])?;
                if let Some(id) = id {
                    let key = relative
                        .rsplit('/')
                        .next()
                        .unwrap_or_default()
                        .to_lowercase();
                    add.execute(params![stamp.generation, relative, key, id_bytes(id)])?;
                }
            }
        }
        verify()?;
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

    pub(super) fn page(&self, live: &Stamp, after: &str, name: Option<&str>) -> Result<Vec<Leaf>> {
        self.check(live, true)?;
        let mut q = self.db.prepare_cached(if name.is_some() {
            "SELECT relative,directory,identity FROM leaf
             WHERE generation=?1 AND relative>?2 AND name_key=?4 ORDER BY relative LIMIT ?3"
        } else {
            "SELECT relative,directory,identity FROM leaf
             WHERE generation=?1 AND relative>?2 ORDER BY relative LIMIT ?3"
        })?;
        let limit = i64::try_from(CHUNK)?;
        let mut rows = if let Some(name) = name {
            q.query(params![live.generation, after, limit, name])?
        } else {
            q.query(params![live.generation, after, limit])?
        };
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

#[derive(Debug)]
struct DamagedCandidates;
impl std::fmt::Display for DamagedCandidates {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Disposable SQLite candidate data is damaged")
    }
}
impl std::error::Error for DamagedCandidates {}

fn candidate_corruption(err: &anyhow::Error) -> bool {
    err.is::<DamagedCandidates>()
        || err.downcast_ref::<rusqlite::Error>().is_some_and(|e| {
            matches!(e, rusqlite::Error::SqliteFailure(error, _) if matches!(error.code,
            rusqlite::ErrorCode::DatabaseCorrupt | rusqlite::ErrorCode::NotADatabase))
        })
}

fn owned_file(cache: &Path, name: &str) -> Result<(PathBuf, bool)> {
    let path = cache.join(name);
    match std::fs::symlink_metadata(&path) {
        Ok(meta) => {
            ensure!(
                plain_file(&meta),
                "Index file is not an ordinary private file"
            );
            #[cfg(windows)]
            ensure!(
                fyler_fsops::index_io::single_cache_file(&path)?,
                "Index file is linked"
            );
            Ok((path, true))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok((path, false)),
        Err(error) => Err(error.into()),
    }
}

fn checked_db_path(cache: &Path, name: &str) -> Result<(PathBuf, bool)> {
    for suffix in ["-journal", "-wal", "-shm"] {
        owned_file(cache, &format!("{name}{suffix}"))?;
    }
    owned_file(cache, name)
}

fn private_connection(path: &Path, create: bool, writable: bool) -> Result<Connection> {
    let flags = if writable {
        OpenFlags::SQLITE_OPEN_READ_WRITE
    } else {
        OpenFlags::SQLITE_OPEN_READ_ONLY
    };
    let create = if create {
        OpenFlags::SQLITE_OPEN_CREATE
    } else {
        OpenFlags::empty()
    };
    let db = Connection::open_with_flags(path, flags | create | OpenFlags::SQLITE_OPEN_NOFOLLOW)?;
    db.busy_timeout(std::time::Duration::ZERO)?;
    db.execute_batch(
        "PRAGMA trusted_schema=OFF; PRAGMA temp_store=MEMORY; PRAGMA cache_size=-4096;",
    )?;
    Ok(db)
}

fn fingerprint(db: &Connection) -> Result<(i64, i64)> {
    Ok((
        db.pragma_query_value(None, "application_id", |r| r.get(0))?,
        db.pragma_query_value(None, "user_version", |r| r.get(0))?,
    ))
}

fn has_table(db: &Connection, name: &str) -> Result<bool> {
    Ok(db
        .query_row(
            "SELECT type='table' FROM sqlite_schema WHERE name=?1",
            [name],
            |row| row.get::<_, bool>(0),
        )
        .optional()?
        .unwrap_or(false))
}

fn no_objects(db: &Connection) -> Result<bool> {
    Ok(db.query_row("SELECT count(*)=0 FROM sqlite_schema", [], |row| row.get(0))?)
}

fn open_policy(cache: &Path, any_candidates: bool) -> Result<Connection> {
    let (marker, marked) = owned_file(cache, POLICY_ESTABLISHED)?;
    let (path, exists) = checked_db_path(cache, POLICY)?;
    let mut policy = if exists {
        private_connection(&path, false, true)?
    } else {
        ensure!(
            !marked && !any_candidates,
            "Saved filename index privacy policy is missing"
        );
        private_connection(&path, true, true)?
    };
    let tx = policy.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    match fingerprint(&tx)? {
        (POLICY_ID, 1) => {
            // Even if the policy was published just before an interrupted
            // first open, a complete policy takes precedence over legacy.
            read_registrations(&tx)?;
            read_exclusions(&tx)?;
        }
        (0, 0) if !marked && !any_candidates && no_objects(&tx)? => {
            let (legacy, exists) = checked_db_path(cache, LEGACY)?;
            let (roots, rules) = if exists {
                let legacy = private_connection(&legacy, false, false)?;
                let (_, version) = match fingerprint(&legacy)? {
                    pair @ (LEGACY_ID, 1 | 2) => pair,
                    _ => anyhow::bail!("Cannot authenticate the legacy filename index policy"),
                };
                let excluded = if version == 1 {
                    ensure!(
                        !has_table(&legacy, "exclusion")?,
                        "Unexpected legacy exclusion table"
                    );
                    vec![]
                } else {
                    read_exclusions(&legacy)?
                };
                (read_registrations(&legacy)?, excluded)
            } else {
                (vec![], vec![])
            };
            tx.execute_batch(REGISTRATION_SCHEMA)?;
            tx.execute_batch(EXCLUSION_SCHEMA)?;
            for root in roots {
                tx.execute(
                    "INSERT INTO registered_scope VALUES(?,?,?)",
                    params![
                        root.path.to_str().context("Invalid legacy scope path")?,
                        id_bytes(&root.identity),
                        root.volume.as_ref().and_then(|volume| volume.to_str()),
                    ],
                )?;
            }
            for rule in rules {
                tx.execute(
                    "INSERT INTO exclusion VALUES(?,?,?,?)",
                    params![
                        rule.path
                            .to_str()
                            .context("Invalid legacy exclusion path")?,
                        rule.scope
                            .path
                            .to_str()
                            .context("Invalid legacy exclusion scope")?,
                        id_bytes(&rule.scope.identity),
                        rule.scope
                            .volume
                            .as_ref()
                            .and_then(|volume| volume.to_str()),
                    ],
                )?;
            }
            tx.pragma_update(None, "application_id", POLICY_ID)?;
            tx.pragma_update(None, "user_version", 1)?;
        }
        _ => anyhow::bail!("Cannot verify the saved filename index privacy policy"),
    }
    tx.commit()?;
    if !marked {
        match std::fs::File::create_new(&marker) {
            Ok(file) => file.sync_all()?,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                ensure!(
                    owned_file(cache, POLICY_ESTABLISHED)?.1,
                    "Filename index policy marker disappeared"
                );
            }
            Err(error) => return Err(error.into()),
        }
    }
    Ok(policy)
}

fn open_candidates(cache: &Path, path: &Path, exists: bool) -> Result<Connection> {
    let mut db = private_connection(path, !exists, true)?;
    let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    match fingerprint(&tx)? {
        (0, 0) if no_objects(&tx)? => {
            tx.execute_batch(SCHEMA)?;
            tx.pragma_update(None, "application_id", CANDIDATE_ID)?;
            tx.pragma_update(None, "user_version", 1)?;
        }
        (CANDIDATE_ID, 1) => {
            // This worker starts only after the input window is usable. On
            // opening an existing candidate store, catch damaged pages even
            // if the schema and header still parse. Never read old results.
            let check: String = tx.query_row("PRAGMA quick_check(1)", [], |r| r.get(0))?;
            if check != "ok" {
                return Err(DamagedCandidates.into());
            }
            let name_key: bool = tx.query_row(
                "SELECT count(*)=1 FROM sqlite_schema
                WHERE name='leaf_name' AND type='index' AND tbl_name='leaf'",
                [],
                |row| row.get(0),
            )?;
            if !has_table(&tx, "scope")? || !has_table(&tx, "leaf")? || !name_key {
                #[cfg(windows)]
                {
                    let free = fyler_fsops::index_io::local_cache_available(cache)?;
                    let needed = std::fs::metadata(path)?
                        .len()
                        .saturating_mul(2)
                        .saturating_add(256 * 1024 * 1024);
                    ensure!(
                        free >= needed,
                        "Insufficient space for safe filename-index repair"
                    );
                }
                tx.execute_batch("DROP TABLE IF EXISTS leaf; DROP TABLE IF EXISTS scope;")?;
                tx.execute_batch(SCHEMA)?;
            }
        }
        _ => anyhow::bail!("An unrelated database occupies the filename candidate slot"),
    }
    #[cfg(not(windows))]
    let _ = cache;
    tx.commit()?;
    Ok(db)
}

fn read_registrations(db: &Connection) -> Result<Vec<fyler_fsops::index_io::IndexRoot>> {
    let mut q =
        db.prepare("SELECT root,identity,volume FROM registered_scope ORDER BY root LIMIT 17")?;
    let mut rows = q.query([])?;
    let mut roots = Vec::new();
    while let Some(row) = rows.next()? {
        ensure!(roots.len() < 16, "Too many index registrations");
        let key: String = row.get(0)?;
        let path =
            fyler_fsops::index_io::explicit_path(&key).context("Invalid registered scope")?;
        roots.push(fyler_fsops::index_io::IndexRoot {
            path,
            identity: parse_id(&row.get::<_, Vec<u8>>(1)?)?,
            volume: row.get::<_, Option<String>>(2)?.map(PathBuf::from),
        });
    }
    Ok(roots)
}

fn read_exclusions(db: &Connection) -> Result<Vec<super::exclusion::Rule>> {
    let mut q =
        db.prepare("SELECT path,root,identity,volume FROM exclusion ORDER BY path LIMIT 129")?;
    let mut rows = q.query([])?;
    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        let path = PathBuf::from(row.get::<_, String>(0)?);
        let bound = PathBuf::from(row.get::<_, String>(1)?);
        ensure!(
            path.is_absolute()
                && bound.is_absolute()
                && fyler_fsops::index_io::within_path(&path, &bound)
                && out.len() < 128,
            "Invalid or excessive filename-index exclusions"
        );
        out.push(super::exclusion::Rule {
            path,
            scope: fyler_fsops::index_io::IndexRoot {
                path: bound,
                identity: parse_id(&row.get::<_, Vec<u8>>(2)?)?,
                volume: row.get::<_, Option<String>>(3)?.map(PathBuf::from),
            },
        });
    }
    Ok(out)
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
        assert!(store.page(&build.0, "", None).is_err());
        let stamp = store.seal(build)?;
        assert_eq!(
            store.page(&stamp, "", Some("資料.txt"))?[0].relative,
            "資料.txt"
        );
        assert!(store.page(&stamp, "", Some("different.txt"))?.is_empty());
        let mut restarted = Store::open(cache.path())?;
        assert!(restarted.page(&stamp, "", None).is_err());
        assert!(restarted.trim_one(&[])?);
        assert!(restarted.trim_one(&[])?);
        assert!(!restarted.trim_one(&[])?);
        assert!(store.page(&stamp, "", None).is_err());
        let other = restarted.start(root.clone())?;
        let stamp = restarted.seal(other)?;
        assert!(restarted.page(&stamp, "", None)?.is_empty());
        assert!(!restarted.trim_one(&[&stamp])?);
        Ok(())
    }

    #[test]
    fn cache_shape_can_be_rebuilt_but_missing_privacy_policy_cannot_be_invented() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (root, scope) = scope()?;
        let mut db = Store::open(dir.path())?;
        let rule = super::super::exclusion::Rule {
            path: root.path().join("generated-excluded"),
            scope: fyler_fsops::index_io::IndexRoot {
                path: root.path().to_owned(),
                identity: scope.id.clone(),
                volume: None,
            },
        };
        db.exclude(&rule)?;
        let old = db.start(scope.clone())?;
        db.append(
            &old,
            &[Leaf {
                relative: "old.txt".into(),
                kind: EntryKind::File,
                id: scope.id.clone(),
            }],
        )?;
        let old = db.seal(old)?;
        db.db.execute_batch("DROP INDEX leaf_name;")?;
        drop(db);
        let db = Store::open(dir.path())?;
        assert_eq!(db.exclusions()?, [rule]);
        assert!(db.page(&old, "", None).is_err());
        let candidates: i64 = db
            .db
            .query_row("SELECT count(*) FROM leaf", [], |row| row.get(0))?;
        assert_eq!(candidates, 0);
        db.policy.execute_batch("DROP TABLE exclusion;")?;
        drop(db);
        assert!(Store::open(dir.path()).is_err());
        let raw = Connection::open(dir.path().join(POLICY))?;
        let still_missing: i64 = raw.query_row(
            "SELECT count(*) FROM sqlite_schema WHERE name='exclusion'",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(still_missing, 0);
        Ok(())
    }

    #[test]
    fn heavily_damaged_candidates_rebuild_without_touching_routes_or_exclusions() -> Result<()> {
        let home = tempfile::tempdir()?;
        let (directory, source) = scope()?;
        let mut store = Store::open(home.path())?;
        let exclusion = super::super::exclusion::Rule {
            path: directory.path().join("private"),
            scope: fyler_fsops::index_io::IndexRoot {
                path: directory.path().to_owned(),
                identity: source.id.clone(),
                volume: None,
            },
        };
        let registration = fyler_fsops::index_io::IndexRoot {
            path: PathBuf::from(r"R:\generated-never-opened"),
            identity: FileIdentity {
                volume: 47,
                file: 91,
            },
            volume: Some(PathBuf::from("fixture-volume")),
        };
        store.exclude(&exclusion)?;
        store.register(&registration)?;
        let build = store.start(source)?;
        let old = store.seal(build)?;
        drop(store);

        let malformed = b"generated invalid bytes; preserve the physical file";
        let primary = home.path().join(CANDIDATES[0]);
        std::fs::write(&primary, malformed)?;
        let store = Store::open(home.path())?;
        assert!(home.path().join(CANDIDATES[1]).is_file());
        assert_eq!(std::fs::read(primary)?, malformed);
        assert_eq!(store.exclusions()?, [exclusion]);
        assert_eq!(store.registrations()?, [registration]);
        assert!(store.page(&old, "", None).is_err());
        drop(store);

        // The two recovery slots are bounded; never delete evidence or fall
        // back to a stale prior route list to make a successful result.
        for slot in [CANDIDATES[1], CANDIDATES[2]] {
            std::fs::write(home.path().join(slot), malformed)?;
        }
        assert!(Store::open(home.path()).is_err());
        Ok(())
    }

    #[test]
    fn legacy_policy_migrates_once_and_is_never_reimported_after_loss() -> Result<()> {
        let home = tempfile::tempdir()?;
        let (directory, source) = scope()?;
        let path = home.path().join(LEGACY);
        let old = Connection::open(&path)?;
        old.pragma_update(None, "application_id", LEGACY_ID)?;
        old.pragma_update(None, "user_version", 2)?;
        old.execute_batch(SCHEMA)?;
        old.execute_batch(EXCLUSION_SCHEMA)?;
        old.execute_batch(REGISTRATION_SCHEMA)?;
        let excluded = directory.path().join("legacy-private");
        old.execute(
            "INSERT INTO exclusion VALUES(?1,?2,?3,NULL)",
            params![
                excluded.to_str(),
                directory.path().to_str(),
                id_bytes(&source.id)
            ],
        )?;
        drop(old);
        let mut store = Store::open(home.path())?;
        assert_eq!(store.exclusions()?[0].path, excluded);
        assert!(home.path().join(POLICY_ESTABLISHED).is_file());
        assert!(store.include(&excluded)?);
        drop(store);

        // The previous format's unchanged rule list is not a valid fallback
        // for the current policy, which has since been edited.
        let current = Store::open(home.path())?;
        assert!(current.exclusions()?.is_empty());
        drop(current);
        std::fs::remove_file(home.path().join(POLICY))?;
        assert!(Store::open(home.path()).is_err());
        assert!(!home.path().join(POLICY).exists());
        assert!(path.is_file());
        Ok(())
    }

    #[test]
    fn unrelated_or_transiently_locked_db_does_not_start_a_fallback_scan() -> Result<()> {
        let home = tempfile::tempdir()?;
        let store = Store::open(home.path())?;
        let mut concurrent = Connection::open(home.path().join(CANDIDATES[0]))?;
        let lock =
            concurrent.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        assert!(Store::open(home.path()).is_err());
        assert!(!home.path().join(CANDIDATES[1]).exists());
        drop(lock);
        drop(store);
        concurrent.execute_batch("PRAGMA application_id=123; PRAGMA user_version=31;")?;
        drop(concurrent);
        assert!(Store::open(home.path()).is_err());
        assert!(!home.path().join(CANDIDATES[1]).exists());
        Ok(())
    }

    #[test]
    fn interrupted_delta_cannot_publish_a_partially_reconciled_database() -> Result<()> {
        let cache = tempfile::tempdir()?;
        let (_folder, root) = scope()?;
        let mut storage = Store::open(cache.path())?;
        let build = storage.start(root.clone())?;
        storage.append(
            &build,
            &[Leaf {
                relative: "old.txt".into(),
                kind: EntryKind::File,
                id: root.id.clone(),
            }],
        )?;
        let stamp = storage.seal(build)?;
        let changes = [("old.txt".into(), None), ("new.txt".into(), Some(root.id))];
        assert!(
            storage
                .reconcile(&stamp, &changes, || anyhow::bail!("Interrupted evidence"))
                .is_err()
        );
        assert!(storage.leaf(&stamp, "old.txt")?.is_some());
        assert!(storage.leaf(&stamp, "new.txt")?.is_none());
        Ok(())
    }

    #[test]
    fn registration_is_explicit_and_keeps_original_volume_identity() -> Result<()> {
        let cache = tempfile::tempdir()?;
        let mut store = Store::open(cache.path())?;
        assert!(store.registrations()?.is_empty());
        let root = fyler_fsops::index_io::IndexRoot {
            path: PathBuf::from(r"R:\this-generated-registration-is-never-opened"),
            identity: FileIdentity { volume: 7, file: 9 },
            volume: Some(PathBuf::from("generated-device")),
        };
        store.register(&root)?;
        let mut reopened = Store::open(cache.path())?;
        assert_eq!(
            reopened.registrations()?.as_slice(),
            std::slice::from_ref(&root)
        );
        assert!(reopened.unregister(root.path.to_str().unwrap())?);
        assert!(reopened.registrations()?.is_empty());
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
        assert!(storage.page(&complete, "", None)?.is_empty());

        let other = tempfile::tempdir()?;
        let db = Connection::open(other.path().join(LEGACY))?;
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
