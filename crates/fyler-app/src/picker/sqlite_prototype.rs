//! Generated-fixture-only SQLite experiment. No application profile, OS
//! volume discovery, startup hook, or personal files are reachable here.
use super::*;
use anyhow::{Context, Result, bail, ensure};
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use tempfile::TempDir;

mod handoff;
mod incremental;

pub(crate) const ARGUMENT: &str = "--internal-generated-search-index";
const MAX_FILES: usize = 100_000;
const PROOF: Duration = Duration::from_secs(3);
const VERSION: i64 = 2;
const SCHEMA: &str = "
CREATE TABLE roots (
  slot INTEGER PRIMARY KEY, identity BLOB NOT NULL, epoch INTEGER NOT NULL,
  complete INTEGER NOT NULL CHECK(complete IN (0,1)),
  nrows INTEGER NOT NULL CHECK(nrows >= 0)
) STRICT;
CREATE TABLE entries (
  slot INTEGER NOT NULL, rel TEXT NOT NULL COLLATE BINARY, kind INTEGER NOT NULL,
  hidden INTEGER NOT NULL CHECK(hidden IN (0,1)), identity BLOB NOT NULL,
  PRIMARY KEY(slot,rel)
) WITHOUT ROWID, STRICT;
PRAGMA user_version=2;";

/// Only the synthetic fixture manager can mint a proof. The hydrated
/// shortlist expires independently of the remaining UI display lease.
pub(super) struct Coverage {
    registered_root: FixtureRoot,
    snapshot: u64,
    until: Instant,
    identities: HashMap<Box<str>, FileIdentity>,
}
impl Coverage {
    pub(super) fn valid(&self) -> bool {
        Instant::now() < self.until
            && self.registered_root.settled()
            && self.registered_root.epoch.load(Ordering::Acquire) == self.snapshot
    }
    /// Call on the search/selection verification path, not on picker dispatch.
    pub(super) fn registered_root_readable(&self, scope: &Path) -> bool {
        scope == self.registered_root.path || self.registered_root.readable()
    }
    pub(super) fn expires(&self) -> Instant {
        self.until
    }
    pub(super) fn matches(&self, relative: &str, observed: &FileIdentity) -> bool {
        self.valid() && self.identities.get(relative) == Some(observed)
    }
}

#[derive(Clone)]
struct FixtureRoot {
    slot: i64,
    path: PathBuf,
    identity: FileIdentity,
    epoch: Arc<AtomicU64>,
    mutations_inflight: Arc<std::sync::atomic::AtomicUsize>,
}

struct Fixture {
    // TempDir is retained for this entire invocation. There is no command
    // line argument or environment variable to select an indexing input.
    _state: TempDir,
    roots: Vec<FixtureRoot>,
    db: PathBuf,
}
impl Fixture {
    fn new() -> Result<Self> {
        let state = tempfile::tempdir().context("Create isolated generated index fixture")?;
        let mut roots = Vec::new();
        for slot in 1..=2 {
            let path = state.path().join(format!("generated-{slot}"));
            std::fs::create_dir(&path)?;
            let identity = fyler_fsops::catalog::current_root_identity(&path)
                .context("Bind generated root")?;
            roots.push(FixtureRoot {
                slot,
                path,
                identity,
                epoch: Arc::new(AtomicU64::new(1)),
                mutations_inflight: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            });
        }
        let db = state.path().join("prototype.sqlite");
        let connection = Connection::open(&db)?;
        connection.execute_batch(SCHEMA)?;
        Ok(Self {
            _state: state,
            roots,
            db,
        })
    }
    fn writable(&self) -> Result<Connection> {
        let connection = Connection::open_with_flags(&self.db, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        connection.busy_timeout(Duration::ZERO)?;
        Ok(connection)
    }
    fn reader(&self) -> Result<Connection> {
        let connection = Connection::open_with_flags(&self.db, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        connection.busy_timeout(Duration::ZERO)?;
        Ok(connection)
    }
    fn root(&self, slot: usize) -> Result<&FixtureRoot> {
        self.roots.get(slot).context("Unknown generated root")
    }
    fn seed(&self, n: usize) -> Result<()> {
        ensure!(
            (1..=MAX_FILES).contains(&n),
            "Use 1 to {MAX_FILES} generated names per root"
        );
        for root in &self.roots {
            root.changed();
            std::fs::create_dir_all(root.path.join("sub"))?;
            std::fs::create_dir_all(root.path.join("sub-copy"))?;
            for id in 0..n {
                let dir = if id % 2 == 0 { "sub" } else { "sub-copy" };
                std::fs::write(root.path.join(dir).join(format!("資料-{id:06}.txt")), [])?;
            }
        }
        Ok(())
    }

    fn rebuild(
        &self,
        root: &FixtureRoot,
        cancel: &AtomicBool,
        mut before_seal: impl FnMut() -> Result<()>,
    ) -> Result<usize> {
        ensure!(
            self.owns(root) && root.settled() && root.readable(),
            "Generated root was replaced or is unavailable"
        );
        ensure!(!cancel.load(Ordering::Acquire), "Superseded indexing");
        let snapshot = root.epoch.load(Ordering::Acquire);
        let mut connection = self.writable()?;
        let transaction = connection.transaction()?;
        transaction.execute("DELETE FROM entries WHERE slot=?", [root.slot])?;
        // The old complete generation survives cancellation/failure; it
        // cannot be served against a different fixture epoch or root ID.
        transaction.execute("DELETE FROM roots WHERE slot=?", [root.slot])?;
        transaction.execute(
            "INSERT INTO roots VALUES(?,?,?,0,0)",
            params![
                root.slot,
                identity_bytes(&root.identity),
                i64::try_from(snapshot)?
            ],
        )?;
        let mut failure = None;
        let mut count = 0;
        let mut omitted = false;
        {
            let mut insert = transaction.prepare_cached("INSERT INTO entries VALUES(?,?,?,?,?)")?;
            let summary = fyler_fsops::catalog::build_catalog(
                &root.path,
                cancel,
                |rows| {
                    if failure.is_some() {
                        return;
                    }
                    for row in rows {
                        if cancel.load(Ordering::Acquire) {
                            break;
                        }
                        if count >= MAX_FILES + 2 {
                            failure = Some(anyhow::anyhow!("Generated index row budget reached"));
                            break;
                        }
                        let Some(identity) = fyler_fsops::catalog::current_candidate_identity(
                            &root.path,
                            &row.display,
                            row.kind,
                            true,
                        ) else {
                            omitted = true;
                            continue;
                        };
                        if let Err(error) = insert.execute(params![
                            root.slot,
                            row.display.as_ref(),
                            kind_id(row.kind),
                            i64::from(row.hidden),
                            identity_bytes(&identity)
                        ]) {
                            failure = Some(error.into());
                            break;
                        }
                        count += 1;
                    }
                },
                |_| {},
            )?;
            if let Some(error) = failure {
                return Err(error);
            }
            ensure!(
                summary.is_some_and(|s| s.skipped_directories == 0 && s.indexed_count == count)
                    && !omitted,
                "Generated snapshot was partial or cancelled"
            );
        }
        before_seal()?;
        ensure!(
            !cancel.load(Ordering::Acquire)
                && root.settled()
                && snapshot == root.epoch.load(Ordering::Acquire)
                && root.readable(),
            "Generated source changed before sealing"
        );
        transaction.execute(
            "UPDATE roots SET complete=1,nrows=? WHERE slot=?",
            params![i64::try_from(count)?, root.slot],
        )?;
        transaction.commit()?;
        Ok(count)
    }

    fn owns(&self, root: &FixtureRoot) -> bool {
        self.roots
            .iter()
            .any(|known| known.slot == root.slot && Arc::ptr_eq(&known.epoch, &root.epoch))
    }

    /// Runs off the visible picker path. A prototype provider never asks
    /// the ordinary local matcher to wait for SQLite or this read.
    fn read_subtree(
        &self,
        root: &FixtureRoot,
        subtree: &str,
        cancel: &AtomicBool,
    ) -> Result<Arc<SearchCatalog>> {
        ensure!(self.owns(root), "Not a generated root");
        let started = Instant::now();
        let until = started + PROOF;
        let still = || !cancel.load(Ordering::Acquire) && Instant::now() < until;
        ensure!(
            still() && root.settled() && root.readable(),
            "Generated root is inaccessible or superseded"
        );
        ensure!(
            subtree.is_empty() || safe_relative(subtree),
            "Invalid subtree"
        );
        let connection = self.reader()?;
        // Use one SQLite read transaction so metadata, scope coverage, and
        // candidate rows always come from the same committed generation.
        connection.execute_batch("BEGIN")?;
        let version: i64 = connection.pragma_query_value(None, "user_version", |r| r.get(0))?;
        ensure!(version == VERSION, "Unknown experiment schema");
        let (identity, snapshot, complete): (Vec<u8>, i64, bool) = connection
            .query_row(
                "SELECT identity,epoch,complete FROM roots WHERE slot=?",
                [root.slot],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?
            .context("No completed index for this root")?;
        let snapshot = u64::try_from(snapshot)?;
        ensure!(
            identity == identity_bytes(&root.identity)
                && complete
                && snapshot == root.epoch.load(Ordering::Acquire),
            "Incomplete, stale or replaced index"
        );
        let path = if subtree.is_empty() {
            root.path.clone()
        } else {
            root.path.join(subtree)
        };
        let subtree_identity = if subtree.is_empty() {
            root.identity.clone()
        } else {
            let (bytes, hidden): (Vec<u8>, bool) = connection
                .query_row(
                    "SELECT identity,hidden FROM entries WHERE slot=? AND rel=? AND kind=1",
                    params![root.slot, subtree],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?
                .context("Subtree has no complete indexed coverage")?;
            ensure!(
                !hidden,
                "Hidden subtree uses the ordinary local visibility rules"
            );
            parse_identity(&bytes)?
        };
        let readable = || {
            fyler_fsops::catalog::current_root_identity(&path).as_ref() == Some(&subtree_identity)
        };
        ensure!(readable(), "Generated subtree is inaccessible or replaced");
        let mut descriptor = SearchCatalog::new(&path);
        descriptor.source = OnceLock::from(subtree_identity.clone());
        descriptor.complete.store(true, Ordering::Release);
        let mut identities = HashMap::new();
        let mut batch = Vec::with_capacity(512);
        // BINARY range upper bound uses the next ASCII byte after '/'; it
        // excludes sibling 'sub-copy' and makes no LIKE wildcard active.
        let (sql, prefix, upper) = if subtree.is_empty() {
            (
                "SELECT rel,kind,hidden,identity FROM entries WHERE slot=?1 ORDER BY rel",
                "",
                "".to_owned(),
            )
        } else {
            (
                "SELECT rel,kind,hidden,identity FROM entries WHERE slot=?1 AND rel>=?2 AND rel<?3 ORDER BY rel",
                subtree,
                format!("{subtree}0"),
            )
        };
        let prefix_bound = if subtree.is_empty() {
            String::new()
        } else {
            format!("{prefix}/")
        };
        let mut query = connection.prepare(sql)?;
        let mut rows = if subtree.is_empty() {
            query.query([root.slot])?
        } else {
            query.query(params![root.slot, prefix_bound, upper])?
        };
        while let Some(row) = rows.next()? {
            ensure!(still(), "Index read was delayed or superseded");
            let name: String = row.get(0)?;
            let name = name
                .strip_prefix(&prefix_bound)
                .context("Index scope mismatch")?;
            ensure!(safe_relative(name), "Invalid indexed relative path");
            ensure!(
                identities.len() < MAX_FILES + 2,
                "Generated index snapshot too large"
            );
            let kind = decode_kind(row.get(1)?)?;
            let hidden: bool = row.get(2)?;
            let id = parse_identity(&row.get::<_, Vec<u8>>(3)?)?;
            identities.insert(name.into(), id);
            let candidate = SearchCandidate::new(name.to_owned(), kind, hidden);
            batch.push(candidate);
            if batch.len() == 512 {
                descriptor.append_build_batch(std::mem::take(&mut batch));
            }
        }
        if !batch.is_empty() {
            descriptor.append_build_batch(batch);
        }
        drop(rows);
        drop(query);
        connection.execute_batch("COMMIT")?;
        ensure!(
            still()
                && root.settled()
                && root.readable()
                && readable()
                && snapshot == root.epoch.load(Ordering::Acquire),
            "Generated coverage changed during read"
        );
        descriptor.prototype = Some(Coverage {
            registered_root: root.clone(),
            snapshot,
            until,
            identities,
        });
        Ok(Arc::new(descriptor))
    }
}

impl FixtureRoot {
    fn readable(&self) -> bool {
        fyler_fsops::catalog::current_root_identity(&self.path).as_ref() == Some(&self.identity)
    }
    fn settled(&self) -> bool {
        self.mutations_inflight.load(Ordering::Acquire) == 0
    }
    fn changed(&self) -> u64 {
        self.epoch.fetch_add(1, Ordering::AcqRel)
    }
}

fn safe_relative(name: &str) -> bool {
    name.len() <= 4096
        && name
            .split('/')
            .all(|s| !matches!(s, "" | "." | "..") && !s.contains(['\\', ':', '\0']))
}
fn kind_id(kind: EntryKind) -> i64 {
    match kind {
        EntryKind::Dir => 1,
        EntryKind::File => 2,
        EntryKind::Symlink => 3,
    }
}
fn decode_kind(kind: i64) -> Result<EntryKind> {
    Ok(match kind {
        1 => EntryKind::Dir,
        2 => EntryKind::File,
        3 => EntryKind::Symlink,
        _ => bail!("Unknown indexed kind"),
    })
}
fn identity_bytes(id: &FileIdentity) -> Vec<u8> {
    [
        id.volume.to_le_bytes().as_slice(),
        id.file.to_le_bytes().as_slice(),
    ]
    .concat()
}
fn parse_identity(bytes: &[u8]) -> Result<FileIdentity> {
    ensure!(bytes.len() == 24, "Invalid index identity");
    Ok(FileIdentity {
        volume: u64::from_le_bytes(bytes[..8].try_into()?),
        file: u128::from_le_bytes(bytes[8..].try_into()?),
    })
}

/// Rank using the normal Picker worker, never SQL collation/rank. The only
/// alternative used by this experiment is where the candidate rows came from.
fn search(catalog: Arc<SearchCatalog>, query: &str, include_hidden: bool) -> Result<GuiEvent> {
    let (tx, rx) = mpsc::channel();
    let worker = PickerSearchWorker::new(CountingSender::new(
        tx,
        Arc::new(crate::queue_stats::QueueGauge::new()),
    ))?;
    worker.request_scope(PaneId::new(1), 3, query, vec![(catalog, include_hidden)]);
    let until = Instant::now() + Duration::from_secs(4);
    loop {
        let event = rx
            .recv_timeout(until.saturating_duration_since(Instant::now()))
            .context("Generated search worker did not publish")?;
        if matches!(
            event,
            GuiEvent::PickerResults {
                retrieving: false,
                ..
            }
        ) {
            return Ok(event);
        }
    }
}

fn memory_subtree(root: &Path) -> Result<Arc<SearchCatalog>> {
    let identity =
        fyler_fsops::catalog::current_root_identity(root).context("Local source unavailable")?;
    let mut catalog = SearchCatalog::new(root);
    catalog.source = OnceLock::from(identity);
    fyler_fsops::catalog::build_catalog(
        root,
        &AtomicBool::new(false),
        |batch| catalog.append_build_batch(batch),
        |_| {},
    )?
    .context("Local scan cancelled")?;
    catalog.complete.store(true, Ordering::Release);
    Ok(Arc::new(catalog))
}

pub(crate) fn run_generated() -> Result<()> {
    let mut args = std::env::args().skip(2);
    let count = args.next().map_or(Ok(10_000), |s| s.parse::<usize>())?;
    let query = args
        .next()
        .unwrap_or_else(|| "exact:資料-000008.txt".into());
    ensure!(
        args.next().is_none(),
        "Use {ARGUMENT} [files per generated root] [query]"
    );
    generated_trial(count, &query)
}

fn generated_trial(count: usize, query: &str) -> Result<()> {
    let workspace = Fixture::new()?;
    workspace.seed(count)?;
    let zero = AtomicBool::new(false);
    let start = Instant::now();
    let mut scopes = Vec::new();
    for root in &workspace.roots {
        scopes.push(workspace.rebuild(root, &zero, || Ok(()))?);
    }
    let build = start.elapsed();
    let bytes = std::fs::metadata(&workspace.db)?.len();
    let root = workspace.root(0)?;
    let local_path = root.path.join("sub");
    let at = Instant::now();
    let memory = memory_subtree(&local_path)?;
    let scan = at.elapsed();
    let at = Instant::now();
    let local = search(memory.clone(), query, false)?;
    let memory_elapsed = at.elapsed();
    let at = Instant::now();
    let candidate = workspace.read_subtree(root, "sub", &zero)?;
    let (tx, rx) = mpsc::channel();
    tx.send(Ok(candidate.clone()))?;
    let chosen = ReadySource::new(rx).choose(memory.clone());
    ensure!(
        Arc::ptr_eq(&candidate, &chosen),
        "Generated warm coverage expired"
    );
    let matched = search(chosen, query, false)?;
    let indexed = at.elapsed();
    ensure!(
        matches!(
            local,
            GuiEvent::PickerResults {
                fresh_until: Some(_),
                query_error: None,
                ..
            }
        ) && matches!(
            matched,
            GuiEvent::PickerResults {
                fresh_until: Some(_),
                query_error: None,
                ..
            }
        ) && result_paths(&local) == result_paths(&matched),
        "SQLite and local search disagree"
    );
    println!("Generated roots=2 files/root={count} indexed_rows={scopes:?} db_bytes={bytes}");
    println!(
        "Build {:?}; local walk {:?}; warm memory query {:?}; SQLite hydrate + fresh local query {:?}",
        build, scan, memory_elapsed, indexed
    );
    let global_at = Instant::now();
    let generated = workspace
        .roots
        .iter()
        .map(|root| workspace.read_subtree(root, "", &zero))
        .collect::<Result<Vec<_>>>()?;
    let global = search_scopes(generated, &format!("workspace: {query}"))?;
    let global_elapsed = global_at.elapsed();
    println!(
        "Local verified rows={}; both generated roots verified rows={}; combined generated {:?}; no PC-wide scan or profile changes",
        result_paths(&matched).len(),
        result_paths(&global).len(),
        global_elapsed
    );
    let replay = measure_reuse(&workspace, root, memory, &zero)?;
    let delta = incremental::run_sample(&workspace, count)?;
    handoff::run_sample(&workspace, count)?;

    let ms = |d: Duration| d.as_secs_f64() * 1000.0;
    println!(
        "FYLER_SQLITE_TRIAL_V1 {}",
        serde_json::json!({
            "schema": 1, "root_count": scopes.len(), "files_per_root": count,
            "db_bytes": bytes, "build_ms": ms(build),
            "local_walk_ms": ms(scan), "local_search_ms": ms(memory_elapsed),
            "hydrate_and_search_ms": ms(indexed), "scoped_pair_ms": ms(global_elapsed),
            "local_replay_ms": ms(replay.local), "replay_hydrate_ms": ms(replay.hydrate),
            "ready_replay_ms": ms(replay.ready), "ready_reuse_count": replay.reused,
            "delta_commit_ms": ms(delta), "local_verified_rows": result_paths(&local).len(),
            "scoped_pair_verified_rows": result_paths(&global).len(),
        })
    );
    Ok(())
}

fn result_paths(event: &GuiEvent) -> Vec<&str> {
    if let GuiEvent::PickerResults {
        results,
        fresh_until: Some(_),
        query_error: None,
        ..
    } = event
    {
        results.iter().map(|hit| hit.display.as_str()).collect()
    } else {
        vec![]
    }
}
/// Generated-only simulation of a warmed request provider. Retain the
/// immutable exact coverage for subsequent keystrokes without touching the
/// database; replacing/expiring it returns to the current local view.
struct ReadySource {
    pending: mpsc::Receiver<Result<Arc<SearchCatalog>>>,
    warm: Option<Arc<SearchCatalog>>,
}
impl ReadySource {
    fn new(pending: mpsc::Receiver<Result<Arc<SearchCatalog>>>) -> Self {
        Self {
            pending,
            warm: None,
        }
    }
    fn choose(&mut self, local: Arc<SearchCatalog>) -> Arc<SearchCatalog> {
        // Never stat or wait for SQLite on the picker dispatch path.
        if let Ok(reply) = self.pending.try_recv() {
            self.warm = reply.ok();
        }
        if let Some(warm) = &self.warm
            && warm.prototype.is_some()
            && warm.active()
            && warm.root.as_ref() == local.root.as_ref()
            && warm.source.get() == local.source.get()
        {
            return warm.clone();
        }
        self.warm = None;
        local
    }
}

struct QueryTrial {
    worker: PickerSearchWorker,
    rx: mpsc::Receiver<GuiEvent>,
    request: u64,
}
impl QueryTrial {
    fn new() -> Result<Self> {
        let (tx, rx) = mpsc::channel();
        let worker = PickerSearchWorker::new(CountingSender::new(
            tx,
            Arc::new(crate::queue_stats::QueueGauge::new()),
        ))?;
        Ok(Self {
            worker,
            rx,
            request: 0,
        })
    }
    fn measured(&mut self, source: Arc<SearchCatalog>, query: &str) -> Result<GuiEvent> {
        self.request += 1;
        self.worker
            .request_scope(PaneId::new(1), self.request, query, vec![(source, false)]);
        let until = Instant::now() + Duration::from_secs(4);
        loop {
            let event = self
                .rx
                .recv_timeout(until.saturating_duration_since(Instant::now()))?;
            if matches!(event,GuiEvent::PickerResults{request_id,retrieving:false,..} if request_id==self.request)
            {
                ensure!(
                    matches!(
                        event,
                        GuiEvent::PickerResults {
                            query_error: None,
                            fresh_until: Some(_),
                            ..
                        }
                    ),
                    "Generated search result became unavailable"
                );
                return Ok(event);
            }
        }
    }
}

struct ReplayMeasurement {
    local: Duration,
    hydrate: Duration,
    ready: Duration,
    reused: usize,
}

fn measure_reuse(
    workspace: &Fixture,
    root: &FixtureRoot,
    local: Arc<SearchCatalog>,
    cancel: &AtomicBool,
) -> Result<ReplayMeasurement> {
    let query = ["資料 008", "資料 0080", "資料 00803"];
    let mut memory = QueryTrial::new()?;
    let at = Instant::now();
    let expected = query
        .iter()
        .map(|q| memory.measured(local.clone(), q))
        .collect::<Result<Vec<_>>>()?;
    let memory_elapsed = at.elapsed();

    let at = Instant::now();
    let indexed = workspace.read_subtree(root, "sub", cancel)?;
    let hydrated = at.elapsed();
    let (tx, rx) = mpsc::channel();
    tx.send(Ok(indexed.clone()))?;
    let mut ready = ReadySource::new(rx);
    let mut worker = QueryTrial::new()?;
    let at = Instant::now();
    let mut warm = 0;
    for (needle, expected) in query.iter().zip(expected) {
        let source = ready.choose(local.clone());
        warm += usize::from(Arc::ptr_eq(&source, &indexed));
        let tested = worker.measured(source, needle)?;
        ensure!(
            result_paths(&tested) == result_paths(&expected),
            "Warm search differs from local result"
        );
    }
    let ready_elapsed = at.elapsed();
    println!(
        "3 successive queries: memory {:?}; hydrate once {:?}; subsequent same Picker worker queries {:?} (warm coverage used {warm}/3)",
        memory_elapsed, hydrated, ready_elapsed
    );
    Ok(ReplayMeasurement {
        local: memory_elapsed,
        hydrate: hydrated,
        ready: ready_elapsed,
        reused: warm,
    })
}

fn search_scopes(sources: Vec<Arc<SearchCatalog>>, query: &str) -> Result<GuiEvent> {
    ensure!(!sources.is_empty(), "Generated scope unavailable");
    ensure!(
        sources.len() <= crate::pane_runtime::MAX_PANES,
        "Too many generated roots"
    );
    let (tx, rx) = mpsc::channel();
    let worker = PickerSearchWorker::new(CountingSender::new(
        tx,
        Arc::new(crate::queue_stats::QueueGauge::new()),
    ))?;
    worker.request_scope(
        PaneId::new(1),
        3,
        query,
        sources.into_iter().map(|source| (source, false)).collect(),
    );
    let until = Instant::now() + Duration::from_secs(4);
    loop {
        let event = rx
            .recv_timeout(until.saturating_duration_since(Instant::now()))
            .context("Generated scopes unavailable or timed out")?;
        match &event {
            GuiEvent::PickerResults {
                query_error: Some(error),
                ..
            } => bail!("{error}"),
            GuiEvent::PickerResults {
                indexing: false,
                retrieving: false,
                fresh_until: Some(_),
                ..
            } => return Ok(event),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn fixture() -> Result<Fixture> {
        let workspace = Fixture::new()?;
        workspace.seed(12)?;
        Ok(workspace)
    }
    fn full(workspace: &Fixture, root: &FixtureRoot) -> Result<()> {
        workspace.rebuild(root, &AtomicBool::new(false), || Ok(()))?;
        Ok(())
    }
    #[test]
    fn cold_locked_partial_or_expired_sqlite_never_blocks_the_local_source() -> Result<()> {
        let work = fixture()?;
        let root = work.root(0)?;
        let local_path = root.path.join("sub");
        let local = memory_subtree(&local_path)?;
        let (tx, rx) = mpsc::channel();
        let mut ready = ReadySource::new(rx);
        let first = ready.choose(local.clone());
        assert!(Arc::ptr_eq(&first, &local)); // provider not ready at all
        let query = "exact:資料-000008.txt";
        assert_eq!(
            result_paths(&search(first, query, false)?),
            ["資料-000008.txt"]
        );
        let cancel = AtomicBool::new(false);
        tx.send(work.read_subtree(root, "sub", &cancel))?;
        assert!(Arc::ptr_eq(&ready.choose(local.clone()), &local));
        full(&work, root)?;
        let lock = work.writable()?;
        lock.execute_batch("BEGIN EXCLUSIVE")?;
        let busy = work.read_subtree(root, "sub", &cancel);
        assert!(busy.is_err());
        tx.send(busy)?;
        assert!(Arc::ptr_eq(&ready.choose(local.clone()), &local));
        lock.execute_batch("ROLLBACK")?;

        let warm = work.read_subtree(root, "sub", &cancel)?;
        tx.send(Ok(warm.clone()))?;
        let chosen = ready.choose(local.clone());
        assert!(Arc::ptr_eq(&chosen, &warm));
        assert!(Arc::ptr_eq(&ready.choose(local.clone()), &warm));
        assert_eq!(
            result_paths(&search(chosen, query, false)?),
            ["資料-000008.txt"]
        );
        assert!(work.read_subtree(root, "sub/../sub-copy", &cancel).is_err());

        let mut expired = work.read_subtree(root, "sub", &cancel)?;
        Arc::get_mut(&mut expired)
            .unwrap()
            .prototype
            .as_mut()
            .unwrap()
            .until = Instant::now();
        tx.send(Ok(expired))?;
        assert!(Arc::ptr_eq(&ready.choose(local.clone()), &local));
        work.writable()?
            .execute("UPDATE roots SET complete=0 WHERE slot=1", [])?;
        tx.send(work.read_subtree(root, "sub", &cancel))?;
        assert!(Arc::ptr_eq(&ready.choose(local.clone()), &local));
        Ok(())
    }

    #[test]
    fn delayed_index_does_not_serialize_the_local_worker_and_a_new_epoch_drops_cached_rows()
    -> Result<()> {
        let f = fixture()?;
        let root = f.root(0)?;
        full(&f, root)?;
        let local = memory_subtree(&root.path.join("sub"))?;
        thread::scope(|scope| -> Result<()> {
            let (gate, hold) = mpsc::channel();
            let (tx, rx) = mpsc::channel();
            let work = &f;
            scope.spawn(move || {
                let result = hold
                    .recv_timeout(Duration::from_secs(3))
                    .context("Generated test release missing")
                    .and_then(|()| work.read_subtree(root, "sub", &AtomicBool::new(false)));
                let _ = tx.send(result);
            });
            let mut ready = ReadySource::new(rx);
            let still_local = ready.choose(local.clone());
            assert!(Arc::ptr_eq(&still_local, &local));
            assert_eq!(
                result_paths(&search(still_local, "exact:資料-000008.txt", false)?),
                ["資料-000008.txt"]
            );
            gate.send(())?;
            // Wait on the fixture join, not on the simulated picker dispatch.
            let until = Instant::now() + Duration::from_secs(3);
            let indexed = loop {
                let selected = ready.choose(local.clone());
                if !Arc::ptr_eq(&selected, &local) {
                    break selected;
                }
                ensure!(
                    Instant::now() < until,
                    "Generated query provider never became ready"
                );
                thread::sleep(Duration::from_millis(1));
            };
            assert!(Arc::ptr_eq(&ready.choose(local.clone()), &indexed));
            root.changed();
            assert!(!indexed.active());
            assert!(Arc::ptr_eq(&ready.choose(local.clone()), &local));
            Ok(())
        })
    }

    #[test]
    fn latest_generated_query_and_cancelled_build_never_publish_a_partial_generation() -> Result<()>
    {
        let work = fixture()?;
        let root = work.root(0)?;
        full(&work, root)?;
        let stop = AtomicBool::new(false);
        let at_first = work.read_subtree(root, "sub", &stop)?;
        // Cancel just after every row has reached the uncommitted generation.
        assert!(
            work.rebuild(root, &stop, || {
                stop.store(true, Ordering::Release);
                Ok(())
            })
            .is_err()
        );
        let connection = work.reader()?;
        let (count, pending): (i64, i64) = connection.query_row(
            "SELECT (SELECT count(*) FROM entries),(SELECT count(*) FROM roots WHERE complete=0)",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        assert_eq!((count, pending), (14, 0));
        assert!(work.read_subtree(root, "sub", &stop).is_err());

        let (tx, rx) = mpsc::channel();
        let worker = PickerSearchWorker::new(CountingSender::new(
            tx,
            Arc::new(crate::queue_stats::QueueGauge::new()),
        ))?;
        let pane = PaneId::new(1);
        worker.request_scope(
            pane,
            100,
            "exact:資料-000006.txt",
            vec![(at_first.clone(), false)],
        );
        worker.invalidate_pending();
        worker.request_scope(pane, 101, "exact:資料-000008.txt", vec![(at_first, false)]);
        let latest = loop {
            let event = rx.recv_timeout(Duration::from_secs(2))?;
            if matches!(
                event,
                GuiEvent::PickerResults {
                    request_id: 101,
                    ..
                }
            ) {
                break event;
            }
        };
        assert_eq!(result_paths(&latest), ["資料-000008.txt"]);
        assert!(rx.try_recv().is_err());
        Ok(())
    }

    #[test]
    fn generated_global_search_distinguishes_same_names_and_rechecks_replacements() -> Result<()> {
        let work = fixture()?;
        let [a, b] = [work.root(0)?, work.root(1)?];
        full(&work, a)?;
        full(&work, b)?;
        let stop = AtomicBool::new(false);
        let roots = vec![
            work.read_subtree(a, "", &stop)?,
            work.read_subtree(b, "", &stop)?,
        ];
        let latest = search_scopes(roots, "workspace: exact:資料-000008.txt")?;
        let GuiEvent::PickerResults {
            results,
            indexed_count,
            ..
        } = latest
        else {
            unreachable!()
        };
        assert_eq!(indexed_count, 2);
        assert_eq!(results.len(), 2);
        assert_ne!(results[0].target.root, results[1].target.root);
        assert!(
            results
                .iter()
                .all(|hit| hit.display.ends_with("資料-000008.txt"))
        );
        let query = "exact:資料-000008.txt";
        let only = work.read_subtree(a, "sub", &stop)?;
        let before = search(only.clone(), query, false)?;
        let GuiEvent::PickerResults { results, .. } = before else {
            unreachable!()
        };
        let approved = results[0].target.clone();
        assert_eq!(
            only.check_selection(
                &approved.root,
                "資料-000008.txt",
                EntryKind::File,
                false,
                query
            ),
            Some(approved.identity)
        );
        let path = a.path.join("sub/資料-000008.txt");
        std::fs::rename(&path, a.path.join("removed-name"))?;
        std::fs::write(&path, "replacement")?;
        // Even before the generated fixture publishes its epoch change,
        // a same-name new object cannot stand in for the indexed one.
        assert!(result_paths(&search(only.clone(), query, false)?).is_empty());
        assert!(
            only.check_selection(
                &approved.root,
                "資料-000008.txt",
                EntryKind::File,
                false,
                query
            )
            .is_none()
        );
        a.changed();
        assert!(!only.active());
        assert!(work.read_subtree(a, "sub", &stop).is_err());
        std::fs::rename(&a.path, a.path.with_file_name("old-generated-root"))?;
        std::fs::create_dir(&a.path)?;
        assert!(work.rebuild(a, &stop, || Ok(())).is_err());
        assert!(work.read_subtree(a, "", &stop).is_err());
        assert_eq!(
            result_paths(&search(work.read_subtree(b, "sub", &stop)?, query, false)?),
            ["資料-000008.txt"]
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn generated_scope_revoked_after_hydration_yields_no_name_count_or_selection() -> Result<()> {
        use std::fs::{self, Permissions};
        use std::os::unix::fs::PermissionsExt;

        let f = fixture()?;
        let root = f.root(0)?;
        let cancel = AtomicBool::new(false);
        full(&f, root)?;
        let indexed = f.read_subtree(root, "sub", &cancel)?;
        let path = root.path.join("sub");
        let local = memory_subtree(&path)?;
        let needle = "exact:資料-000008.txt";
        let GuiEvent::PickerResults { results, .. } = search(indexed.clone(), needle, false)?
        else {
            bail!("Generated index did not return picker results");
        };
        assert_eq!(results.len(), 1);
        let approved = &results[0].target;
        assert!(indexed.readable());

        struct Restore<'a>(&'a Path, Permissions);
        impl Drop for Restore<'_> {
            fn drop(&mut self) {
                fs::set_permissions(self.0, self.1.clone())
                    .expect("restore generated directory permissions");
            }
        }
        let restore = Restore(&path, fs::metadata(&path)?.permissions());
        fs::set_permissions(&path, Permissions::from_mode(0o000))?;
        // Some privileged test runners ignore chmod. The normal unprivileged
        // runner must exercise an actual denial, not a synthetic generation bump.
        if fs::read_dir(&path).is_ok() {
            eprintln!("Generated chmod test skipped: runner bypasses directory permissions");
            return Ok(());
        }
        assert!(
            indexed.active(),
            "the permission loss must not rely on epoch expiry"
        );
        assert!(f.read_subtree(root, "sub", &cancel).is_err());
        for source in [indexed.clone(), local.clone()] {
            let event = search(source, needle, false)?;
            assert!(matches!(
                event,
                GuiEvent::PickerResults {
                    results,
                    indexed_count: 0,
                    fresh_until: None,
                    indexing: true,
                    ..
                } if results.is_empty()
            ));
        }
        assert!(
            indexed
                .check_selection(
                    &approved.root,
                    "資料-000008.txt",
                    approved.kind,
                    false,
                    needle
                )
                .is_none()
        );
        drop(restore);

        // The registered parent can deny enumeration while an independently
        // known child remains locally accessible. Don't reuse a parent index
        // in that case; the real local scope keeps its own authority.
        let restore = Restore(&root.path, fs::metadata(&root.path)?.permissions());
        fs::set_permissions(&root.path, Permissions::from_mode(0o100))?;
        assert!(!root.readable());
        assert!(local.readable());
        assert!(indexed.active());
        assert!(f.read_subtree(root, "sub", &cancel).is_err());
        assert!(matches!(
            search(indexed, needle, false)?,
            GuiEvent::PickerResults {
                results,
                indexed_count: 0,
                fresh_until: None,
                indexing: true,
                ..
            } if results.is_empty()
        ));
        assert_eq!(
            result_paths(&search(local, needle, false)?),
            ["資料-000008.txt"]
        );
        drop(restore);

        assert_eq!(
            result_paths(&search(
                f.read_subtree(root, "sub", &cancel)?,
                needle,
                false
            )?),
            ["資料-000008.txt"]
        );
        Ok(())
    }

    // A console test binary is required because Windows fyler.exe is a GUI
    // application: its console output is not a portable measurement interface.
    #[test]
    #[ignore = "dedicated bounded generated performance run"]
    fn generated_release_trial_report() -> Result<()> {
        let count = std::env::var("FYLER_GENERATED_SQLITE_TRIAL_COUNT")?.parse::<usize>()?;
        ensure!(
            matches!(count, 1_000 | 10_000 | 100_000),
            "Unknown generated trial size"
        );
        generated_trial(count, "資料 008")
    }

    #[tokio::test]
    #[ignore = "requires compatible Neovim; generated SQLite roots only"]
    async fn actual_neovim_g_slash_works_cold_then_can_compare_a_warm_exact_subtree() -> Result<()>
    {
        use fyler_core::editor::{Key, KeyInput, Modifiers};
        use fyler_core::{EditorCommand, EditorEngine, EditorEvent};
        use fyler_engine_nvim::{NvimConfig, NvimEngine};
        let work = fixture()?;
        let root = work.root(0)?;
        let path = root.path.join("sub");
        let exe = std::env::var_os("FYLER_NVIM_EXE")
            .map(PathBuf::from)
            .unwrap_or_else(|| "nvim".into());
        let (engine, mut editor) = NvimEngine::start(NvimConfig::new(exe, path.clone())).await?;
        for c in ['g', '/'] {
            engine.send(EditorCommand::Key(KeyInput {
                key: Key::Char(c),
                mods: Modifiers::default(),
            }))?;
        }
        tokio::time::timeout(Duration::from_secs(5), async {
            while let Some(event) = editor.recv().await {
                if matches!(event, EditorEvent::OpenFilePicker) {
                    return Ok(());
                }
            }
            bail!("Neovim events closed without g/")
        })
        .await??;
        let local = memory_subtree(&path)?;
        let (tx, rx) = mpsc::channel();
        let mut ready = ReadySource::new(rx);
        let selected = ready.choose(local.clone());
        assert!(Arc::ptr_eq(&selected, &local));
        let needle = "exact:資料-000008.txt";
        assert_eq!(
            result_paths(&search(selected, needle, false)?),
            ["資料-000008.txt"]
        );
        full(&work, root)?;
        let index = work.read_subtree(root, "sub", &AtomicBool::new(false))?;
        tx.send(Ok(index.clone()))?;
        let selected = ready.choose(local.clone());
        assert!(Arc::ptr_eq(&selected, &index));
        assert_eq!(
            result_paths(&search(selected, needle, false)?),
            ["資料-000008.txt"]
        );

        // Re-open through actual Neovim keys after an on-disk mutation.
        // The no-wait provider must use the updated local view until the
        // newly sealed SQLite coverage is delivered.
        incremental::run_sample(&work, 12)?;
        assert!(!index.active());
        for c in ['g', '/'] {
            engine.send(EditorCommand::Key(KeyInput {
                key: Key::Char(c),
                mods: Modifiers::default(),
            }))?;
        }
        tokio::time::timeout(Duration::from_secs(5), async {
            while let Some(event) = editor.recv().await {
                if matches!(event, EditorEvent::OpenFilePicker) {
                    return Ok(());
                }
            }
            bail!("Neovim events closed without a second g/")
        })
        .await??;
        let next_local = memory_subtree(&path)?;
        let local_first = ready.choose(next_local.clone());
        assert!(Arc::ptr_eq(&local_first, &next_local));
        let added = "exact:増分.txt";
        assert_eq!(
            result_paths(&search(local_first, added, false)?),
            ["増分.txt"]
        );
        let next_index = work.read_subtree(root, "sub", &AtomicBool::new(false))?;
        tx.send(Ok(next_index.clone()))?;
        let warm = ready.choose(next_local);
        assert!(Arc::ptr_eq(&warm, &next_index));
        assert_eq!(result_paths(&search(warm, added, false)?), ["増分.txt"]);
        Ok(())
    }
}
