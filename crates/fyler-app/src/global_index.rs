//! Product-wide search metadata and lifecycle, separate from the local Picker.
mod exclusion;
mod query;
#[cfg(all(windows, target_env = "msvc"))]
pub(crate) use query::History;
use query::Query;
#[cfg(any(test, all(windows, target_env = "msvc")))]
mod diagnostics;
mod store;

use nucleo_matcher::pattern::{CaseMatching, Normalization, Pattern};
use nucleo_matcher::{Config, Matcher, Utf32Str};
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicU8, AtomicU64, Ordering},
};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use exclusion::{Policy, PolicyLease, Rule};
use fyler_core::{tree::EntryKind, undo::FileIdentity};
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
const PAGE_LIMIT: usize = 256;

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
            Self::Waiting => "Waiting for the main window",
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
    pub(super) results: Vec<Hit>,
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
            results: vec![],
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
    pub(super) kind: EntryKind,
    pub(super) id: FileIdentity,
    meta: fyler_core::fileinfo::EntryMeta,
    lease: IndexLease,
    policy: PolicyLease,
    revision: u64,
}
pub(super) struct RevealRequest {
    request: u64,
    page: u64,
    query: String,
    displayed: Hit,
}

impl RevealRequest {
    pub(super) fn matches(&self, hit: &Hit) -> bool {
        hit.root == self.displayed.root
            && hit.relative == self.displayed.relative
            && hit.kind == self.displayed.kind
            && hit.id == self.displayed.id
    }
}

pub(super) enum RevealError {
    Pending,
    Unavailable,
}

impl Hit {
    pub(super) fn fresh(&self) -> bool {
        self.revision == index_io::revision() && self.lease.current() && self.policy.fresh()
    }
    pub(super) fn visible(&self) -> bool {
        self.revision == index_io::revision() && self.lease.healthy() && self.policy.fresh()
    }
    /// Marks cannot transfer across an index generation or identity change.
    pub(super) fn is_same_mark(&self, current: &Self) -> bool {
        self.fresh()
            && current.fresh()
            && self.root == current.root
            && self.relative == current.relative
            && self.kind == current.kind
            && self.id == current.id
    }
    pub(super) fn display(&self) -> String {
        self.path().display().to_string()
    }
    pub(super) fn path(&self) -> PathBuf {
        let mut path = self.root.path.clone();
        for component in self.relative.split('/') {
            path.push(component);
        }
        path
    }
    pub(super) fn begin_preview(&self) -> Result<fyler_fsops::preview::IndexedSource> {
        self.verify()?;
        ensure!(
            matches!(self.kind, EntryKind::File | EntryKind::Dir),
            "Only files and folders can be previewed"
        );
        Ok(fyler_fsops::preview::IndexedSource {
            scope: self.root.path.clone(),
            scope_id: self.root.identity.clone(),
            relative: self.relative.clone(),
            file_id: self.id.clone(),
            kind: self.kind,
        })
    }
    pub(super) fn finish_preview(&self) -> Result<()> {
        self.verify()?;
        Ok(())
    }
    pub(super) fn reveal(&self) -> Result<fyler_core::editor::IndexedLocation> {
        self.location(false)
    }
    pub(super) fn location(
        &self,
        select_in_parent: bool,
    ) -> Result<fyler_core::editor::IndexedLocation> {
        let path = self.verify()?;
        let destination = if !select_in_parent && self.kind == EntryKind::Dir {
            path.as_path()
        } else {
            path.parent().context("Missing indexed parent")?
        };
        let destination_id = fyler_fsops::catalog::current_root_identity(destination)
            .context("Cannot list the indexed destination")?;
        self.verify()?;
        Ok(fyler_core::editor::IndexedLocation {
            scope: self.root.path.clone(),
            scope_id: self.root.identity.clone(),
            relative: self.relative.clone(),
            kind: self.kind,
            item_id: self.id.clone(),
            destination_id,
            select_in_parent,
            permit: {
                let live = self.clone();
                fyler_core::editor::IndexedPermit::new(move || live.fresh())
            },
        })
    }
    pub(super) fn placement_ticket(&self) -> Result<fyler_core::editor::IndexedLocation> {
        let mut ticket = self.reveal()?;
        let expiry = Instant::now() + Duration::from_secs(12);
        let hit = self.clone();
        ticket.permit =
            fyler_core::editor::IndexedPermit::new(move || hit.fresh() && Instant::now() < expiry);
        Ok(ticket)
    }

    pub(super) fn begin_shell_menu(&self) -> Result<PathBuf> {
        let path = self.verify()?;
        ensure!(
            self.kind == EntryKind::File,
            "Indexed Shell menu requires an ordinary file"
        );
        Ok(path)
    }
    pub(super) fn cut_ticket(&self) -> Result<fyler_core::editor::IndexedLocation> {
        ensure!(
            self.kind == EntryKind::File,
            "Indexed Cut supports ordinary files only"
        );
        let mut ticket = self.location(true)?;
        let expiry = Instant::now() + Duration::from_secs(120);
        let hit = self.clone();
        ticket.permit =
            fyler_core::editor::IndexedPermit::new(move || hit.fresh() && Instant::now() < expiry);
        Ok(ticket)
    }
    pub(super) fn verify(&self) -> Result<PathBuf> {
        self.verify_metadata().map(|(path, _)| path)
    }
    fn verify_metadata(&self) -> Result<(PathBuf, fyler_core::fileinfo::EntryMeta)> {
        ensure!(
            self.fresh() && self.root.current(),
            "Indexed source is no longer current"
        );
        let (id, attrs) = fyler_fsops::catalog::current_candidate(
            &self.root.path,
            &self.relative,
            self.kind,
            true,
        )
        .context("Indexed item cannot be verified")?;
        ensure!(
            id == self.id && !attrs.is_placeholder,
            "Indexed item was replaced"
        );
        let path = self.path();
        if self.kind == EntryKind::Dir {
            ensure!(
                index_io::safe_relative(&self.relative)
                    && fyler_fsops::catalog::current_root_identity(&path).as_ref() == Some(&id),
                "Indexed directory is no longer listable"
            );
        }
        ensure!(
            self.fresh() && self.root.current(),
            "Index scope changed during validation"
        );
        Ok((path, attrs))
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
    catalog_ready: bool,
}
struct Shared {
    snapshot: Mutex<Snapshot>,
    changed: tokio::sync::watch::Sender<()>,
    desired: AtomicU8,
    query: Mutex<String>,
    requests: AtomicU64,
    page: AtomicU64,
    enrollment: Mutex<Option<Enrollment>>,
    exclusion: Mutex<Option<Enrollment>>,
    policy: Policy,
    resume_requests: AtomicU64,
}
impl Handle {
    pub(super) fn new() -> Self {
        Self {
            #[cfg(all(windows, target_env = "msvc"))]
            worker: None,
            #[cfg(all(windows, target_env = "msvc"))]
            catalog_ready: false,
            shared: Arc::new(Shared {
                snapshot: Mutex::new(Snapshot::default()),
                changed: tokio::sync::watch::channel(()).0,
                desired: AtomicU8::new(Control::Auto as u8),
                query: Mutex::new(String::new()),
                requests: AtomicU64::new(0),
                page: AtomicU64::new(0),
                enrollment: Mutex::new(None),
                exclusion: Mutex::new(None),
                policy: Policy::default(),
                resume_requests: AtomicU64::new(0),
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
    pub(super) fn request_reveal(&self, query: &str, displayed: &Hit) -> RevealRequest {
        RevealRequest {
            request: self.shared.requests.load(Ordering::Acquire),
            page: self.shared.page.load(Ordering::Acquire),
            query: query.to_owned(),
            displayed: displayed.clone(),
        }
    }

    pub(super) fn resolve_reveal(&self, request: &RevealRequest) -> Result<Hit, RevealError> {
        if matches!(self.shared.mode(), Control::Pause | Control::Disable)
            || !request.displayed.visible()
            || self.shared.query.lock().expect("index query").as_str() != request.query
            || self.shared.requests.load(Ordering::Acquire) != request.request
            || self.shared.page.load(Ordering::Acquire) != request.page
        {
            return Err(RevealError::Unavailable);
        }
        let view = self.shared.snapshot.lock().expect("index snapshot");
        if matches!(
            view.status,
            Status::Paused | Status::Disabled | Status::Unavailable
        ) {
            return Err(RevealError::Unavailable);
        }
        if view.request != request.request
            || view.page != request.page
            || view.query != request.query
        {
            return Err(RevealError::Pending);
        }
        if let Some(hit) = view.results.iter().find(|hit| request.matches(hit)) {
            return if hit.fresh() {
                Ok(hit.clone())
            } else if hit.visible() {
                Err(RevealError::Pending)
            } else {
                Err(RevealError::Unavailable)
            };
        }
        if view.searching {
            Err(RevealError::Pending)
        } else {
            Err(RevealError::Unavailable)
        }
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
                    view.results.clear();
                }
                view.searching = !current.trim().is_empty();
                view.query_note = "";
                view.more = false;
                view.page = 0;
            });
            self.wake_worker();
        }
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
            || !view.results.last().is_some_and(Hit::fresh)
        {
            return false;
        }
        let Some(next) = view.page.checked_add(1) else {
            return false;
        };
        self.shared.page.store(next, Ordering::Release);
        view.more = false;
        view.results.clear();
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
            view.results.clear();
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
            view.results.clear();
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
        self.shared.policy.invalidate();
        if control == Control::Resume {
            self.shared.resume_requests.fetch_add(1, Ordering::AcqRel);
        }
        let mut view = self.shared.snapshot.lock().expect("index snapshot");
        view.results.clear();
        view.more = false;
        view.query.clear();
        view.query_note = "";
        view.status = match control {
            Control::Pause => Status::Paused,
            Control::Disable => Status::Disabled,
            _ => Status::Building,
        };
        drop(view);
        self.shared.notify();
        self.wake_worker();
        #[cfg(all(windows, target_env = "msvc"))]
        if control == Control::Resume && self.catalog_ready {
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
        if self.catalog_ready {
            return;
        }
        self.catalog_ready = true;
        self.start_worker();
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
                        view.results.clear();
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
            view.results.clear();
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
            registered: false,
            automatic: false,
            revision: index_io::revision(),
        }
    }
    fn needs_build(&self, now: Instant) -> bool {
        // Healthy generations change only through reconciliation. A whole
        // build is due after initial discovery or an explicit retirement.
        !self.complete && now >= self.retry_after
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
    query: Option<&str>,
) -> Result<(IndexLease, bool)> {
    let watcher = live.watcher.as_ref().context("Index watcher lost")?;
    let (lease, paths) = watcher.drain().map_err(anyhow::Error::msg)?;
    if paths.is_empty() {
        return Ok((lease, false));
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
    // Plain fuzzy path/name queries can use the old/new subtree ranking check.
    // Queries with scope or attributes keep conservative invalidation.
    let parsed = query
        .filter(|q| PrefixCache::eligible(q))
        .and_then(|q| Query::parse(q).ok());
    let mut ranker = Ranker::new();
    let mut relevant = parsed.is_none();
    if let (Some(parsed), None) = (&parsed, build) {
        let stamp = &live
            .ready
            .as_ref()
            .context("Index generation unavailable")?
            .0;
        for relative in &paths {
            if store.subtree_matches(stamp, relative, |name| {
                ranker.score(parsed, &live.root, name).is_some()
            })? {
                relevant = true;
                break;
            }
        }
    }
    store.replace_subtrees(
        target,
        paths.iter().map(String::as_str),
        |relative, emit| {
            let report =
                index_io::walk_change(&live.root, relative, &live.excluded, current, |entry| {
                    if let Some(parsed) = &parsed {
                        relevant |= ranker.score(parsed, &live.root, &entry.relative).is_some();
                    }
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
    Ok((lease, relevant))
}

fn build(
    store: &mut Store,
    live: &mut Live,
    excluded: &Exclusions,
    permit: impl Fn() -> bool,
    mut check_space: impl FnMut() -> Result<()>,
    mut progress: impl FnMut(&Store, usize, &Live),
) -> Result<()> {
    live.complete = false;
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
        store.append(&build, batch)?;
        let (lease, _) = apply_changes(store, live, Some(&build), permit, None)?;
        live.ready = Some((store.building_stamp(&build), lease));
        progress(store, batch.len(), live);
        batch.clear();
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
    let (lease, _) = apply_changes(store, live, Some(&build), permit, None)?;
    ensure!(
        permit() && root.current(),
        "Index construction permission or generation retired before sealing"
    );
    let stamp = store.seal(build)?;
    ensure!(permit(), "Generation retired during seal");
    live.inaccessible += report.inaccessible;
    live.ready = Some((stamp, lease));
    live.complete = true;
    Ok(())
}

/// Apply queued changed subtrees atomically. Newly arriving events remain in
/// the watcher's journal for the next worker turn.
#[cfg(test)]
fn reconcile(store: &mut Store, live: &mut Live, permit: impl Fn() -> bool) -> Result<bool> {
    reconcile_for_query(store, live, permit, None)
}
fn reconcile_for_query(
    store: &mut Store,
    live: &mut Live,
    permit: impl Fn() -> bool,
    query: Option<&str>,
) -> Result<bool> {
    ensure!(live.identity_current() && permit(), "Index scope retired");
    let Some((_, lease)) = live.ready.as_ref() else {
        return Ok(false);
    };
    if lease.current() {
        return Ok(false);
    }
    let (lease, changed) = apply_changes(store, live, None, permit, query)?;
    live.ready.as_mut().expect("existing generation").1 = lease;
    Ok(changed)
}

enum NameQuery {
    Fuzzy {
        pattern: Pattern,
        folded: Option<Pattern>,
        path: bool,
        literal: Option<String>,
    },
    Exact {
        text: String,
        case: CaseMatching,
    },
    Contains {
        text: String,
        case: CaseMatching,
    },
    Regex(regex::Regex),
}

fn plain_name(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|b| b.is_ascii_alphanumeric())
}

fn fuzzy_sql_filter<'a>(text: &str, roots: impl Iterator<Item = &'a Path>) -> Option<String> {
    if !PrefixCache::eligible(text) {
        return None;
    }
    // The matcher also tries absolute paths. Only require the suffix that
    // cannot be consumed by any root, including its trailing separator.
    let mut offset = 0;
    if text.contains('/') {
        for root in roots {
            let root = root.to_str().filter(|s| s.is_ascii())?;
            let mut needle = text.bytes().peekable();
            for byte in root.bytes().chain(std::iter::once(b'/')) {
                let byte = if byte == b'\\' { b'/' } else { byte };
                needle.next_if(|c| c.eq_ignore_ascii_case(&byte));
            }
            offset = offset.max(text.len() - needle.len());
        }
    }
    let text = &text[offset..];
    (text.len() >= 3).then(|| {
        let mut pattern = String::from("%");
        for ch in text.chars() {
            pattern.push(ch.to_ascii_lowercase());
            pattern.push('%');
        }
        pattern
    })
}
fn fuzzy_fold(text: &str) -> impl Iterator<Item = char> + '_ {
    text.chars()
        .flat_map(char::to_lowercase)
        .map(|c| if c == 'ς' { 'σ' } else { c })
}
impl NameQuery {
    fn parse(text: &str) -> Result<Self> {
        ensure!(
            !["exact:", "contains:", "re:", "glob:"].contains(&text),
            "Enter a search pattern"
        );
        let case = crate::picker::smart_case(text);
        let query = if let Some(exact) = text.strip_prefix("exact:") {
            Self::Exact {
                text: exact.to_owned(),
                case,
            }
        } else if let Some(p) = text.strip_prefix("contains:") {
            Self::Contains {
                text: p.to_owned(),
                case,
            }
        } else if let Some(p) = text.strip_prefix("re:") {
            Self::Regex(
                regex::RegexBuilder::new(p)
                    .size_limit(256 * 1024)
                    .case_insensitive(case == CaseMatching::Ignore)
                    .build()?,
            )
        } else if let Some(p) = text.strip_prefix("glob:") {
            let mut pattern = String::from("^");
            for c in p.chars() {
                match c {
                    '*' => pattern.push_str(".*"),
                    '?' => pattern.push('.'),
                    _ => pattern.push_str(&regex::escape(&c.to_string())),
                }
            }
            pattern.push('$');
            Self::Regex(
                regex::RegexBuilder::new(&pattern)
                    .size_limit(256 * 1024)
                    .case_insensitive(case == CaseMatching::Ignore)
                    .build()?,
            )
        } else {
            let mut path = false;
            let mut chars = text.chars().peekable();
            let mut normalized = String::with_capacity(text.len());
            while let Some(ch) = chars.next() {
                let separator = ch == '/'
                    || (ch == '\\' && !matches!(chars.peek(), Some(' ' | '!' | '^' | '\'' | '$')));
                path |= separator;
                normalized.push(if separator { '/' } else { ch });
            }
            let folded =
                case == CaseMatching::Ignore && !normalized.contains(['!', '^', '\'', '$']);
            Self::Fuzzy {
                pattern: Pattern::parse(&normalized, case, Normalization::Smart),
                folded: folded.then(|| {
                    Pattern::parse(
                        &fuzzy_fold(&normalized).collect::<String>(),
                        case,
                        Normalization::Smart,
                    )
                }),
                path,
                literal: plain_name(&normalized).then(|| normalized.to_ascii_lowercase()),
            }
        };
        Ok(query)
    }
    #[cfg(test)]
    fn matches(&self, candidate: &str) -> bool {
        self.score(
            candidate,
            &mut Matcher::new(Config::DEFAULT.match_paths()),
            &mut Vec::new(),
            &mut String::new(),
        )
        .is_some()
    }
    fn score(
        &self,
        candidate: &str,
        matcher: &mut Matcher,
        wide: &mut Vec<char>,
        folded_text: &mut String,
    ) -> Option<u32> {
        match self {
            Self::Regex(re) => re.is_match(candidate).then_some(1),
            Self::Exact { text, case } => (if *case == CaseMatching::Respect {
                candidate == text
            } else {
                candidate.to_lowercase() == *text
            })
            .then_some(1),
            Self::Contains { text, case } => (if *case == CaseMatching::Respect {
                candidate.contains(text)
            } else {
                candidate.to_lowercase().contains(text)
            })
            .then_some(1),
            Self::Fuzzy {
                pattern,
                folded,
                literal,
                ..
            } => {
                let score = pattern
                    .score(Utf32Str::new(candidate, wide), matcher)
                    .or_else(|| {
                        if candidate.is_ascii() {
                            return None;
                        }
                        let pattern = folded.as_ref()?;
                        folded_text.clear();
                        folded_text.extend(fuzzy_fold(candidate));
                        pattern.score(Utf32Str::new(folded_text, wide), matcher)
                    })?;
                let contiguous = literal.as_ref().is_some_and(|literal| {
                    candidate
                        .as_bytes()
                        .windows(literal.len())
                        .any(|part| part.eq_ignore_ascii_case(literal.as_bytes()))
                });
                Some(score.saturating_add(if contiguous { 1 << 24 } else { 0 }))
            }
        }
    }
}

type Rank = (Reverse<u32>, PathBuf, String);

/// Reuse matching scratch for an entire search slice. In particular,
/// non-ASCII filenames do not allocate a new UTF-32 buffer for every query hit.
struct Ranker {
    matcher: Matcher,
    wide: Vec<char>,
    folded: String,
    full: String,
    root: PathBuf,
    normalized_root: String,
}
impl Ranker {
    fn new() -> Self {
        Self {
            matcher: Matcher::new(Config::DEFAULT.match_paths()),
            wide: Vec::new(),
            folded: String::new(),
            full: String::new(),
            root: PathBuf::new(),
            normalized_root: String::new(),
        }
    }
    fn score(&mut self, parsed: &Query, root: &IndexRoot, relative: &str) -> Option<u32> {
        let candidate =
            if parsed.path || matches!(parsed.matcher, NameQuery::Fuzzy { path: true, .. }) {
                relative
            } else {
                relative.rsplit('/').next().unwrap_or(relative)
            };
        let score = parsed.matcher.score(
            candidate,
            &mut self.matcher,
            &mut self.wide,
            &mut self.folded,
        );
        if score.is_some() || !matches!(parsed.matcher, NameQuery::Fuzzy { path: true, .. }) {
            return score;
        }
        if self.root != root.path {
            self.root.clone_from(&root.path);
            self.normalized_root = root.path.to_string_lossy().replace('\\', "/");
        }
        self.full.clear();
        self.full
            .push_str(self.normalized_root.trim_end_matches('/'));
        self.full.push('/');
        self.full.push_str(relative);
        parsed.matcher.score(
            &self.full,
            &mut self.matcher,
            &mut self.wide,
            &mut self.folded,
        )
    }
    fn rank(&mut self, parsed: &Query, root: &IndexRoot, relative: &str) -> Option<Rank> {
        self.score(parsed, root, relative)
            .map(|score| (Reverse(score), root.path.clone(), relative.to_owned()))
    }
}

fn borrowed_rank(rank: &Rank) -> (Reverse<u32>, &Path, &str) {
    (rank.0, rank.1.as_path(), rank.2.as_str())
}

/// Cheap visual narrowing only. These rows are never a new query's permits.
#[cfg(all(windows, target_env = "msvc"))]
pub(super) fn provisional_hits(text: &str, hits: &[Hit]) -> Vec<Hit> {
    let Ok(parsed) = Query::parse(text) else {
        return vec![];
    };
    if text.trim().is_empty()
        || !matches!(parsed.matcher, NameQuery::Fuzzy { .. })
        || (text.contains(':') && !text.as_bytes().get(1).is_some_and(|c| *c == b':'))
    {
        return vec![];
    }
    let mut ranker = Ranker::new();
    let mut ranks = hits
        .iter()
        .filter(|h| {
            h.visible()
                && (!plain_name(text)
                    || h.relative
                        .rsplit('/')
                        .next()
                        .unwrap_or(&h.relative)
                        .as_bytes()
                        .windows(text.len())
                        .any(|part| part.eq_ignore_ascii_case(text.as_bytes())))
        })
        .filter_map(|h| {
            ranker
                .rank(&parsed, &h.root, &h.relative)
                .map(|key| (key, h.clone()))
        })
        .collect::<Vec<_>>();
    ranks.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    ranks.into_iter().map(|(_, h)| h).collect()
}

// Only complete candidate-name matches, not access proofs. Broad queries
// overflow this budget and fall back to the ordinary SQLite cursor. This
// cache never caps search results, and is invalidated by any notification.
const PREFIX_CACHE_COUNT: usize = 16_384;
const PREFIX_CACHE_BYTES: usize = 4 * 1024 * 1024;

struct PrefixCache {
    text: String,
    generations: BTreeSet<i64>,
    leases: Vec<IndexLease>,
    rows: BTreeMap<i64, Vec<Leaf>>,
    count: usize,
    bytes: usize,
}
impl PrefixCache {
    fn eligible(text: &str) -> bool {
        !text.is_empty()
            && text
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'/'))
    }
    fn refines(&self, text: &str) -> bool {
        Self::eligible(text)
            && text.starts_with(&self.text)
            && text.contains('/') == self.text.contains('/')
    }
    fn valid(&self, generations: &BTreeSet<i64>, unavailable: bool) -> bool {
        !unavailable
            && &self.generations == generations
            && self.leases.iter().all(IndexLease::current)
    }
    fn page(&self, generation: i64, after: &str) -> Vec<Leaf> {
        let Some(rows) = self.rows.get(&generation) else {
            return vec![];
        };
        let start = rows.partition_point(|row| row.relative.as_str() <= after);
        rows[start..(start + CHUNK).min(rows.len())].to_vec()
    }
    fn add(&mut self, generation: i64, leaf: &Leaf) -> bool {
        let bytes = leaf.relative.len() + std::mem::size_of::<Leaf>();
        if self.count >= PREFIX_CACHE_COUNT || self.bytes + bytes > PREFIX_CACHE_BYTES {
            return false;
        }
        self.count += 1;
        self.bytes += bytes;
        self.rows.entry(generation).or_default().push(leaf.clone());
        true
    }
}

#[derive(Default)]
struct SearchProgress {
    cursors: BTreeMap<i64, (String, bool)>,
    hits: Vec<Hit>,
    generations: BTreeSet<i64>,
    // Only the bounded top page and one lookahead are retained.
    extra: Option<Hit>,
    boundary: Option<Rank>,
    finished: bool,
    revisit: bool,
    scope_unavailable: bool,
    advanced: bool,
    text: String,
    ready_cache: Option<PrefixCache>,
    source_cache: Option<PrefixCache>,
    collecting_cache: Option<PrefixCache>,
    #[cfg(test)]
    cache_pages: usize,
}

fn search_step<'a>(
    store: &Store,
    lives: impl IntoIterator<Item = &'a Live>,
    text: &str,
    progress: &mut SearchProgress,
    current: impl Fn() -> bool,
) -> Result<bool> {
    progress.advanced = false;
    let parsed = Query::parse(text)?;
    let exact_name = if !parsed.path
        && let NameQuery::Exact { text, .. } = &parsed.matcher
    {
        Some(text.to_lowercase())
    } else {
        None
    };
    let path_query = parsed.path || matches!(parsed.matcher, NameQuery::Fuzzy { path: true, .. });
    let deadline = Instant::now() + Duration::from_millis(400);
    let mut pages = 0;
    let mut truncated = false;
    let mut matched_scope = false;
    let now = std::time::SystemTime::now();
    let mut ranker = Ranker::new();
    let mut generations = BTreeSet::new();
    let mut cursors = lives
        .into_iter()
        .filter_map(|live| {
            if !parsed.includes_root(&live.root.path, live.registered) {
                return None;
            }
            matched_scope = true;
            let Some((stamp, lease)) = live.ready.as_ref() else {
                truncated = true;
                return None;
            };
            generations.insert(stamp.generation());
            truncated |= !live.complete;
            if live.revision != index_io::revision() || !live.policy.fresh() || !lease.healthy() {
                truncated = true;
                return None;
            }
            Some((live, stamp, lease))
        })
        .collect::<Vec<_>>();
    let fuzzy_filter = fuzzy_sql_filter(
        text,
        cursors.iter().map(|(live, _, _)| live.root.path.as_path()),
    );
    progress.scope_unavailable = truncated || !matched_scope;
    let same_query = progress.text == text;
    let new_pass = !same_query || progress.generations != generations;
    let mut collect = new_pass;
    if new_pass {
        progress.hits.clear();
        progress.extra = None;
        // During rapid prefix typing, the previous source may itself be a
        // complete broader pass even if its current refinement is unfinished.
        let prior = progress
            .ready_cache
            .take()
            .or_else(|| progress.source_cache.take());
        progress.source_cache = prior.filter(|cache| {
            cache.refines(text) && cache.valid(&generations, progress.scope_unavailable)
        });
        progress.collecting_cache = None;
    } else if progress
        .source_cache
        .as_ref()
        .is_some_and(|cache| !cache.valid(&generations, progress.scope_unavailable))
    {
        // A name may have become newly eligible outside the cached subset.
        // Fall back to a complete SQLite pass, not a truncated prefix set.
        progress.source_cache = None;
        progress.collecting_cache = None;
        progress.cursors.clear();
        progress.finished = false;
        progress.hits.clear();
        progress.extra = None;
        collect = true;
    }
    if progress
        .collecting_cache
        .as_ref()
        .is_some_and(|cache| !cache.valid(&generations, progress.scope_unavailable))
    {
        progress.collecting_cache = None;
    }
    if progress
        .ready_cache
        .as_ref()
        .is_some_and(|cache| !cache.valid(&generations, progress.scope_unavailable))
    {
        progress.ready_cache = None;
    }
    if !same_query || progress.generations != generations {
        progress.cursors.clear();
        progress.boundary = None;
        progress.finished = false;
        progress.revisit = false;
        progress.text = text.to_owned();
        progress.generations = generations.clone();
    }
    // Complete the current pass before restarting for concurrent deltas.
    // Otherwise a busy volume can perpetually starve later names.
    if progress.finished && (progress.revisit || cursors.iter().any(|(live, _, _)| !live.complete))
    {
        progress.cursors.clear();
        progress.finished = false;
        progress.revisit = false;
        progress.source_cache = None;
        progress.collecting_cache = None;
        progress.hits.clear();
        progress.extra = None;
        collect = true;
    }
    if collect
        && progress.boundary.is_none()
        && !progress.scope_unavailable
        && PrefixCache::eligible(text)
    {
        progress.collecting_cache = Some(PrefixCache {
            text: text.to_owned(),
            generations: generations.clone(),
            leases: cursors
                .iter()
                .map(|(_, _, lease)| (*lease).clone())
                .collect(),
            rows: BTreeMap::new(),
            count: 0,
            bytes: 0,
        });
    }
    let mut ranked = BTreeMap::new();
    let previous = std::mem::take(&mut progress.hits)
        .into_iter()
        .chain(progress.extra.take());
    for mut hit in previous {
        if !current() {
            break;
        }
        let Some((live, stamp, lease)) = cursors.iter().find(|(live, _, _)| live.root == hit.root)
        else {
            continue;
        };
        let Some(key) = ranker.rank(&parsed, &hit.root, &hit.relative) else {
            continue;
        };
        if progress
            .boundary
            .as_ref()
            .is_some_and(|bound| key <= *bound)
            || !parsed.includes(&hit.path())
            || !parsed.attributes.matches_name(
                hit.relative.rsplit('/').next().unwrap_or(&hit.relative),
                hit.kind,
            )
            || !parsed
                .attributes
                .matches_metadata(hit.kind, Some(&hit.meta), now)
        {
            continue;
        }
        if !hit.fresh() && live.complete {
            let Some(leaf) = store.leaf(stamp, &hit.relative)? else {
                progress.revisit = true;
                continue;
            };
            if leaf.id != hit.id || leaf.kind != hit.kind {
                progress.revisit = true;
                continue;
            }
            hit.meta = leaf.meta;
        }
        hit.lease = (*lease).clone();
        hit.policy = live.policy.clone();
        hit.revision = live.revision;
        ranked.insert(key, hit);
    }
    'all: while !progress.finished && !cursors.is_empty() {
        for (live, stamp, lease) in &cursors {
            if !current() || Instant::now() >= deadline || pages >= PAGE_LIMIT {
                truncated = true;
                break 'all;
            }
            let (after, done) = progress.cursors.entry(stamp.generation()).or_default();
            if *done {
                continue;
            }
            if !lease.healthy() {
                truncated = true;
                break 'all;
            }
            pages += 1;
            let page = if let Some(cache) = progress.source_cache.as_ref() {
                #[cfg(test)]
                {
                    progress.cache_pages += 1;
                }
                cache.page(stamp.generation(), after)
            } else if let Some(filter) = fuzzy_filter.as_deref() {
                store.page_filtered(
                    stamp,
                    after,
                    exact_name.as_deref(),
                    Some(filter),
                    path_query,
                )?
            } else {
                store.page(stamp, after, exact_name.as_deref())?
            };
            if fuzzy_filter.is_none() {
                let len = page.len();
                for leaf in page {
                    if !current() || Instant::now() >= deadline || !lease.healthy() {
                        truncated = true;
                        break 'all;
                    }
                    *after = leaf.relative.clone();
                    progress.advanced = true;
                    let name = after.rsplit('/').next().unwrap_or(after);
                    if !parsed.attributes.matches_name(name, leaf.kind) {
                        continue;
                    }
                    let Some(score) = ranker.score(&parsed, &live.root, after) else {
                        continue;
                    };
                    if let Some(cache) = progress.collecting_cache.as_mut()
                        && !cache.add(stamp.generation(), &leaf)
                    {
                        progress.collecting_cache = None;
                    }
                    // Broad queries can match hundreds of thousands of rows.
                    // Reject ranks below the indexed page using borrowed paths,
                    // rather than allocate a PathBuf and String for every match.
                    let key_ref = (Reverse(score), live.root.path.as_path(), after.as_str());
                    if progress
                        .boundary
                        .as_ref()
                        .is_some_and(|bound| key_ref <= borrowed_rank(bound))
                        || (ranked.len() > MAX_RESULTS
                            && ranked
                                .last_key_value()
                                .is_some_and(|(worst, _)| key_ref >= borrowed_rank(worst)))
                    {
                        continue;
                    }
                    let key = (Reverse(score), live.root.path.clone(), after.clone());
                    if ranked.contains_key(&key) {
                        continue;
                    }
                    let hit = Hit {
                        root: live.root.clone(),
                        relative: after.clone(),
                        kind: leaf.kind,
                        id: leaf.id,
                        meta: leaf.meta,
                        lease: (*lease).clone(),
                        policy: live.policy.clone(),
                        revision: live.revision,
                    };
                    if parsed.includes(&hit.path())
                        && parsed
                            .attributes
                            .matches_metadata(hit.kind, Some(&hit.meta), now)
                    {
                        ranked.insert(key, hit);
                        if ranked.len() > MAX_RESULTS + 1 {
                            ranked.pop_last();
                        }
                    }
                }
                *done = len < CHUNK;
                continue;
            }
            let len = page.len();
            let next_after = page.last().map(|leaf| leaf.relative.clone());
            let mut candidates = Vec::new();
            // Sort bounded candidate batches before applying indexed metadata
            // and ranking, advancing only after the full batch is handled.
            for leaf in page {
                if !current() || !lease.healthy() {
                    truncated = true;
                    break 'all;
                }
                let relative = &leaf.relative;
                let name = relative.rsplit('/').next().unwrap_or(relative);
                if !parsed.attributes.matches_name(name, leaf.kind) {
                    continue;
                }
                let Some(score) = ranker.score(&parsed, &live.root, relative) else {
                    continue;
                };
                if let Some(cache) = progress.collecting_cache.as_mut()
                    && !cache.add(stamp.generation(), &leaf)
                {
                    progress.collecting_cache = None;
                }
                let key = (Reverse(score), live.root.path.clone(), relative.clone());
                if progress
                    .boundary
                    .as_ref()
                    .is_some_and(|bound| key <= *bound)
                {
                    continue;
                }
                candidates.push((key, leaf));
            }
            candidates.sort_unstable_by(|a, b| a.0.cmp(&b.0));
            for (key, leaf) in candidates {
                if !current() || !lease.healthy() {
                    truncated = true;
                    break 'all;
                }
                if ranked.len() > MAX_RESULTS
                    && ranked
                        .last_key_value()
                        .is_some_and(|(worst, _)| &key >= worst)
                {
                    break;
                }
                if ranked.contains_key(&key) {
                    continue;
                }
                let hit = Hit {
                    root: live.root.clone(),
                    relative: leaf.relative,
                    kind: leaf.kind,
                    id: leaf.id,
                    meta: leaf.meta,
                    lease: (*lease).clone(),
                    policy: live.policy.clone(),
                    revision: live.revision,
                };
                if parsed.includes(&hit.path())
                    && parsed
                        .attributes
                        .matches_metadata(hit.kind, Some(&hit.meta), now)
                {
                    ranked.insert(key, hit);
                    if ranked.len() > MAX_RESULTS + 1 {
                        ranked.pop_last();
                    }
                }
            }
            if let Some(next_after) = next_after {
                *after = next_after;
                progress.advanced = true;
            }
            *done = len < CHUNK;
        }
        cursors.retain(|(_, s, _)| {
            !progress
                .cursors
                .get(&s.generation())
                .is_some_and(|(_, done)| *done)
        });
    }
    if cursors.is_empty() {
        progress.finished = progress
            .generations
            .iter()
            .all(|g| progress.cursors.get(g).is_some_and(|(_, done)| *done));
    }
    if progress.finished && current() {
        if !progress.revisit
            && let Some(cache) = progress.collecting_cache.take()
            && cache.valid(&progress.generations, progress.scope_unavailable)
        {
            progress.ready_cache = Some(cache);
        }
        progress.source_cache = None;
    }
    progress.hits = ranked.into_values().collect();
    if progress.hits.len() > MAX_RESULTS {
        progress.extra = progress.hits.pop();
    }
    Ok(truncated || !matched_scope || progress.revisit)
}

struct QueryFeed {
    serial: u64,
    page: u64,
    continue_now: bool,
    status: Option<Status>,
    lifecycle: Vec<(PathBuf, bool, Option<i64>)>,
    progress: SearchProgress,
}
impl QueryFeed {
    fn new() -> Self {
        Self {
            serial: u64::MAX,
            page: 0,
            continue_now: false,
            status: None,
            lifecycle: Vec::new(),
            progress: SearchProgress::default(),
        }
    }
    fn tick<'a>(
        &mut self,
        shared: &Shared,
        store: &Store,
        lives: impl IntoIterator<Item = &'a Live>,
    ) {
        let lives = lives.into_iter().collect::<Vec<_>>();
        let request = shared.requests.load(Ordering::Acquire);
        let page = shared.page.load(Ordering::Acquire);
        let status = shared.snapshot.lock().expect("index snapshot").status;
        let lifecycle_changed = self.lifecycle.len() != lives.len()
            || lives
                .iter()
                .zip(&self.lifecycle)
                .any(|(live, (root, complete, generation))| {
                    &live.root.path != root
                        || live.complete != *complete
                        || live.ready.as_ref().map(|(stamp, _)| stamp.generation()) != *generation
                });
        if request == self.serial
            && self.page == page
            && !self.continue_now
            && self.progress.finished
            && !self.progress.revisit
            && self.status == Some(status)
            && !lifecycle_changed
        {
            return;
        }
        self.status = Some(status);
        if lifecycle_changed {
            self.lifecycle = lives
                .iter()
                .map(|live| {
                    (
                        live.root.path.clone(),
                        live.complete,
                        live.ready.as_ref().map(|(stamp, _)| stamp.generation()),
                    )
                })
                .collect();
        }
        if request != self.serial {
            // Keep the previous shortlist only as candidates for fresh
            // matching and authorization, never as new-query permits.
            self.progress.extra = None;
            self.progress.boundary = None;
            self.progress.text.clear();
            self.progress.cursors.clear();
            self.progress.finished = false;
            self.progress.revisit = false;
        } else if page != self.page {
            self.progress.boundary = self.progress.hits.last().and_then(|hit| {
                let query = shared.query.lock().ok()?;
                Ranker::new().rank(&Query::parse(&query).ok()?, &hit.root, &hit.relative)
            });
            self.progress.hits.clear();
            self.progress.extra = None;
            self.progress.collecting_cache = None;
            self.progress.source_cache = None;
            self.progress.cursors.clear();
            self.progress.finished = false;
        }
        self.serial = request;
        self.page = page;
        self.continue_now = false;
        let query = shared.query.lock().expect("index query").clone();
        let current = || {
            shared.requests.load(Ordering::Acquire) == request
                && shared.page.load(Ordering::Acquire) == page
                && !matches!(shared.mode(), Control::Pause | Control::Disable)
        };
        if !query.trim().is_empty() && (!self.progress.finished || self.progress.revisit) {
            shared.update_if(|view| {
                if !current() {
                    return false;
                }
                let changed = !view.searching || view.more;
                view.searching = true;
                view.more = false;
                changed
            });
        }
        let result = if query.trim().is_empty() {
            let cache = self
                .progress
                .ready_cache
                .take()
                .or_else(|| self.progress.source_cache.take());
            self.progress = SearchProgress::default();
            self.progress.ready_cache = cache;
            self.progress.finished = true;
            Ok(false)
        } else {
            search_step(
                store,
                lives.iter().copied(),
                &query,
                &mut self.progress,
                current,
            )
        };
        if result.is_err() {
            self.progress.finished = true;
            self.progress.revisit = false;
        }
        // Only continue without an idle delay when advancing through actual
        // candidates. Missing or invalid scopes must still wait for discovery
        // or reconciliation rather than spin on an empty pass.
        self.continue_now = current()
            && result.is_ok()
            && ((!self.progress.finished && self.progress.advanced)
                || (self.progress.finished && self.progress.revisit));
        shared.update_if(|view| {
            if !current() {
                return false;
            }
            let before = (
                view.request,
                view.page,
                view.searching,
                view.more,
                view.query_note,
            );
            // A new input must never install an unfinished page. The UI can
            // narrow its previous verified page provisionally, but actions
            // remain disabled until the latest request's ranking is complete.
            if result.is_ok() && (!self.progress.finished || self.progress.revisit) {
                let changed = !view.searching;
                view.searching = true;
                return changed;
            }
            let old = std::mem::take(&mut view.results);
            view.query = query;
            view.request = request;
            view.page = page;
            view.more = false;
            view.searching = !self.progress.finished;
            match result {
                Ok(_) => {
                    view.results = self
                        .progress
                        .hits
                        .iter()
                        .filter(|hit| hit.visible())
                        .cloned()
                        .collect();
                    view.more = self.progress.finished
                        && !self.progress.revisit
                        && self.progress.extra.as_ref().is_some_and(Hit::fresh);
                    // The scope status already explains an unfinished or
                    // unavailable build. Paging is documented in Help, not
                    // another persistent "capped" warning beside the query.
                    view.query_note = incomplete_note(self.progress.scope_unavailable, view.status);
                }
                Err(_) => {
                    view.results.clear();
                    view.searching = false;
                    view.query_note = "Query or index unavailable";
                }
            }
            before
                != (
                    view.request,
                    view.page,
                    view.searching,
                    view.more,
                    view.query_note,
                )
                || old.len() != view.results.len()
                || old
                    .iter()
                    .zip(&view.results)
                    .any(|(a, b)| !a.is_same_mark(b))
        });
    }
}

fn incomplete_note(incomplete: bool, status: Status) -> &'static str {
    if incomplete && matches!(status, Status::Available | Status::CompleteWithSkips) {
        "Search results may be incomplete"
    } else {
        ""
    }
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
fn log_space(
    diagnostics: &mut diagnostics::IndexDiagnostics,
    stage: &str,
    reason: &str,
    available: Option<u64>,
    space: Result<store::Space>,
) {
    match space {
        Ok(space) => diagnostics.record(format_args!(
            "space {stage}: reason={reason} bytes={} free={} reusable={} limit={}",
            space.bytes,
            available.map_or_else(|| "unknown".to_owned(), |value| value.to_string()),
            space.reusable,
            space.limit
        )),
        Err(error) => diagnostics.record(format_args!(
            "space {stage}: reason={reason} free={} unavailable={error:#}",
            available.map_or_else(|| "unknown".to_owned(), |value| value.to_string())
        )),
    }
}

#[cfg(all(windows, target_env = "msvc"))]
fn space_failure(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<rusqlite::Error>()
            .is_some_and(|e| matches!(e, rusqlite::Error::SqliteFailure(code, _) if code.code == rusqlite::ErrorCode::DiskFull))
            || cause
                .downcast_ref::<std::io::Error>()
                .is_some_and(|e| e.kind() == std::io::ErrorKind::StorageFull)
    })
}
fn space_recovered(previous_free: u64, free: u64, reserve: u64, explicit_retry: bool) -> bool {
    free >= reserve && (explicit_retry || free > previous_free.saturating_add(1024 * 1024))
}

#[cfg(all(windows, target_env = "msvc"))]
fn run_windows(weak: &std::sync::Weak<Shared>) -> Result<()> {
    let _background = index_io::Background::begin()
        .context(IndexStartup("Could not set background indexing priority."))?;
    let _power = index_io::PowerNotifications::register().context(IndexStartup(
        "Could not register sleep/resume notifications for the filename index.",
    ))?;
    let mut revision = index_io::revision();
    let base = fyler_fsops::known_folders::local_app_data().context(IndexStartup(
        "Could not locate local profile storage for the filename index.",
    ))?;
    let cache = fyler_fsops::index_cache::prepare(&base).context(IndexStartup(
        "Could not verify private local storage for the filename index.",
    ))?;
    let mut diagnostics = diagnostics::IndexDiagnostics::open(&cache);
    diagnostics.record(format_args!("worker started"));
    let disabled = cache.join("disabled");
    const FREE_RESERVE: u64 = 256 * 1024 * 1024;
    let available = index_io::local_cache_available(&cache).context(IndexStartup(
        "Could not verify free disk space for the filename index (256 MiB minimum).",
    ))?;
    if available < FREE_RESERVE {
        return Err(std::io::Error::new(
            std::io::ErrorKind::StorageFull,
            "filename-index reserve unavailable",
        )
        .into());
    }
    let mut store = Store::open(&cache).context(IndexStartup(
        "Could not open the filename index database or its privacy settings.",
    ))?;
    let space = store
        .configure_space(available, FREE_RESERVE)
        .context(IndexStartup(
            "Could not configure filename index disk space.",
        ))?;
    log_space(
        &mut diagnostics,
        "startup",
        "configured",
        Some(available),
        Ok(space),
    );
    let capacity = || -> Result<()> {
        let available = index_io::local_cache_available(&cache)?;
        if available < FREE_RESERVE {
            return Err(std::io::Error::new(
                std::io::ErrorKind::StorageFull,
                "filename-index reserve unavailable",
            )
            .into());
        }
        Ok(())
    };

    let mut blocked_free = None::<u64>;
    let mut next_space_check = Instant::now();
    let mut last_resume = 0;
    let mut scopes = Vec::<Live>::new();
    let mut previous_discovery = None;
    let mut default_dirs = fyler_fsops::known_folders::index_installation_dirs();
    default_dirs.extend(fyler_fsops::known_folders::index_profile_cache_dirs());

    let mut control = None;
    let mut feed = QueryFeed::new();
    let mut next_source_poll = Instant::now();
    let mut next_cleanup = Instant::now();
    let mut rules = store.exclusions().context(IndexStartup(
        "Could not load the filename index exclusion settings.",
    ))?;
    if let Some(shared) = weak.upgrade() {
        shared.update(|view| view.exclusions = rules.iter().map(|r| r.path.clone()).collect());
    }
    let mut missing_registered = 0;
    while let Some(shared) = weak.upgrade() {
        let resume = shared.resume_requests.load(Ordering::Acquire);
        if let Some(previous_free) = blocked_free
            && (resume != last_resume || Instant::now() >= next_space_check)
        {
            let free = index_io::local_cache_available(&cache)?;
            if space_recovered(previous_free, free, FREE_RESERVE, resume != last_resume) {
                match store.configure_space(free, FREE_RESERVE) {
                    Ok(space) => {
                        log_space(
                            &mut diagnostics,
                            "recovery",
                            "space recovered",
                            Some(free),
                            Ok(space),
                        );
                        blocked_free = None;
                        shared.update(|view| view.action_note = "");
                        next_source_poll = Instant::now();
                    }
                    Err(error) => {
                        log_space(
                            &mut diagnostics,
                            "recovery",
                            "configure failed",
                            Some(free),
                            store.space(),
                        );
                        diagnostics.record(format_args!(
                            "space recovery configuration failed: {error:#}"
                        ));
                    }
                }
            }
            next_space_check = Instant::now() + RETRY;
        }
        let manual_retry = resume != last_resume;
        last_resume = resume;
        let actual = index_io::revision();
        if revision != actual {
            revision = actual;
            scopes.clear();
            shared.restart_feed(&mut feed);
            shared.update(|view| {
                view.roots_ready = 0;
                view.status = Status::Building;
                view.action_note = "Storage changed or Windows resumed; verifying current scopes";
            });
            next_source_poll = Instant::now();
        }
        let prune = shared.exclusion.lock().expect("index exclusion").take();
        if let Some(command) = prune {
            // Authenticate against the admitted roots that prompted this edit
            // before clearing them. Even failures retire the preceding result
            // generation; no pre-edit hit can enter a new preview callback.
            let path =
                index_io::explicit_path(&command.path).context("Invalid exclusion request")?;
            let result = if command.remove {
                store.include(&path)
            } else {
                let roots = scopes.iter().map(|s| s.root.clone()).collect::<Vec<_>>();
                Rule::admit(path, &roots).and_then(|rule| {
                    store.exclude(&rule)?;
                    Ok(true)
                })
            };
            rules = store.exclusions()?;
            scopes.clear();
            shared.update(|view| {
                view.exclusions = rules.iter().map(|r| r.path.clone()).collect();
                view.results.clear();
                view.action_note = match result {
                    Ok(true) if command.remove => {
                        "Exclusion removed; current scopes will be rebuilt"
                    }
                    Ok(true) => "Exclusion saved; current scopes will be rebuilt",
                    Ok(false) => "No saved exclusion matched that path",
                    Err(_) => {
                        "Exclusion not changed; use an ordinary file or folder in a live scope"
                    }
                };
            });
            next_source_poll = Instant::now();
            shared.restart_feed(&mut feed);
        }

        let enrollment = shared.enrollment.lock().expect("index enrollment").take();
        if let Some(command) = enrollment {
            let result = if command.remove {
                store.unregister(&command.path)
            } else {
                index_io::explicit_root(&command.path).and_then(|root| {
                    if root.path.ancestors().any(|p| p == cache) {
                        anyhow::bail!("The index cannot index its own storage");
                    }
                    store.register(&root)?;
                    Ok(true)
                })
            };
            shared.update(|view| {
                view.action_note = match result {
                    Ok(true) if command.remove => "Explicit scope removed from the index",
                    Ok(true) => "Explicit scope registered",
                    Ok(false) => "No exact registration matched that path",
                    Err(_) => "Scope unavailable or not admitted",
                };
                view.results.clear();
            });
            next_source_poll = Instant::now();
            scopes.clear();
            shared.restart_feed(&mut feed);
        }
        let mode = shared.mode();
        if control != Some(mode)
            || (mode == Control::Resume && manual_retry && blocked_free.is_none())
        {
            control = Some(mode);
            scopes.clear();
            next_source_poll = Instant::now();
            shared.restart_feed(&mut feed);
            match mode {
                Control::Disable => {
                    match std::fs::OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .open(&disabled)
                    {
                        Ok(_) => (),
                        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => (),
                        Err(_) => shared.update(|view| {
                            view.query_note =
                                "Disabled this session only: could not save preference"
                        }),
                    }
                }
                Control::Resume => match std::fs::symlink_metadata(&disabled) {
                    Ok(_) if index_io::single_cache_file(&disabled)? => {
                        std::fs::remove_file(&disabled)?;
                    }
                    Ok(_) => anyhow::bail!("Invalid filename-index preference marker"),
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => (),
                    Err(err) => return Err(err.into()),
                },
                _ => (),
            }
            if matches!(mode, Control::Pause | Control::Disable) {
                scopes.clear();
                shared.update(|view| {
                    view.results.clear();
                    view.roots_ready = 0;
                    view.roots_total = 0;
                });
            }
        }
        let disabled_on_disk =
            mode == Control::Auto && std::fs::symlink_metadata(&disabled).is_ok();
        if disabled_on_disk || matches!(mode, Control::Pause | Control::Disable) {
            shared.update_if(|view| {
                let previous = view.status;
                view.status = if mode == Control::Pause {
                    Status::Paused
                } else {
                    Status::Disabled
                };
                view.status != previous
            });
            drop(shared);
            std::thread::sleep(Duration::from_millis(200));
            continue;
        }
        if Instant::now() >= next_source_poll {
            let automatic_roots = index_io::fixed_roots();
            let mut seen = automatic_roots.clone();
            let admitted = store.registrations()?;
            let discovery = (automatic_roots.clone(), admitted.clone());
            if previous_discovery.as_ref() != Some(&discovery) {
                diagnostics.record(format_args!(
                    "discovery: fixed_roots={} registered_roots={}",
                    seen.len(),
                    admitted.len()
                ));
                previous_discovery = Some(discovery);
            }
            let mut missing = 0;
            for root in &admitted {
                if !root.current() {
                    missing += 1;
                    continue;
                }
                if !seen.contains(root) {
                    seen.push(root.clone());
                }
            }
            seen.retain(|root| {
                !rules
                    .iter()
                    .any(|r| r.overlaps(root) && index_io::within_path(&root.path, &r.path))
            });
            missing_registered = missing;
            let kept = scopes.len();
            // A scope surviving as an explicit registration after its
            // automatic classification changes must not retain the old
            // automatic exclusion policy forever. Retire that generation.
            scopes.retain(|s| {
                seen.contains(&s.root) && s.automatic == automatic_roots.contains(&s.root)
            });
            if scopes.len() != kept {
                shared.restart_feed(&mut feed);
            }
            for root in seen {
                if !scopes.iter().any(|s| s.root == root) {
                    let mut scope = Live::new(root, shared.policy.lease());
                    scope.automatic = automatic_roots.contains(&scope.root);
                    scopes.push(scope);
                }
            }
            for scope in &mut scopes {
                scope.registered = admitted.contains(&scope.root);
            }
            next_source_poll = Instant::now() + RETRY;
        }
        for live in &mut scopes {
            if live.complete && !live.ready() && blocked_free.is_none() {
                if let Err(error) = capacity() {
                    let free = index_io::local_cache_available(&cache)?;
                    diagnostics.record(format_args!("space reconcile blocked: {error:#}"));
                    log_space(
                        &mut diagnostics,
                        "reconcile",
                        "reserve failure",
                        Some(free),
                        store.space(),
                    );
                    blocked_free = Some(free);
                    next_space_check = Instant::now() + RETRY;
                    continue;
                }
                let query_text = shared.query.lock().expect("index query").clone();
                match reconcile_for_query(
                    &mut store,
                    live,
                    || {
                        weak.strong_count() > 1
                            && !matches!(shared.mode(), Control::Pause | Control::Disable)
                            && shared.exclusion.lock().expect("index exclusion").is_none()
                    },
                    Some(&query_text),
                ) {
                    Ok(relevant) => {
                        feed.progress.revisit |= relevant;
                        feed.continue_now = true;
                    }
                    Err(error) if space_failure(&error) => {
                        let free = index_io::local_cache_available(&cache)?;
                        log_space(
                            &mut diagnostics,
                            "reconcile",
                            "disk full",
                            Some(free),
                            store.space(),
                        );
                        diagnostics.record(format_args!("reconcile paused: {error:#}"));
                        blocked_free = Some(free);
                        next_space_check = Instant::now() + RETRY;
                        live.ready = None;
                        live.complete = false;
                        live.watcher = None;
                        shared.restart_feed(&mut feed);
                    }
                    Err(error) => {
                        diagnostics.record(format_args!("reconcile failed: {error:#}"));
                        live.ready = None;
                        live.complete = false;
                        live.watcher = None;
                        shared.restart_feed(&mut feed);
                    }
                }
            }
        }
        let ready = scopes
            .iter()
            .filter(|s| {
                s.identity_current()
                    && s.complete
                    && s.ready.as_ref().is_some_and(|(_, lease)| {
                        lease.healthy() && (blocked_free.is_none() || lease.current())
                    })
            })
            .count();
        let now = Instant::now();
        let next = scopes.iter().position(|s| s.needs_build(now));
        shared.update_if(|view| {
            let before = (view.status, view.action_note);
            view.roots_ready = ready;
            view.roots_total = scopes.len() + missing_registered;
            view.status = index_status(
                ready,
                scopes.len(),
                missing_registered,
                scopes.iter().any(|s| s.inaccessible != 0),
                next.is_some(),
                blocked_free.is_some(),
            );
            if blocked_free.is_some() {
                view.action_note = "Index paused until free disk space recovers or Ctrl+R retries";
            }
            before != (view.status, view.action_note)
        });
        feed.tick(&shared, &store, &scopes);
        // Retire stale generations even when no new build is due. Otherwise a
        // completed replacement keeps the previous full-volume copy until
        // the next scan. One bounded deletion per turn keeps input responsive.
        if blocked_free.is_none() && (next.is_some() || Instant::now() >= next_cleanup) {
            let free = index_io::local_cache_available(&cache)?;
            if free < FREE_RESERVE {
                log_space(
                    &mut diagnostics,
                    "cleanup",
                    "low space",
                    Some(free),
                    store.space(),
                );
                blocked_free = Some(free);
                next_space_check = Instant::now() + RETRY;
                continue;
            }
            let keep = scopes
                .iter()
                .filter_map(|s| s.ready.as_ref().map(|(stamp, _)| stamp))
                .collect::<Vec<_>>();
            match store.trim_one(&keep) {
                Ok(true) => {
                    next_cleanup = Instant::now();
                    std::thread::park_timeout(Duration::from_millis(2));
                    continue;
                }
                Ok(false) => next_cleanup = Instant::now() + RETRY,
                Err(error) if space_failure(&error) => {
                    let free = index_io::local_cache_available(&cache)?;
                    log_space(
                        &mut diagnostics,
                        "cleanup",
                        "disk full",
                        Some(free),
                        store.space(),
                    );
                    blocked_free = Some(free);
                    next_space_check = Instant::now() + RETRY;
                    continue;
                }
                Err(error) => return Err(error),
            }
            // Startup's discarded generations have no live reader. Compact the
            // empty disposable candidate database before building it again;
            // never VACUUM live candidates or the policy database.
            if next.is_some()
                && keep.is_empty()
                && let Err(error) = store.compact_empty_candidates()
            {
                diagnostics.record(format_args!(
                    "empty candidate compaction skipped: {error:#}"
                ));
            }
        }
        if let Some(i) = next.filter(|_| blocked_free.is_none()) {
            let free = index_io::local_cache_available(&cache)?;
            if free < FREE_RESERVE {
                log_space(
                    &mut diagnostics,
                    "preflight",
                    "low space",
                    Some(free),
                    store.space(),
                );
                blocked_free = Some(free);
                next_space_check = Instant::now() + RETRY;
                continue;
            }
            let space = match store.configure_space(free, FREE_RESERVE) {
                Ok(space) => space,
                Err(error) if space_failure(&error) => {
                    log_space(
                        &mut diagnostics,
                        "build",
                        "reserve/configuration failure",
                        Some(free),
                        store.space(),
                    );
                    diagnostics.record(format_args!("build space configuration failed: {error:#}"));
                    blocked_free = Some(free);
                    next_space_check = Instant::now() + RETRY;
                    drop(shared);
                    continue;
                }
                Err(error) => return Err(error),
            };
            log_space(
                &mut diagnostics,
                "build",
                "configured",
                Some(free),
                Ok(space),
            );
            let (before, after) = scopes.split_at_mut(i);
            let (live, after) = after.split_first_mut().expect("valid scope slot");
            live.retry_after = Instant::now() + RETRY;
            let mut excluded = vec![cache.clone()];
            excluded.extend(default_automatic_exclusions(
                &live.root,
                live.automatic,
                &default_dirs,
            ));
            excluded.extend(
                rules
                    .iter()
                    .filter(|r| r.overlaps(&live.root))
                    .map(|r| r.path.clone()),
            );
            let excluded = Exclusions::new(excluded, live.automatic);
            diagnostics.record(format_args!(
                "build started: scope={i} registered={}",
                live.registered
            ));
            let started = Instant::now();
            let mut scanned = 0_u64;
            let mut next_build_refresh = CHUNK as u64;
            let mut replacement = Live::new(live.root.clone(), live.policy.clone());
            replacement.registered = live.registered;
            replacement.automatic = live.automatic;
            replacement.watcher = match IndexWatch::start(&live.root, excluded.clone()) {
                Ok(watcher) => Some(watcher),
                Err(error) => {
                    diagnostics.record(format_args!("watcher start failed: {error:#}"));
                    None
                }
            };
            let allowed = || {
                weak.strong_count() > 1
                    && !matches!(shared.mode(), Control::Pause | Control::Disable)
                    && shared
                        .enrollment
                        .lock()
                        .expect("index enrollment")
                        .is_none()
            };
            let outcome = build(
                &mut store,
                &mut replacement,
                &excluded,
                allowed,
                capacity,
                |db, n, current| {
                    scanned += n as u64;
                    if scanned >= next_build_refresh {
                        next_build_refresh = next_build_refresh.saturating_mul(2);
                        if feed.progress.finished && !feed.progress.text.is_empty() {
                            feed.progress.revisit = true;
                        }
                    }
                    shared.snapshot.lock().expect("index snapshot").scanned += n as u64;
                    feed.tick(
                        &shared,
                        db,
                        before
                            .iter()
                            .chain(std::iter::once(if live.ready() { &*live } else { current }))
                            .chain(after.iter()),
                    );
                },
            );
            if outcome.is_ok() {
                *live = replacement;
            }
            match &outcome {
                Ok(()) => diagnostics.record(format_args!(
                    "build completed: scope={i} elapsed_ms={} scanned={scanned} inaccessible={}",
                    started.elapsed().as_millis(),
                    live.inaccessible
                )),
                Err(error) => diagnostics.record(format_args!(
                    "build failed: scope={i} elapsed_ms={} scanned={scanned} error={error:#}",
                    started.elapsed().as_millis()
                )),
            }
            shared.restart_feed(&mut feed);
            next_cleanup = Instant::now();
            live.retry_after = Instant::now()
                + if outcome.is_ok() {
                    RETRY
                } else {
                    Duration::from_secs(75)
                };
            if let Err(error) = outcome
                && space_failure(&error)
            {
                let free = index_io::local_cache_available(&cache)?;
                log_space(
                    &mut diagnostics,
                    "failure",
                    "disk full or reserve",
                    Some(free),
                    store.space(),
                );
                blocked_free = Some(free);
                live.retry_after = Instant::now();
                next_space_check = Instant::now() + RETRY;
            }
        }
        drop(shared);
        if feed.continue_now {
            // A productive query is already bounded by its time/page slice.
            // Let other threads run without inserting another fixed idle gap.
            std::thread::yield_now();
        } else {
            std::thread::park_timeout(Duration::from_millis(100));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    /// Opt-in benchmark on an immutable, locally captured database. The
    /// live candidate metadata checks are real; the watcher is isolated so
    /// unrelated host activity cannot change the input between versions.
    #[cfg(all(windows, target_env = "msvc"))]
    #[test]
    #[ignore = "requires an explicitly supplied read-only filename index snapshot"]
    fn benchmark_immutable_native_index() -> Result<()> {
        let path = PathBuf::from(
            std::env::var_os("FYLER_INDEX_BENCH_SNAPSHOT").context("snapshot required")?,
        );
        let (store, stamp, count) = Store::benchmark_snapshot(&path)?;
        let root = IndexRoot {
            path: stamp.scope.path.clone(),
            identity: stamp.scope.id.clone(),
            volume: None,
        };
        ensure!(root.current(), "snapshot root not current");
        let watch_dir = tempfile::tempdir()?;
        let watcher = IndexWatch::start(&generated_root(watch_dir.path()), Exclusions::default())?;
        let handle = Handle::new();
        let mut live = Live::new(root, handle.shared.policy.lease());
        live.ready = Some((stamp, watcher.lease()));
        live.watcher = Some(watcher);
        live.complete = true;
        handle.shared.update(|v| v.status = Status::Available);
        let mut feed = QueryFeed::new();
        for round in 0..4 {
            handle.query("");
            feed.tick(&handle.shared, &store, [&live]);
            let started = Instant::now();
            handle.query("wezterm");
            let shared = handle.shared.clone();
            let monitor = std::thread::spawn(move || {
                let mut first = None;
                let mut last = Vec::new();
                let mut updates = 0;
                loop {
                    let snap = shared.snapshot.lock().unwrap().clone();
                    if snap.query == "wezterm"
                        && snap.request == shared.requests.load(Ordering::Acquire)
                    {
                        let rows = snap
                            .results
                            .iter()
                            .filter(|h| h.fresh())
                            .map(|h| h.relative.clone())
                            .collect::<Vec<_>>();
                        if !rows.is_empty() {
                            first.get_or_insert(started.elapsed().as_micros());
                        }
                        if rows != last {
                            updates += 1;
                            last = rows;
                        }
                        if !snap.searching {
                            return (
                                first,
                                started.elapsed().as_micros(),
                                updates,
                                last.len(),
                                snap.query_note,
                            );
                        }
                    }
                    if started.elapsed() > Duration::from_secs(30) {
                        panic!("benchmark exceeded 30s");
                    }
                    std::thread::sleep(Duration::from_millis(1));
                }
            });
            loop {
                feed.tick(&handle.shared, &store, [&live]);
                if (feed.progress.finished && !feed.progress.revisit)
                    || started.elapsed() > Duration::from_secs(30)
                {
                    break;
                }
                if !feed.continue_now {
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
            let (first, stable, updates, hits, note) = monitor.join().expect("benchmark monitor");
            eprintln!(
                "INDEXBENCH rows={count} round={round} first_us={first:?} stable_us={stable} updates={updates} visible={hits} note={note:?}"
            );
        }
        Ok(())
    }

    fn generated_root(path: &std::path::Path) -> IndexRoot {
        IndexRoot {
            path: path.to_owned(),
            identity: fyler_fsops::catalog::current_root_identity(path).unwrap(),
            volume: None,
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn help_shortcut_leaves_glob_and_regex_question_marks_alone() {
        assert!(!query_uses_question_mark(""));
        assert!(!query_uses_question_mark("quarterly report"));
        assert!(query_uses_question_mark("re:"));
        assert!(query_uses_question_mark("scope:pc glob:*.txt"));
        assert!(query_uses_question_mark(
            r#"in:"C:\Files and folders" path:re:x"#
        ));
    }

    #[cfg(windows)]
    #[test]
    fn writes_during_build_preserve_the_index_and_reconcile_new_names() -> Result<()> {
        let files = tempfile::tempdir()?;
        let cache = tempfile::tempdir()?;
        let root = generated_root(files.path());
        let path = root.path.join("busy.txt");
        std::fs::write(&path, "x")?;
        for i in 0..400 {
            std::fs::write(root.path.join(format!("seed-{i:03}.txt")), "seed")?;
        }
        let policy = Policy::default();
        let mut live = Live::new(root.clone(), policy.lease());
        let watcher = IndexWatch::start(&root, Exclusions::default())?;
        let before = watcher.lease();
        live.watcher = Some(watcher);
        let mut store = Store::open(cache.path())?;
        let mut wrote = false;

        build(
            &mut store,
            &mut live,
            &Exclusions::default(),
            || true,
            || {
                if !wrote {
                    std::fs::write(&path, "updated during enumeration")?;
                    std::fs::write(root.path.join("new.txt"), "new")?;
                    for i in 0..400 {
                        std::fs::write(root.path.join(format!("churn-{i:03}.txt")), "new")?;
                    }
                    wrote = true;
                    let deadline = Instant::now() + Duration::from_secs(3);
                    while before.current() {
                        ensure!(Instant::now() < deadline, "No filesystem notification");
                        std::thread::sleep(Duration::from_millis(5));
                    }
                }
                Ok(())
            },
            |_, _, _| {},
        )?;
        assert!(live.ready());
        let stamp = &live.ready.as_ref().unwrap().0;
        assert!(store.leaf(stamp, "new.txt")?.is_some());
        assert!(store.leaf(stamp, "churn-399.txt")?.is_some());
        let mut results = SearchProgress::default();
        search_step(
            &store,
            &[live],
            "size:>1B exact:busy.txt",
            &mut results,
            || true,
        )?;
        assert_eq!(results.hits.len(), 1);
        assert_eq!(results.hits[0].relative, "busy.txt");
        Ok(())
    }

    #[test]
    fn committed_build_batches_are_searchable_before_sealing() -> Result<()> {
        let files = tempfile::tempdir()?;
        let cache = tempfile::tempdir()?;
        let root = generated_root(files.path());
        for i in 0..400 {
            std::fs::write(root.path.join(format!("partial-{i:04}.txt")), "partial")?;
        }
        let mut live = Live::new(root.clone(), Policy::default().lease());
        live.watcher = Some(IndexWatch::start(&root, Exclusions::default())?);
        let mut store = Store::open(cache.path())?;
        let mut found = false;
        build(
            &mut store,
            &mut live,
            &Exclusions::default(),
            || true,
            || Ok(()),
            |db, _, provisional| {
                if found {
                    return;
                }
                let stamp = &provisional.ready.as_ref().unwrap().0;
                let page = db.page(stamp, "", None).expect("building page");
                let leaf = page.first().expect("committed build rows");
                let mut progress = SearchProgress::default();
                let incomplete = search_step(
                    db,
                    [provisional],
                    &format!("exact:{}", leaf.relative),
                    &mut progress,
                    || true,
                )
                .expect("partial search");
                assert!(incomplete);
                assert_eq!(progress.hits.len(), 1);
                found = true;
            },
        )?;
        assert!(found);
        assert!(live.ready());
        Ok(())
    }

    #[test]
    fn a_second_change_during_reconciliation_is_not_lost() -> Result<()> {
        let files = tempfile::tempdir()?;
        let cache = tempfile::tempdir()?;
        let root = generated_root(files.path());
        let mut live = Live::new(root.clone(), Policy::default().lease());
        live.watcher = Some(IndexWatch::start(&root, Exclusions::default())?);
        let mut store = Store::open(cache.path())?;
        build(
            &mut store,
            &mut live,
            &Exclusions::default(),
            || true,
            || Ok(()),
            |_, _, _| {},
        )?;
        let (stamp, lease) = live.ready.clone().unwrap();
        std::fs::write(root.path.join("first.txt"), "first")?;
        let wait = |lease: &IndexLease| {
            let deadline = Instant::now() + Duration::from_secs(3);
            while lease.current() {
                assert!(
                    Instant::now() < deadline,
                    "watcher did not deliver a change"
                );
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        wait(&lease);
        let next = live.watcher.as_ref().unwrap().lease();
        let wrote = std::cell::Cell::new(false);
        let (applied, changed) = apply_changes(
            &mut store,
            &mut live,
            None,
            || {
                if !wrote.replace(true) {
                    std::fs::write(root.path.join("second.txt"), "second").unwrap();
                    wait(&next);
                }
                true
            },
            None,
        )?;
        assert!(changed && !applied.current());
        live.ready = Some((stamp.clone(), applied));
        assert!(reconcile(&mut store, &mut live, || true)?);
        assert!(store.leaf(&stamp, "first.txt")?.is_some());
        assert!(store.leaf(&stamp, "second.txt")?.is_some());
        Ok(())
    }
    #[test]
    fn unrelated_watcher_updates_do_not_withhold_path_query_results() -> Result<()> {
        let files = tempfile::tempdir()?;
        let cache = tempfile::tempdir()?;
        let root = generated_root(files.path());
        let query = ".config/nvim";
        let target = root.path.join(query);
        std::fs::create_dir_all(&target)?;
        let mut live = Live::new(root.clone(), Policy::default().lease());
        live.watcher = Some(IndexWatch::start(&root, Exclusions::default())?);
        let mut store = Store::open(cache.path())?;
        build(
            &mut store,
            &mut live,
            &Exclusions::default(),
            || true,
            || Ok(()),
            |_, _, _| {},
        )?;
        let handle = Handle::new();
        let mut feed = QueryFeed::new();
        handle.query(query);
        feed.tick(&handle.shared, &store, [&live]);
        assert!(!handle.snapshot().searching);
        assert_eq!(handle.snapshot().results[0].relative, query);

        let (_, old_lease) = live.ready.clone().unwrap();
        std::fs::write(root.path.join("unrelated.txt"), "")?;
        let deadline = Instant::now() + Duration::from_secs(3);
        while old_lease.current() {
            ensure!(Instant::now() < deadline, "watcher missed unrelated update");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(!reconcile_for_query(
            &mut store,
            &mut live,
            || true,
            Some(query),
        )?);
        feed.continue_now = true;
        feed.tick(&handle.shared, &store, [&live]);
        assert!(!handle.snapshot().searching);
        assert_eq!(handle.snapshot().results[0].relative, query);

        let (_, old_lease) = live.ready.clone().unwrap();
        std::fs::remove_dir(&target)?;
        let deadline = Instant::now() + Duration::from_secs(3);
        while old_lease.current() {
            ensure!(
                Instant::now() < deadline,
                "watcher missed relevant deletion"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        let relevant = reconcile_for_query(&mut store, &mut live, || true, Some(query))?;
        assert!(relevant);
        feed.progress.revisit |= relevant;
        feed.continue_now = true;
        feed.tick(&handle.shared, &store, [&live]);
        assert!(!handle.snapshot().searching);
        assert!(handle.snapshot().results.is_empty());
        Ok(())
    }

    #[test]
    fn watched_file_changes_advance_a_persistent_store_without_replaying_uncertain_events()
    -> Result<()> {
        let files = tempfile::tempdir()?;
        let cache = tempfile::tempdir()?;
        let root = generated_root(files.path());
        let policy = Policy::default();
        let mut live = Live::new(root.clone(), policy.lease());
        std::fs::write(root.path.join("old.txt"), "old")?;
        std::fs::write(root.path.join("delete.txt"), "delete")?;
        std::fs::create_dir_all(root.path.join("nested/deep"))?;
        std::fs::write(root.path.join("nested/deep/remove.txt"), "gone")?;
        std::fs::write(root.path.join("nested/deep/keep.txt"), "kept")?;
        live.watcher = Some(IndexWatch::start(&root, Exclusions::default())?);
        let mut store = Store::open(cache.path())?;
        build(
            &mut store,
            &mut live,
            &Exclusions::default(),
            || true,
            || Ok(()),
            |_, _, _| {},
        )?;
        let stamp = live.ready.as_ref().unwrap().0.clone();
        let mut old = SearchProgress::default();
        search_step(
            &store,
            std::slice::from_ref(&live),
            "exact:old.txt",
            &mut old,
            || true,
        )?;
        let held = old.hits[0].clone();
        std::fs::rename(root.path.join("old.txt"), root.path.join("renamed.txt"))?;
        std::fs::write(root.path.join("new.txt"), "new")?;
        std::fs::remove_file(root.path.join("delete.txt"))?;
        std::fs::rename(root.path.join("nested"), root.path.join("moved"))?;
        std::fs::remove_file(root.path.join("moved/deep/remove.txt"))?;
        for _ in 0..100 {
            reconcile(&mut store, &mut live, || true)?;
            if live.ready()
                && store.leaf(&stamp, "renamed.txt")?.is_some()
                && store.leaf(&stamp, "moved/deep/keep.txt")?.is_some()
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(!held.fresh());
        assert!(live.ready());
        assert_eq!(
            live.ready.as_ref().unwrap().0.generation(),
            stamp.generation()
        );
        assert!(store.leaf(&stamp, "delete.txt")?.is_none());
        assert!(store.leaf(&stamp, "old.txt")?.is_none());
        std::fs::write(root.path.join("old.txt"), "replacement")?;
        assert!(held.verify().is_err());
        assert!(store.leaf(&stamp, "new.txt")?.is_some());
        assert!(store.leaf(&stamp, "nested/deep/keep.txt")?.is_none());

        assert!(store.leaf(&stamp, "moved/deep/remove.txt")?.is_none());
        assert!(store.leaf(&stamp, "moved/deep/keep.txt")?.is_some());
        std::fs::create_dir(root.path.join("not-a-leaf"))?;
        for _ in 0..100 {
            reconcile(&mut store, &mut live, || true)?;
            if live.ready() && store.leaf(&stamp, "not-a-leaf")?.is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(live.ready());
        assert!(store.leaf(&stamp, "not-a-leaf")?.is_some());
        Ok(())
    }

    #[test]
    fn sleep_or_media_revision_discards_an_existing_generation() -> Result<()> {
        let files = tempfile::tempdir()?;
        let cache = tempfile::tempdir()?;
        let root = generated_root(files.path());
        std::fs::write(root.path.join("fixture.txt"), "before")?;
        let policy = Policy::default();
        let mut live = Live::new(root.clone(), policy.lease());
        // A generated old epoch rather than touching global state used by other tests.
        let mut hit = {
            live.watcher = Some(IndexWatch::start(&root, Exclusions::default())?);
            let mut store = Store::open(cache.path())?;
            build(
                &mut store,
                &mut live,
                &Exclusions::default(),
                || true,
                || Ok(()),
                |_, _, _| {},
            )?;
            let mut result = SearchProgress::default();
            search_step(&store, [&live], "exact:fixture.txt", &mut result, || true)?;
            result.hits.remove(0)
        };
        let former = live.ready.as_ref().unwrap().0.clone();
        hit.revision = hit.revision.wrapping_sub(1);
        live.revision = hit.revision;
        assert!(!hit.fresh());
        assert!(!live.ready());
        let mut reopened = Store::open(cache.path())?;
        assert!(reopened.page(&former, "", None).is_err());
        assert!(reconcile(&mut reopened, &mut live, || true).is_err());
        assert!(
            build(
                &mut reopened,
                &mut live,
                &Exclusions::default(),
                || true,
                || Ok(()),
                |_, _, _| {}
            )
            .is_err()
        );
        drop(live);
        std::fs::rename(root.path.join("fixture.txt"), root.path.join("offline.txt"))?;
        let mut rebuilt = Live::new(root.clone(), policy.lease());
        rebuilt.watcher = Some(IndexWatch::start(&root, Exclusions::default())?);
        build(
            &mut reopened,
            &mut rebuilt,
            &Exclusions::default(),
            || true,
            || Ok(()),
            |_, _, _| {},
        )?;
        let mut returned = SearchProgress::default();
        search_step(
            &reopened,
            [&rebuilt],
            "exact:fixture.txt",
            &mut returned,
            || true,
        )?;
        assert!(returned.hits.is_empty());
        let mut returned = SearchProgress::default();
        search_step(
            &reopened,
            [&rebuilt],
            "exact:offline.txt",
            &mut returned,
            || true,
        )?;
        assert_eq!(returned.hits.len(), 1);
        Ok(())
    }

    #[test]
    fn verified_next_page_and_metadata_criteria_never_mix_or_repeat_hits() -> Result<()> {
        let files = tempfile::tempdir()?;
        let cache = tempfile::tempdir()?;
        let root = generated_root(files.path());
        let policy = Policy::default();
        let mut live = Live::new(root.clone(), policy.lease());
        live.registered = true;
        for i in 0..(MAX_RESULTS + 7) {
            std::fs::write(
                root.path.join(format!("報告-{i:04}.pdf")),
                "bounded generated data",
            )?;
        }
        std::fs::write(root.path.join("報告-tiny.pdf"), "x")?;
        std::fs::write(root.path.join("報告-large.txt"), "bounded generated data")?;
        live.watcher = Some(IndexWatch::start(&root, Exclusions::default())?);
        let mut store = Store::open(cache.path())?;
        build(
            &mut store,
            &mut live,
            &Exclusions::default(),
            || true,
            || Ok(()),
            |_, _, _| {},
        )?;
        let handle = Handle::new();
        let mut feed = QueryFeed::new();
        let query = "scope:registered ext:pdf size:>1B contains:報告";
        handle.query(query);
        feed.tick(&handle.shared, &store, [&live]);
        let first = handle.snapshot();
        assert!(first.more);
        assert_eq!(first.results.len(), MAX_RESULTS);
        assert!(handle.next_page());
        assert!(!handle.next_page());
        assert!(handle.snapshot().results.is_empty());
        feed.tick(&handle.shared, &store, [&live]);
        let last = handle.snapshot();
        assert_eq!(last.page, 1);
        assert!(!last.more);
        assert_eq!(last.results.len(), 7);
        assert!(
            last.results
                .iter()
                .all(|hit| first.results.iter().all(|other| hit.path() != other.path()))
        );
        handle.query("scope:registered not-found");
        feed.tick(&handle.shared, &store, [&live]);
        assert!(handle.snapshot().results.is_empty());
        assert_eq!(handle.snapshot().page, 0);
        Ok(())
    }

    #[test]
    fn exclusion_withdraws_held_results_rebuilds_and_is_reversible() -> Result<()> {
        let home = tempfile::tempdir()?;
        let cache = tempfile::tempdir()?;
        let outside = tempfile::tempdir()?;
        let root = generated_root(home.path());
        let excluded = home.path().join("quiet");
        let neighbor = home.path().join("quiet-neighbor");
        std::fs::create_dir(&excluded)?;
        std::fs::create_dir(&neighbor)?;
        std::fs::write(excluded.join("same.txt"), "generated private fixture")?;
        std::fs::write(neighbor.join("same.txt"), "generated visible fixture")?;
        assert!(Rule::admit(outside.path().to_owned(), std::slice::from_ref(&root)).is_err());
        let rule = Rule::admit(excluded.clone(), std::slice::from_ref(&root))?;
        assert!(rule.overlaps(&generated_root(&excluded)));
        assert!(!rule.overlaps(&generated_root(&neighbor)));
        let policy = Policy::default();
        let first = policy.lease();
        let mut live = Live::new(root.clone(), first);
        live.watcher = Some(IndexWatch::start(&root, Exclusions::default())?);
        let mut db = Store::open(cache.path())?;
        build(
            &mut db,
            &mut live,
            &Exclusions::default(),
            || true,
            || Ok(()),
            |_, _, _| {},
        )?;
        let mut state = SearchProgress::default();
        search_step(
            &db,
            std::slice::from_ref(&live),
            "exact:same.txt",
            &mut state,
            || true,
        )?;
        assert_eq!(state.hits.len(), 2);
        let held = state
            .hits
            .iter()
            .find(|h| h.path().starts_with(&excluded))
            .unwrap()
            .clone();
        let reveal = held.reveal()?;
        assert!(reveal.permit.current());
        assert!(held.fresh());
        assert!(held.is_same_mark(&held));
        let mut replaced = held.clone();
        replaced.id.file ^= 1;
        assert!(!held.is_same_mark(&replaced));
        let source = held.begin_preview()?;
        let doc = fyler_fsops::preview::read_indexed(&source, 1, 0)?;
        assert_eq!(doc.data, b"generated private fixture");
        policy.invalidate();
        assert!(!reveal.permit.current());
        assert!(held.finish_preview().is_err());
        assert!(!held.fresh());
        assert!(held.verify().is_err());
        search_step(
            &db,
            std::slice::from_ref(&live),
            "exact:same.txt",
            &mut state,
            || true,
        )?;
        assert!(state.hits.is_empty());

        db.exclude(&rule)?;
        drop(db);
        let mut db = Store::open(cache.path())?;
        assert_eq!(db.exclusions()?.as_slice(), std::slice::from_ref(&rule));
        let mut modified = Live::new(root.clone(), policy.lease());
        modified.watcher = Some(IndexWatch::start(
            &root,
            Exclusions::new(vec![excluded.clone()], false),
        )?);
        build(
            &mut db,
            &mut modified,
            &Exclusions::new(vec![excluded.clone()], false),
            || true,
            || Ok(()),
            |_, _, _| {},
        )?;
        search_step(
            &db,
            std::slice::from_ref(&modified),
            "exact:same.txt",
            &mut state,
            || true,
        )?;
        assert_eq!(
            state.hits.iter().map(Hit::path).collect::<Vec<_>>(),
            [neighbor.join("same.txt")]
        );
        assert!(db.include(&excluded)?);
        policy.invalidate();
        assert!(db.exclusions()?.is_empty());
        let mut restored = Live::new(root.clone(), policy.lease());
        restored.watcher = Some(IndexWatch::start(&root, Exclusions::default())?);
        build(
            &mut db,
            &mut restored,
            &Exclusions::default(),
            || true,
            || Ok(()),
            |_, _, _| {},
        )?;
        search_step(
            &db,
            std::slice::from_ref(&restored),
            "exact:same.txt",
            &mut state,
            || true,
        )?;
        assert_eq!(state.hits.len(), 2);
        assert!(excluded.join("same.txt").is_file());
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn completed_prefix_cache_refines_without_sqlite_and_invalidates_on_events() -> Result<()> {
        let files = tempfile::tempdir()?;
        let cache = tempfile::tempdir()?;
        let root = generated_root(files.path());
        for name in ["main.txt", "many.txt", "unrelated.txt"] {
            std::fs::write(root.path.join(name), "")?;
        }
        let mut live = Live::new(root.clone(), Policy::default().lease());
        live.watcher = Some(IndexWatch::start(&root, Exclusions::default())?);
        let mut store = Store::open(cache.path())?;
        build(
            &mut store,
            &mut live,
            &Exclusions::default(),
            || true,
            || Ok(()),
            |_, _, _| {},
        )?;
        let mut progress = SearchProgress::default();
        search_step(&store, [&live], "ma", &mut progress, || true)?;
        assert!(progress.finished);
        assert_eq!(progress.ready_cache.as_ref().unwrap().count, 2);
        assert_eq!(progress.cache_pages, 0);
        search_step(&store, [&live], "main", &mut progress, || true)?;
        assert!(progress.cache_pages > 0);
        assert_eq!(progress.hits[0].relative, "main.txt");
        let cached = progress.cache_pages;
        std::fs::write(root.path.join("main-new.txt"), "")?;
        for _ in 0..200 {
            if !live.ready() {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(!live.ready());
        assert!(reconcile(&mut store, &mut live, || true)?);
        progress.revisit = true;
        search_step(&store, [&live], "mainnew", &mut progress, || true)?;
        assert_eq!(progress.cache_pages, cached);
        assert_eq!(progress.hits[0].relative, "main-new.txt");
        // Backspace and the first slash also change the candidate universe.
        search_step(&store, [&live], "main", &mut progress, || true)?;
        assert_eq!(progress.cache_pages, cached);
        search_step(&store, [&live], "main/", &mut progress, || true)?;
        assert_eq!(progress.cache_pages, cached);
        Ok(())
    }

    #[test]
    fn latest_query_is_atomic_and_contiguous_names_win() -> Result<()> {
        let files = tempfile::tempdir()?;
        let cache = tempfile::tempdir()?;
        let root = generated_root(files.path());
        std::fs::create_dir(root.path.join("src"))?;
        for name in [
            "a-w-e-z-t-e-r-m.txt",
            "wezterm.exe",
            "wezterm.txt",
            "wézterm.txt",
            "other.txt",
            "wezt.txt",
            "fyle.txt",
            "fyler.txt",
            "we.txt",
            "w-e.txt",
            "w.e.txt",
            "src/Main.rs",
            "main.rs",
            "Σigma.txt",
            "src/ςigma.txt",
        ] {
            std::fs::write(root.path.join(name), "")?;
        }
        let handle = Handle::new();
        let mut live = Live::new(root.clone(), handle.shared.policy.lease());
        live.watcher = Some(IndexWatch::start(&root, Exclusions::default())?);
        let mut store = Store::open(cache.path())?;
        build(
            &mut store,
            &mut live,
            &Exclusions::default(),
            || true,
            || Ok(()),
            |_, _, _| {},
        )?;
        handle.shared.update(|v| v.status = Status::Available);
        let mut feed = QueryFeed::new();
        let settle = |feed: &mut QueryFeed, text: &str| {
            for _ in 0..40 {
                feed.tick(&handle.shared, &store, [&live]);
                let snap = handle.snapshot();
                if handle.current_snapshot(&snap) && snap.query == text && !snap.searching {
                    return snap;
                }
                assert!(!handle.current_snapshot(&snap) || snap.query == text);
            }
            panic!("latest query did not settle");
        };
        // Rapid typing must not authorize a result from an earlier request.
        for q in ["w", "we", "wez", "wezt", "wezte", "wezter", "wezterm"] {
            handle.query(q);
        }
        let result = settle(&mut feed, "wezterm");
        assert!(result.results[0].relative.starts_with("wezterm"));
        assert!(
            result.results.iter().any(|h| h.relative == "wézterm.txt"),
            "SQL prefilter must not lose Unicode normalization"
        );
        handle.query("fyle");
        let fyle = settle(&mut feed, "fyle");
        assert!(
            fyle.results.iter().any(|hit| hit.relative == "fyle.txt")
                && fyle.results.iter().any(|hit| hit.relative == "fyler.txt")
        );
        handle.query("fyler");
        let fyler = settle(&mut feed, "fyler");
        assert!(fyler.results.iter().any(|hit| hit.relative == "fyler.txt"));
        feed.tick(&handle.shared, &store, [&live]);
        let fyler = handle.snapshot();
        assert!(handle.current_snapshot(&fyler) && !fyler.searching);
        assert!(
            fyler
                .results
                .iter()
                .any(|hit| hit.relative == "fyler.txt" && hit.visible())
        );
        handle.query("we");
        let we = settle(&mut feed, "we");
        assert!(we.results.iter().any(|hit| hit.relative == "we.txt"));
        for (query, expected) in [("w-e", "w-e.txt"), ("w.e", "w.e.txt")] {
            handle.query(query);
            let result = settle(&mut feed, query);
            assert!(result.results.iter().any(|hit| hit.relative == expected));
        }
        for (query, expected) in [
            ("src/Main.rs", "src/Main.rs"),
            ("src/main.rs", "src/Main.rs"),
            (".rs", "src/Main.rs"),
        ] {
            handle.query(query);
            let result = settle(&mut feed, query);
            assert!(
                result.results.iter().any(|hit| hit.relative == expected),
                "{query}"
            );
        }
        handle.query("src/MAIN.rs$");
        assert!(settle(&mut feed, "src/MAIN.rs$").results.is_empty());
        for query in ["exact:Main.rs", "contains:Main"] {
            handle.query(query);
            let result = settle(&mut feed, query);
            assert!(
                result
                    .results
                    .iter()
                    .any(|hit| hit.relative.ends_with("Main.rs"))
            );
            assert!(
                result
                    .results
                    .iter()
                    .all(|hit| !hit.relative.ends_with("main.rs"))
            );
        }
        handle.query("Σigma");
        let greek = settle(&mut feed, "Σigma");
        assert!(
            greek.results.iter().any(|hit| hit.relative == "Σigma.txt")
                && greek
                    .results
                    .iter()
                    .all(|hit| hit.relative != "src/ςigma.txt")
        );
        let query = Query::parse("wezterm")?;
        assert!(
            result
                .results
                .iter()
                .all(|h| h.fresh() && Ranker::new().rank(&query, &h.root, &h.relative).is_some())
        );
        let unfiltered = |text: &str| -> Result<Vec<String>> {
            let parsed = Query::parse(text)?;
            let mut ranker = Ranker::new();
            let stamp = &live.ready.as_ref().unwrap().0;
            let mut all = store
                .page(stamp, "", None)?
                .into_iter()
                .filter_map(|leaf| {
                    ranker
                        .rank(&parsed, &root, &leaf.relative)
                        .map(|rank| (rank, leaf.relative))
                })
                .collect::<Vec<_>>();
            all.sort_unstable_by(|a, b| a.0.cmp(&b.0));
            Ok(all.into_iter().map(|(_, relative)| relative).collect())
        };
        let names = |snapshot: &Snapshot| {
            snapshot
                .results
                .iter()
                .map(|hit| hit.relative.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(names(&result), unfiltered("wezterm")?);
        assert!(
            result
                .results
                .iter()
                .any(|hit| hit.relative == "a-w-e-z-t-e-r-m.txt"),
            "gapped fuzzy matches remain available"
        );
        let saved = result.clone();
        let rooted = format!("{}/wezterm", root.path.to_string_lossy().replace('\\', "/"));
        handle.query(&rooted);
        let rooted_results = settle(&mut feed, &rooted);
        assert!(!rooted_results.results.is_empty());
        assert_eq!(names(&rooted_results), unfiltered(&rooted)?);
        for q in ["wezter", "wezte", "wezt"] {
            handle.query(q);
        }
        assert!(!handle.current_snapshot(&saved));
        let result = settle(&mut feed, "wezt");
        assert!(result.results.iter().any(|h| h.relative == "wezt.txt"));
        handle.query("wezterm");
        assert!(
            !handle.current_snapshot(&saved),
            "A→B→A never revives old permits"
        );
        let result = settle(&mut feed, "wezterm");
        assert!(result.results.iter().all(|h| h.relative != "wezt.txt"));
        handle.query("");
        assert!(
            handle.snapshot().results.is_empty(),
            "clear synchronously removes rows"
        );
        let result = settle(&mut feed, "");
        assert!(result.results.is_empty() && result.query_note.is_empty());
        let _ = settle(&mut feed, "");
        assert!(handle.snapshot().results.is_empty());
        Ok(())
    }

    #[test]
    fn unrelated_watcher_delta_renews_without_reranking_and_matching_delta_updates() -> Result<()> {
        let files = tempfile::tempdir()?;
        let cache = tempfile::tempdir()?;
        let root = generated_root(files.path());
        std::fs::write(root.path.join("wezterm-old.txt"), "")?;
        let handle = Handle::new();
        let mut live = Live::new(root.clone(), handle.shared.policy.lease());
        live.watcher = Some(IndexWatch::start(&root, Exclusions::default())?);
        let mut store = Store::open(cache.path())?;
        build(
            &mut store,
            &mut live,
            &Exclusions::default(),
            || true,
            || Ok(()),
            |_, _, _| {},
        )?;
        handle.shared.update(|v| v.status = Status::Available);
        let mut feed = QueryFeed::new();
        handle.query("wezterm");
        let settle = |feed: &mut QueryFeed, store: &Store, live: &Live| {
            for _ in 0..40 {
                feed.tick(&handle.shared, store, [live]);
                let s = handle.snapshot();
                if handle.current_snapshot(&s) && !s.searching && s.results.iter().all(Hit::fresh) {
                    return s;
                }
            }
            panic!("watch query did not settle");
        };
        let first = settle(&mut feed, &store, &live);
        assert_eq!(first.results.len(), 1);
        let shown = first.results[0].clone();
        let request = handle.request_reveal("wezterm", &shown);
        assert!(handle.resolve_reveal(&request).is_ok());
        let wait = |live: &Live| {
            for _ in 0..200 {
                if !live.ready() {
                    return;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            panic!("watch notification missing");
        };
        for i in 0..3 {
            std::fs::write(root.path.join(format!("unrelated-{i}.txt")), "")?;
            wait(&live);
            feed.tick(&handle.shared, &store, [&live]);
            // Pending change is not an empty final replacement; stale permits
            // are still rejected until the original checks succeed.
            let pending = handle.snapshot();
            assert_eq!(pending.results.len(), 1);
            assert!(pending.results[0].visible());
            assert!(!pending.results[0].fresh());
            assert!(!shown.fresh());
            assert!(matches!(
                handle.resolve_reveal(&request),
                Err(RevealError::Pending)
            ));
            let relevant = reconcile_for_query(&mut store, &mut live, || true, Some("wezterm"))?;
            assert!(!relevant);
            feed.progress.revisit |= relevant;
            feed.continue_now = true;
            let after = settle(&mut feed, &store, &live);
            assert!(after.results[0].fresh());
            assert_eq!(after.results[0].relative, first.results[0].relative);
            let Ok(current) = handle.resolve_reveal(&request) else {
                panic!("the original Enter must resolve after reconciliation");
            };
            assert!(current.is_same_mark(&after.results[0]));
            let renewed = handle.request_reveal("wezterm", &pending.results[0]);
            assert!(handle.resolve_reveal(&renewed).is_ok());
            assert!(after.query_note.is_empty());
            assert!(
                !feed.progress.advanced,
                "unrelated events cannot launch a new full scan"
            );
        }
        std::fs::write(root.path.join("wezterm.exe"), "")?;
        wait(&live);
        assert!(reconcile_for_query(
            &mut store,
            &mut live,
            || true,
            Some("wezterm")
        )?);
        feed.progress.revisit = true;
        let new = settle(&mut feed, &store, &live);
        let deleted = new
            .results
            .iter()
            .find(|h| h.relative == "wezterm.exe")
            .unwrap();
        let deleted_request = handle.request_reveal("wezterm", deleted);
        std::fs::remove_file(root.path.join("wezterm.exe"))?;
        wait(&live);
        assert!(matches!(
            handle.resolve_reveal(&deleted_request),
            Err(RevealError::Pending)
        ));
        assert!(reconcile_for_query(
            &mut store,
            &mut live,
            || true,
            Some("wezterm")
        )?);
        feed.progress.revisit = true;
        let after = settle(&mut feed, &store, &live);
        assert!(after.results.iter().all(|h| h.relative != "wezterm.exe"));
        assert!(matches!(
            handle.resolve_reveal(&deleted_request),
            Err(RevealError::Unavailable)
        ));
        handle.query("wezt");
        handle.query("wezterm");
        assert!(matches!(
            handle.resolve_reveal(&request),
            Err(RevealError::Unavailable)
        ));
        Ok(())
    }

    #[test]
    fn snapshot_notifications_coalesce_and_idle_checks_stay_silent() -> Result<()> {
        let handle = Handle::new();
        let mut changes = handle.subscribe();
        assert!(!changes.has_changed()?);
        handle.shared.update_if(|_| false);
        assert!(!changes.has_changed()?);
        handle.query("m");
        handle.query("ma");
        handle.query("main");
        assert!(changes.has_changed()?);
        changes.borrow_and_update();
        assert!(!changes.has_changed()?);
        // An idle completed query has no reason to repaint.
        let cache = tempfile::tempdir()?;
        let store = Store::open(cache.path())?;
        let mut feed = QueryFeed::new();
        handle.query("");
        feed.tick(&handle.shared, &store, []);
        changes.borrow_and_update();
        feed.tick(&handle.shared, &store, []);
        assert!(!changes.has_changed()?);
        Ok(())
    }

    #[test]
    fn cold_query_and_refinement_rank_the_complete_verified_page() -> Result<()> {
        let files = tempfile::tempdir()?;
        let cache = tempfile::tempdir()?;
        let root = generated_root(files.path());
        for n in 0..(MAX_RESULTS + 10) {
            std::fs::write(root.path.join(format!("a-{n:04}-m-a-i-n.txt")), "")?;
        }
        std::fs::create_dir(root.path.join("zzz"))?;
        std::fs::write(root.path.join("zzz/main.txt"), "")?;
        let mut live = Live::new(root.clone(), Policy::default().lease());
        live.watcher = Some(IndexWatch::start(&root, Exclusions::default())?);
        let mut store = Store::open(cache.path())?;
        build(
            &mut store,
            &mut live,
            &Exclusions::default(),
            || true,
            || Ok(()),
            |_, _, _| {},
        )?;
        let mut progress = SearchProgress::default();
        search_step(&store, [&live], "ma", &mut progress, || true)?;
        for _ in 0..20 {
            if progress.finished {
                break;
            }
            search_step(&store, [&live], "ma", &mut progress, || true)?;
        }
        assert!(progress.finished);
        assert_eq!(progress.hits[0].relative, "zzz/main.txt");
        let previous = progress.hits.len();
        assert_eq!(previous, MAX_RESULTS);
        search_step(&store, [&live], "main", &mut progress, || true)?;
        for _ in 0..20 {
            if progress.finished {
                break;
            }
            search_step(&store, [&live], "main", &mut progress, || true)?;
        }
        assert!(progress.finished);
        assert_eq!(progress.hits[0].relative, "zzz/main.txt");
        assert_eq!(progress.hits.len(), MAX_RESULTS);
        assert!(progress.extra.is_some());
        Ok(())
    }

    #[test]
    fn cancelled_scan_does_not_complete_or_consume_all_candidates() -> Result<()> {
        use std::cell::Cell;
        let files = tempfile::tempdir()?;
        let cache = tempfile::tempdir()?;
        let root = generated_root(files.path());
        std::fs::write(root.path.join("a-main.txt"), "")?;
        std::fs::write(root.path.join("zzz-main.txt"), "")?;
        let mut live = Live::new(root.clone(), Policy::default().lease());
        live.watcher = Some(IndexWatch::start(&root, Exclusions::default())?);
        let mut store = Store::open(cache.path())?;
        build(
            &mut store,
            &mut live,
            &Exclusions::default(),
            || true,
            || Ok(()),
            |_, _, _| {},
        )?;
        let mut progress = SearchProgress::default();
        let checks = Cell::new(0);
        let partial = search_step(&store, [&live], "ma", &mut progress, || {
            checks.set(checks.get() + 1);
            checks.get() <= 2
        })?;
        assert!(partial);
        assert!(!progress.finished);
        assert!(progress.hits.len() < 2);
        Ok(())
    }

    #[test]
    fn productive_global_scan_continues_without_waiting_for_idle_tick() -> Result<()> {
        let files = tempfile::tempdir()?;
        let cache = tempfile::tempdir()?;
        let root = generated_root(files.path());
        std::fs::write(root.path.join("a-m-a-i-n.txt"), "")?;
        std::fs::create_dir(root.path.join("zzz"))?;
        std::fs::write(root.path.join("zzz/main.txt"), "")?;
        let mut store = Store::open(cache.path())?;
        let build = store.start(Scope {
            path: root.path.clone(),
            id: root.identity.clone(),
        })?;
        let real = |relative: &str| -> Leaf {
            Leaf {
                relative: relative.into(),
                kind: EntryKind::File,
                id: fyler_fsops::catalog::current_candidate_identity(
                    &root.path,
                    relative,
                    EntryKind::File,
                    true,
                )
                .unwrap(),
                meta: Default::default(),
            }
        };
        store.append(&build, &[real("a-m-a-i-n.txt")])?;
        // Exercise the full SQLite cursor without creating nonmatching files.
        let count = PAGE_LIMIT * CHUNK + CHUNK;
        for batch in (0..count).collect::<Vec<_>>().chunks(CHUNK) {
            let leaves = batch
                .iter()
                .map(|index| Leaf {
                    relative: format!("x/{index:06}.bin"),
                    kind: EntryKind::File,
                    id: root.identity.clone(),
                    meta: Default::default(),
                })
                .collect::<Vec<_>>();
            store.append(&build, &leaves)?;
        }
        store.append(&build, &[real("zzz/main.txt")])?;
        let stamp = store.seal(build)?;
        // This synthetic generation represents an immutable, already built
        // index. Start watching after the lengthy fixture population and
        // all candidate identity probes, not before. Real builds reconcile
        // pending events before sealing; this test intentionally bypasses
        // the build path to exercise only the bounded query cursor.
        let mut live = Live::new(root.clone(), Policy::default().lease());
        let watcher = IndexWatch::start(&root, Exclusions::default())?;
        live.ready = Some((stamp, watcher.lease()));
        live.watcher = Some(watcher);
        live.complete = true;
        assert!(live.ready());

        let handle = Handle::new();
        let mut feed = QueryFeed::new();
        handle.query("m");
        feed.tick(&handle.shared, &store, [&live]);
        assert!(!feed.progress.finished);
        assert!(
            feed.continue_now,
            "a productive partial slice must not wait"
        );
        assert!(
            handle.snapshot().results.is_empty(),
            "do not publish an unfinished new query"
        );
        let mut result = handle.snapshot();
        for _ in 0..80 {
            if !live.ready() {
                // A real Windows watcher may observe a delayed attribute or
                // security event even on an otherwise static fixture. Like
                // run_windows, reconcile it rather than assuming the old
                // permit is still actionable or replacing it without proof.
                feed.progress.revisit |=
                    reconcile_for_query(&mut store, &mut live, || true, Some("m"))?;
                feed.continue_now = true;
            }
            if feed.progress.finished
                && !feed.progress.revisit
                && result.results.iter().all(Hit::fresh)
            {
                break;
            }
            assert!(feed.continue_now);
            // Even if the last slice just ended, no arbitrary 100 ms
            // throttle is allowed to block the next productive slice.
            feed.tick(&handle.shared, &store, [&live]);
            result = handle.snapshot();
        }
        assert!(feed.progress.finished && !feed.progress.revisit);
        assert!(live.ready(), "fixture watcher must be reconciled");
        let result = handle.snapshot();
        assert!(!result.searching);
        assert_eq!(result.results[0].relative, "zzz/main.txt");
        assert_eq!(result.results.len(), 2);
        assert!(result.results.iter().all(Hit::fresh));
        Ok(())
    }

    #[test]
    fn ranked_search_reaches_better_late_match_and_pages_without_duplicates() -> Result<()> {
        let files = tempfile::tempdir()?;
        let cache = tempfile::tempdir()?;
        let root = generated_root(files.path());
        for n in 0..(MAX_RESULTS + 10) {
            std::fs::write(root.path.join(format!("a-{n:04}-m-a-i-n.txt")), "")?;
        }
        std::fs::create_dir(root.path.join("zzz"))?;
        std::fs::write(root.path.join("zzz/main.txt"), "")?;
        let mut live = Live::new(root.clone(), Policy::default().lease());
        live.watcher = Some(IndexWatch::start(&root, Exclusions::default())?);
        let mut store = Store::open(cache.path())?;
        build(
            &mut store,
            &mut live,
            &Exclusions::default(),
            || true,
            || Ok(()),
            |_, _, _| {},
        )?;
        let handle = Handle::new();
        let mut feed = QueryFeed::new();
        handle.query("main");
        for _ in 0..20 {
            feed.tick(&handle.shared, &store, [&live]);
            if feed.progress.finished {
                break;
            }
        }
        let first = handle.snapshot();
        assert_eq!(first.results.len(), MAX_RESULTS);
        assert_eq!(first.results[0].relative, "zzz/main.txt");
        assert!(first.more);
        assert!(handle.current_snapshot(&first));
        assert!(handle.next_page());
        assert!(!handle.current_snapshot(&first));
        for _ in 0..20 {
            feed.tick(&handle.shared, &store, [&live]);
            if feed.progress.finished {
                break;
            }
        }
        let second = handle.snapshot();
        assert_eq!(second.results.len(), 11);
        assert!(
            second
                .results
                .iter()
                .all(|h| first.results.iter().all(|old| h.path() != old.path()))
        );
        handle.query("zzz/main");
        feed.tick(&handle.shared, &store, [&live]);
        assert_eq!(handle.snapshot().results[0].relative, "zzz/main.txt");
        handle.query(r"zzz\main");
        feed.tick(&handle.shared, &store, [&live]);
        let saved = handle.snapshot();
        assert_eq!(saved.results[0].relative, "zzz/main.txt");
        handle.query("different");
        handle.query(r"zzz\main");
        assert!(
            !handle.current_snapshot(&saved),
            "A→B→A must not revive an old request"
        );
        handle.query(" ");
        feed.tick(&handle.shared, &store, [&live]);
        assert!(handle.snapshot().results.is_empty());
        Ok(())
    }

    #[test]
    fn fuzzy_search_resumes_past_the_first_bounded_slice() -> Result<()> {
        use std::cell::Cell;
        let temp = tempfile::tempdir()?;
        let cache = tempfile::tempdir()?;
        let path = temp.path().to_owned();
        let identity = fyler_fsops::catalog::current_root_identity(&path).unwrap();
        for n in 0..310 {
            std::fs::File::create(path.join(format!("a-{n:03}.txt")))?;
        }
        std::fs::File::create(path.join("zzz-last-match.txt"))?;
        let mut live = Live::new(
            IndexRoot {
                path: path.clone(),
                identity,
                volume: None,
            },
            Policy::default().lease(),
        );
        live.watcher = Some(IndexWatch::start(&live.root, Exclusions::default())?);
        let mut store = Store::open(cache.path())?;
        build(
            &mut store,
            &mut live,
            &Exclusions::default(),
            || true,
            || Ok(()),
            |_, _, _| {},
        )?;
        let mut state = SearchProgress::default();
        for round in 0..12 {
            let checks = Cell::new(0);
            let more = search_step(
                &store,
                std::slice::from_ref(&live),
                "contains:last-match",
                &mut state,
                || {
                    checks.set(checks.get() + 1);
                    checks.get() < 45
                },
            )?;
            if round == 0 {
                assert!(more);
                assert!(state.hits.is_empty());
            }
            if !more {
                break;
            }
        }
        assert_eq!(state.hits.len(), 1);
        assert_eq!(state.hits[0].verify()?, path.join("zzz-last-match.txt"));
        Ok(())
    }
    #[test]
    fn generated_worker_can_search_and_recheck_replaced_identity() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let cache = tempfile::tempdir()?;
        let path = temp.path().to_owned();
        std::fs::write(path.join("資料.txt"), "not indexed")?;
        let identity = fyler_fsops::catalog::current_root_identity(&path).unwrap();
        let mut live = Live::new(
            IndexRoot {
                path: path.clone(),
                identity,
                volume: None,
            },
            Policy::default().lease(),
        );
        live.watcher = Some(IndexWatch::start(&live.root, Exclusions::default())?);
        let mut store = Store::open(cache.path())?;
        build(
            &mut store,
            &mut live,
            &Exclusions::default(),
            || true,
            || Ok(()),
            |_, _, _| {},
        )?;
        assert!(live.ready());
        let mut state = SearchProgress::default();
        let partial = search_step(
            &store,
            std::slice::from_ref(&live),
            "exact:資料.txt",
            &mut state,
            || true,
        )?;
        let hits = &state.hits;
        assert!(!partial);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].verify()?, path.join("資料.txt"));
        std::fs::rename(path.join("資料.txt"), path.join("retained.txt"))?;
        std::fs::write(path.join("資料.txt"), "replacement")?;
        assert!(hits[0].verify().is_err());
        for _ in 0..100 {
            if !hits[0].fresh() {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(!hits[0].fresh());
        search_step(&store, [&live], "exact:資料.txt", &mut state, || true)?;
        assert_eq!(state.hits.len(), 1);
        assert!(state.hits[0].visible());
        assert!(state.hits[0].verify().is_err());
        let mut handle = Handle::new();
        assert_eq!(handle.snapshot().status, Status::Waiting);
        handle.query("name");
        handle.control(Control::Pause);
        assert_eq!(handle.snapshot().status, Status::Paused);
        Ok(())
    }
    #[test]
    fn fuzzy_search_folds_greek_sigma_and_unicode_expansions_in_order() {
        for (query, candidate) in [("ΟΣ", "ΟΣ"), ("οσ", "ος"), ("οσ", "ΟΣ"), ("i\u{307}", "İ")]
        {
            assert!(
                NameQuery::parse(query).unwrap().matches(candidate),
                "{query:?} should match {candidate:?}"
            );
        }

        assert!(NameQuery::parse("σxσ").unwrap().matches("Σxς"));
        assert!(!NameQuery::parse("σxσ").unwrap().matches("Σςx"));
        assert!(NameQuery::parse("οΣ").unwrap().matches("οΣ"));
        assert!(!NameQuery::parse("οΣ").unwrap().matches("Ος"));
    }
    #[test]
    fn installation_exclusions_are_exact_automatic_paths_not_data_dirs() -> Result<()> {
        let drive = tempfile::tempdir()?;
        let other = tempfile::tempdir()?;
        for name in [
            "Windows",
            "Program Files",
            "Program Files (x86)",
            "ProgramData",
            "AppData",
            "work",
        ] {
            std::fs::create_dir(drive.path().join(name))?;
            std::fs::write(drive.path().join(name).join("sample.txt"), "x")?;
        }
        let known = ["Windows", "Program Files", "Program Files (x86)"]
            .iter()
            .map(|name| drive.path().join(name))
            .chain([drive.path().to_owned(), other.path().join("Windows")])
            .collect::<Vec<_>>();
        let root = generated_root(drive.path());
        let excluded = default_automatic_exclusions(&root, true, &known);
        assert_eq!(excluded.len(), 3);
        let mut seen = Vec::new();
        index_io::walk(
            &root,
            &Exclusions::new(excluded, true),
            || true,
            |entry| {
                seen.push(entry.relative);
                Ok(())
            },
        )?;
        seen.sort();
        assert_eq!(
            seen,
            [
                "AppData",
                "AppData/sample.txt",
                "ProgramData",
                "ProgramData/sample.txt",
                "work",
                "work/sample.txt"
            ]
        );
        let explicit = generated_root(&drive.path().join("Windows"));
        assert!(default_automatic_exclusions(&explicit, false, &known).is_empty());
        let mut explicit_names = Vec::new();
        index_io::walk(
            &explicit,
            &Exclusions::default(),
            || true,
            |entry| {
                explicit_names.push(entry.relative);
                Ok(())
            },
        )?;
        assert_eq!(explicit_names, ["sample.txt"]);
        assert!(
            default_automatic_exclusions(&generated_root(other.path()), true, &known[..4])
                .is_empty()
        );
        Ok(())
    }

    #[test]
    fn automatic_exclusions_apply_to_initial_and_changed_subtrees_with_explicit_opt_in()
    -> Result<()> {
        let drive = tempfile::tempdir()?;
        let profile = drive.path().join("Users/example");
        let local = profile.join("AppData/Local");
        let known = [
            profile.join(".rustup/toolchains"),
            profile.join(".cargo/registry"),
            profile.join(".cargo/git"),
            profile.join(".cache"),
            local.join("Temp"),
        ];
        let generated = [
            profile.join("proj/node_modules"),
            profile.join("proj/__PYCACHE__"),
            profile.join("proj/.git"),
        ];
        let retained = [
            profile.join(".rustup/settings"),
            profile.join(".cargo/config"),
            profile.join(".config"),
            local.join("other"),
            drive.path().join("ProgramData/keep"),
            profile.join("proj/.gitignore"),
            profile.join("proj/node_modules_backup"),
            profile.join("proj/target"),
            profile.join("other-/.cache"),
        ];
        for folder in known.iter().chain(&generated).chain(&retained) {
            std::fs::create_dir_all(folder)?;
            std::fs::write(folder.join("fixture.txt"), "x")?;
        }
        // A Git worktree's .git file is not a directory and must remain visible.
        std::fs::create_dir_all(profile.join("worktree"))?;
        std::fs::write(profile.join("worktree/.git"), "gitdir: ../repo")?;
        let root = generated_root(drive.path());
        let rules = Exclusions::new(default_automatic_exclusions(&root, true, &known), true);
        let mut indexed = Vec::new();
        index_io::walk(
            &root,
            &rules,
            || true,
            |entry| {
                indexed.push(root.path.join(entry.relative));
                Ok(())
            },
        )?;
        for folder in known.iter().chain(&generated) {
            assert!(
                !indexed.iter().any(|entry| entry.starts_with(folder)),
                "{folder:?}"
            );
            let relative = folder
                .strip_prefix(&root.path)?
                .to_string_lossy()
                .replace('\\', "/");
            let update = index_io::walk_change(
                &root,
                &relative,
                &rules,
                || true,
                |_| anyhow::bail!("excluded subtree emitted an entry"),
            )?;
            assert_eq!(update.observed, 0);
            let explicit = generated_root(folder);
            let opted_in = Exclusions::new(
                default_automatic_exclusions(&explicit, false, &known),
                false,
            );
            let mut count = 0;
            index_io::walk(
                &explicit,
                &opted_in,
                || true,
                |_| {
                    count += 1;
                    Ok(())
                },
            )?;
            assert_eq!(count, 1, "explicit opt-in for {folder:?}");
        }
        for folder in retained {
            assert!(indexed.contains(&folder.join("fixture.txt")), "{folder:?}");
        }
        assert!(indexed.contains(&profile.join("worktree/.git")));
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn acl_grant_and_revoke_reconcile_without_a_full_rebuild() -> Result<()> {
        use std::process::Command;
        let files = tempfile::tempdir()?;
        let cache = tempfile::tempdir()?;
        let parent = files.path().join("parent");
        std::fs::create_dir(&parent)?;
        std::fs::write(parent.join("item.txt"), "fixture")?;
        let whoami = Command::new("whoami")
            .args(["/user", "/fo", "csv", "/nh"])
            .output()?;
        ensure!(whoami.status.success(), "Could not resolve fixture user");
        let name = String::from_utf8_lossy(&whoami.stdout);
        let (_, sid) = name
            .trim()
            .rsplit_once(',')
            .context("Missing fixture SID")?;
        let sid = format!("*{}", sid.trim_matches('"'));
        struct RestoreAcl(PathBuf, String);
        impl Drop for RestoreAcl {
            fn drop(&mut self) {
                let _ = Command::new("icacls")
                    .arg(&self.0)
                    .arg("/remove:d")
                    .arg(&self.1)
                    .status();
            }
        }
        let _restore = RestoreAcl(parent.clone(), sid.clone());
        let deny = || -> Result<()> {
            ensure!(
                Command::new("icacls")
                    .arg(&parent)
                    .arg("/deny")
                    .arg(format!("{sid}:(RD)"))
                    .status()?
                    .success(),
                "Fixture ACL deny failed"
            );
            Ok(())
        };
        let allow = || -> Result<()> {
            ensure!(
                Command::new("icacls")
                    .arg(&parent)
                    .arg("/remove:d")
                    .arg(&sid)
                    .status()?
                    .success(),
                "Fixture ACL restore failed"
            );
            Ok(())
        };
        deny()?;
        let root = generated_root(files.path());
        let rules = Exclusions::default();
        let mut live = Live::new(root.clone(), Policy::default().lease());
        live.watcher = Some(IndexWatch::start(&root, rules.clone())?);
        let mut store = Store::open(cache.path())?;
        build(
            &mut store,
            &mut live,
            &rules,
            || true,
            || Ok(()),
            |_, _, _| {},
        )?;
        let stamp = live.ready.as_ref().context("Missing generation")?.0.clone();
        assert!(store.leaf(&stamp, "parent/item.txt")?.is_none());
        let wait = |live: &mut Live, store: &mut Store, present: bool| -> Result<()> {
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                reconcile(store, live, || true)?;
                if store.leaf(&stamp, "parent/item.txt")?.is_some() == present {
                    assert!(live.complete);
                    assert!(!live.needs_build(Instant::now() + Duration::from_secs(24 * 60 * 60)));
                    return Ok(());
                }
                ensure!(
                    Instant::now() < deadline,
                    "No reconciled security notification"
                );
                std::thread::sleep(Duration::from_millis(10));
            }
        };
        allow()?;
        wait(&mut live, &mut store, true)?;
        deny()?;
        wait(&mut live, &mut store, false)?;
        allow()?;
        Ok(())
    }

    #[test]
    fn completed_index_with_skipped_entries_is_not_still_building() {
        assert_eq!(
            index_status(1, 1, 0, true, false, false),
            Status::CompleteWithSkips
        );
        assert_eq!(
            index_status(1, 1, 0, false, false, false),
            Status::Available
        );
        assert_eq!(index_status(0, 1, 0, false, true, false), Status::Building);
        assert_eq!(index_status(0, 1, 0, false, true, true), Status::Degraded);
        assert_eq!(index_status(1, 1, 1, false, false, false), Status::Degraded);
    }

    #[test]
    fn healthy_completed_index_never_rebuilds_just_because_time_passes() -> Result<()> {
        let root = tempfile::tempdir()?;
        let policy = Policy::default();
        let mut live = Live::new(generated_root(root.path()), policy.lease());
        let now = Instant::now();
        assert!(live.needs_build(now));
        live.complete = true;
        assert!(!live.needs_build(now + Duration::from_secs(30 * 60)));
        assert!(!live.needs_build(now + Duration::from_secs(24 * 60 * 60)));
        assert!(!live.needs_build(now + Duration::from_secs(365 * 24 * 60 * 60)));
        // Loss of continuity still requires a rebuild, subject to backoff.
        live.complete = false;
        live.retry_after = now + RETRY;
        assert!(!live.needs_build(now));
        assert!(live.needs_build(now + RETRY));
        Ok(())
    }

    #[test]
    fn blocked_index_retries_only_after_space_recovery_or_explicit_retry() {
        let reserve = 256 * 1024 * 1024;
        let blocked_at = reserve + 10 * 1024 * 1024;
        assert!(!space_recovered(blocked_at, reserve - 1, reserve, true));
        assert!(!space_recovered(
            blocked_at,
            blocked_at + 1024 * 1024,
            reserve,
            false
        ));
        assert!(space_recovered(
            blocked_at,
            blocked_at + 1024 * 1024 + 1,
            reserve,
            false
        ));
        assert!(space_recovered(blocked_at, reserve, reserve, true));
    }
}
