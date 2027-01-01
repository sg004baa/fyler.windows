//! Disposable index storage. An on-disk generation never proves freshness:
//! only the live caller can promote a completed build to a session token.
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, ensure};
use fyler_core::{fileinfo::EntryMeta, tree::EntryKind, undo::FileIdentity};
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};

mod packed;
mod rows;
pub(super) use rows::Candidates;

pub(super) const CHUNK: usize = 256;
const LEGACY_ID: i64 = 0x46594958; // FYIX, former combined store.
const LEGACY: &str = "filename-v1.sqlite3";
const POLICY_ID: i64 = 0x46594950; // FYIP
const POLICY: &str = "filename-policy-v1.sqlite3";
const POLICY_ESTABLISHED: &str = "filename-policy-established-v1";
const CANDIDATE_ID: i64 = 0x46594943; // FYIC
const CANDIDATE_SCHEMA_VERSION: i64 = 6;
const CANDIDATES: [&str; 3] = [
    "filename-candidates-v3.sqlite3",
    "filename-candidates-v3-rebuild-1.sqlite3",
    "filename-candidates-v3-rebuild-2.sqlite3",
];
const BLOB_PREFIX: &str = "filename-generation-";
const MERGE_MIN_CHANGES: usize = 256;
const EXCLUSION_SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS exclusion (
    path TEXT PRIMARY KEY, root TEXT NOT NULL, identity BLOB NOT NULL, volume TEXT
) STRICT, WITHOUT ROWID;";
const REGISTRATION_SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS registered_scope (
    root TEXT PRIMARY KEY, identity BLOB NOT NULL, volume TEXT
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
    blob TEXT,
    CHECK((policy IS NULL AND journal IS NULL AND next IS NULL AND inaccessible IS NULL)
       OR (policy IS NOT NULL AND journal IS NOT NULL AND next IS NOT NULL AND inaccessible IS NOT NULL))
) STRICT;
CREATE TABLE change (
    generation INTEGER NOT NULL,
    relative TEXT NOT NULL COLLATE BINARY,
    kind INTEGER CHECK(kind IN(0,1,2)),
    identity BLOB,
    meta BLOB,
    PRIMARY KEY(generation,relative),
    CHECK((kind IS NULL AND identity IS NULL AND meta IS NULL)
       OR (kind IS NOT NULL AND identity IS NOT NULL AND meta IS NOT NULL))
) STRICT, WITHOUT ROWID;";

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
struct LeafData {
    kind: EntryKind,
    id: FileIdentity,
    meta: EntryMeta,
}
impl LeafData {
    fn leaf(&self, relative: String) -> Leaf {
        Leaf {
            relative,
            kind: self.kind,
            id: self.id.clone(),
            meta: self.meta.clone(),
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
struct Resident {
    base: Arc<packed::Packed>,
    changes: BTreeMap<String, Option<LeafData>>,
    removed: BTreeSet<usize>,
}
pub(super) struct Store {
    db: Connection,
    policy: Connection,
    cache: PathBuf,
    session: Arc<()>,
    builds: RefCell<BTreeMap<i64, BTreeMap<String, LeafData>>>,
    candidates: RefCell<BTreeMap<i64, Resident>>,
    snapshots: RefCell<BTreeMap<i64, Arc<Candidates>>>,
    directory_ids: RefCell<BTreeMap<i64, Arc<Vec<(u128, usize)>>>>,
    retired: RefCell<BTreeSet<i64>>,
}

impl Store {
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
        for (path, exists) in &slots[current.unwrap_or(0)..] {
            match open_candidates(cache, path, *exists) {
                Ok(db) => {
                    return Ok(Self {
                        db,
                        policy,
                        cache: cache.to_owned(),
                        session: Arc::new(()),
                        builds: RefCell::new(BTreeMap::new()),
                        candidates: RefCell::new(BTreeMap::new()),
                        snapshots: RefCell::new(BTreeMap::new()),
                        directory_ids: RefCell::new(BTreeMap::new()),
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
    pub(super) fn configure_space(&self, available: u64, reserve: u64) -> Result<Space> {
        let page_size = pragma_u64(&self.db, "page_size")?;
        let pages = pragma_u64(&self.db, "page_count")?;
        ensure!(
            page_size != 0 && pages <= 4_294_967_294,
            "Invalid index page count"
        );
        let growth = available.saturating_sub(reserve) / page_size;
        let max_pages = pages.saturating_add(growth).min(4_294_967_294);
        let applied: i64 = self.db.query_row(
            &format!("PRAGMA max_page_count={}", i64::try_from(max_pages)?),
            [],
            |row| row.get(0),
        )?;
        ensure!(
            u64::try_from(applied)? == max_pages,
            "Could not apply filename-index storage limit"
        );
        self.space()
    }
    pub(super) fn space(&self) -> Result<Space> {
        let page_size = pragma_u64(&self.db, "page_size")?;
        let db_bytes = pragma_u64(&self.db, "page_count")?.saturating_mul(page_size);
        let reusable = pragma_u64(&self.db, "freelist_count")?.saturating_mul(page_size);
        let db_limit = pragma_u64(&self.db, "max_page_count")?.saturating_mul(page_size);
        let mut blobs = 0u64;
        let mut query = self
            .db
            .prepare("SELECT blob FROM scope WHERE blob IS NOT NULL")?;
        let mut rows = query.query([])?;
        while let Some(row) = rows.next()? {
            let name: String = row.get(0)?;
            if valid_blob_name(&name) {
                if let Ok((path, true)) = owned_file(&self.cache, &name) {
                    if let Ok(metadata) = std::fs::metadata(path) {
                        blobs = blobs.saturating_add(metadata.len());
                    }
                }
            }
        }
        Ok(Space {
            bytes: db_bytes.saturating_add(blobs),
            reusable,
            limit: db_limit.saturating_add(blobs),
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
        ensure!(
            tx.query_row(
                "SELECT count(*) FROM registered_scope WHERE root<>?",
                [key],
                |r| r.get::<_, i64>(0)
            )? < 16,
            "Index registration slots are full"
        );
        tx.execute("INSERT INTO registered_scope VALUES(?,?,?) ON CONFLICT(root) DO UPDATE SET identity=excluded.identity,volume=excluded.volume",params![key,id_bytes(&root.identity),volume])?;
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
            .context("Exclusion scope path is not Unicode")?;
        let volume = rule.scope.volume.as_ref().and_then(|v| v.to_str());
        let tx = self
            .policy
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        ensure!(
            tx.query_row("SELECT count(*) FROM exclusion WHERE path<>?", [key], |r| r
                .get::<_, i64>(0))?
                < 128,
            "Exclusion list is full"
        );
        tx.execute("INSERT INTO exclusion VALUES(?,?,?,?) ON CONFLICT(path) DO UPDATE SET root=excluded.root,identity=excluded.identity,volume=excluded.volume",params![key,root,id_bytes(&rule.scope.identity),volume])?;
        tx.commit()?;
        Ok(())
    }
    pub(super) fn include(&mut self, path: &Path) -> Result<bool> {
        Ok(self.policy.execute(
            "DELETE FROM exclusion WHERE path=?",
            [path.to_str().context("Exclusion path is not Unicode")?],
        )? != 0)
    }
    pub(super) fn exclusions(&self) -> Result<Vec<super::exclusion::Rule>> {
        read_exclusions(&self.policy)
    }
    pub(super) fn release_memory(&self) -> Result<()> {
        self.db.flush_prepared_statement_cache();
        self.policy.flush_prepared_statement_cache();
        self.db.execute_batch("PRAGMA shrink_memory;")?;
        self.policy.execute_batch("PRAGMA shrink_memory;")?;
        self.candidates.borrow_mut().clear();
        self.snapshots.borrow_mut().clear();
        self.directory_ids.borrow_mut().clear();
        Ok(())
    }
    pub(super) fn trim_one(&mut self, keep: &[&Stamp]) -> Result<bool> {
        let dead = {
            let mut q = self
                .db
                .prepare("SELECT generation,blob FROM scope ORDER BY generation")?;
            let mut rs = q.query([])?;
            let mut found = None;
            while let Some(row) = rs.next()? {
                let id: i64 = row.get(0)?;
                if !keep
                    .iter()
                    .any(|s| Arc::ptr_eq(&self.session, &s.owner) && s.generation == id)
                {
                    found = Some((id, row.get::<_, Option<String>>(1)?));
                    break;
                }
            }
            found
        };
        let Some((id, blob)) = dead else {
            return Ok(false);
        };
        let tx = self
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        tx.execute("DELETE FROM change WHERE generation=?", [id])?;
        tx.execute("DELETE FROM scope WHERE generation=?", [id])?;
        tx.commit()?;
        self.builds.borrow_mut().remove(&id);
        self.candidates.borrow_mut().remove(&id);
        self.snapshots.borrow_mut().remove(&id);
        self.directory_ids.borrow_mut().remove(&id);
        self.retired.borrow_mut().insert(id);
        if let Some(blob) = blob {
            if let Ok(path) = self.blob_path(&blob) {
                let _ = std::fs::remove_file(path);
            }
        }
        Ok(true)
    }
    pub(super) fn compact_empty_candidates(&self) -> Result<()> {
        if self.space()?.reusable < 16 * 1024 * 1024 {
            return Ok(());
        }
        let empty: bool = self.db.query_row(
            "SELECT NOT EXISTS(SELECT 1 FROM scope) AND NOT EXISTS(SELECT 1 FROM change)",
            [],
            |row| row.get(0),
        )?;
        ensure!(empty, "Cannot compact candidates while generations exist");
        self.db.execute_batch("VACUUM;")?;
        let (busy, _, _): (i64, i64, i64) =
            self.db
                .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?))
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
        self.builds.borrow_mut().insert(generation, BTreeMap::new());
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
        ensure!(self.db.execute("UPDATE scope SET policy=?,journal=?,next=?,inaccessible=? WHERE generation=? AND done=1",params![policy,journal.to_be_bytes().as_slice(),next,inaccessible.to_be_bytes().as_slice(),stamp.generation])?==1,"Index checkpoint is not current");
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
                "SELECT generation,journal,next,inaccessible,blob FROM scope
             WHERE root=? AND identity=? AND done=1 AND policy=? AND journal IS NOT NULL
             AND next IS NOT NULL AND inaccessible IS NOT NULL ORDER BY generation DESC LIMIT 1",
                params![root, id_bytes(&scope.id), policy],
                |r| {
                    Ok((
                        r.get(0)?,
                        r.get::<_, [u8; 8]>(1)?,
                        r.get(2)?,
                        r.get::<_, [u8; 8]>(3)?,
                        r.get::<_, Option<String>>(4)?,
                    ))
                },
            )
            .optional()?;
        let Some((generation, journal, next, inaccessible, blob)) = row else {
            return Ok(None);
        };
        let Some(blob) = blob else { return Ok(None) };
        self.load_resident(generation, &blob)?;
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
        let blob = self
            .blob_for(stamp.generation)?
            .context("Index blob missing")?;
        self.load_resident(stamp.generation, &blob)?;
        let all = self.candidates.borrow();
        let resident = all
            .get(&stamp.generation)
            .context("Index generation unavailable")?;
        let (start, end) = if parent.is_empty() {
            (0, resident.base.len())
        } else {
            (
                base_lower_bound(&resident.base, &prefix),
                base_lower_bound(&resident.base, &format!("{parent}0")),
            )
        };
        let mut out = Vec::new();
        let mut index = start;
        while index < end {
            let (directory, basename, _) = resident.base.parts(index);
            if directory == prefix {
                let mut path = String::with_capacity(directory.len() + basename.len());
                path.push_str(directory);
                path.push_str(basename);
                if !resident.changes.contains_key(&path) {
                    out.push((path, resident.base.file_id(index)));
                }
                index += 1;
            } else {
                let remainder = directory
                    .strip_prefix(&prefix)
                    .context("Packed child escaped directory range")?;
                let child = remainder
                    .split('/')
                    .next()
                    .context("Missing packed child name")?;
                index = base_lower_bound(&resident.base, &format!("{prefix}{child}0"));
            }
        }
        let lower = if parent.is_empty() {
            String::new()
        } else {
            prefix.clone()
        };
        let upper = (!parent.is_empty()).then(|| format!("{parent}0"));
        for (path, value) in resident.changes.range(lower..) {
            if upper
                .as_ref()
                .is_some_and(|upper| path.as_str() >= upper.as_str())
            {
                break;
            }
            let Some(value) = value else {
                continue;
            };
            let direct = if parent.is_empty() {
                !path.contains('/')
            } else {
                path.strip_prefix(&prefix)
                    .is_some_and(|remainder| !remainder.contains('/'))
            };
            if direct {
                out.push((path.clone(), value.id.file));
            }
        }
        out.sort_unstable_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));
        Ok(out)
    }
    #[cfg(any(test, all(windows, target_env = "msvc")))]
    pub(super) fn directory(&self, stamp: &Stamp, frn: u64) -> Result<Option<String>> {
        self.check(stamp, true)?;
        let blob = self
            .blob_for(stamp.generation)?
            .context("Index blob missing")?;
        self.load_resident(stamp.generation, &blob)?;
        let wanted = u128::from(frn);
        if !self.directory_ids.borrow().contains_key(&stamp.generation) {
            let all = self.candidates.borrow();
            let resident = all
                .get(&stamp.generation)
                .context("Index generation unavailable")?;
            let mut index = Vec::new();
            for i in 0..resident.base.len() {
                if resident.base.parts(i).2 == EntryKind::Dir {
                    index.push((resident.base.file_id(i), i));
                }
            }
            index.sort_unstable();
            self.directory_ids
                .borrow_mut()
                .insert(stamp.generation, Arc::new(index));
        }
        let indexes = self.directory_ids.borrow();
        let all = self.candidates.borrow();
        let resident = all
            .get(&stamp.generation)
            .context("Index generation unavailable")?;
        if let Some(rows) = indexes.get(&stamp.generation) {
            let start = rows.partition_point(|(id, _)| *id < wanted);
            let end = rows.partition_point(|(id, _)| *id <= wanted);
            for &(_, i) in &rows[start..end] {
                let leaf = resident.base.leaf(i)?;
                if leaf.id.volume == stamp.scope.id.volume
                    && !resident.changes.contains_key(&leaf.relative)
                {
                    return Ok(Some(leaf.relative));
                }
            }
        }
        for (path, value) in &resident.changes {
            if value.as_ref().is_some_and(|v| {
                v.kind == EntryKind::Dir
                    && v.id.volume == stamp.scope.id.volume
                    && v.id.file == wanted
            }) {
                return Ok(Some(path.clone()));
            }
        }
        Ok(None)
    }
    pub(super) fn append_owned(&mut self, build: &Build, batch: &mut Vec<Leaf>) -> Result<()> {
        self.check(&build.0, false)?;
        ensure!(batch.len() <= CHUNK, "Index chunk exceeds its bound");
        ensure!(
            batch.iter().all(|leaf| safe_relative(&leaf.relative)),
            "Unusable indexed relative path"
        );
        let mut builds = self.builds.borrow_mut();
        let rows = builds
            .get_mut(&build.0.generation)
            .context("Index build not current")?;
        for leaf in batch.drain(..) {
            rows.insert(
                leaf.relative,
                LeafData {
                    kind: leaf.kind,
                    id: leaf.id,
                    meta: leaf.meta,
                },
            );
        }
        self.snapshots.borrow_mut().remove(&build.0.generation);
        Ok(())
    }

    #[cfg(test)]
    pub(super) fn append(&mut self, build: &Build, batch: &[Leaf]) -> Result<()> {
        self.append_owned(build, &mut batch.to_vec())
    }
    pub(super) fn building_stamp(&self, build: &Build) -> Stamp {
        let mut stamp = build.0.clone();
        stamp.partial = true;
        stamp
    }
    #[cfg(test)]
    pub(super) fn leaf(&self, stamp: &Stamp, relative: &str) -> Result<Option<Leaf>> {
        self.check(stamp, true)?;
        self.lookup(stamp.generation, relative)
    }
    pub(super) fn replace_subtrees<'a>(
        &mut self,
        target: Update<'_>,
        paths: impl IntoIterator<Item = &'a str>,
        mut populate: impl FnMut(&str, &mut dyn FnMut(Leaf) -> Result<()>) -> Result<()>,
    ) -> Result<()> {
        let (stamp, building) = match target {
            Update::Building(build) => (&build.0, true),
            Update::Published(stamp) => (stamp, false),
        };
        self.check(stamp, !building)?;
        let mut roots = paths.into_iter().collect::<Vec<_>>();
        roots.sort_unstable_by(|a, b| a.as_bytes().cmp(b.as_bytes()));
        roots.dedup();
        let mut filtered = Vec::with_capacity(roots.len());
        for root in roots {
            ensure!(safe_relative(root), "Invalid subtree path");
            if root
                .match_indices('/')
                .any(|(slash, _)| filtered.binary_search(&&root[..slash]).is_ok())
            {
                continue;
            }
            filtered.push(root);
        }

        let mut replacements = Vec::with_capacity(filtered.len());
        for root in &filtered {
            let prefix = format!("{root}/");
            let mut added = BTreeMap::new();
            populate(root, &mut |leaf| {
                ensure!(
                    leaf.relative == *root || leaf.relative.starts_with(&prefix),
                    "Replacement leaf escaped subtree"
                );
                ensure!(safe_relative(&leaf.relative), "Invalid replacement path");
                added.insert(
                    leaf.relative,
                    LeafData {
                        kind: leaf.kind,
                        id: leaf.id,
                        meta: leaf.meta,
                    },
                );
                Ok(())
            })?;
            replacements.push(((*root).to_owned(), added));
        }

        if building {
            let mut builds = self.builds.borrow_mut();
            let rows = builds
                .get_mut(&stamp.generation)
                .context("Index build not current")?;
            for (root, added) in replacements {
                let prefix = format!("{root}/");
                let upper = format!("{root}0");
                rows.remove(&root);
                rows.extract_if(prefix..upper, |_, _| true).for_each(drop);
                rows.extend(added);
            }
            drop(builds);
            self.snapshots.borrow_mut().remove(&stamp.generation);
            return Ok(());
        }

        let blob = self
            .blob_for(stamp.generation)?
            .context("Index blob missing")?;
        self.load_resident(stamp.generation, &blob)?;
        let mut pending = BTreeMap::<String, Option<LeafData>>::new();
        let mut deleted_changes = BTreeSet::new();
        {
            let all = self.candidates.borrow();
            let resident = all
                .get(&stamp.generation)
                .context("Sealed index not loaded")?;
            for (root, added) in replacements {
                let prefix = format!("{root}/");
                if find_base(&resident.base, &root).is_some() {
                    pending.insert(root.clone(), None);
                }
                let start = base_lower_bound(&resident.base, &prefix);
                let end = base_lower_bound(&resident.base, &format!("{root}0"));
                for index in start..end {
                    let (directory, basename, _) = resident.base.parts(index);
                    let mut path = String::with_capacity(directory.len() + basename.len());
                    path.push_str(directory);
                    path.push_str(basename);
                    pending.insert(path, None);
                }
                if resident.changes.contains_key(&root) && !pending.contains_key(&root) {
                    deleted_changes.insert(root.clone());
                }
                for (path, _) in resident.changes.range(prefix.clone()..format!("{root}0")) {
                    if !pending.contains_key(path) {
                        deleted_changes.insert(path.clone());
                    }
                }
                for (path, value) in added {
                    deleted_changes.remove(&path);
                    pending.insert(path, Some(value));
                }
            }
        }

        let tx = self
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        {
            let mut delete =
                tx.prepare_cached("DELETE FROM change WHERE generation=? AND relative=?")?;
            for path in &deleted_changes {
                delete.execute(params![stamp.generation, path])?;
            }
        }
        {
            let mut tombstone = tx.prepare_cached(
                "INSERT INTO change(generation,relative) VALUES(?,?)
                 ON CONFLICT(generation,relative) DO UPDATE SET kind=NULL,identity=NULL,meta=NULL",
            )?;
            let mut insert = tx.prepare_cached(
                "INSERT INTO change VALUES(?,?,?,?,?)
                 ON CONFLICT(generation,relative) DO UPDATE SET
                 kind=excluded.kind,identity=excluded.identity,meta=excluded.meta",
            )?;
            for (path, value) in &pending {
                if let Some(value) = value {
                    insert.execute(params![
                        stamp.generation,
                        path,
                        encode_kind(value.kind),
                        id_bytes(&value.id),
                        encode_meta(value.meta).as_slice(),
                    ])?;
                } else {
                    tombstone.execute(params![stamp.generation, path])?;
                }
            }
        }
        tx.commit()?;

        let mut layout_changed = false;
        let mut all = self.candidates.borrow_mut();
        let resident = all
            .get_mut(&stamp.generation)
            .context("Sealed index not loaded")?;
        for path in deleted_changes {
            layout_changed |= resident.changes.remove(&path).flatten().is_some();
        }
        for (path, value) in pending {
            let base_index = find_base(&resident.base, &path);
            let old_kind = match resident.changes.get(&path) {
                Some(previous) => previous.as_ref().map(|leaf| leaf.kind),
                None => base_index.map(|index| resident.base.parts(index).2),
            };
            layout_changed |= old_kind != value.as_ref().map(|leaf| leaf.kind);
            if let Some(index) = base_index {
                resident.removed.insert(index);
            }
            resident.changes.insert(path, value);
        }
        drop(all);
        if layout_changed {
            self.snapshots.borrow_mut().remove(&stamp.generation);
        }
        Ok(())
    }

    pub(super) fn seal(&mut self, build: Build) -> Result<Stamp> {
        self.check(&build.0, false)?;
        let generation = build.0.generation;
        let rows = self
            .builds
            .borrow_mut()
            .remove(&generation)
            .context("Index build not current")?;
        let blob = self.unique_blob_name(generation);
        let path = self.cache.join(&blob);
        let packed = match packed::Packed::write(
            &path,
            generation,
            rows.into_iter().map(|(relative, data)| data.leaf(relative)),
        ) {
            Ok(packed) => Arc::new(packed),
            Err(error) => return Err(storage_error(error)),
        };
        let publish = (|| -> Result<()> {
            sync_directory(&self.cache)?;
            let tx = self
                .db
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            ensure!(
                tx.execute(
                    "UPDATE scope SET done=1,blob=? WHERE generation=? AND done=0",
                    params![blob, generation]
                )? == 1,
                "Index build not current"
            );
            tx.commit()?;
            Ok(())
        })();
        if let Err(error) = publish {
            drop(packed);
            if matches!(self.blob_for(generation), Ok(current) if current.as_deref() != Some(blob.as_str()))
            {
                let _ = std::fs::remove_file(&path);
            }
            return Err(error);
        }
        self.candidates.borrow_mut().insert(
            generation,
            Resident {
                base: packed,
                changes: BTreeMap::new(),
                removed: BTreeSet::new(),
            },
        );
        self.directory_ids.borrow_mut().remove(&generation);
        self.snapshots.borrow_mut().remove(&generation);
        Ok(build.0)
    }

    #[cfg(all(test, windows, target_env = "msvc"))]
    pub(super) fn benchmark_snapshot(path: &Path) -> Result<(Self, Stamp, u64)> {
        let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        let policy = Connection::open_in_memory()?;
        let session = Arc::new(());
        let (generation, root, identity, blob): (i64, String, Vec<u8>, String) = db.query_row(
            "SELECT generation,root,identity,blob FROM scope WHERE done=1 AND blob IS NOT NULL ORDER BY generation DESC LIMIT 1",
            [], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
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
        let store = Self {
            db,
            policy,
            cache: path
                .parent()
                .context("Missing snapshot directory")?
                .to_owned(),
            session,
            builds: RefCell::new(BTreeMap::new()),
            candidates: RefCell::new(BTreeMap::new()),
            snapshots: RefCell::new(BTreeMap::new()),
            directory_ids: RefCell::new(BTreeMap::new()),
            retired: RefCell::new(BTreeSet::new()),
        };
        store.load_resident(generation, &blob)?;
        let count = store.candidates(&stamp)?.len() as u64;
        Ok((store, stamp, count))
    }

    #[cfg(test)]
    pub(super) fn page(&self, stamp: &Stamp, after: &str, name: Option<&str>) -> Result<Vec<Leaf>> {
        self.check(stamp, !stamp.partial)?;
        let mut records = Vec::new();
        let mut accept = |leaf: Leaf| {
            if leaf.relative.as_str() > after
                && name.is_none_or(|filter| {
                    leaf.relative
                        .rsplit('/')
                        .next()
                        .unwrap_or_default()
                        .to_lowercase()
                        == filter
                })
                && records.len() < CHUNK
            {
                records.push(leaf);
            }
            records.len() == CHUNK
        };
        if stamp.partial {
            if let Some(rows) = self.builds.borrow().get(&stamp.generation) {
                for (path, data) in rows {
                    if accept(data.leaf(path.clone())) {
                        break;
                    }
                }
            }
        } else {
            let blob = self
                .blob_for(stamp.generation)?
                .context("Index blob missing")?;
            self.load_resident(stamp.generation, &blob)?;
            let all = self.candidates.borrow();
            let resident = all
                .get(&stamp.generation)
                .context("Index generation unavailable")?;
            for leaf in MergeIter::new(resident) {
                if accept(leaf?) {
                    break;
                }
            }
        }
        Ok(records)
    }

    pub(super) fn candidates(&self, stamp: &Stamp) -> Result<Arc<Candidates>> {
        let sealed = self.generation_sealed(stamp)?;
        ensure!(
            stamp.partial != sealed,
            "Stale or incomplete index generation"
        );
        if let Some(snapshot) = self.snapshots.borrow().get(&stamp.generation) {
            return Ok(snapshot.clone());
        }
        let rows = if stamp.partial {
            let builds = self.builds.borrow();
            let map = builds
                .get(&stamp.generation)
                .context("Index build not current")?;
            rows::building(map.iter().map(|(path, data)| data.leaf(path.clone())))
        } else {
            if !self.candidates.borrow().contains_key(&stamp.generation) {
                let blob = self
                    .blob_for(stamp.generation)?
                    .context("Index blob missing")?;
                self.load_resident(stamp.generation, &blob)?;
            }
            let all = self.candidates.borrow();
            let resident = all
                .get(&stamp.generation)
                .context("Index generation unavailable")?;
            rows::mapped(
                resident.base.clone(),
                &resident.removed,
                resident.changes.iter().filter_map(|(path, value)| {
                    value.as_ref().map(|value| value.leaf(path.clone()))
                }),
            )
        };
        let rows = Arc::new(rows);
        self.snapshots
            .borrow_mut()
            .insert(stamp.generation, rows.clone());
        Ok(rows)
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
    fn ensure_stamp(&self, stamp: &Stamp) -> Result<()> {
        ensure!(
            Arc::ptr_eq(&self.session, &stamp.owner),
            "Index belongs to a previous session"
        );
        ensure!(
            !self.retired.borrow().contains(&stamp.generation),
            "Stale index generation"
        );
        let row: Option<(String, Vec<u8>, bool)> = self.db.query_row(
            "SELECT root,identity,policy IS NOT NULL AND journal IS NOT NULL AND next IS NOT NULL AND inaccessible IS NOT NULL FROM scope WHERE generation=?",
            [stamp.generation], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        ).optional()?;
        let (root, id, checkpointed) = row.context("Stale index generation")?;
        ensure!(
            stamp.scope.path.to_str() == Some(&root) && id == id_bytes(&stamp.scope.id),
            "Index scope changed"
        );
        ensure!(
            !stamp.checkpointed || checkpointed,
            "Resumed index checkpoint was invalidated"
        );
        Ok(())
    }
    fn generation_sealed(&self, stamp: &Stamp) -> Result<bool> {
        self.ensure_stamp(stamp)?;
        Ok(self.db.query_row(
            "SELECT done FROM scope WHERE generation=?",
            [stamp.generation],
            |r| r.get(0),
        )?)
    }
    fn blob_for(&self, generation: i64) -> Result<Option<String>> {
        Ok(self
            .db
            .query_row(
                "SELECT blob FROM scope WHERE generation=?",
                [generation],
                |r| r.get(0),
            )
            .optional()?
            .flatten())
    }
    fn blob_path(&self, name: &str) -> Result<PathBuf> {
        ensure!(valid_blob_name(name), "Invalid generation filename");
        let (path, exists) = owned_file(&self.cache, name)?;
        ensure!(exists, "Generation file missing");
        Ok(path)
    }
    fn read_changes(&self, generation: i64) -> Result<BTreeMap<String, Option<LeafData>>> {
        let mut changes = BTreeMap::new();
        let mut q = self.db.prepare(
            "SELECT relative,kind,identity,meta FROM change WHERE generation=? ORDER BY relative",
        )?;
        let mut rs = q.query([generation])?;
        while let Some(row) = rs.next()? {
            let path: String = row.get(0)?;
            ensure!(safe_relative(&path), "Invalid path in index");
            let kind: Option<i64> = row.get(1)?;
            let value = if let Some(kind) = kind {
                Some(LeafData {
                    kind: decode_kind(kind)?,
                    id: parse_id(row.get_ref(2)?.as_blob()?)?,
                    meta: decode_meta(row.get_ref(3)?.as_blob()?)?,
                })
            } else {
                None
            };
            changes.insert(path, value);
        }
        Ok(changes)
    }
    fn load_resident(&self, generation: i64, name: &str) -> Result<()> {
        if self.candidates.borrow().contains_key(&generation) {
            return Ok(());
        }
        let base = Arc::new(packed::Packed::open(&self.blob_path(name)?, generation)?);
        let changes = self.read_changes(generation)?;
        let removed = changes
            .keys()
            .filter_map(|path| find_base(&base, path))
            .collect();
        self.candidates.borrow_mut().insert(
            generation,
            Resident {
                base,
                changes,
                removed,
            },
        );
        Ok(())
    }
    #[cfg(test)]
    fn lookup(&self, generation: i64, path: &str) -> Result<Option<Leaf>> {
        let blob = self.blob_for(generation)?.context("Index blob missing")?;
        self.load_resident(generation, &blob)?;
        let all = self.candidates.borrow();
        let r = all
            .get(&generation)
            .context("Index generation unavailable")?;
        if let Some(value) = r.changes.get(path) {
            return Ok(value.as_ref().map(|v| v.leaf(path.to_owned())));
        }
        Ok(find_base(&r.base, path)
            .map(|i| r.base.leaf(i))
            .transpose()?)
    }
    pub(super) fn merge_one(&mut self, keep: &[&Stamp]) -> Result<bool> {
        let mut selected = None;
        for stamp in keep {
            if !Arc::ptr_eq(&self.session, &stamp.owner) || stamp.partial {
                continue;
            }
            let blob: Option<String> = self
                .db
                .query_row(
                    "SELECT blob FROM scope WHERE generation=? AND done=1",
                    [stamp.generation],
                    |row| row.get(0),
                )
                .optional()?
                .flatten();
            let Some(blob) = blob else {
                continue;
            };
            let count: i64 = self.db.query_row(
                "SELECT count(*) FROM change WHERE generation=?",
                [stamp.generation],
                |row| row.get(0),
            )?;
            let base_len = if let Some(resident) = self.candidates.borrow().get(&stamp.generation) {
                resident.base.len()
            } else {
                packed::Packed::open(&self.blob_path(&blob)?, stamp.generation)?.len()
            };
            if usize::try_from(count)? >= MERGE_MIN_CHANGES.max(base_len / 16) {
                selected = Some((stamp.generation, blob));
                break;
            }
        }
        let Some((generation, old_blob)) = selected else {
            return Ok(false);
        };
        self.load_resident(generation, &old_blob)?;
        let blob = self.unique_blob_name(generation);
        let path = self.cache.join(&blob);
        let all = self.candidates.borrow();
        let resident = all
            .get(&generation)
            .context("Index generation unavailable")?;
        let packed = match packed::Packed::write_merged(&path, generation, MergeIter::new(resident))
        {
            Ok(packed) => Arc::new(packed),
            Err(error) => return Err(storage_error(error)),
        };
        drop(all);
        let switch = (|| -> Result<()> {
            sync_directory(&self.cache)?;
            let tx = self
                .db
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            ensure!(
                tx.execute(
                    "UPDATE scope SET blob=? WHERE generation=? AND blob=?",
                    params![blob, generation, old_blob]
                )? == 1,
                "Generation changed during merge"
            );
            tx.execute("DELETE FROM change WHERE generation=?", [generation])?;
            tx.commit()?;
            Ok(())
        })();
        if let Err(error) = switch {
            if matches!(self.blob_for(generation), Ok(current) if current.as_deref() != Some(blob.as_str()))
            {
                let _ = std::fs::remove_file(&path);
            }
            return Err(error);
        }
        self.candidates
            .borrow_mut()
            .get_mut(&generation)
            .context("Index generation unavailable")?
            .base = packed;
        self.candidates
            .borrow_mut()
            .get_mut(&generation)
            .context("Index generation unavailable")?
            .changes
            .clear();
        self.snapshots.borrow_mut().remove(&generation);
        let old = self.blob_path(&old_blob)?;
        let _ = std::fs::remove_file(old);
        Ok(true)
    }
    fn unique_blob_name(&self, generation: i64) -> String {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        format!(
            "{BLOB_PREFIX}{generation}-{}-{nonce:x}-{}.bin",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        )
    }
}

fn valid_blob_name(name: &str) -> bool {
    let Some(body) = name
        .strip_prefix(BLOB_PREFIX)
        .and_then(|value| value.strip_suffix(".bin"))
    else {
        return false;
    };
    let mut parts = body.split('-');
    let valid = parts
        .next()
        .is_some_and(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
        && parts
            .next()
            .is_some_and(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
        && parts
            .next()
            .is_some_and(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_hexdigit()))
        && parts
            .next()
            .is_some_and(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()));
    valid && parts.next().is_none()
}

fn compare_path_parts(path: &str, directory: &str, basename: &str) -> std::cmp::Ordering {
    path.bytes().cmp(directory.bytes().chain(basename.bytes()))
}

fn base_lower_bound(base: &packed::Packed, path: &str) -> usize {
    let mut low = 0;
    let mut high = base.len();
    while low < high {
        let middle = low + (high - low) / 2;
        let (directory, basename, _) = base.parts(middle);
        if compare_path_parts(path, directory, basename).is_gt() {
            low = middle + 1;
        } else {
            high = middle;
        }
    }
    low
}

fn find_base(base: &packed::Packed, path: &str) -> Option<usize> {
    let index = base_lower_bound(base, path);
    if index < base.len() {
        let (directory, basename, _) = base.parts(index);
        (compare_path_parts(path, directory, basename).is_eq()).then_some(index)
    } else {
        None
    }
}

struct MergeIter<'a> {
    resident: &'a Resident,
    changes: std::iter::Peekable<std::collections::btree_map::Iter<'a, String, Option<LeafData>>>,
    base_index: usize,
}

impl<'a> MergeIter<'a> {
    fn new(resident: &'a Resident) -> Self {
        Self {
            resident,
            changes: resident.changes.iter().peekable(),
            base_index: 0,
        }
    }
}

impl Iterator for MergeIter<'_> {
    type Item = Result<Leaf>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if self.base_index == self.resident.base.len() {
                let (path, value) = self.changes.next()?;
                if let Some(value) = value {
                    return Some(Ok(value.leaf(path.clone())));
                }
                continue;
            }
            let (directory, basename, _) = self.resident.base.parts(self.base_index);
            match self
                .changes
                .peek()
                .map(|(path, _)| compare_path_parts(path, directory, basename))
            {
                Some(std::cmp::Ordering::Less) => {
                    let (path, value) = self.changes.next()?;
                    if let Some(value) = value {
                        return Some(Ok(value.leaf(path.clone())));
                    }
                }
                Some(std::cmp::Ordering::Equal) => {
                    self.base_index += 1;
                    let (path, value) = self.changes.next()?;
                    if let Some(value) = value {
                        return Some(Ok(value.leaf(path.clone())));
                    }
                }
                Some(std::cmp::Ordering::Greater) | None => {
                    let index = self.base_index;
                    self.base_index += 1;
                    return Some(self.resident.base.leaf(index));
                }
            }
        }
    }
}

fn sync_directory(path: &Path) -> Result<()> {
    #[cfg(unix)]
    std::fs::File::open(path)?.sync_all()?;
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

fn storage_error(error: anyhow::Error) -> anyhow::Error {
    if error.chain().any(|cause| {
        cause
            .downcast_ref::<std::io::Error>()
            .is_some_and(|io| io.kind() == std::io::ErrorKind::StorageFull)
    }) {
        anyhow::Error::new(std::io::Error::new(
            std::io::ErrorKind::StorageFull,
            error.to_string(),
        ))
    } else {
        error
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
        (CANDIDATE_ID, version @ (1 | 2 | 3 | 4 | 5 | CANDIDATE_SCHEMA_VERSION)) => {
            let check: String = tx.query_row("PRAGMA quick_check(1)", [], |r| r.get(0))?;
            if check != "ok" {
                return Err(DamagedCandidates.into());
            }
            let valid:bool=tx.query_row("SELECT EXISTS(SELECT 1 FROM pragma_table_info('scope') WHERE name='blob') AND EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='change')",[],|r|r.get(0))?;
            if version != CANDIDATE_SCHEMA_VERSION || !valid {
                #[cfg(windows)]
                {
                    let free = fyler_fsops::index_io::local_cache_available(cache)?;
                    let needed = std::fs::metadata(path)?
                        .len()
                        .saturating_add(256 * 1024 * 1024);
                    ensure!(
                        free >= needed,
                        "Insufficient space for safe filename-index repair"
                    );
                }
                tx.execute_batch("DROP TABLE IF EXISTS leaf; DROP TABLE IF EXISTS change; DROP TABLE IF EXISTS scope;")?;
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
    db.pragma_update(None, "synchronous", "FULL")?;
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
mod recovery_tests;
#[cfg(test)]
mod tests;
