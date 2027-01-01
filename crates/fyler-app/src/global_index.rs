//! Product-wide search metadata and lifecycle, separate from the local Picker.
mod exclusion;
mod query;
#[cfg(all(windows, target_env = "msvc"))]
pub(crate) use query::History;
use query::Query;
#[cfg(any(test, all(windows, target_env = "msvc")))]
mod diagnostics;
pub(crate) mod ranking;
mod store;
use ranking::*;
#[cfg(all(windows, target_env = "msvc"))]
mod worker;
use rayon::prelude::*;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering},
};
use std::time::{Duration, Instant};
#[cfg(all(windows, target_env = "msvc"))]
use worker::run_windows;

use anyhow::{Context, Result, ensure};
use exclusion::{Policy, PolicyLease, Rule};
use fyler_core::tree::EntryKind;
use fyler_fsops::index_io::{self, Exclusions, IndexLease, IndexRoot, IndexWatch};
use store::{CHUNK, Leaf, Scope, Stamp, Store};

/// Regex and glob queries need to be able to type a literal question-mark
/// keystroke as pattern syntax even though it opens Help in ordinary search.
#[cfg(any(test, all(windows, target_env = "msvc")))]
pub(super) fn query_uses_question_mark(text: &str) -> bool {
    let Some((first, _)) = text.split_once(':') else {
        return false;
    };
    text.split_whitespace().any(|part| {
        let part = part.strip_prefix("path:").unwrap_or(part);
        part.starts_with("re:") || part.starts_with("glob:")
    }) || matches!(first, "re" | "glob")
}

const RETRY: Duration = Duration::from_secs(15);
const MAX_RESULTS: usize = 60;
const FREE_RESERVE: u64 = 256 * 1024 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Status {
    Waiting,
    Building,
    Available,
    CompleteWithSkips,
    Degraded,
    Unavailable,
    Paused,
    Disabled,
}
impl Status {
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Waiting => "Preparing filename index…",
            Self::Building => "Indexing local fixed drives; results are incomplete",
            Self::Available => "Indexed scopes available",
            Self::CompleteWithSkips => "Index complete; some entries were skipped",
            Self::Degraded => "Some scopes or entries are unavailable; results are incomplete",
            Self::Unavailable => "Filename index unavailable",
            Self::Paused => "Indexing paused",
            Self::Disabled => "Filename index disabled",
        }
    }
}
fn index_status(
    ready: usize,
    total: usize,
    missing: usize,
    skipped: bool,
    build_due: bool,
    blocked: bool,
) -> Status {
    if total == 0 {
        Status::Unavailable
    } else if ready == total && missing == 0 {
        if skipped {
            Status::CompleteWithSkips
        } else {
            Status::Available
        }
    } else if build_due && !blocked {
        Status::Building
    } else {
        Status::Degraded
    }
}
#[derive(Clone)]
pub(super) struct Snapshot {
    pub(super) status: Status,
    pub(super) roots_ready: usize,
    pub(super) roots_total: usize,
    pub(super) scanned: u64,
    pub(super) query: String,
    pub(super) results: Arc<[Hit]>,
    pub(super) preview: Arc<[Hit]>,
    pub(super) more: bool,
    pub(super) page: u64,
    request: u64,
    pub(super) query_note: &'static str,
    pub(super) searching: bool,
    pub(super) action_note: &'static str,
    pub(super) startup_detail: Option<String>,
    pub(super) exclusions: Arc<[PathBuf]>,
}
impl Default for Snapshot {
    fn default() -> Self {
        Self {
            status: Status::Waiting,
            roots_ready: 0,
            roots_total: 0,
            scanned: 0,
            query: String::new(),
            results: Arc::from([]),
            preview: Arc::from([]),
            more: false,
            page: 0,
            request: u64::MAX,
            query_note: "",
            searching: false,
            action_note: "",
            startup_detail: None,
            exclusions: Arc::from([]),
        }
    }
}
#[derive(Clone)]
pub(super) struct Hit {
    root: IndexRoot,
    pub(super) relative: String,
}

impl Hit {
    pub(super) fn path(&self) -> PathBuf {
        let mut path = self.root.path.clone();
        for component in self.relative.split('/') {
            path.push(component);
        }
        path
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
#[repr(u8)]
pub(super) enum Control {
    Auto = 0,
    Pause = 1,
    Disable = 2,
    Resume = 3,
}

struct Enrollment {
    path: String,
    remove: bool,
}

pub(super) struct Handle {
    shared: Arc<Shared>,
    #[cfg(all(windows, target_env = "msvc"))]
    worker: Option<std::thread::JoinHandle<()>>,
    #[cfg(all(windows, target_env = "msvc"))]
    displayed: bool,
}
struct Shared {
    snapshot: Mutex<Snapshot>,
    changed: tokio::sync::watch::Sender<()>,
    desired: AtomicU8,
    query: Mutex<String>,
    requests: AtomicU64,
    warm_requested: AtomicBool,
    page: AtomicU64,
    enrollment: Mutex<Option<Enrollment>>,
    exclusion: Mutex<Option<Enrollment>>,
    policy: Policy,
    resume_requests: AtomicU64,
    build_allowed: AtomicBool,
}
impl Handle {
    pub(super) fn new() -> Self {
        Self {
            #[cfg(all(windows, target_env = "msvc"))]
            worker: None,
            #[cfg(all(windows, target_env = "msvc"))]
            displayed: false,
            shared: Arc::new(Shared {
                snapshot: Mutex::new(Snapshot::default()),
                changed: tokio::sync::watch::channel(()).0,
                desired: AtomicU8::new(Control::Auto as u8),
                query: Mutex::new(String::new()),
                requests: AtomicU64::new(0),
                warm_requested: AtomicBool::new(false),
                page: AtomicU64::new(0),
                enrollment: Mutex::new(None),
                exclusion: Mutex::new(None),
                policy: Policy::default(),
                resume_requests: AtomicU64::new(0),
                build_allowed: AtomicBool::new(false),
            }),
        }
    }
    pub(super) fn snapshot(&self) -> Snapshot {
        self.shared.snapshot.lock().expect("index snapshot").clone()
    }
    /// Coalesced, latest-value notification. A slow UI has at most one
    /// pending wake, and never holds the worker's snapshot lock while drawing.
    #[cfg(any(test, all(windows, target_env = "msvc")))]
    pub(super) fn subscribe(&self) -> tokio::sync::watch::Receiver<()> {
        self.shared.changed.subscribe()
    }
    #[cfg(any(test, all(windows, target_env = "msvc")))]
    pub(super) fn current_snapshot(&self, snapshot: &Snapshot) -> bool {
        snapshot.request == self.shared.requests.load(Ordering::Acquire)
            && snapshot.page == self.shared.page.load(Ordering::Acquire)
            && !matches!(self.shared.mode(), Control::Pause | Control::Disable)
    }

    pub(super) fn query(&self, query: &str) {
        let mut current = self.shared.query.lock().expect("index query");
        let bounded: String = query.chars().take(300).collect();
        if *current != bounded {
            *current = bounded;
            self.shared.page.store(0, Ordering::Release);
            self.shared.requests.fetch_add(1, Ordering::AcqRel);
            self.shared.update(|view| {
                if current.trim().is_empty() {
                    view.results = Arc::from([]);
                }
                view.preview = Arc::from([]);
                view.searching = !current.trim().is_empty();
                view.query_note = "";
                view.more = false;
                view.page = 0;
            });
            self.wake_worker();
        }
    }
    #[cfg(all(windows, target_env = "msvc"))]
    pub(super) fn prepare_search(&self) {
        self.query("");
        self.shared.warm_requested.store(true, Ordering::Release);
        self.wake_worker();
    }
    /// Resubmit the current text against current index state, including when
    /// the query string itself has not changed.
    pub(super) fn refresh(&self) {
        let searching = !self
            .shared
            .query
            .lock()
            .expect("index query")
            .trim()
            .is_empty();
        self.shared.page.store(0, Ordering::Release);
        self.shared.requests.fetch_add(1, Ordering::AcqRel);
        self.shared.update(|view| {
            view.preview = Arc::from([]);
            view.searching = searching;
            view.query_note = "";
            view.more = false;
            view.page = 0;
        });
        self.wake_worker();
    }

    /// Do not make a new query wait for the worker's idle polling interval.
    /// The request serial still cancels prior work and guards publication.
    fn wake_worker(&self) {
        #[cfg(all(windows, target_env = "msvc"))]
        if let Some(worker) = &self.worker {
            worker.thread().unpark();
        }
    }

    pub(super) fn next_page(&self) -> bool {
        let mut view = self.shared.snapshot.lock().expect("index snapshot");
        if view.searching
            || !view.more
            || view.request != self.shared.requests.load(Ordering::Acquire)
            || view.page != self.shared.page.load(Ordering::Acquire)
        {
            return false;
        }
        let Some(next) = view.page.checked_add(1) else {
            return false;
        };
        self.shared.page.store(next, Ordering::Release);
        view.more = false;
        view.results = Arc::from([]);
        view.preview = Arc::from([]);
        drop(view);
        self.shared.notify();
        self.wake_worker();
        true
    }
    pub(super) fn enroll(&self, path: &str, remove: bool) -> bool {
        #[cfg(all(windows, target_env = "msvc"))]
        if self.worker_stopped() {
            return false;
        }
        if index_io::explicit_path(path).is_none() {
            return false;
        }
        let mut pending = self.shared.enrollment.lock().expect("index enrollment");
        if pending.is_some() {
            return false;
        }
        self.shared.policy.invalidate();
        self.shared.requests.fetch_add(1, Ordering::AcqRel);
        *pending = Some(Enrollment {
            path: path.to_owned(),
            remove,
        });
        self.shared.update(|view| {
            view.results = Arc::from([]);
            view.preview = Arc::from([]);
            view.action_note = "Checking explicit index scope…";
        });
        true
    }
    pub(super) fn exclude(&self, path: &str, remove: bool) -> bool {
        #[cfg(all(windows, target_env = "msvc"))]
        if self.worker_stopped() {
            return false;
        }
        if index_io::explicit_path(path).is_none() {
            return false;
        }
        let mut pending = self.shared.exclusion.lock().expect("index exclusion");
        if pending.is_some() {
            return false;
        }
        self.shared.policy.invalidate();
        self.shared.requests.fetch_add(1, Ordering::AcqRel);
        *pending = Some(Enrollment {
            path: path.to_owned(),
            remove,
        });
        self.shared.update(|view| {
            view.results = Arc::from([]);
            view.preview = Arc::from([]);
            view.query_note = "";
            view.status = Status::Building;
            view.action_note = "Checking filename-index exclusion…";
        });
        true
    }
    pub(super) fn control(&mut self, control: Control) {
        #[cfg(all(windows, target_env = "msvc"))]
        if control != Control::Resume && self.worker_stopped() {
            return;
        }
        self.shared.desired.store(control as u8, Ordering::Release);
        let mut view = self.shared.snapshot.lock().expect("index snapshot");
        if control != Control::Resume {
            self.shared.policy.invalidate();
        } else {
            self.shared.resume_requests.fetch_add(1, Ordering::AcqRel);
            if matches!(
                view.status,
                Status::Paused | Status::Disabled | Status::Unavailable
            ) {
                self.shared.page.store(0, Ordering::Release);
                self.shared.requests.fetch_add(1, Ordering::AcqRel);
            }
        }
        if control != Control::Resume {
            view.results = Arc::from([]);
            view.preview = Arc::from([]);
            view.more = false;
            view.query.clear();
            view.query_note = "";
        }
        view.status = match control {
            Control::Pause => Status::Paused,
            Control::Disable => Status::Disabled,
            _ => Status::Building,
        };
        drop(view);
        self.shared.notify();
        self.wake_worker();
        #[cfg(all(windows, target_env = "msvc"))]
        if control == Control::Resume && self.displayed {
            self.start_worker();
        }
    }

    #[cfg(all(windows, target_env = "msvc"))]
    fn worker_stopped(&self) -> bool {
        self.shared.snapshot.lock().expect("index snapshot").status == Status::Unavailable
            && self
                .worker
                .as_ref()
                .is_none_or(std::thread::JoinHandle::is_finished)
    }

    #[cfg(all(windows, target_env = "msvc"))]
    pub(super) fn start_after_display(&mut self) {
        self.displayed = true;
        self.start_worker();
    }
    #[cfg(all(windows, target_env = "msvc"))]
    pub(super) fn catalog_ready(&self) {
        self.shared.build_allowed.store(true, Ordering::Release);
        self.wake_worker();
    }
    #[cfg(all(windows, target_env = "msvc"))]
    fn start_worker(&mut self) {
        if self
            .worker
            .as_ref()
            .is_some_and(|worker| !worker.is_finished())
        {
            return;
        }
        self.shared.update(|view| {
            view.status = match self.shared.mode() {
                Control::Pause => Status::Paused,
                Control::Disable => Status::Disabled,
                Control::Auto | Control::Resume => Status::Waiting,
            };
            view.action_note = "";
            view.query_note = "";
            view.startup_detail = None;
        });
        let weak = Arc::downgrade(&self.shared);
        match std::thread::Builder::new()
            .name("fyler-filename-index".into())
            .spawn(move || {
                if let Err(error) = run_windows(&weak)
                    && let Some(shared) = weak.upgrade()
                {
                    // Never carry a failed or unacknowledged policy edit over a retry.
                    shared.enrollment.lock().expect("index enrollment").take();
                    shared.exclusion.lock().expect("index exclusion").take();
                    shared.policy.invalidate();
                    shared.update(|view| {
                        view.status = Status::Unavailable;
                        view.action_note = error
                            .downcast_ref::<IndexStartup>()
                            .map_or("Filename index stopped.", |stage| stage.0);
                        let storage_stage =
                            error.downcast_ref::<fyler_fsops::index_cache::PrepareStep>();
                        view.startup_detail = storage_stage.map(|stage| {
                            if let Some(code) = error
                                .downcast_ref::<std::io::Error>()
                                .and_then(std::io::Error::raw_os_error)
                            {
                                format!("{stage} (Windows error {code})")
                            } else {
                                stage.to_string()
                            }
                        });
                        if view.startup_detail.is_some() {
                            view.action_note = "";
                        }
                        view.query_note = "Ctrl+R: retry indexing";
                        view.more = false;
                        view.roots_ready = 0;
                        view.results = Arc::from([]);
                    });
                }
            }) {
            Ok(worker) => self.worker = Some(worker),
            Err(_) => self.shared.update(|view| {
                view.status = Status::Unavailable;
                view.action_note = "Could not start the filename indexing worker.";
                view.query_note = "Ctrl+R: retry indexing";
            }),
        }
    }
}
impl Shared {
    fn restart_feed(&self, feed: &mut QueryFeed) {
        self.page.store(0, Ordering::Release);
        self.update(|view| {
            view.more = false;
            view.page = 0;
            view.request = u64::MAX;
            view.results = Arc::from([]);
        });
        *feed = QueryFeed::new();
    }

    fn notify(&self) {
        self.changed.send_replace(());
    }
    fn update(&self, f: impl FnOnce(&mut Snapshot)) {
        self.update_if(|view| {
            f(view);
            true
        });
    }
    fn update_if(&self, f: impl FnOnce(&mut Snapshot) -> bool) {
        let changed = f(&mut self.snapshot.lock().expect("index snapshot"));
        if changed {
            self.notify();
        }
    }
    fn mode(&self) -> Control {
        // Cancellation checks run per candidate during broad fuzzy scans.
        // The control is a single enum; no mutex acquisition is necessary.
        match self.desired.load(Ordering::Acquire) {
            0 => Control::Auto,
            1 => Control::Pause,
            2 => Control::Disable,
            3 => Control::Resume,
            _ => unreachable!("Only Control variants are stored"),
        }
    }
}

struct Live {
    root: IndexRoot,
    watcher: Option<IndexWatch>,
    policy: PolicyLease,
    ready: Option<(Stamp, IndexLease)>,
    complete: bool,
    excluded: Exclusions,
    inaccessible: u64,
    retry_after: Instant,
    rebuild_due: bool,
    registered: bool,
    automatic: bool,
    revision: u64,
}
impl Live {
    fn new(root: IndexRoot, policy: PolicyLease) -> Self {
        Self {
            root,
            watcher: None,
            policy,
            ready: None,
            complete: false,
            excluded: Exclusions::default(),
            inaccessible: 0,
            retry_after: Instant::now(),
            rebuild_due: false,
            registered: false,
            automatic: false,
            revision: index_io::revision(),
        }
    }
    fn request_rebuild(&mut self) {
        self.rebuild_due = true;
        self.retry_after = Instant::now();
    }
    fn needs_build(&self, now: Instant) -> bool {
        (!self.complete || self.rebuild_due) && now >= self.retry_after
    }

    fn identity_current(&self) -> bool {
        self.revision == index_io::revision() && self.policy.fresh() && self.root.current()
    }
    fn ready(&self) -> bool {
        self.identity_current()
            && self.complete
            && self.ready.as_ref().is_some_and(|(_, l)| l.current())
    }
}

/// Only an automatically discovered drive skips the resolved installation
/// and exact per-profile cache directories. An explicitly registered subdirectory is a separate scope
/// and can opt in. Never exclude similarly named folders on another drive,
/// or an entire root if a Known Folder happens to resolve to that root.
fn default_automatic_exclusions(
    root: &IndexRoot,
    automatic: bool,
    default_dirs: &[PathBuf],
) -> Vec<PathBuf> {
    if !automatic {
        return Vec::new();
    }
    default_dirs
        .iter()
        .filter(|path| {
            path.is_absolute()
                && index_io::within_path(path, &root.path)
                && !index_io::within_path(&root.path, path)
        })
        .cloned()
        .collect()
}

fn coalesce_paths(root: &IndexRoot, paths: BTreeSet<PathBuf>) -> Result<BTreeSet<String>> {
    let mut minimal = BTreeSet::new();
    'path: for absolute in paths {
        let path = index_io::notification_leaf(root, &absolute)?;
        let mut parent = path.as_str();
        while let Some((next, _)) = parent.rsplit_once('/') {
            if minimal.contains(next) {
                continue 'path;
            }
            parent = next;
        }
        minimal.insert(path);
    }
    Ok(minimal)
}

fn apply_changes(
    store: &mut Store,
    live: &mut Live,
    build: Option<&store::Build>,
    permit: impl Fn() -> bool,
) -> Result<IndexLease> {
    let watcher = live.watcher.as_ref().context("Index watcher lost")?;
    let (lease, paths) = watcher.drain().map_err(anyhow::Error::msg)?;
    apply_paths(store, live, build, paths, permit)?;
    Ok(lease)
}

fn apply_paths(
    store: &mut Store,
    live: &mut Live,
    build: Option<&store::Build>,
    paths: BTreeSet<PathBuf>,
    permit: impl Fn() -> bool,
) -> Result<()> {
    if paths.is_empty() {
        return Ok(());
    }
    let target = match build {
        Some(build) => store::Update::Building(build),
        None => store::Update::Published(
            &live
                .ready
                .as_ref()
                .context("Index generation unavailable")?
                .0,
        ),
    };
    let paths = coalesce_paths(&live.root, paths)?;
    let current = || permit() && live.revision == index_io::revision() && live.policy.fresh();
    let mut inaccessible = 0;
    store.replace_subtrees(
        target,
        paths.iter().map(String::as_str),
        |relative, emit| {
            let report =
                index_io::walk_change(&live.root, relative, &live.excluded, current, |entry| {
                    emit(Leaf {
                        relative: entry.relative,
                        kind: entry.kind,
                        id: entry.identity,
                        meta: entry.meta,
                    })
                })?;
            ensure!(
                current() && live.root.current(),
                "Index scope retired during update"
            );
            inaccessible += report.inaccessible;
            Ok(())
        },
    )?;
    live.inaccessible += inaccessible;
    Ok(())
}

fn build(
    store: &mut Store,
    live: &mut Live,
    excluded: &Exclusions,
    permit: impl Fn() -> bool,
    mut check_space: impl FnMut() -> Result<()>,
    mut progress: impl FnMut(&mut Store, usize, &Live),
) -> Result<()> {
    if live.ready.is_none() {
        live.complete = false;
    }
    live.inaccessible = 0;
    live.excluded = excluded.clone();
    let policy = live.policy.clone();
    let expected = live.revision;
    let permit = || expected == index_io::revision() && policy.fresh() && permit();
    let root = live.root.clone();
    ensure!(
        live.watcher.is_some() && permit(),
        "Index watcher unavailable or scope retired"
    );
    let build = store.start(Scope {
        path: root.path.clone(),
        id: root.identity.clone(),
    })?;
    let mut batch = Vec::with_capacity(CHUNK);
    let mut flush = |batch: &mut Vec<Leaf>| -> Result<()> {
        check_space()?;
        ensure!(
            permit(),
            "Index construction permission or generation retired"
        );
        let count = batch.len();
        store.append_owned(&build, batch)?;
        let lease = apply_changes(store, live, Some(&build), permit)?;
        live.ready = Some((store.building_stamp(&build), lease));
        progress(store, count, live);
        Ok(())
    };
    let report = index_io::walk(&root, excluded, permit, |e| {
        batch.push(Leaf {
            relative: e.relative,
            kind: e.kind,
            id: e.identity,
            meta: e.meta,
        });
        if batch.len() == CHUNK {
            flush(&mut batch)?;
        }
        Ok(())
    })?;
    if !batch.is_empty() {
        flush(&mut batch)?;
    }
    let lease = apply_changes(store, live, Some(&build), permit)?;
    ensure!(
        permit() && root.current(),
        "Index construction permission or generation retired before sealing"
    );
    let stamp = store.seal(build)?;
    ensure!(permit(), "Generation retired during seal");
    live.inaccessible += report.inaccessible;
    live.ready = Some((stamp, lease));
    live.complete = true;
    live.rebuild_due = false;
    Ok(())
}

/// Apply queued changed subtrees atomically. Newly arriving events remain in
/// the watcher's journal for the next worker turn.
fn reconcile(store: &mut Store, live: &mut Live, permit: impl Fn() -> bool) -> Result<bool> {
    ensure!(live.identity_current() && permit(), "Index scope retired");
    let Some((_, lease)) = live.ready.as_ref() else {
        return Ok(false);
    };
    if lease.current() {
        return Ok(false);
    }
    let lease = apply_changes(store, live, None, permit)?;
    live.ready.as_mut().expect("existing generation").1 = lease;
    Ok(true)
}

#[derive(Default)]
struct SearchProgress {
    #[cfg(test)]
    hits: Arc<[Hit]>,
    finished: bool,
    scope_unavailable: bool,
    text: String,
    roots: Vec<IndexRoot>,
    candidates: Vec<Option<Arc<store::Candidates>>>,
    direct: Vec<String>,
    ranked: Vec<RankedHit>,
    prior: Vec<RankedHit>,
    cursor: Vec<SearchCursor>,
    matched_scope: bool,
    incomplete: bool,
    parsed: Option<Query>,
    next_root: usize,
    ranker: Option<Ranker>,
    prior_at: usize,
    refining: bool,
    preview_published: bool,
    direct_cache: Option<DirectCache>,
}
struct DirectEntry {
    relative: String,
    kind: EntryKind,
    meta: fyler_core::fileinfo::EntryMeta,
}
struct DirectCache {
    root: IndexRoot,
    folder_root: IndexRoot,
    recursive: bool,
    revision: u64,
    policy: PolicyLease,
    exclusions: Vec<u8>,
    lease: IndexLease,
    _watcher: IndexWatch,
    entries: Vec<DirectEntry>,
    inaccessible: bool,
}
#[derive(Clone, Copy)]
struct RankedHit {
    score: u32,
    root: usize,
    index: usize,
    relative_len: u32,
}
struct SearchCursor {
    root: usize,
    stamp: Stamp,
    candidates: Arc<store::Candidates>,
    index: usize,
    done: bool,
}
const SEARCH_BUDGET: Duration = Duration::from_millis(8);
const SEARCH_BATCH: usize = 2048;
const PARALLEL_THRESHOLD: usize = 32 * 1024;

fn search_step<'a>(
    store: &Store,
    lives: impl IntoIterator<Item = &'a Live>,
    text: &str,
    progress: &mut SearchProgress,
    current: impl Fn() -> bool,
) -> Result<bool> {
    if progress.finished && progress.text == text {
        return Ok(progress.scope_unavailable);
    }
    if progress.text != text || progress.parsed.is_none() {
        let mut old = std::mem::take(progress);
        let parsed = Query::parse(text)?;
        let can_refine = !old.text.is_empty()
            && old.parsed.as_ref().is_some_and(|previous| {
                !previous.name_source.is_empty()
                    && previous.path == parsed.path
                    && previous.attribute_source == parsed.attribute_source
                    && previous.name_source.len() < parsed.name_source.len()
                    && parsed.name_source.starts_with(&previous.name_source)
                    && refine_name(&previous.name_source)
                    && refine_name(&parsed.name_source)
                    && (!previous.has_attributes || !previous.attributes.has_metadata_filters())
                    && matches!(previous.matcher, NameQuery::Fuzzy { .. })
                    && previous.folder().is_none()
            })
            && (!parsed.has_attributes || !parsed.attributes.has_metadata_filters())
            && parsed.folder().is_none()
            && matches!(parsed.matcher, NameQuery::Fuzzy { .. });
        let mut next = SearchProgress {
            text: text.to_owned(),
            parsed: Some(parsed),
            ..SearchProgress::default()
        };
        let mut roots = Vec::new();
        let mut cursors = Vec::new();
        let mut ranker = Ranker::new();
        for live in lives {
            if !current() {
                return Ok(true);
            }
            let parsed = next.parsed.as_ref().expect("parsed query");
            if !parsed.includes_root(&live.root.path, live.registered) {
                continue;
            }
            next.matched_scope = true;
            if let Some((folder, recursive)) = parsed.folder()
                && index_io::within_path(folder, &live.root.path)
                && (live.excluded.is_pruned(&live.root, folder)
                    || live.ready.is_none()
                    || !live.complete)
            {
                let allowed_scope = live.excluded.allows_scope(&live.root, folder);
                let live_fresh = live.identity_current();
                if !allowed_scope || !live_fresh {
                    next.incomplete = true;
                    continue;
                }
                let Some(folder_identity) = fyler_fsops::catalog::current_root_identity(folder)
                else {
                    next.incomplete = true;
                    continue;
                };
                let folder_root = IndexRoot {
                    path: folder.to_owned(),
                    identity: folder_identity,
                    volume: None,
                };
                let exclusions = live.excluded.cache_key();
                let reusable = old.direct_cache.take().filter(|cache| {
                    cache.root == live.root
                        && cache.recursive == recursive
                        && !cache.inaccessible
                        && cache.exclusions == exclusions
                        && cache.revision == live.revision
                        && cache.policy.fresh()
                        && cache.lease.current()
                        && cache.folder_root == folder_root
                });
                let cache = if let Some(cache) = reusable {
                    cache
                } else {
                    let watcher = IndexWatch::start(&folder_root, Exclusions::default())?;
                    let lease = watcher.lease();
                    let mut entries = Vec::new();
                    let scan_current = || current() && lease.current();
                    let report = index_io::walk_scoped(
                        &live.root,
                        folder,
                        recursive,
                        &live.excluded,
                        scan_current,
                        |entry| {
                            entries.push(DirectEntry {
                                relative: entry.relative,
                                kind: entry.kind,
                                meta: entry.meta,
                            });
                            Ok(())
                        },
                    )?;
                    if !live.identity_current()
                        || !folder_root.current()
                        || !live.excluded.allows_scope(&live.root, folder)
                        || !lease.current()
                    {
                        next.incomplete = true;
                        continue;
                    }
                    DirectCache {
                        root: live.root.clone(),
                        folder_root,
                        recursive,
                        revision: live.revision,
                        policy: live.policy.clone(),
                        exclusions,
                        lease,
                        _watcher: watcher,
                        entries,
                        inaccessible: report.inaccessible > 0,
                    }
                };
                let root_index = roots.len();
                roots.push(live.root.clone());
                next.candidates.push(None);
                next.incomplete |= cache.inaccessible;
                let now = std::time::SystemTime::now();
                let metadata_needed = parsed.attributes.has_metadata_filters();
                let folder_relative = folder
                    .components()
                    .skip(live.root.path.components().count())
                    .map(|component| component.as_os_str().to_string_lossy().into_owned())
                    .collect::<Vec<_>>()
                    .join("/");
                for entry in &cache.entries {
                    if !current() {
                        return Ok(true);
                    }
                    if entry.relative == folder_relative {
                        continue;
                    }
                    if parsed.has_attributes
                        && !parsed.attributes.matches_name(
                            entry.relative.rsplit('/').next().unwrap_or(&entry.relative),
                            entry.kind,
                        )
                    {
                        continue;
                    }
                    if metadata_needed
                        && !parsed
                            .attributes
                            .matches_metadata(entry.kind, Some(&entry.meta), now)
                    {
                        continue;
                    }
                    if let Some(score) = ranker.score(parsed, &live.root, &entry.relative) {
                        let index = next.direct.len();
                        next.direct.push(entry.relative.clone());
                        next.ranked.push(RankedHit {
                            score,
                            root: root_index,
                            index,
                            relative_len: entry.relative.len() as u32,
                        });
                    }
                }
                if !cache.inaccessible {
                    next.direct_cache = Some(cache);
                }
                continue;
            }
            let Some((stamp, lease)) = live.ready.as_ref() else {
                next.incomplete = true;
                continue;
            };
            if !lease.healthy() || !live.identity_current() {
                next.incomplete = true;
                continue;
            }
            let root_index = roots.len();
            let candidates = store.candidates(stamp)?;
            cursors.push(SearchCursor {
                root: root_index,
                stamp: stamp.clone(),
                index: 0,
                done: candidates.len() == 0,
                candidates: candidates.clone(),
            });
            roots.push(live.root.clone());
            next.candidates.push(Some(candidates));
            next.incomplete |= !live.complete;
        }
        next.roots = roots;
        next.cursor = cursors;
        if can_refine
            && old.roots.len() == next.roots.len()
            && old
                .roots
                .iter()
                .zip(&next.roots)
                .all(|(a, b)| a.path == b.path)
            && old.candidates.len() == next.candidates.len()
            && old.candidates.iter().zip(&next.candidates).all(|(a, b)| {
                a.as_ref()
                    .zip(b.as_ref())
                    .is_some_and(|(a, b)| Arc::ptr_eq(a, b))
            })
        {
            next.prior = if old.refining {
                old.ranked
                    .into_iter()
                    .chain(old.prior.into_iter().skip(old.prior_at))
                    .collect()
            } else {
                old.ranked
            };
            next.cursor = old.cursor;
            next.refining = true;
        }
        next.ranker = Some(ranker);
        *progress = next;
    }

    let parsed = progress.parsed.as_ref().expect("active query");
    let started = Instant::now();
    let parallel = matches!(parsed.matcher, NameQuery::Fuzzy { .. })
        && !parsed.attributes.has_metadata_filters()
        && parsed.folder().is_none()
        && (progress.prior.len() >= PARALLEL_THRESHOLD
            || progress
                .cursor
                .iter()
                .map(|c| c.candidates.len())
                .sum::<usize>()
                >= PARALLEL_THRESHOLD);
    let batch = if parallel {
        8192
    } else if parsed.attributes.has_metadata_filters() {
        32
    } else {
        SEARCH_BATCH
    };
    let yield_preview = parallel && !progress.preview_published && progress.ranked.is_empty();
    while started.elapsed() < SEARCH_BUDGET && current() {
        if yield_preview && progress.ranked.len() >= MAX_RESULTS {
            break;
        }
        if progress.refining {
            if progress.prior_at == progress.prior.len() {
                progress.refining = false;
                break;
            }
            let end = (progress.prior_at + batch).min(progress.prior.len());
            if parallel && end - progress.prior_at >= SEARCH_BATCH {
                let prior = &progress.prior;
                let roots = &progress.roots;
                let candidates = &progress.candidates;
                score_parallel(&mut progress.ranked, progress.prior_at..end, |ranker, i| {
                    let hit = prior[i];
                    let rows = candidates[hit.root].as_ref()?;
                    let (directory, basename, kind) = rows.parts(hit.index);
                    if parsed.has_attributes && !parsed.attributes.matches_name(basename, kind) {
                        return None;
                    }
                    ranker
                        .score_parts(parsed, &roots[hit.root], directory, basename)
                        .map(|score| RankedHit { score, ..hit })
                });
                progress.prior_at = end;
                continue;
            }
            for n in progress.prior_at..end {
                if !current() {
                    return Ok(true);
                }
                let hit = progress.prior[n];
                progress.prior_at = n + 1;
                let rows = progress.candidates[hit.root].as_ref().expect("snapshot");
                let (directory, basename, _) = rows.parts(hit.index);
                if let Some(score) = progress.ranker.as_mut().expect("ranker").score_parts(
                    parsed,
                    &progress.roots[hit.root],
                    directory,
                    basename,
                ) {
                    progress.ranked.push(RankedHit { score, ..hit });
                }
            }
            continue;
        }
        let count = progress.cursor.len();
        let Some(i) = (0..count)
            .map(|n| (progress.next_root + n) % count)
            .find(|&i| !progress.cursor[i].done)
        else {
            break;
        };
        progress.next_root = (i + 1) % count;
        let cursor = &mut progress.cursor[i];
        let root_index = cursor.root;
        let start = cursor.index;
        let end = (start + batch).min(cursor.candidates.len());
        let root = &progress.roots[root_index];
        debug_assert_eq!(cursor.stamp.scope.path.as_path(), root.path.as_path());
        if parallel && end - start >= SEARCH_BATCH {
            let candidates = &cursor.candidates;
            score_parallel(&mut progress.ranked, start..end, |ranker, index| {
                let (directory, basename, kind) = candidates.parts(index);
                if parsed.has_attributes && !parsed.attributes.matches_name(basename, kind) {
                    return None;
                }
                ranker
                    .score_parts(parsed, root, directory, basename)
                    .map(|score| RankedHit {
                        score,
                        root: root_index,
                        index,
                        relative_len: (directory.len() + basename.len()) as u32,
                    })
            });
            cursor.index = end;
            cursor.done = end == candidates.len();
            continue;
        }
        let ranker = progress.ranker.as_mut().expect("ranker");
        let metadata_needed = parsed.attributes.has_metadata_filters();
        let needs_relative = parsed.folder().is_some() || metadata_needed;
        let mut relative = String::new();
        for n in start..end {
            if !current() {
                return Ok(true);
            }
            cursor.index = n + 1;
            let (directory, basename, kind) = cursor.candidates.parts(n);
            if needs_relative {
                relative.clear();
                relative.push_str(directory);
                relative.push_str(basename);
                if parsed.folder().is_some() && !parsed.includes(&root.path.join(&relative)) {
                    continue;
                }
            }
            if parsed.has_attributes && !parsed.attributes.matches_name(basename, kind) {
                continue;
            }
            let Some(score) = ranker.score_parts(parsed, root, directory, basename) else {
                continue;
            };
            if metadata_needed {
                let Some((_, meta)) = index_io::current_entry(root, &relative, kind) else {
                    continue;
                };
                if !parsed.attributes.matches_metadata(
                    kind,
                    Some(&meta),
                    std::time::SystemTime::now(),
                ) {
                    continue;
                }
            }
            progress.ranked.push(RankedHit {
                score,
                root: root_index,
                index: n,
                relative_len: directory.len() as u32 + basename.len() as u32,
            });
        }
        cursor.done = end == cursor.candidates.len();
    }
    if progress.direct_cache.as_ref().is_some_and(|cache| {
        !cache.lease.current()
            || !cache.policy.fresh()
            || !cache.root.current()
            || !cache.folder_root.current()
            || cache.revision != index_io::revision()
    }) {
        progress
            .ranked
            .retain(|hit| progress.candidates[hit.root].is_some());
        progress.direct_cache = None;
        progress.incomplete = true;
    }
    let done = !progress.refining && progress.cursor.iter().all(|cursor| cursor.done);
    if done && current() {
        if progress.roots.iter().enumerate().any(|(i, root)| {
            progress.roots.iter().skip(i + 1).any(|other| {
                index_io::within_path(&root.path, &other.path)
                    || index_io::within_path(&other.path, &root.path)
            })
        }) {
            let mut seen = std::collections::HashSet::new();
            progress.ranked.retain(|hit| {
                seen.insert(progress.roots[hit.root].path.join(hit_relative(
                    hit,
                    &progress.candidates,
                    &progress.direct,
                )))
            });
        }
        #[cfg(test)]
        {
            progress.hits = progress.page(0);
        }
        progress.cursor.clear();
        progress.prior = Vec::new();
        progress.ranker = None;
        progress.scope_unavailable = progress.incomplete || !progress.matched_scope;
        progress.finished = true;
    }
    Ok(!progress.finished || progress.scope_unavailable)
}

fn score_parallel(
    ranked: &mut Vec<RankedHit>,
    range: std::ops::Range<usize>,
    score: impl Fn(&mut Ranker, usize) -> Option<RankedHit> + Sync + Send,
) {
    crate::picker::search_pool().install(|| {
        ranked.par_extend(range.into_par_iter().with_min_len(1024).filter_map(|i| {
            std::thread_local! {
                static RANKER: std::cell::RefCell<Ranker> =
                    std::cell::RefCell::new(Ranker::new());
            }
            RANKER.with_borrow_mut(|ranker| score(ranker, i))
        }));
    });
}

fn hit_parts<'a>(
    hit: &RankedHit,
    candidates: &'a [Option<Arc<store::Candidates>>],
    direct: &'a [String],
) -> (&'a str, &'a str) {
    if let Some(rows) = &candidates[hit.root] {
        let (directory, basename, _) = rows.parts(hit.index);
        (directory, basename)
    } else {
        let relative = &direct[hit.index];
        match relative.rsplit_once('/') {
            Some((directory, basename)) => (&relative[..=directory.len()], basename),
            None => ("", relative),
        }
    }
}

fn compare_relative_parts(a: (&str, &str), b: (&str, &str)) -> std::cmp::Ordering {
    let mut left = [a.0.as_bytes(), a.1.as_bytes()];
    let mut right = [b.0.as_bytes(), b.1.as_bytes()];
    let (mut li, mut ri) = (0, 0);
    loop {
        while li < left.len() && left[li].is_empty() {
            li += 1;
        }
        while ri < right.len() && right[ri].is_empty() {
            ri += 1;
        }
        if li == left.len() || ri == right.len() {
            return (left.len() - li).cmp(&(right.len() - ri));
        }
        let common = left[li].len().min(right[ri].len());
        let ordering = left[li][..common].cmp(&right[ri][..common]);
        if ordering != std::cmp::Ordering::Equal {
            return ordering;
        }
        left[li] = &left[li][common..];
        right[ri] = &right[ri][common..];
    }
}

fn hit_relative(
    hit: &RankedHit,
    candidates: &[Option<Arc<store::Candidates>>],
    direct: &[String],
) -> String {
    if let Some(rows) = &candidates[hit.root] {
        rows.relative(hit.index)
    } else {
        direct[hit.index].clone()
    }
}

fn compare_hits(
    a: &RankedHit,
    b: &RankedHit,
    roots: &[IndexRoot],
    candidates: &[Option<Arc<store::Candidates>>],
    direct: &[String],
    fuzzy: bool,
) -> std::cmp::Ordering {
    b.score.cmp(&a.score).then_with(|| {
        let left_len = a.relative_len;
        let right_len = b.relative_len;
        if a.root == b.root {
            let relative = if candidates[a.root]
                .as_ref()
                .is_some_and(|rows| rows.is_sorted_base(a.index) && rows.is_sorted_base(b.index))
            {
                a.index.cmp(&b.index)
            } else {
                compare_relative_parts(
                    hit_parts(a, candidates, direct),
                    hit_parts(b, candidates, direct),
                )
            };
            return if fuzzy {
                left_len.cmp(&right_len).then(relative)
            } else {
                relative
            };
        }
        let root_a = &roots[a.root].path;
        let root_b = &roots[b.root].path;
        let length = |root: &Path, name_len: u32| {
            let prefix = root.as_os_str().as_encoded_bytes();
            prefix.len()
                + usize::from(!matches!(prefix.last(), Some(b'/' | b'\\')))
                + name_len as usize
        };
        (if fuzzy {
            length(root_a, left_len).cmp(&length(root_b, right_len))
        } else {
            std::cmp::Ordering::Equal
        })
        .then_with(|| root_a.cmp(root_b))
        .then_with(|| {
            compare_relative_parts(
                hit_parts(a, candidates, direct),
                hit_parts(b, candidates, direct),
            )
        })
    })
}
fn preview_ready(progress: &SearchProgress) -> bool {
    !progress.preview_published
        && progress.ranked.len() >= MAX_RESULTS
        && progress.parsed.as_ref().is_some_and(|query| {
            !query.has_attributes
                && query.folder().is_none()
                && matches!(query.matcher, NameQuery::Fuzzy { .. })
        })
}
impl SearchProgress {
    fn page(&mut self, start: usize) -> Arc<[Hit]> {
        if start >= self.ranked.len() {
            return Arc::from([]);
        }
        let end = (start + MAX_RESULTS).min(self.ranked.len());
        let fuzzy = self
            .parsed
            .as_ref()
            .is_some_and(|query| matches!(query.matcher, NameQuery::Fuzzy { .. }));
        if end < self.ranked.len() {
            self.ranked[start..].select_nth_unstable_by(end - start, |a, b| {
                compare_hits(a, b, &self.roots, &self.candidates, &self.direct, fuzzy)
            });
        }
        self.ranked[start..end].sort_unstable_by(|a, b| {
            compare_hits(a, b, &self.roots, &self.candidates, &self.direct, fuzzy)
        });
        self.ranked[start..end]
            .iter()
            .map(|hit| Hit {
                root: self.roots[hit.root].clone(),
                relative: hit_relative(hit, &self.candidates, &self.direct),
            })
            .collect()
    }
}

struct QueryFeed {
    serial: u64,
    page: u64,
    continue_now: bool,
    progress: SearchProgress,
}
impl QueryFeed {
    fn new() -> Self {
        Self {
            serial: u64::MAX,
            page: 0,
            continue_now: false,
            progress: SearchProgress::default(),
        }
    }

    fn tick<'a>(
        &mut self,
        shared: &Shared,
        store: &Store,
        lives: impl IntoIterator<Item = &'a Live>,
    ) {
        let request = shared.requests.load(Ordering::Acquire);
        let page = shared.page.load(Ordering::Acquire);
        if request == self.serial && page == self.page && !self.continue_now {
            return;
        }
        let query = shared.query.lock().expect("index query").clone();
        let changed_query = request != self.serial;
        if changed_query && self.progress.text == query {
            self.progress = SearchProgress::default();
        }
        self.serial = request;
        self.page = page;
        self.continue_now = false;
        let current = || {
            shared.requests.load(Ordering::Acquire) == request
                && shared.page.load(Ordering::Acquire) == page
                && !matches!(shared.mode(), Control::Pause | Control::Disable)
        };
        let result = if query.trim().is_empty() {
            self.progress = SearchProgress {
                finished: true,
                text: query.clone(),
                ..SearchProgress::default()
            };
            Ok(false)
        } else {
            search_step(store, lives, &query, &mut self.progress, current)
        };
        self.continue_now = current() && result.is_ok() && !self.progress.finished;
        let preview = if self.continue_now && preview_ready(&self.progress) {
            self.progress.preview_published = true;
            self.progress.page(0)
        } else {
            Arc::from([])
        };
        let start = (page as usize).saturating_mul(MAX_RESULTS);
        let results = if result.is_ok() && self.progress.finished && current() {
            self.progress.page(start)
        } else {
            Arc::from([])
        };
        shared.update_if(|view| {
            if !current() {
                return false;
            }
            if !self.progress.finished && result.is_ok() {
                view.query = query.clone();
                view.request = request;
                view.page = page;
                view.searching = true;
                if !preview.is_empty() {
                    view.preview = preview;
                    return true;
                }
                return false;
            }
            view.query = query.clone();
            view.request = request;
            view.page = page;
            view.searching = false;
            view.preview = Arc::from([]);
            view.more = false;
            match result {
                Ok(_) => {
                    view.results = results;
                    view.more = self.progress.ranked.len() > start + view.results.len();
                    view.query_note = if self.progress.scope_unavailable
                        && matches!(view.status, Status::Available | Status::CompleteWithSkips)
                    {
                        "Search results may be incomplete"
                    } else {
                        ""
                    };
                }
                Err(_) => {
                    view.results = Arc::from([]);
                    view.query_note = "Query or index unavailable";
                }
            }
            true
        });
    }
}

fn refine_name(text: &str) -> bool {
    !text.is_empty()
        && text.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || b".-_/".contains(&byte)
        })
}
#[cfg(all(windows, target_env = "msvc"))]
#[derive(Debug)]
struct IndexStartup(&'static str);

#[cfg(all(windows, target_env = "msvc"))]
impl std::fmt::Display for IndexStartup {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

#[cfg(all(windows, target_env = "msvc"))]
impl std::error::Error for IndexStartup {}

#[cfg(all(windows, target_env = "msvc"))]
fn log_space(
    diagnostics: &mut diagnostics::IndexDiagnostics,
    stage: &str,
    reason: &str,
    available: Option<u64>,
    space: Result<store::Space>,
) {
    diagnostics.record(format_args!(
        "{stage}: {reason}; available={available:?}; space={space:?}"
    ));
}

#[cfg(all(windows, target_env = "msvc"))]
fn space_failure(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause.downcast_ref::<rusqlite::Error>().is_some_and(|e|
            matches!(e, rusqlite::Error::SqliteFailure(code, _) if code.code == rusqlite::ErrorCode::DiskFull))
            || cause.downcast_ref::<std::io::Error>().is_some_and(|e| e.kind() == std::io::ErrorKind::StorageFull)
    })
}
fn space_recovered(previous_free: u64, free: u64, reserve: u64, explicit_retry: bool) -> bool {
    free >= reserve && (explicit_retry || free > previous_free.saturating_add(1024 * 1024))
}
#[cfg(test)]
mod bench_storage;
#[cfg(test)]
mod tests;
