//! Disposable index storage. An on-disk generation never proves freshness:
//! only the live caller can promote a completed build to a session token.
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, ensure};
use fyler_core::{fileinfo::EntryMeta, tree::EntryKind, undo::FileIdentity};
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
#[cfg(test)]
use std::time::Duration;
use std::time::{SystemTime, UNIX_EPOCH};

pub(super) const CHUNK: usize = 256;
const LEGACY_ID: i64 = 0x46594958; // FYIX, former combined store.
const LEGACY: &str = "filename-v1.sqlite3";
const POLICY_ID: i64 = 0x46594950; // FYIP
const POLICY: &str = "filename-policy-v1.sqlite3";
const POLICY_ESTABLISHED: &str = "filename-policy-established-v1";
const CANDIDATE_ID: i64 = 0x46594943; // FYIC
const CANDIDATE_SCHEMA_VERSION: i64 = 5;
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
    done INTEGER NOT NULL CHECK(done IN(0,1)),
    policy BLOB,
    journal BLOB CHECK(journal IS NULL OR length(journal)=8),
    next INTEGER,
    inaccessible BLOB CHECK(inaccessible IS NULL OR length(inaccessible)=8),
    CHECK((policy IS NULL AND journal IS NULL AND next IS NULL AND inaccessible IS NULL)
       OR (policy IS NOT NULL AND journal IS NOT NULL AND next IS NOT NULL AND inaccessible IS NOT NULL))
) STRICT;
CREATE TABLE leaf (
    generation INTEGER NOT NULL,
    relative TEXT NOT NULL COLLATE BINARY,
    name_key TEXT NOT NULL COLLATE BINARY,
    kind INTEGER NOT NULL CHECK(kind IN(0,1,2)),
    identity BLOB NOT NULL,
    meta BLOB NOT NULL CHECK(length(meta)=45),
    PRIMARY KEY(generation,relative)
) STRICT, WITHOUT ROWID;
CREATE INDEX leaf_directory_identity ON leaf(generation,identity) WHERE kind=1;";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Space {
    pub(super) bytes: u64,
    pub(super) reusable: u64,
    pub(super) limit: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Scope {
    pub(super) path: PathBuf,
    pub(super) id: FileIdentity,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Leaf {
    pub(super) relative: String,
    pub(super) kind: EntryKind,
    pub(super) id: FileIdentity,
    pub(super) meta: EntryMeta,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Candidate {
    pub(super) relative: Arc<str>,
    pub(super) kind: EntryKind,
}

#[derive(Clone, Default)]
pub(super) struct Candidates {
    chunks: Vec<Arc<Vec<Candidate>>>,
    len: usize,
}

impl Candidates {
    pub(super) fn len(&self) -> usize {
        self.len
    }

    pub(super) fn get(&self, index: usize) -> &Candidate {
        &self.chunks[index / CHUNK][index % CHUNK]
    }

    fn slot(&mut self, index: usize) -> &mut Candidate {
        &mut Arc::make_mut(&mut self.chunks[index / CHUNK])[index % CHUNK]
    }
}

#[derive(Default)]
struct Resident {
    rows: Arc<Candidates>,
    positions: BTreeMap<Arc<str>, usize>,
}

impl Resident {
    fn insert(&mut self, relative: &str, kind: EntryKind) {
        let rows = Arc::make_mut(&mut self.rows);
        if let Some(&index) = self.positions.get(relative) {
            rows.slot(index).kind = kind;
            return;
        }
        let relative = Arc::<str>::from(relative);
        self.positions.insert(relative.clone(), rows.len);
        if rows.len.is_multiple_of(CHUNK) {
            rows.chunks.push(Arc::new(Vec::with_capacity(CHUNK)));
        }
        Arc::make_mut(rows.chunks.last_mut().unwrap()).push(Candidate { relative, kind });
        rows.len += 1;
    }

    fn remove(&mut self, relative: &str) {
        let Some(index) = self.positions.remove(relative) else {
            return;
        };
        let rows = Arc::make_mut(&mut self.rows);
        let chunk = Arc::make_mut(rows.chunks.last_mut().unwrap());
        let last = chunk.pop().unwrap();
        if chunk.is_empty() {
            rows.chunks.pop();
        }
        rows.len -= 1;
        if index != rows.len {
            *self.positions.get_mut(&last.relative).unwrap() = index;
            *rows.slot(index) = last;
        }
    }

    fn remove_tree(&mut self, relative: &str) {
        self.remove(relative);
        let prefix = format!("{relative}/");
        while let Some((key, _)) = self
            .positions
            .range::<str, _>((
                std::ops::Bound::Included(prefix.as_str()),
                std::ops::Bound::Unbounded,
            ))
            .next()
        {
            if !key.starts_with(&prefix) {
                break;
            }
            self.remove(&key.clone());
        }
    }
}
#[derive(Clone)]
pub(super) struct Stamp {
    owner: Arc<()>,
    generation: i64,
    partial: bool,
    checkpointed: bool,
    pub(super) scope: Scope,
}
impl Stamp {
    #[cfg(test)]
    pub(super) fn generation(&self) -> i64 {
        self.generation
    }
}
pub(super) struct Build(Stamp);
pub(super) enum Update<'a> {
    Building(&'a Build),
    Published(&'a Stamp),
}
pub(super) struct Store {
    db: Connection,
    policy: Connection,
    session: Arc<()>,
    candidates: RefCell<BTreeMap<i64, Resident>>,
    retired: RefCell<BTreeSet<i64>>,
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
                        candidates: RefCell::new(BTreeMap::new()),
                        retired: RefCell::new(BTreeSet::new()),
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

    /// Set a storage ceiling based on currently available disk space.
    pub(super) fn configure_space(&self, available: u64, reserve: u64) -> Result<Space> {
        let page_size = pragma_u64(&self.db, "page_size")?;
        let page_count = pragma_u64(&self.db, "page_count")?;
        ensure!(page_size != 0, "Invalid index page size");
        ensure!(page_count <= 4_294_967_294, "Invalid index page count");
        let growth_pages = available.saturating_sub(reserve) / page_size;
        let max_pages = page_count.saturating_add(growth_pages).min(4_294_967_294);
        let requested = i64::try_from(max_pages)?;
        let applied: i64 =
            self.db
                .query_row(&format!("PRAGMA max_page_count={requested}"), [], |row| {
                    row.get(0)
                })?;
        ensure!(
            u64::try_from(applied)? == max_pages,
            "Could not apply filename-index storage limit"
        );
        ensure!(
            pragma_u64(&self.db, "max_page_count")? == max_pages,
            "Could not verify filename-index storage limit"
        );
        self.space()
    }

    pub(super) fn space(&self) -> Result<Space> {
        let page_size = pragma_u64(&self.db, "page_size")?;
        let pages = pragma_u64(&self.db, "page_count")?;
        let reusable_pages = pragma_u64(&self.db, "freelist_count")?;
        let limit_pages = pragma_u64(&self.db, "max_page_count")?;
        Ok(Space {
            bytes: pages.saturating_mul(page_size),
            reusable: reusable_pages.saturating_mul(page_size),
            limit: limit_pages.saturating_mul(page_size),
        })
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

    /// Release prepared statements and SQLite page caches before the worker idles.
    pub(super) fn release_memory(&self) -> Result<()> {
        self.db.flush_prepared_statement_cache();
        self.policy.flush_prepared_statement_cache();
        self.db.execute_batch("PRAGMA shrink_memory;")?;
        self.policy.execute_batch("PRAGMA shrink_memory;")?;
        self.candidates.borrow_mut().clear();
        Ok(())
    }

    /// Drop at most 8192 discarded rows per call. Only the cache is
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
        // A partially trimmed generation can no longer prove its checkpoint.
        tx.execute(
            "UPDATE scope SET policy=NULL,journal=NULL,next=NULL,inaccessible=NULL
             WHERE generation=?",
            [id],
        )?;
        let n = tx.execute(
            "DELETE FROM leaf WHERE generation=?1 AND relative IN
             (SELECT relative FROM leaf WHERE generation=?1 ORDER BY relative LIMIT 8192)",
            [id],
        )?;
        if n == 0 {
            tx.execute("DELETE FROM scope WHERE generation=?", [id])?;
        }
        tx.commit()?;
        self.candidates.borrow_mut().remove(&id);
        if n == 0 {
            self.retired.borrow_mut().remove(&id);
        } else {
            self.retired.borrow_mut().insert(id);
        }
        Ok(true)
    }

    /// Reclaim the file's high-water mark when no generation remains. Startup
    /// never trusts a previous session, so this touches only disposable data
    /// and avoids a full VACUUM of either a live corpus or the policy store.
    pub(super) fn compact_empty_candidates(&self) -> Result<()> {
        let space = self.space()?;
        if space.reusable < 16 * 1024 * 1024 {
            return Ok(());
        }
        let empty: bool = self.db.query_row(
            "SELECT NOT EXISTS(SELECT 1 FROM scope) AND NOT EXISTS(SELECT 1 FROM leaf)",
            [],
            |r| r.get(0),
        )?;
        ensure!(empty, "Cannot compact candidates while generations exist");
        // VACUUM is transactional. The empty DB is small; checkpointing
        // truncates the WAL so the old high-water mark is actually returned.
        self.db.execute_batch("VACUUM;")?;
        let (busy, _, _): (i64, i64, i64) =
            self.db
                .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?))
                })?;
        ensure!(busy == 0, "Candidate checkpoint is busy");
        Ok(())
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
        let generation = self.db.last_insert_rowid();
        self.candidates
            .borrow_mut()
            .insert(generation, Resident::default());

        Ok(Build(Stamp {
            owner: self.session.clone(),
            generation,
            partial: false,
            checkpointed: false,
            scope,
        }))
    }
    #[cfg(any(test, all(windows, target_env = "msvc")))]
    pub(super) fn checkpoint(
        &mut self,
        stamp: &Stamp,
        policy: &[u8],
        journal: u64,
        next: i64,
        inaccessible: u64,
    ) -> Result<()> {
        ensure!(!stamp.partial, "Cannot checkpoint a partial index");
        self.check(stamp, true)?;
        let changed = self.db.execute(
            "UPDATE scope SET policy=?,journal=?,next=?,inaccessible=?
             WHERE generation=? AND done=1",
            params![
                policy,
                journal.to_be_bytes().as_slice(),
                next,
                inaccessible.to_be_bytes().as_slice(),
                stamp.generation
            ],
        )?;
        ensure!(changed == 1, "Index checkpoint is not current");
        Ok(())
    }

    #[cfg(any(test, all(windows, target_env = "msvc")))]
    pub(super) fn resume(
        &self,
        scope: &Scope,
        policy: &[u8],
    ) -> Result<Option<(Stamp, u64, i64, u64)>> {
        let root = scope
            .path
            .to_str()
            .context("Index scope path is not Unicode")?;
        let row = self
            .db
            .query_row(
                "SELECT generation,journal,next,inaccessible FROM scope
             WHERE root=? AND identity=? AND done=1 AND policy=?
               AND journal IS NOT NULL AND next IS NOT NULL AND inaccessible IS NOT NULL
             ORDER BY generation DESC LIMIT 1",
                params![root, id_bytes(&scope.id), policy],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()?;
        let Some((generation, journal, next, inaccessible)) = row else {
            return Ok(None);
        };
        Ok(Some((
            Stamp {
                owner: self.session.clone(),
                generation,
                partial: false,
                checkpointed: true,
                scope: scope.clone(),
            },
            u64::from_be_bytes(journal),
            next,
            u64::from_be_bytes(inaccessible),
        )))
    }

    #[cfg(any(test, all(windows, target_env = "msvc")))]
    pub(super) fn children(&self, stamp: &Stamp, parent: &str) -> Result<Vec<(String, u128)>> {
        self.check(stamp, true)?;
        ensure!(
            parent.is_empty() || safe_relative(parent),
            "Invalid parent path"
        );
        let prefix = if parent.is_empty() {
            String::new()
        } else {
            format!("{parent}/")
        };
        let upper = (!parent.is_empty()).then(|| format!("{parent}0"));
        let mut after = prefix.clone();
        let mut children = Vec::new();
        loop {
            let sql = if upper.is_some() {
                "SELECT relative,identity FROM leaf
                 WHERE generation=? AND relative>=? AND relative<?
                 ORDER BY relative"
            } else {
                "SELECT relative,identity FROM leaf
                 WHERE generation=? AND relative>=?
                 ORDER BY relative"
            };
            let mut query = self.db.prepare_cached(sql)?;
            let mut rows = if let Some(ref upper) = upper {
                query.query(params![stamp.generation, after, upper])?
            } else {
                query.query(params![stamp.generation, after])?
            };
            let mut next = None;
            while let Some(row) = rows.next()? {
                let relative: String = row.get(0)?;
                ensure!(safe_relative(&relative), "Invalid path in index");
                let remainder = relative
                    .strip_prefix(&prefix)
                    .context("Indexed path escaped parent range")?;
                if let Some((name, _)) = remainder.split_once('/') {
                    next = Some(format!("{prefix}{name}0"));
                    break;
                }
                children.push((relative, parse_id(row.get_ref(1)?.as_blob()?)?.file));
            }
            drop(rows);
            if let Some(next) = next {
                after = next;
            } else {
                break;
            }
        }
        Ok(children)
    }

    #[cfg(any(test, all(windows, target_env = "msvc")))]
    pub(super) fn directory(&self, stamp: &Stamp, frn: u64) -> Result<Option<String>> {
        self.check(stamp, true)?;
        let identity = FileIdentity {
            volume: stamp.scope.id.volume,
            file: frn.into(),
        };
        Ok(self
            .db
            .prepare_cached(
                "SELECT relative FROM leaf
             WHERE generation=? AND kind=1 AND identity=? LIMIT 1",
            )?
            .query_row(params![stamp.generation, id_bytes(&identity)], |r| r.get(0))
            .optional()?)
    }

    pub(super) fn building_stamp(&self, build: &Build) -> Stamp {
        let mut stamp = build.0.clone();
        stamp.partial = true;
        stamp
    }

    pub(super) fn append(&mut self, build: &Build, batch: &[Leaf]) -> Result<()> {
        self.check(&build.0, false)?;
        ensure!(batch.len() <= CHUNK, "Index chunk exceeds its bound");
        let tx = self
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        {
            // A notification may already have populated a not-yet-enumerated subtree.
            let mut q = tx.prepare_cached(
                "INSERT INTO leaf VALUES(?,?,?,?,?,?)
                ON CONFLICT(generation,relative) DO UPDATE SET
                kind=excluded.kind, identity=excluded.identity, meta=excluded.meta",
            )?;
            for leaf in batch {
                ensure!(
                    safe_relative(&leaf.relative),
                    "Unusable indexed relative path"
                );
                q.execute(params![
                    build.0.generation,
                    leaf.relative,
                    leaf.relative
                        .rsplit('/')
                        .next()
                        .unwrap_or_default()
                        .to_lowercase(),
                    encode_kind(leaf.kind),
                    id_bytes(&leaf.id),
                    encode_meta(leaf.meta)
                ])?;
            }
        }
        tx.commit()?;
        if let Some(resident) = self.candidates.get_mut().get_mut(&build.0.generation) {
            for leaf in batch {
                resident.insert(&leaf.relative, leaf.kind);
            }
        }
        Ok(())
    }

    #[cfg(test)]
    pub(super) fn leaf(&self, stamp: &Stamp, relative: &str) -> Result<Option<Leaf>> {
        self.check(stamp, true)?;
        let found: Option<(i64, Vec<u8>, Vec<u8>)> = self
            .db
            .query_row(
                "SELECT kind,identity,meta FROM leaf WHERE generation=? AND relative=?",
                params![stamp.generation, relative],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        found
            .map(|(kind, bytes, meta)| {
                Ok(Leaf {
                    relative: relative.to_owned(),
                    kind: decode_kind(kind)?,
                    id: parse_id(&bytes)?,
                    meta: decode_meta(&meta)?,
                })
            })
            .transpose()
    }

    pub(super) fn replace_subtrees<'a>(
        &mut self,
        target: Update<'_>,
        paths: impl IntoIterator<Item = &'a str>,
        mut populate: impl FnMut(&str, &mut dyn FnMut(Leaf) -> Result<()>) -> Result<()>,
    ) -> Result<()> {
        let (stamp, sealed) = match target {
            Update::Building(build) => (&build.0, false),
            Update::Published(stamp) => (stamp, true),
        };
        self.check(stamp, sealed)?;
        let resident = self.candidates.get_mut().get_mut(&stamp.generation);
        let mut changes = Vec::new();
        let tx = self
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        for relative in paths {
            ensure!(safe_relative(relative), "Invalid subtree path");
            if resident.is_some() {
                changes.push((relative, Vec::new()));
            }
            let child_prefix = format!("{relative}/");
            // In BINARY order '0' immediately follows '/', so this is a prefix range.
            let upper = format!("{relative}0");
            tx.prepare_cached("DELETE FROM leaf WHERE generation=? AND relative=?")?
                .execute(params![stamp.generation, relative])?;
            tx.prepare_cached(
                "DELETE FROM leaf WHERE generation=? AND relative>=? AND relative<?",
            )?
            .execute(params![stamp.generation, child_prefix, upper])?;
            let mut insert = tx.prepare_cached("INSERT INTO leaf VALUES(?,?,?,?,?,?)")?;
            let mut emit = |leaf: Leaf| -> Result<()> {
                ensure!(
                    leaf.relative == relative || leaf.relative.starts_with(&child_prefix),
                    "Replacement leaf escaped subtree"
                );
                ensure!(safe_relative(&leaf.relative), "Invalid replacement path");
                insert.execute(params![
                    stamp.generation,
                    leaf.relative,
                    leaf.relative
                        .rsplit('/')
                        .next()
                        .unwrap_or_default()
                        .to_lowercase(),
                    encode_kind(leaf.kind),
                    id_bytes(&leaf.id),
                    encode_meta(leaf.meta)
                ])?;
                if let Some((_, entries)) = changes.last_mut() {
                    entries.push((leaf.relative, leaf.kind));
                }
                Ok(())
            };
            populate(relative, &mut emit)?;
        }
        tx.commit()?;
        if let Some(resident) = resident {
            for (path, entries) in changes {
                resident.remove_tree(path);
                for (relative, kind) in entries {
                    resident.insert(&relative, kind);
                }
            }
        }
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

    // Read-only snapshot for an opt-in native benchmark. Never used by the app.
    #[cfg(all(test, windows, target_env = "msvc"))]
    pub(super) fn benchmark_snapshot(path: &Path) -> Result<(Self, Stamp, u64)> {
        let db = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        let policy = Connection::open_in_memory()?;
        let session = Arc::new(());
        let (generation, root, identity, count): (i64, String, Vec<u8>, i64) = db.query_row(
            "SELECT generation,root,identity,(SELECT count(*) FROM leaf WHERE generation=scope.generation)
             FROM scope WHERE done=1 ORDER BY generation DESC LIMIT 1", [],
            |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?)),
        )?;
        let stamp = Stamp {
            owner: session.clone(),
            generation,
            partial: false,
            checkpointed: false,
            scope: Scope {
                path: root.into(),
                id: parse_id(&identity)?,
            },
        };
        Ok((
            Self {
                db,
                policy,
                session,
                candidates: RefCell::new(BTreeMap::new()),
                retired: RefCell::new(BTreeSet::new()),
            },
            stamp,
            count.try_into()?,
        ))
    }

    #[cfg(test)]
    pub(super) fn page(&self, live: &Stamp, after: &str, name: Option<&str>) -> Result<Vec<Leaf>> {
        self.check(live, !live.partial)?;
        let sql = if name.is_some() {
            "SELECT relative,kind,identity,meta FROM leaf
             WHERE generation=?1 AND relative>?2 AND name_key=?4 ORDER BY relative LIMIT ?3"
        } else {
            "SELECT relative,kind,identity,meta FROM leaf
             WHERE generation=?1 AND relative>?2 ORDER BY relative LIMIT ?3"
        };
        let mut q = self.db.prepare_cached(sql)?;
        let limit = i64::try_from(CHUNK)?;
        let mut rows = if let Some(filter) = name {
            q.query(params![live.generation, after, limit, filter])?
        } else {
            q.query(params![live.generation, after, limit])?
        };
        let mut records = Vec::new();
        while let Some(row) = rows.next()? {
            let relative: String = row.get(0)?;
            ensure!(safe_relative(&relative), "Invalid path in index");
            records.push(Leaf {
                relative,
                kind: decode_kind(row.get(1)?)?,
                id: parse_id(row.get_ref(2)?.as_blob()?)?,
                meta: decode_meta(row.get_ref(3)?.as_blob()?)?,
            });
        }
        Ok(records)
    }

    /// Candidate snapshots are immutable; callers can keep older snapshots.
    pub(super) fn candidates(&self, stamp: &Stamp) -> Result<Arc<Candidates>> {
        ensure!(
            Arc::ptr_eq(&self.session, &stamp.owner),
            "Index belongs to a previous session"
        );
        ensure!(
            !self.retired.borrow().contains(&stamp.generation),
            "Stale index generation"
        );
        let sealed = self.generation_sealed(stamp)?;
        ensure!(stamp.partial || sealed, "Incomplete index generation");
        if let Some(snapshot) = self.candidates.borrow().get(&stamp.generation) {
            return Ok(snapshot.rows.clone());
        }
        let mut q = self
            .db
            .prepare("SELECT relative,kind FROM leaf WHERE generation=? ORDER BY relative")?;
        let mut rows = q.query([stamp.generation])?;
        let mut resident = Resident::default();
        while let Some(row) = rows.next()? {
            let relative = row.get_ref(0)?.as_str()?;
            ensure!(safe_relative(relative), "Invalid path in index");
            resident.insert(relative, decode_kind(row.get(1)?)?);
        }
        let snapshot = resident.rows.clone();
        self.candidates
            .borrow_mut()
            .insert(stamp.generation, resident);
        Ok(snapshot)
    }

    fn check(&self, stamp: &Stamp, completed: bool) -> Result<()> {
        ensure!(
            !completed || !stamp.partial,
            "Partial index stamp is not valid for completed reads"
        );
        ensure!(
            self.generation_sealed(stamp)? == completed,
            "Stale or incomplete index generation"
        );
        Ok(())
    }

    fn generation_sealed(&self, stamp: &Stamp) -> Result<bool> {
        ensure!(
            Arc::ptr_eq(&self.session, &stamp.owner),
            "Index belongs to a previous session"
        );
        ensure!(
            !self.retired.borrow().contains(&stamp.generation),
            "Stale index generation"
        );
        let row: Option<(String, Vec<u8>, bool, bool)> = self.db.query_row(
            "SELECT root,identity,done,
                    policy IS NOT NULL AND journal IS NOT NULL AND next IS NOT NULL AND inaccessible IS NOT NULL
             FROM scope WHERE generation=?",
            [stamp.generation],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        ).optional()?;
        let (root, id, done, checkpointed) = row.context("Stale index generation")?;
        ensure!(
            stamp.scope.path.to_str() == Some(&root) && id == id_bytes(&stamp.scope.id),
            "Index scope changed"
        );
        ensure!(
            !stamp.checkpointed || checkpointed,
            "Resumed index checkpoint was invalidated"
        );
        Ok(done)
    }
}

fn encode_kind(kind: EntryKind) -> i64 {
    match kind {
        EntryKind::File => 0,
        EntryKind::Dir => 1,
        EntryKind::Symlink => 2,
    }
}

fn decode_kind(kind: i64) -> Result<EntryKind> {
    match kind {
        0 => Ok(EntryKind::File),
        1 => Ok(EntryKind::Dir),
        2 => Ok(EntryKind::Symlink),
        _ => anyhow::bail!("Invalid indexed entry kind"),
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

fn encode_meta(meta: EntryMeta) -> [u8; 45] {
    let mut bytes = [0u8; 45];
    bytes[0] = u8::from(meta.hidden)
        | (u8::from(meta.readonly) << 1)
        | (u8::from(meta.is_placeholder) << 2)
        | (u8::from(meta.system.is_some()) << 3)
        | (u8::from(meta.system.unwrap_or(false)) << 4)
        | (u8::from(meta.size.is_some()) << 5);
    for (index, time) in [meta.created, meta.accessed, meta.modified]
        .into_iter()
        .enumerate()
    {
        encode_time(time, &mut bytes[1 + index * 12..1 + (index + 1) * 12]);
    }
    bytes[37..45].copy_from_slice(&meta.size.unwrap_or_default().to_le_bytes());
    bytes
}

#[cfg(test)]
fn decode_meta(bytes: &[u8]) -> Result<EntryMeta> {
    ensure!(bytes.len() == 45, "Invalid indexed metadata");
    ensure!(bytes[0] & !0x3f == 0, "Invalid indexed metadata flags");
    ensure!(
        bytes[0] & 0x10 == 0 || bytes[0] & 0x08 != 0,
        "Invalid indexed system flag"
    );
    let mut times = [None; 3];
    for (index, time) in times.iter_mut().enumerate() {
        *time = decode_time(&bytes[1 + index * 12..1 + (index + 1) * 12])?;
    }
    let raw_size = u64::from_le_bytes(bytes[37..45].try_into()?);
    Ok(EntryMeta {
        created: times[0],
        accessed: times[1],
        modified: times[2],
        hidden: bytes[0] & 1 != 0,
        readonly: bytes[0] & 2 != 0,
        is_placeholder: bytes[0] & 4 != 0,
        system: (bytes[0] & 8 != 0).then_some(bytes[0] & 16 != 0),
        size: (bytes[0] & 0x20 != 0).then_some(raw_size),
    })
}

fn encode_time(time: Option<SystemTime>, bytes: &mut [u8]) {
    let Some(time) = time else {
        bytes.fill(0xff);
        return;
    };
    let (duration, before_epoch) = match time.duration_since(UNIX_EPOCH) {
        Ok(duration) => (duration, false),
        Err(error) => (error.duration(), true),
    };
    let nanos = duration.subsec_nanos() | (u32::from(before_epoch) << 31);
    bytes[..8].copy_from_slice(&duration.as_secs().to_le_bytes());
    bytes[8..12].copy_from_slice(&nanos.to_le_bytes());
}

#[cfg(test)]
fn decode_time(bytes: &[u8]) -> Result<Option<SystemTime>> {
    let seconds = u64::from_le_bytes(bytes[..8].try_into()?);
    let nanos = u32::from_le_bytes(bytes[8..12].try_into()?);
    if nanos == u32::MAX {
        return Ok(None);
    }
    let before_epoch = nanos & (1 << 31) != 0;
    let nanos = nanos & !(1 << 31);
    ensure!(nanos < 1_000_000_000, "Invalid indexed timestamp");
    let duration = Duration::new(seconds, nanos);
    let time = if before_epoch {
        UNIX_EPOCH.checked_sub(duration)
    } else {
        UNIX_EPOCH.checked_add(duration)
    };
    Ok(Some(time.context("Indexed timestamp is out of range")?))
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
fn pragma_u64(db: &Connection, name: &str) -> Result<u64> {
    let value: i64 = db.pragma_query_value(None, name, |row| row.get(0))?;
    Ok(u64::try_from(value)?)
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
            tx.pragma_update(None, "user_version", CANDIDATE_SCHEMA_VERSION)?;
        }
        (CANDIDATE_ID, version @ (1 | 2 | 3 | 4 | CANDIDATE_SCHEMA_VERSION)) => {
            // Candidate rows are disposable and are never trusted across
            // sessions. Older layouts are rebuilt without touching policy.
            let check: String = tx.query_row("PRAGMA quick_check(1)", [], |r| r.get(0))?;
            if check != "ok" {
                return Err(DamagedCandidates.into());
            }
            let has_columns: bool = tx.query_row(
                "SELECT count(*)=2 FROM pragma_table_info('leaf') WHERE name IN ('meta','name_key')",
                [],
                |row| row.get(0),
            )?;
            let has_kind: bool = tx.query_row(
                "SELECT count(*)=1 FROM pragma_table_info('leaf') WHERE name='kind'",
                [],
                |row| row.get(0),
            )?;
            let has_checkpoint: bool = tx.query_row(
                "SELECT count(*)=4 FROM pragma_table_info('scope')
                 WHERE name IN ('policy','journal','next','inaccessible')",
                [],
                |row| row.get(0),
            )?;
            let has_directory_index: bool = tx.query_row(
                "SELECT count(*)=1 FROM sqlite_schema
                 WHERE type='index' AND name='leaf_directory_identity'",
                [],
                |row| row.get(0),
            )?;
            if version != CANDIDATE_SCHEMA_VERSION
                || !has_table(&tx, "scope")?
                || !has_table(&tx, "leaf")?
                || !has_columns
                || !has_kind
                || !has_checkpoint
                || !has_directory_index
            {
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
                tx.pragma_update(None, "user_version", CANDIDATE_SCHEMA_VERSION)?;
            }
        }
        _ => anyhow::bail!("An unrelated database occupies the filename candidate slot"),
    }
    #[cfg(not(windows))]
    let _ = cache;
    tx.commit()?;
    let mode: String = db.query_row("PRAGMA journal_mode=WAL", [], |row| row.get(0))?;
    ensure!(
        mode.eq_ignore_ascii_case("wal"),
        "Could not enable candidate WAL mode"
    );
    db.pragma_update(None, "synchronous", "NORMAL")?;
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
    fn children_returns_only_direct_children_with_prefix_and_punctuation_siblings() -> Result<()> {
        let cache = tempfile::tempdir()?;
        let (_fixture, root) = scope()?;
        let mut store = Store::open(cache.path())?;
        let build = store.start(root.clone())?;
        let paths = [
            "a",
            "a!mark",
            "a.txt",
            "a/deep/leaf",
            "a/inside",
            "a0",
            "folder",
            "folder!mark",
            "folder.txt",
            "folder/child",
            "folder/child/deep",
            "folder/child!mark",
            "folder/child.txt",
            "folder/z",
            "folder0",
            "z",
        ];
        let leaves = paths
            .iter()
            .enumerate()
            .map(|(index, relative)| Leaf {
                relative: (*relative).into(),
                kind: EntryKind::File,
                id: FileIdentity {
                    volume: root.id.volume,
                    file: index as u128 + 1,
                },
                meta: EntryMeta::default(),
            })
            .collect::<Vec<_>>();
        store.append(&build, &leaves)?;
        let stamp = store.seal(build)?;

        assert_eq!(
            store.children(&stamp, "")?,
            [
                "a",
                "a!mark",
                "a.txt",
                "a0",
                "folder",
                "folder!mark",
                "folder.txt",
                "folder0",
                "z",
            ]
            .into_iter()
            .map(|relative| {
                let index = paths.iter().position(|path| *path == relative).unwrap();
                (relative.to_owned(), index as u128 + 1)
            })
            .collect::<Vec<_>>()
        );
        assert_eq!(
            store.children(&stamp, "folder")?,
            [
                "folder/child",
                "folder/child!mark",
                "folder/child.txt",
                "folder/z",
            ]
            .into_iter()
            .map(|relative| {
                let index = paths.iter().position(|path| *path == relative).unwrap();
                (relative.to_owned(), index as u128 + 1)
            })
            .collect::<Vec<_>>()
        );
        Ok(())
    }

    #[test]
    fn candidate_snapshots_are_stable_and_reload_after_idle() -> Result<()> {
        let cache = tempfile::tempdir()?;
        let (_fixture, root) = scope()?;
        let mut store = Store::open(cache.path())?;
        let build = store.start(root.clone())?;
        let first = Leaf {
            relative: "a.txt".into(),
            kind: EntryKind::File,
            id: root.id.clone(),
            meta: EntryMeta::default(),
        };
        store.append(&build, std::slice::from_ref(&first))?;
        let partial = store.building_stamp(&build);
        let before = store.candidates(&partial)?;
        assert_eq!(before.len(), 1);
        let second = Leaf {
            relative: "b.txt".into(),
            kind: EntryKind::Dir,
            ..first.clone()
        };
        store.append(&build, std::slice::from_ref(&second))?;
        let after = store.candidates(&partial)?;
        assert_eq!(before.len(), 1);
        assert_eq!(before.get(0).relative.as_ref(), "a.txt");
        assert_eq!(after.len(), 2);
        assert_eq!(after.get(1).relative.as_ref(), "b.txt");
        assert!(!Arc::ptr_eq(&before, &after));
        store.seal(build)?;
        store.release_memory()?;
        let restored = store.candidates(&partial)?;
        assert_eq!(restored.len(), 2);
        assert_eq!(restored.get(1).kind, EntryKind::Dir);
        Ok(())
    }

    #[test]
    fn invalid_append_does_not_change_candidate_snapshot() -> Result<()> {
        let cache = tempfile::tempdir()?;
        let (_fixture, root) = scope()?;
        let mut store = Store::open(cache.path())?;
        let build = store.start(root.clone())?;
        let valid = Leaf {
            relative: "valid.txt".into(),
            kind: EntryKind::File,
            id: root.id.clone(),
            meta: EntryMeta::default(),
        };
        store.append(&build, std::slice::from_ref(&valid))?;
        let stamp = store.building_stamp(&build);
        let before = store.candidates(&stamp)?;
        let invalid = Leaf {
            relative: "../outside".into(),
            ..valid
        };
        assert!(store.append(&build, &[invalid]).is_err());
        let after = store.candidates(&stamp)?;
        assert!(Arc::ptr_eq(&before, &after));
        assert_eq!(after.len(), 1);
        Ok(())
    }

    #[test]
    fn metadata_round_trips_through_append_page_and_subtree_replacement() -> Result<()> {
        let cache = tempfile::tempdir()?;
        let (_fixture, root) = scope()?;
        let mut store = Store::open(cache.path())?;
        let meta = EntryMeta {
            created: Some(UNIX_EPOCH - Duration::new(7, 123)),
            accessed: Some(UNIX_EPOCH + Duration::new(8, 456)),
            hidden: true,
            readonly: true,
            system: Some(false),
            size: Some(u64::MAX),
            modified: Some(UNIX_EPOCH - Duration::new(2, 999_999_999)),
            is_placeholder: true,
        };
        let build = store.start(root.clone())?;
        let leaf = Leaf {
            relative: "meta.bin".into(),
            kind: EntryKind::File,
            id: root.id.clone(),
            meta,
        };
        store.append(&build, std::slice::from_ref(&leaf))?;
        let stamp = store.seal(build)?;
        assert_eq!(store.leaf(&stamp, "meta.bin")?.unwrap().meta, meta);
        assert_eq!(store.page(&stamp, "", None)?[0].meta, meta);
        store.replace_subtrees(Update::Published(&stamp), ["meta.bin"], |_, emit| {
            emit(leaf.clone())
        })?;
        assert_eq!(store.leaf(&stamp, "meta.bin")?.unwrap().meta, meta);
        Ok(())
    }

    #[test]
    fn symlink_kind_and_placeholder_metadata_round_trip_through_store_paths() -> Result<()> {
        let cache = tempfile::tempdir()?;
        let (_fixture, root) = scope()?;
        let mut store = Store::open(cache.path())?;
        let link = Leaf {
            relative: "cloud/link".into(),
            kind: EntryKind::Symlink,
            id: root.id.clone(),
            meta: EntryMeta {
                is_placeholder: true,
                size: Some(0),
                ..EntryMeta::default()
            },
        };
        let build = store.start(root)?;
        store.append(&build, std::slice::from_ref(&link))?;
        let stamp = store.seal(build)?;
        assert_eq!(store.leaf(&stamp, "cloud/link")?.as_ref(), Some(&link));
        assert_eq!(store.page(&stamp, "", None)?, std::slice::from_ref(&link));
        assert_eq!(store.candidates(&stamp)?.get(0).kind, EntryKind::Symlink);

        store.replace_subtrees(Update::Published(&stamp), ["cloud"], |_, emit| {
            emit(link.clone())
        })?;
        assert_eq!(store.leaf(&stamp, "cloud/link")?.as_ref(), Some(&link));
        assert_eq!(store.page(&stamp, "", None)?, [link]);
        Ok(())
    }

    #[test]
    fn release_memory_preserves_store_behavior() -> Result<()> {
        let cache = tempfile::tempdir()?;
        let (_fixture, root) = scope()?;
        let mut store = Store::open(cache.path())?;
        let build = store.start(root)?;
        let stamp = store.seal(build)?;
        store.release_memory()?;
        assert!(store.page(&stamp, "", None)?.is_empty());
        Ok(())
    }

    #[test]
    fn space_limit_uses_disk_budget_and_reclaimed_pages_without_touching_live_generation()
    -> Result<()> {
        let cache = tempfile::tempdir()?;
        let (_fixture, root) = scope()?;
        let mut store = Store::open(cache.path())?;

        let old = store.start(root.clone())?;
        for batch in (0..8192).collect::<Vec<_>>().chunks(CHUNK) {
            let leaves = batch
                .iter()
                .map(|index| Leaf {
                    relative: format!("stale/{index:05}.txt"),
                    kind: EntryKind::File,
                    id: root.id.clone(),
                    meta: EntryMeta::default(),
                })
                .collect::<Vec<_>>();
            store.append(&old, &leaves)?;
        }
        let old = store.seal(old)?;
        let build = store.start(root.clone())?;
        store.append(
            &build,
            &[Leaf {
                relative: "live.txt".into(),
                kind: EntryKind::File,
                id: root.id.clone(),
                meta: EntryMeta::default(),
            }],
        )?;
        let live = store.seal(build)?;

        assert!(store.trim_one(&[&live])?);
        assert!(store.trim_one(&[&live])?);
        assert!(store.page(&old, "", None).is_err());
        assert_eq!(store.page(&live, "", None)?[0].relative, "live.txt");
        let before = store.space()?;
        assert!(before.reusable > 0);

        let large = store.configure_space(1024 * 1024 * 1024, 256 * 1024 * 1024)?;
        assert!(large.limit > 512 * 1024 * 1024);
        assert_eq!(store.space()?, large);

        let reserved = store.configure_space(1, 2)?;
        assert_eq!(reserved.limit, reserved.bytes);
        assert!(reserved.reusable > 0);
        assert_eq!(store.page(&live, "", None)?[0].relative, "live.txt");
        Ok(())
    }

    #[test]
    fn compact_reclaims_only_empty_disposable_candidate_database() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (_fixture, root) = scope()?;
        let mut db = Store::open(dir.path())?;
        let build = db.start(root.clone())?;
        // A disposable generated corpus with long unique paths creates a
        // substantial freelist when its former session is retired.
        for batch in 0..48 {
            let leaves = (0..CHUNK)
                .map(|i| Leaf {
                    relative: format!("fixture/{batch}/{i}/{}.txt", "x".repeat(800)),
                    kind: EntryKind::File,
                    id: root.id.clone(),
                    meta: EntryMeta::default(),
                })
                .collect::<Vec<_>>();
            db.append(&build, &leaves)?;
        }
        let stamp = db.seal(build)?;
        let before = db.space()?.bytes;
        assert!(before > 16 * 1024 * 1024);
        // A live stamp must keep its rows even if compaction is requested.
        db.compact_empty_candidates()?;
        assert!(!db.page(&stamp, "", None)?.is_empty());
        while db.trim_one(&[])? {}
        assert!(db.space()?.reusable > 16 * 1024 * 1024);
        db.compact_empty_candidates()?;
        assert!(db.space()?.bytes < before / 10);
        assert!(db.page(&stamp, "", None).is_err());
        // Registrations/exclusions live in a separate untouched database.
        assert!(db.registrations()?.is_empty());
        assert!(db.exclusions()?.is_empty());
        let rebuilt = db.start(root)?;
        assert!(db.page(&db.building_stamp(&rebuilt), "", None)?.is_empty());
        Ok(())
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
            meta: EntryMeta::default(),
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
                meta: EntryMeta::default(),
            }],
        )?;
        let old = db.seal(old)?;
        db.db
            .execute_batch("CREATE INDEX leaf_name ON leaf(generation,name_key,relative);")?;
        db.db.pragma_update(None, "user_version", 4)?;
        drop(db);
        let db = Store::open(dir.path())?;
        let name_index: i64 = db.db.query_row(
            "SELECT count(*) FROM sqlite_schema WHERE name='leaf_name' AND type='index'",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(name_index, 0);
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
    fn subtree_replacement_is_scoped_and_rolls_back_on_invalid_population() -> Result<()> {
        let cache = tempfile::tempdir()?;
        let (_fixture, root) = scope()?;
        let mut storage = Store::open(cache.path())?;
        let build = storage.start(root.clone())?;
        let file = |relative: &str| Leaf {
            relative: relative.into(),
            kind: EntryKind::File,
            id: root.id.clone(),
            meta: EntryMeta::default(),
        };
        storage.append(
            &build,
            &[
                file("src"),
                file("src/old.txt"),
                file("src/deep/old.txt"),
                file("src-old/keep.txt"),
                file("src0/keep.txt"),
                file("other.txt"),
            ],
        )?;
        let stamp = storage.seal(build)?;
        let before = storage.candidates(&stamp)?;
        assert!(
            storage
                .replace_subtrees(
                    Update::Published(&stamp),
                    ["other.txt", "src"],
                    |path, emit| {
                        if path == "other.txt" {
                            return Ok(());
                        }
                        emit(file("src/new.txt"))?;
                        emit(file("outside.txt"))
                    }
                )
                .is_err()
        );
        assert!(storage.leaf(&stamp, "src/old.txt")?.is_some());
        assert!(storage.leaf(&stamp, "src/new.txt")?.is_none());
        assert!(Arc::ptr_eq(&before, &storage.candidates(&stamp)?));

        storage.replace_subtrees(Update::Published(&stamp), ["src"], |_, emit| {
            emit(file("src"))?;
            emit(file("src/new.txt"))
        })?;
        assert!(storage.leaf(&stamp, "src/old.txt")?.is_none());
        assert!(storage.leaf(&stamp, "src/deep/old.txt")?.is_none());
        assert!(storage.leaf(&stamp, "src/new.txt")?.is_some());
        assert!(storage.leaf(&stamp, "src-old/keep.txt")?.is_some());
        assert!(storage.leaf(&stamp, "src0/keep.txt")?.is_some());
        assert!(storage.leaf(&stamp, "other.txt")?.is_some());
        let names = |rows: &Candidates| {
            let mut names = (0..rows.len())
                .map(|i| rows.get(i).relative.clone())
                .collect::<Vec<_>>();
            names.sort_unstable();
            names
        };
        let updated = storage.candidates(&stamp)?;
        assert_eq!(
            names(&updated)
                .iter()
                .map(AsRef::as_ref)
                .collect::<Vec<&str>>(),
            [
                "other.txt",
                "src",
                "src-old/keep.txt",
                "src/new.txt",
                "src0/keep.txt"
            ]
        );
        assert!(
            names(&before)
                .iter()
                .any(|p| p.as_ref() == "src/deep/old.txt")
        );
        storage.release_memory()?;
        let restored = storage.candidates(&stamp)?;
        assert_eq!(names(&updated), names(&restored));
        Ok(())
    }

    #[test]
    fn partial_stamp_pages_only_until_its_build_is_sealed() -> Result<()> {
        let cache = tempfile::tempdir()?;
        let (_fixture, root) = scope()?;
        let mut storage = Store::open(cache.path())?;
        let build = storage.start(root.clone())?;
        let partial = storage.building_stamp(&build);
        let file = Leaf {
            relative: "visible.txt".into(),
            kind: EntryKind::File,
            id: root.id.clone(),
            meta: EntryMeta::default(),
        };
        storage.append(&build, std::slice::from_ref(&file))?;
        assert_eq!(storage.page(&partial, "", None)?[0].relative, "visible.txt");
        assert!(storage.leaf(&partial, "visible.txt").is_err());
        assert!(
            storage
                .replace_subtrees(Update::Published(&partial), ["visible.txt"], |_, _| Ok(()))
                .is_err()
        );
        let complete = storage.seal(build)?;
        assert!(storage.page(&partial, "", None).is_err());
        assert_eq!(
            storage.page(&complete, "", None)?[0].relative,
            "visible.txt"
        );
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
            meta: EntryMeta::default(),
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
    #[test]
    fn checkpoint_reopens_only_for_exact_scope_and_policy_and_trim_invalidates_it() -> Result<()> {
        let cache = tempfile::tempdir()?;
        let (_fixture, root) = scope()?;
        let mut store = Store::open(cache.path())?;
        let build = store.start(root.clone())?;
        let directory_id = FileIdentity {
            volume: root.id.volume,
            file: 77,
        };
        store.append(
            &build,
            &[
                Leaf {
                    relative: "folder".into(),
                    kind: EntryKind::Dir,
                    id: directory_id,
                    meta: EntryMeta::default(),
                },
                Leaf {
                    relative: "folder/file.txt".into(),
                    kind: EntryKind::File,
                    id: root.id.clone(),
                    meta: EntryMeta::default(),
                },
            ],
        )?;
        let stamp = store.seal(build)?;
        let policy = b"effective policy";
        store.checkpoint(&stamp, policy, u64::MAX, 123, u64::MAX)?;
        drop(store);

        let mut reopened = Store::open(cache.path())?;
        assert!(reopened.resume(&root, b"different policy")?.is_none());
        let mut changed = root.clone();
        changed.id.file ^= 1;
        assert!(reopened.resume(&changed, policy)?.is_none());
        let (resumed, journal, next, inaccessible) = reopened
            .resume(&root, policy)?
            .context("Expected checkpoint")?;
        assert_eq!((journal, next, inaccessible), (u64::MAX, 123, u64::MAX));
        assert_eq!(reopened.directory(&resumed, 77)?, Some("folder".into()));

        // Subtree updates on a resumed generation must work before populating
        // the in-memory candidate cache.
        reopened.replace_subtrees(Update::Published(&resumed), ["folder"], |_, emit| {
            emit(Leaf {
                relative: "folder/new.txt".into(),
                kind: EntryKind::File,
                id: root.id.clone(),
                meta: EntryMeta::default(),
            })
        })?;
        assert_eq!(
            reopened.candidates(&resumed)?.get(0).relative.as_ref(),
            "folder/new.txt"
        );
        assert!(reopened.trim_one(&[])?);
        assert!(reopened.candidates(&resumed).is_err());
        assert!(reopened.resume(&root, policy)?.is_none());
        Ok(())
    }
}
