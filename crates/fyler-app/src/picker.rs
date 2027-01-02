//! baselineから独立したSearchCatalogと、GUI外でmatchingするペイン数上限付きworker。
//!
//! 照合はnucleo-matcher(低レベルcrate)で行う。overlayが削除を表現するため
//! 高レベル`nucleo`のinjector runtimeは使えない。従来のchunk+overlay+latest-wins
//! worker構成を維持し、スコアリングだけを差し替える。

mod query;
#[cfg(feature = "sqlite-index-prototype")]
pub(crate) mod sqlite_prototype;
#[cfg(any(test, all(windows, target_env = "msvc")))]
pub(crate) mod view;
use query::Query;
use rayon::prelude::*;
use std::cmp::Ordering as CmpOrdering;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak, mpsc};
use std::thread;

use fyler_core::pane::PaneId;
use fyler_core::path::TreePath;
use fyler_core::search::SearchCandidate;
use fyler_core::tree::EntryKind;
use fyler_core::undo::FileIdentity;
use fyler_gui::app::{GuiEvent, PickerHit, PickerTarget};
use nucleo_matcher::pattern::{CaseMatching, Normalization, Pattern};
use nucleo_matcher::{Config, Matcher, Utf32Str, Utf32String};

use super::AppEvent;
use crate::queue_stats::CountingSender;

pub(super) const PICKER_RESULT_LIMIT: usize = 100;

pub(crate) fn smart_case(text: &str) -> CaseMatching {
    if text.chars().any(char::is_uppercase) {
        CaseMatching::Respect
    } else {
        CaseMatching::Ignore
    }
}

pub(crate) fn search_pool() -> &'static rayon::ThreadPool {
    static POOL: std::sync::LazyLock<rayon::ThreadPool> = std::sync::LazyLock::new(|| {
        rayon::ThreadPoolBuilder::new()
            .num_threads(4)
            .thread_name(|i| format!("fyler-search-{i}"))
            .build()
            .expect("search pool")
    });
    &POOL
}

pub(super) fn compare_fuzzy_display(left: &str, right: &str) -> CmpOrdering {
    left.len().cmp(&right.len()).then_with(|| left.cmp(right))
}

#[derive(Clone, Default)]
struct CatalogOverlay {
    entries: HashMap<Box<str>, Option<SearchCandidate>>,
    order: Vec<Box<str>>,
    removed_directories: HashSet<Box<str>>,
}

/// sealed chunk。UTF-32 haystackはpath全体を一度だけ保持し、basenameの開始位置を併記する。
struct SealedChunk {
    candidates: Arc<[SearchCandidate]>,
    haystacks: Vec<Utf32String>,
    basename_starts: Vec<usize>,
}

impl SealedChunk {
    fn new(candidates: Vec<SearchCandidate>) -> Arc<Self> {
        let (haystacks, basename_starts) = candidates
            .iter()
            .map(|candidate| {
                let haystack = Utf32String::from(candidate.display.as_ref());
                let start = match &haystack {
                    Utf32String::Ascii(path) => path.rfind('/'),
                    Utf32String::Unicode(path) => path.iter().rposition(|&ch| ch == '/'),
                }
                .map_or(0, |slash| slash + 1);
                (haystack, start)
            })
            .unzip();
        Arc::new(Self {
            candidates: Arc::from(candidates),
            haystacks,
            basename_starts,
        })
    }
}

/// 完了済みchunkは不変なArcとして共有し、検索中のappend lock競合を避ける。
pub(super) struct SearchCatalog {
    root: Arc<Path>,
    chunks: Mutex<Vec<Arc<SealedChunk>>>,
    // directoryは全entryの一部なので、display重複保持と引き換えにwatch処理をO(1)化する。
    dir_index: Mutex<HashSet<Box<str>>>,
    overlay: Mutex<Arc<CatalogOverlay>>,
    source: OnceLock<FileIdentity>,
    #[cfg(feature = "sqlite-index-prototype")]
    prototype: Option<sqlite_prototype::Coverage>,
    failed: AtomicBool,
    complete: AtomicBool,
    coverage_complete: AtomicBool,
    cancel: AtomicBool,
}

impl SearchCatalog {
    fn new(root: &Path) -> Self {
        Self {
            root: Arc::from(root),
            chunks: Mutex::new(Vec::new()),
            dir_index: Mutex::new(HashSet::new()),
            overlay: Mutex::new(Arc::new(CatalogOverlay::default())),
            source: OnceLock::new(),
            #[cfg(feature = "sqlite-index-prototype")]
            prototype: None,
            failed: AtomicBool::new(false),
            complete: AtomicBool::new(false),
            coverage_complete: AtomicBool::new(false),
            cancel: AtomicBool::new(false),
        }
    }

    // An identical path in a replacement catalog is not the catalog that
    // issued the hit, even when a hard link preserves the file's identity.
    pub fn owns(&self, root: &Arc<Path>) -> bool {
        Arc::ptr_eq(&self.root, root) && self.active()
    }

    pub fn check_selection(
        &self,
        root: &Arc<Path>,
        relative: &str,
        kind: EntryKind,
        hidden: bool,
        query: &str,
    ) -> Option<FileIdentity> {
        if !self.readable() {
            return None;
        }
        if !self.owns(root) {
            return None;
        }
        if query.trim().is_empty() {
            return None;
        }
        let parsed = Query::parse(workspace_query(query).unwrap_or(query)).ok()?;
        let candidate = SearchCandidate::new(relative.to_owned(), kind, false);
        let haystack = Utf32String::from(if parsed.path {
            relative
        } else {
            relative.rsplit('/').next().unwrap_or(relative)
        });
        let mut matcher = Matcher::new(Config::DEFAULT.match_paths());
        if !parsed.empty() {
            parsed.score(&candidate, haystack.slice(..), &mut matcher)?;
        }
        let identity = parsed.check(&self.root, relative, kind, hidden)?;
        #[cfg(feature = "sqlite-index-prototype")]
        if self
            .prototype
            .as_ref()
            .is_some_and(|coverage| !coverage.matches(relative, &identity))
        {
            return None;
        }
        self.readable().then_some(identity)
    }

    fn active(&self) -> bool {
        #[cfg(feature = "sqlite-index-prototype")]
        if self
            .prototype
            .as_ref()
            .is_some_and(|coverage| !coverage.valid())
        {
            return false;
        }
        !self.cancel.load(Ordering::Acquire) && !self.failed.load(Ordering::Acquire)
    }

    fn readable(&self) -> bool {
        if !self.active() {
            return false;
        }
        #[cfg(feature = "sqlite-index-prototype")]
        if self
            .prototype
            .as_ref()
            .is_some_and(|coverage| !coverage.registered_root_readable(&self.root))
        {
            return false;
        }
        let Some(actual) = fyler_fsops::catalog::current_root_identity(&self.root) else {
            return false;
        };
        self.source.get_or_init(|| actual.clone()) == &actual
    }
    fn child_snapshot(
        &self,
        child_root: &Path,
        child_identity: &FileIdentity,
    ) -> Option<Vec<SearchCandidate>> {
        if !self.coverage_complete.load(Ordering::Acquire) || !self.readable() {
            return None;
        }
        if fyler_fsops::catalog::current_root_identity(child_root).as_ref() != Some(child_identity)
        {
            return None;
        }
        let child_relative = child_root.strip_prefix(&self.root).ok()?;
        let child_relative = child_relative
            .components()
            .map(|component| component.as_os_str().to_str())
            .collect::<Option<Vec<_>>>()?
            .join("/");
        if child_relative.is_empty() {
            return None;
        }
        let prefix = format!("{child_relative}/");
        let overlay = self.overlay.lock().ok()?.clone();
        if !overlay.entries.is_empty() || !overlay.removed_directories.is_empty() {
            return None;
        }
        let chunks = self.chunks();
        let child = chunks
            .iter()
            .flat_map(|chunk| chunk.candidates.iter())
            .find(|candidate| candidate.display.as_ref() == child_relative)?;
        if child.kind != EntryKind::Dir
            || child.hidden
            || child.meta.as_ref().is_some_and(|meta| meta.is_placeholder)
            || child.identity.as_ref() != Some(child_identity)
        {
            return None;
        }
        let mut projected = Vec::new();
        for chunk in chunks {
            for candidate in chunk.candidates.iter() {
                if let Some(relative) = candidate.display.strip_prefix(&prefix) {
                    let mut item =
                        SearchCandidate::new(relative.to_owned(), candidate.kind, candidate.hidden);
                    item.identity = candidate.identity.clone();
                    item.meta = candidate.meta;
                    projected.push(item);
                }
            }
        }
        Arc::ptr_eq(&overlay, &*self.overlay.lock().ok()?).then_some(projected)
    }

    fn chunks(&self) -> Vec<Arc<SealedChunk>> {
        self.chunks
            .lock()
            .map_or_else(|_| Vec::new(), |chunks| chunks.clone())
    }

    fn append_build_batch(&self, batch: Vec<SearchCandidate>) {
        if let Ok(mut dir_index) = self.dir_index.lock() {
            dir_index.extend(
                batch
                    .iter()
                    .filter(|candidate| candidate.kind == EntryKind::Dir)
                    .map(|candidate| candidate.display.clone()),
            );
        }
        let chunk = SealedChunk::new(batch);
        if let Ok(mut chunks) = self.chunks.lock() {
            chunks.push(chunk);
        }
    }

    fn update_overlay(&self, root: &Path, paths: &BTreeSet<PathBuf>) {
        for path in paths {
            let Ok(relative) = path.strip_prefix(root) else {
                continue;
            };
            let Some(display) = relative
                .components()
                .map(|component| component.as_os_str().to_str())
                .collect::<Option<Vec<_>>>()
                .map(|components| components.join("/"))
            else {
                continue;
            };
            if display.is_empty() {
                continue;
            }
            let candidate = match fyler_fsops::catalog::candidate_for_path(root, path) {
                Ok(candidate) => candidate,
                Err(_) => continue,
            };
            let Ok(mut dir_index) = self.dir_index.lock() else {
                continue;
            };
            let directory = candidate.as_ref().is_some_and(|c| c.kind == EntryKind::Dir);
            let removed_directory = if directory {
                dir_index.insert(display.clone().into_boxed_str());
                false
            } else {
                dir_index.remove(display.as_str())
            };
            drop(dir_index);
            let Ok(mut overlay) = self.overlay.lock() else {
                continue;
            };
            let overlay = Arc::make_mut(&mut overlay);
            if !overlay.entries.contains_key(display.as_str()) {
                overlay.order.push(display.clone().into_boxed_str());
            }
            if removed_directory {
                overlay
                    .removed_directories
                    .insert(display.clone().into_boxed_str());
                let prefix = format!("{display}/");
                for (path, candidate) in &mut overlay.entries {
                    if path.starts_with(&prefix) {
                        *candidate = None;
                    }
                }
            } else if directory {
                overlay.removed_directories.remove(display.as_str());
            }
            overlay.entries.insert(display.into_boxed_str(), candidate);
        }
    }
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct RootKey {
    path: PathBuf,
    identity: FileIdentity,
}

pub(super) struct CatalogService {
    catalogs: HashMap<RootKey, Arc<SearchCatalog>>,
    pane_roots: HashMap<PaneId, RootKey>,
    retained_roots: HashMap<PaneId, RootKey>,
    event_tx: CountingSender<AppEvent>,
}

impl CatalogService {
    pub(super) fn new(event_tx: CountingSender<AppEvent>) -> Self {
        Self {
            catalogs: HashMap::new(),
            pane_roots: HashMap::new(),
            retained_roots: HashMap::new(),
            event_tx,
        }
    }

    /// Build only when the pane completed its own root binding. The search
    /// reader checks this exact file/volume, not whatever occupies the path
    /// when a delayed background worker begins. Two historical bindings
    /// for the same path cannot share results.
    pub(super) fn register_pane(
        &mut self,
        pane_id: PaneId,
        root: PathBuf,
        identity: Option<FileIdentity>,
        retain_previous: bool,
    ) {
        let previous = self.pane_roots.remove(&pane_id);
        if let Some(identity) = identity {
            let key = RootKey {
                path: root,
                identity,
            };
            let returning_to_retained = self.retained_roots.get(&pane_id) == Some(&key);
            if returning_to_retained {
                self.retained_roots.remove(&pane_id);
            } else if let Some(previous) = previous {
                if retain_previous
                    && key.path != previous.path
                    && key.path.starts_with(&previous.path)
                {
                    self.retained_roots.insert(pane_id, previous);
                } else {
                    self.retained_roots.remove(&pane_id);
                }
            } else {
                self.retained_roots.remove(&pane_id);
            }
            self.pane_roots.insert(pane_id, key);
        } else {
            self.retained_roots.remove(&pane_id);
        }
        self.drop_unreferenced();
        self.ensure_for(pane_id);
    }

    pub(super) fn remove_pane(&mut self, pane_id: PaneId) {
        self.pane_roots.remove(&pane_id);
        self.retained_roots.remove(&pane_id);
        self.drop_unreferenced();
    }

    fn drop_unreferenced(&mut self) {
        self.catalogs.retain(|key, catalog| {
            let keep = self.pane_roots.values().any(|pane_key| pane_key == key)
                || self.retained_roots.values().any(|pane_key| pane_key == key);
            if !keep {
                catalog.cancel.store(true, Ordering::Release);
            }
            keep
        });
    }

    pub(super) fn ensure_for(&mut self, owner: PaneId) {
        let Some(key) = self.pane_roots.get(&owner).cloned() else {
            return;
        };
        if let Some(catalog) = self.catalogs.get(&key) {
            if !catalog.failed.load(Ordering::Acquire) {
                return;
            }
            catalog.cancel.store(true, Ordering::Release);
        }
        let parent = self
            .catalogs
            .iter()
            .filter(|(root, catalog)| {
                key.path != root.path
                    && key.path.starts_with(&root.path)
                    && catalog.coverage_complete.load(Ordering::Acquire)
            })
            .max_by_key(|(root, _)| root.path.as_os_str().len())
            .map(|(_, catalog)| Arc::clone(catalog));
        let mut catalog = SearchCatalog::new(&key.path);
        catalog.source = OnceLock::from(key.identity.clone());
        let catalog = Arc::new(catalog);
        self.catalogs.insert(key.clone(), catalog.clone());
        self.spawn_build(key.path, catalog, parent, key.identity);
    }

    pub(super) fn get_for(&self, owner: PaneId, root: &Path) -> Option<Arc<SearchCatalog>> {
        let key = self.pane_roots.get(&owner).filter(|key| key.path == root)?;
        self.catalogs.get(key).cloned()
    }

    fn spawn_build(
        &self,
        root: PathBuf,
        catalog: Arc<SearchCatalog>,
        parent: Option<Arc<SearchCatalog>>,
        child_identity: FileIdentity,
    ) {
        let event_tx = self.event_tx.clone();
        let worker_catalog = Arc::clone(&catalog);
        let worker_root = root.clone();
        let spawn = thread::Builder::new()
            .name("fyler-catalog-scan".to_owned())
            // filesystem再帰の深さが読めないため既定stackを維持する。
            .spawn(move || {
                if !worker_catalog.readable() {
                    worker_catalog.failed.store(true, Ordering::Release);
                    worker_catalog.complete.store(true, Ordering::Release);
                    let _ = event_tx.send(AppEvent::CatalogChanged {
                        root: worker_catalog.root.clone(),
                        error: Some("Search unavailable: folder cannot be verified".to_owned()),
                    });
                    return;
                }
                if let Some(parent) = parent
                    && let Some(batch) = parent.child_snapshot(&worker_root, &child_identity)
                    && worker_catalog.readable()
                    && !worker_catalog.cancel.load(Ordering::Acquire)
                {
                    worker_catalog.append_build_batch(batch);
                    worker_catalog
                        .coverage_complete
                        .store(true, Ordering::Release);
                    worker_catalog.complete.store(true, Ordering::Release);
                    let _ = event_tx.send(AppEvent::CatalogChanged {
                        root: worker_catalog.root.clone(),
                        error: None,
                    });
                    return;
                }
                let result = fyler_fsops::catalog::build_catalog(
                    &worker_root,
                    &worker_catalog.cancel,
                    |batch| {
                        worker_catalog.append_build_batch(batch);
                        let _ = event_tx.send(AppEvent::CatalogChanged {
                            root: worker_catalog.root.clone(),
                            error: None,
                        });
                    },
                    |_| {},
                );
                match result {
                    Ok(Some(summary)) => {
                        worker_catalog
                            .coverage_complete
                            .store(summary.skipped_directories == 0, Ordering::Release);
                        worker_catalog.complete.store(true, Ordering::Release);
                        let _ = event_tx.send(AppEvent::CatalogChanged {
                            root: worker_catalog.root.clone(),
                            error: None,
                        });
                    }
                    Ok(None) => {}
                    Err(error) => {
                        worker_catalog.failed.store(true, Ordering::Release);
                        worker_catalog.complete.store(true, Ordering::Release);
                        let _ = event_tx.send(AppEvent::CatalogChanged {
                            root: worker_catalog.root.clone(),
                            error: Some(format!("Failed to index files: {error:#}")),
                        });
                    }
                }
            });
        if spawn.is_err() {
            catalog.failed.store(true, Ordering::Release);
            catalog.complete.store(true, Ordering::Release);
            let _ = self.event_tx.send(AppEvent::CatalogChanged {
                root: catalog.root.clone(),
                error: Some("Failed to start file indexing worker".to_owned()),
            });
        }
    }

    pub(super) fn current_source(&self, pane: PaneId, root: &Arc<Path>) -> bool {
        self.get_for(pane, root)
            .is_some_and(|catalog| Arc::ptr_eq(&catalog.root, root))
    }

    pub(super) fn update_sources(
        &self,
        changes: &std::collections::BTreeMap<PaneId, BTreeSet<PathBuf>>,
    ) -> Vec<Arc<Path>> {
        let changed = changes
            .values()
            .flat_map(|paths| paths.iter())
            .collect::<BTreeSet<_>>();
        self.catalogs
            .iter()
            .filter_map(|(key, catalog)| {
                if !catalog.readable() {
                    return None;
                }
                let paths = changed
                    .iter()
                    .filter(|path| path.starts_with(&key.path))
                    .map(|path| (*path).clone())
                    .collect::<BTreeSet<_>>();
                if paths.is_empty() {
                    return None;
                }
                catalog.update_overlay(&key.path, &paths);
                Some(catalog.root.clone())
            })
            .collect()
    }

    pub(super) fn invalidate(&mut self, pane_id: PaneId) {
        if let Some(key) = self.pane_roots.get(&pane_id).cloned() {
            let shared = self
                .pane_roots
                .iter()
                .any(|(other, pane_key)| *other != pane_id && pane_key == &key);
            if !shared && let Some(catalog) = self.catalogs.remove(&key) {
                catalog.cancel.store(true, Ordering::Release);
            }
        }
        self.retained_roots.remove(&pane_id);
        self.drop_unreferenced();
    }
}

pub(super) struct PickerSearchWorker {
    lanes: Vec<mpsc::Sender<Job>>,
    gui_tx: CountingSender<GuiEvent>,
    generation: Arc<AtomicU64>,
    last_local: Mutex<Option<LocalRequest>>,
}

/// Catalog batches can arrive faster than a complete search. Keep a running
/// single-root request alive and queue one more scan of the newest snapshot.
struct LocalRequest {
    pane_id: PaneId,
    request_id: u64,
    query: String,
    include_hidden: bool,
    catalog: Weak<SearchCatalog>,
}

struct SearchRequest {
    generation: u64,
    pane_id: PaneId,
    request_id: u64,
    query: String,
    include_hidden: bool,
    catalog: Arc<SearchCatalog>,
}

struct Publication {
    source: Arc<SearchCatalog>,
    hits: Vec<PickerHit>,
    pending: bool,
    unavailable: bool,
}

struct Job {
    request: SearchRequest,
    original_query: Arc<str>,
    publications: Arc<Mutex<Vec<Option<Publication>>>>,
}

impl Job {
    fn publish(&self, lane: usize, result: Publication, tx: &CountingSender<GuiEvent>) {
        let Ok(mut batch) = self.publications.lock() else {
            return;
        };
        batch[lane] = Some(result);
        let live = batch
            .iter()
            .flatten()
            .filter(|publication| publication.source.owns(&publication.source.root))
            .collect::<Vec<_>>();
        let indexing =
            live.len() != batch.len() || live.iter().any(|publication| publication.pending);
        let retrieving = batch.iter().any(Option::is_none);
        let mut results = Vec::new();
        // Interleave panes so a full local page cannot crowd out other roots.
        'rows: for row in 0..live.iter().map(|p| p.hits.len()).max().unwrap_or(0) {
            for publication in &live {
                let Some(mut hit) = publication.hits.get(row).cloned() else {
                    continue;
                };
                if workspace_query(&self.original_query).is_some() {
                    hit.display = hit
                        .target
                        .path
                        .to_fs_path(&hit.target.root)
                        .display()
                        .to_string();
                }
                results.push(hit);
                if results.len() == PICKER_RESULT_LIMIT {
                    break 'rows;
                }
            }
        }
        let query_error = (workspace_query(&self.original_query).is_none()
            && batch
                .first()
                .and_then(Option::as_ref)
                .is_some_and(|p| p.unavailable))
        .then(|| "Search unavailable: folder access could not be verified".into());
        let _ = tx.send(GuiEvent::PickerResults {
            query_error,
            pane_id: self.request.pane_id,
            request_id: self.request.request_id,
            query: self.original_query.to_string(),
            indexed_count: results.len(),
            results,
            indexing,
            retrieving,
        });
    }
}

fn workspace_query(query: &str) -> Option<&str> {
    query.strip_prefix("workspace:").map(str::trim_start)
}

impl PickerSearchWorker {
    pub(super) fn new(gui_event_tx: CountingSender<GuiEvent>) -> anyhow::Result<Self> {
        let generation = Arc::new(AtomicU64::new(0));
        let mut lanes = vec![];
        for lane in 0..crate::pane_runtime::MAX_PANES {
            let (request_tx, request_rx) = mpsc::channel::<Job>();
            let worker_generation = Arc::clone(&generation);
            let tx = gui_event_tx.clone();
            thread::Builder::new()
                .name(format!("fyler-picker-search-{lane}"))
                .spawn(move || {
                    let mut matcher = Matcher::new(Config::DEFAULT.match_paths());
                    let mut ranks = RankCache::default();
                    while let Ok(mut job) = request_rx.recv() {
                        while let Ok(latest) = request_rx.try_recv() {
                            job = latest;
                        }
                        let request = &job.request;
                        let cancelled =
                            || worker_generation.load(Ordering::Acquire) != request.generation;
                        if cancelled() {
                            continue;
                        }
                        let parsed = match Query::parse(&request.query) {
                            Ok(query) => query,
                            Err(error) => {
                                if lane == 0 && !cancelled() {
                                    let _ = tx.send(GuiEvent::PickerResults {
                                        pane_id: request.pane_id,
                                        request_id: request.request_id,
                                        query: job.original_query.to_string(),
                                        query_error: Some(error.to_string().into_boxed_str()),
                                        results: vec![],
                                        indexed_count: 0,
                                        indexing: false,
                                        retrieving: false,
                                    });
                                }
                                continue;
                            }
                        };
                        let readable = request.catalog.active();
                        let result = if readable {
                            let Some(results) = run_search_cached(
                                request,
                                &parsed,
                                &mut matcher,
                                &mut ranks,
                                cancelled,
                                |candidate| candidate.identity.clone(),
                            ) else {
                                continue;
                            };
                            results
                        } else {
                            vec![]
                        };
                        if !cancelled() {
                            job.publish(
                                lane,
                                Publication {
                                    source: Arc::clone(&request.catalog),
                                    hits: result,
                                    pending: !request.catalog.complete.load(Ordering::Acquire),
                                    unavailable: !readable,
                                },
                                &tx,
                            );
                        }
                    }
                })
                .map_err(|error| {
                    anyhow::anyhow!("Failed to start picker search worker: {error}")
                })?;
            lanes.push(request_tx);
        }
        Ok(Self {
            lanes,
            generation,
            gui_tx: gui_event_tx,
            last_local: Mutex::new(None),
        })
    }

    #[cfg(test)]
    fn request(
        &self,
        pane_id: PaneId,
        request_id: u64,
        query: String,
        include_hidden: bool,
        catalog: Arc<SearchCatalog>,
    ) {
        self.request_scope(pane_id, request_id, &query, vec![(catalog, include_hidden)])
    }

    fn request_scope(
        &self,
        pane_id: PaneId,
        request_id: u64,
        query: &str,
        sources: Vec<(Arc<SearchCatalog>, bool)>,
    ) {
        let mut last = self.last_local.lock().unwrap();
        let local = match sources.as_slice() {
            [(catalog, hidden)] if workspace_query(query).is_none() => Some(LocalRequest {
                pane_id,
                request_id,
                query: query.to_owned(),
                include_hidden: *hidden,
                catalog: Arc::downgrade(catalog),
            }),
            _ => None,
        };
        let same = last.as_ref().zip(local.as_ref()).is_some_and(|(old, new)| {
            old.pane_id == new.pane_id
                && old.request_id == new.request_id
                && old.query == new.query
                && old.include_hidden == new.include_hidden
                && Weak::ptr_eq(&old.catalog, &new.catalog)
        });
        let generation = if same {
            self.generation.load(Ordering::Acquire)
        } else {
            self.generation.fetch_add(1, Ordering::AcqRel) + 1
        };
        *last = local;
        drop(last);
        let original_query: Arc<str> = Arc::from(query);
        let publications = Arc::new(Mutex::new((0..sources.len()).map(|_| None).collect()));
        for (lane, (catalog, include_hidden)) in self.lanes.iter().zip(sources) {
            let request = SearchRequest {
                generation,
                pane_id,
                request_id,
                query: workspace_query(query)
                    .map(|q| if q.trim().is_empty() { "under:." } else { q })
                    .unwrap_or(query)
                    .to_owned(),
                include_hidden,
                catalog,
            };
            let _ = lane.send(Job {
                request,
                original_query: original_query.clone(),
                publications: publications.clone(),
            });
        }
    }

    fn source_unavailable(&self, pane_id: PaneId, request_id: u64, query: &str) {
        self.invalidate_pending();
        let _ = self.gui_tx.send(GuiEvent::PickerResults {
            pane_id,
            request_id,
            query: query.into(),
            query_error: Some(
                "Search unavailable: the active folder has no verified catalog".into(),
            ),
            results: vec![],
            indexed_count: 0,
            indexing: false,
            retrieving: false,
        });
    }

    pub(super) fn invalidate_pending(&self) {
        let mut last = self.last_local.lock().unwrap();
        *last = None;
        self.generation.fetch_add(1, Ordering::AcqRel);
    }
}

/// Immutable catalog ranks and candidate identity/metadata are cached, never
/// filesystem probes. Bound retained scores to roughly 8 MiB per lane.
const MAX_CACHED_RANKS: usize = 500_000;

struct ChunkRanks {
    source: Weak<SealedChunk>,
    rows: Vec<(usize, u32)>,
}

#[derive(Default)]
struct RankCache {
    query: String,
    include_hidden: bool,
    catalog: Weak<SearchCatalog>,
    chunks: Vec<ChunkRanks>,
    #[cfg(test)]
    score_calls: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Reuse {
    Exact,
    Narrower,
}

impl RankCache {
    fn reuse(
        &self,
        query: &str,
        include_hidden: bool,
        catalog: &Arc<SearchCatalog>,
    ) -> Option<Reuse> {
        if include_hidden != self.include_hidden
            || !Weak::ptr_eq(&self.catalog, &Arc::downgrade(catalog))
        {
            return None;
        }
        if self.query == query {
            return Some(Reuse::Exact);
        }
        // Only an appended plain ASCII fuzzy atom is proven monotonic.
        // The first separator changes basename matching to path matching,
        // so it must rescan every name. Operators/fields and backspace also
        // require a full scan.
        let path = |q: &str| q.contains(['/', '\\']);
        (!self.query.is_empty()
            && query.starts_with(&self.query)
            && path(query) == path(&self.query)
            && query.bytes().all(|b| {
                b.is_ascii_alphanumeric() || matches!(b, b'/' | b'\\' | b'.' | b'_' | b'-')
            }))
        .then_some(Reuse::Narrower)
    }
}

/// sealed chunks + overlayをnucleoで照合し、上位`PICKER_RESULT_LIMIT`件を返す。
///
/// fuzzy scoreは降順、同点は表示pathのbyte長、path順で安定させる。
/// non-fuzzyのtieは従来通りpath順。明示的な絞り込み条件だけの場合は走査順の
/// 先頭N件を返す。空入力は候補なし。
#[cfg(test)]
fn run_search(
    request: &SearchRequest,
    parsed: &Query,
    matcher: &mut Matcher,
    is_cancelled: impl Fn() -> bool + Sync,
    accepts: impl FnMut(&SearchCandidate) -> Option<FileIdentity>,
) -> Option<Vec<PickerHit>> {
    run_search_cached(
        request,
        parsed,
        matcher,
        &mut RankCache::default(),
        is_cancelled,
        accepts,
    )
}

fn run_search_cached(
    request: &SearchRequest,
    parsed: &Query,
    matcher: &mut Matcher,
    cache: &mut RankCache,
    is_cancelled: impl Fn() -> bool + Sync,
    mut accepts: impl FnMut(&SearchCandidate) -> Option<FileIdentity>,
) -> Option<Vec<PickerHit>> {
    if is_cancelled() {
        return None;
    }
    // Empty input is not an instruction to enumerate the catalog. Explicit
    // scope and attribute-only searches retain their existing semantics.
    if request.query.trim().is_empty() {
        return Some(Vec::new());
    }
    let chunks = request.catalog.chunks();
    let overlay = Arc::clone(&request.catalog.overlay.lock().expect("picker overlay"));
    let overlay_entries = &overlay.entries;
    let overlay_order = overlay.order.as_slice();
    let removed_directories = &overlay.removed_directories;

    let include_overlay = |candidate: &SearchCandidate, cancelled: &dyn Fn() -> bool| {
        if !removed_directories.is_empty() {
            let display = candidate.display.as_ref();
            if cancelled() {
                return None;
            }
            for (slash, _) in display.match_indices('/') {
                if cancelled() {
                    return None;
                }
                if removed_directories.contains(&display[..slash]) {
                    return Some(false);
                }
            }
        }
        Some(true)
    };
    let include = |candidate: &SearchCandidate, cancelled: &dyn Fn() -> bool| {
        if (!request.include_hidden && candidate.hidden) || !parsed.eligible(candidate) {
            return Some(false);
        }
        include_overlay(candidate, cancelled)
    };

    let path_scope = parsed.path;
    // Explicit attribute/scope-only query: bounded enumeration, no sort.
    if parsed.empty() {
        let mut hits = Vec::with_capacity(PICKER_RESULT_LIMIT);
        for chunk in &chunks {
            for candidate in chunk.candidates.iter() {
                if is_cancelled() {
                    return None;
                }
                if !overlay_entries.contains_key(candidate.display.as_ref())
                    && include(candidate, &is_cancelled)?
                {
                    let identity = accepts(candidate);
                    if is_cancelled() {
                        return None;
                    }
                    if let Some(identity) = identity {
                        hits.push(picker_hit(&request.catalog.root, candidate, identity));
                        if is_cancelled() {
                            return None;
                        }
                        if hits.len() >= PICKER_RESULT_LIMIT {
                            return (!is_cancelled()).then_some(hits);
                        }
                    }
                }
            }
        }
        for path in overlay_order {
            if is_cancelled() {
                return None;
            }
            if let Some(Some(candidate)) = overlay_entries.get(path.as_ref())
                && include(candidate, &is_cancelled)?
            {
                let identity = accepts(candidate);
                if is_cancelled() {
                    return None;
                }
                if let Some(identity) = identity {
                    hits.push(picker_hit(&request.catalog.root, candidate, identity));
                    if is_cancelled() {
                        return None;
                    }
                    if hits.len() >= PICKER_RESULT_LIMIT {
                        return (!is_cancelled()).then_some(hits);
                    }
                }
            }
        }
        return (!is_cancelled()).then_some(hits);
    }

    let mut matches: Vec<(&SearchCandidate, u32)> = Vec::new();
    let reuse = cache.reuse(&request.query, request.include_hidden, &request.catalog);
    let mut next_cache = RankCache {
        query: request.query.clone(),
        include_hidden: request.include_hidden,
        catalog: Arc::downgrade(&request.catalog),
        chunks: Vec::with_capacity(chunks.len()),
        #[cfg(test)]
        score_calls: 0,
    };
    let mut cache_budget = MAX_CACHED_RANKS;
    let mut previous = std::mem::take(&mut cache.chunks).into_iter();
    let score_chunk = |chunk: &SealedChunk,
                       prior: Option<ChunkRanks>,
                       matcher: &mut Matcher,
                       cancelled: &dyn Fn() -> bool| {
        let score = |index: usize, matcher: &mut Matcher| {
            let candidate = &chunk.candidates[index];
            if (!request.include_hidden && candidate.hidden) || !parsed.eligible(candidate) {
                return None;
            }
            let text = &chunk.haystacks[index];
            let start = if path_scope {
                0
            } else {
                chunk.basename_starts[index]
            };
            parsed.score(candidate, text.slice(start..), matcher)
        };
        if let Some(mut prior) = prior {
            if reuse == Some(Reuse::Narrower) {
                let mut interrupted = false;
                prior.rows.retain_mut(|(index, value)| {
                    if cancelled() {
                        interrupted = true;
                        return false;
                    }
                    if let Some(updated) = score(*index, matcher) {
                        *value = updated;
                        true
                    } else {
                        false
                    }
                });
                if interrupted {
                    return None;
                }
            }
            return Some(prior.rows);
        }
        let mut rows = Vec::new();
        for index in 0..chunk.candidates.len() {
            if cancelled() {
                return None;
            }
            if let Some(value) = score(index, matcher) {
                rows.push((index, value));
            }
        }
        Some(rows)
    };
    // Dispatch whole sealed chunks together. Every worker shares the
    // cancellation predicate, while each owns its matcher and rank buffer.
    let mut batch = Vec::with_capacity(8);
    for group in chunks.chunks(8) {
        if is_cancelled() {
            *cache = next_cache;
            return None;
        }
        let mut work = 0;
        for chunk in group {
            let prior = previous
                .next()
                .filter(|old| reuse.is_some() && Weak::ptr_eq(&old.source, &Arc::downgrade(chunk)));
            work += match &prior {
                Some(_) if reuse == Some(Reuse::Exact) => 0,
                Some(old) => old.rows.len(),
                None => chunk.candidates.len(),
            };
            batch.push((chunk, prior, Vec::new()));
        }
        #[cfg(test)]
        {
            next_cache.score_calls += work;
        }
        if work >= 8192 && group.len() > 1 && parsed.is_fuzzy() {
            thread_local! {
                static MATCHER: std::cell::RefCell<Matcher> =
                    std::cell::RefCell::new(Matcher::new(Config::DEFAULT.match_paths()));
            }
            let batch_result = search_pool().install(|| {
                batch.par_iter_mut().try_for_each(|(chunk, prior, rows)| {
                    *rows = MATCHER.with_borrow_mut(|matcher| {
                        score_chunk(chunk, prior.take(), matcher, &is_cancelled)
                    })?;
                    Some(())
                })
            });
            if batch_result.is_none() {
                *cache = next_cache;
                return None;
            }
        } else {
            for (chunk, prior, rows) in &mut batch {
                let Some(scored) = score_chunk(chunk, prior.take(), matcher, &is_cancelled) else {
                    *cache = next_cache;
                    return None;
                };
                *rows = scored;
            }
        }
        for (chunk, _, rows) in batch.drain(..) {
            if is_cancelled() {
                *cache = next_cache;
                return None;
            }
            for &(index, value) in &rows {
                let candidate = &chunk.candidates[index];
                if (overlay_entries.is_empty()
                    || !overlay_entries.contains_key(candidate.display.as_ref()))
                    && (reuse != Some(Reuse::Exact) || parsed.eligible(candidate))
                    && include_overlay(candidate, &is_cancelled)?
                {
                    matches.push((candidate, value));
                }
            }
            cache_budget = cache_budget.saturating_sub(rows.len());
            if cache_budget > 0 {
                next_cache.chunks.push(ChunkRanks {
                    source: Arc::downgrade(chunk),
                    rows,
                });
            }
        }
    }
    *cache = next_cache;
    let mut scratch = Vec::new();
    for path in overlay_order {
        if is_cancelled() {
            return None;
        }
        if let Some(Some(candidate)) = overlay_entries.get(path.as_ref())
            && include(candidate, &is_cancelled)?
        {
            let path = candidate.display.as_ref();
            let text = if path_scope {
                path
            } else {
                path.rsplit_once('/').map_or(path, |(_, name)| name)
            };
            let haystack = Utf32Str::new(text, &mut scratch);
            if let Some(score) = parsed.score(candidate, haystack, matcher) {
                matches.push((candidate, score));
            }
        }
    }

    let fuzzy = parsed.is_fuzzy();
    let rank = |left: &(&SearchCandidate, u32), right: &(&SearchCandidate, u32)| {
        right.1.cmp(&left.1).then_with(|| {
            if fuzzy {
                compare_fuzzy_display(&left.0.display, &right.0.display)
            } else {
                left.0.display.cmp(&right.0.display)
            }
        })
    };

    let mut hits = Vec::with_capacity(matches.len().min(PICKER_RESULT_LIMIT));
    let mut batch_len = PICKER_RESULT_LIMIT;
    let mut remaining = matches.as_mut_slice();
    loop {
        if is_cancelled() {
            return None;
        }
        let selected_len = remaining.len().min(batch_len);
        if selected_len < remaining.len() {
            remaining.select_nth_unstable_by(selected_len, rank);
        }
        if is_cancelled() {
            return None;
        }
        let (batch, rest) = remaining.split_at_mut(selected_len);
        batch.sort_unstable_by(rank);
        for (candidate, _) in batch {
            if is_cancelled() {
                return None;
            }
            let identity = accepts(candidate);
            if is_cancelled() {
                return None;
            }
            if let Some(identity) = identity {
                hits.push(picker_hit(&request.catalog.root, candidate, identity));
                if is_cancelled() {
                    return None;
                }
                if hits.len() == PICKER_RESULT_LIMIT {
                    return Some(hits);
                }
            }
        }
        if rest.is_empty() {
            return Some(hits);
        }
        remaining = rest;
        batch_len = batch_len.saturating_mul(2);
    }
}

fn picker_hit(root: &Arc<Path>, candidate: &SearchCandidate, identity: FileIdentity) -> PickerHit {
    PickerHit {
        display: candidate.display.to_string(),
        target: PickerTarget {
            root: Arc::clone(root),
            path: TreePath::parse(&candidate.display),
            kind: candidate.kind,
            identity,
        },
    }
}

#[derive(Debug, Clone)]
pub(super) struct ActivePicker {
    pub pane_id: PaneId,
    pub request_id: Option<u64>,
    pub root: PathBuf,
    pub query: String,
    pub include_hidden: bool,
    pub other_roots: Vec<(PaneId, PathBuf, bool)>,
}

impl ActivePicker {
    pub fn owner(&self, root: &Path) -> Option<(PaneId, bool)> {
        if root == self.root {
            return Some((self.pane_id, self.include_hidden));
        }
        workspace_query(&self.query)?;
        self.other_roots
            .iter()
            .find(|(_, path, _)| path == root)
            .map(|(id, _, hidden)| (*id, *hidden))
    }
    pub fn refresh(&self, catalogs: &CatalogService, worker: &PickerSearchWorker) {
        let Some(id) = self.request_id else { return };
        let Some(local) = catalogs.get_for(self.pane_id, &self.root) else {
            worker.source_unavailable(self.pane_id, id, &self.query);
            return;
        };
        let mut sources = vec![(local, self.include_hidden)];
        if workspace_query(&self.query).is_some() {
            for (pane, root, hidden) in &self.other_roots {
                if !sources
                    .iter()
                    .any(|(catalog, _)| catalog.root.as_ref() == root)
                    && let Some(catalog) = catalogs.get_for(*pane, root)
                {
                    sources.push((catalog, *hidden));
                }
            }
        }
        worker.request_scope(self.pane_id, id, &self.query, sources);
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use crate::queue_stats::QueueGauge;

    use super::*;

    fn catalog(candidates: Vec<SearchCandidate>) -> Arc<SearchCatalog> {
        let candidates = candidates
            .into_iter()
            .map(|mut candidate| {
                if candidate.identity.is_none() {
                    candidate.identity = Some(FileIdentity { volume: 0, file: 0 });
                }
                candidate
            })
            .collect::<Vec<_>>();
        let dir_index = candidates
            .iter()
            .filter(|candidate| candidate.kind == EntryKind::Dir)
            .map(|candidate| candidate.display.clone())
            .collect();
        Arc::new(SearchCatalog {
            root: Arc::from(PathBuf::new()),
            source: OnceLock::new(),
            #[cfg(feature = "sqlite-index-prototype")]
            prototype: None,
            failed: AtomicBool::new(false),
            complete: AtomicBool::new(true),
            coverage_complete: AtomicBool::new(true),
            chunks: Mutex::new(vec![SealedChunk::new(candidates)]),
            dir_index: Mutex::new(dir_index),
            overlay: Mutex::new(Arc::new(CatalogOverlay::default())),
            cancel: AtomicBool::new(false),
        })
    }

    fn file(path: &str) -> SearchCandidate {
        let mut candidate = SearchCandidate::new(path.to_owned(), EntryKind::File, false);
        candidate.identity = Some(FileIdentity { volume: 0, file: 0 });
        candidate
    }

    fn searched(catalog: &Arc<SearchCatalog>, query: &str, include_hidden: bool) -> Vec<PickerHit> {
        let mut matcher = Matcher::new(Config::DEFAULT.match_paths());
        let request = SearchRequest {
            generation: 0,
            pane_id: PaneId::new(1),
            request_id: 0,
            query: query.to_owned(),
            include_hidden,
            catalog: Arc::clone(catalog),
        };
        run_search(
            &request,
            &Query::parse(&request.query).unwrap(),
            &mut matcher,
            || false,
            |candidate| candidate.identity.clone(),
        )
        .unwrap()
    }

    fn matched(candidates: Vec<SearchCandidate>, query: &str, include_hidden: bool) -> Vec<String> {
        searched(&catalog(candidates), query, include_hidden)
            .into_iter()
            .map(|hit| hit.display)
            .collect()
    }

    #[test]
    fn basename_matches_by_default_and_path_prefix_opts_in() {
        let candidates = vec![
            file("foo/other.txt"),
            file("docs/foo.txt"),
            file("bar/baz.txt"),
        ];
        let unicode = vec![file("Cafe\u{301}/報告.txt")];
        assert_eq!(matched(unicode, "報告", true), ["Cafe\u{301}/報告.txt"]);
        let basename_matches = matched(candidates.clone(), "foo", true);
        assert_eq!(basename_matches, ["docs/foo.txt"]);
        let mut path_matches = matched(candidates, "path:foo", true);
        path_matches.sort();
        assert_eq!(path_matches, ["docs/foo.txt", "foo/other.txt"]);
    }

    #[test]
    fn plain_path_fuzzy_search_normalizes_separators_without_rewriting_explicit_modes() {
        let candidates = vec![
            file("src/main.rs"),
            file("src/domain/main.rs"),
            file("tests/main.rs"),
            file("src/lib.rs"),
            file("docs/two words.txt"),
            file("docs/!note.txt"),
        ];
        let result = matched(candidates.clone(), "src/ma", true);
        assert_eq!(result.first().map(String::as_str), Some("src/main.rs"));
        assert!(result.contains(&"src/domain/main.rs".into()));
        assert!(!result.contains(&"tests/main.rs".into()));
        assert_eq!(matched(candidates.clone(), r"src\ma", true), result);
        assert_eq!(
            matched(candidates.clone(), "exact:src/main.rs", true),
            Vec::<String>::new()
        );
        assert_eq!(
            matched(candidates.clone(), "path:exact:src/main.rs", true),
            ["src/main.rs"]
        );
        assert_eq!(
            matched(candidates.clone(), r"path:re:^src/main\.rs$", true),
            ["src/main.rs"]
        );
        assert_eq!(
            matched(candidates.clone(), r"two\ words", true),
            ["docs/two words.txt"]
        );
        assert_eq!(matched(candidates, r"\!note", true), ["docs/!note.txt"]);
    }

    #[test]
    fn first_slash_rescans_basename_misses_and_subsequent_path_extension_reuses_cache() {
        let catalog = catalog(vec![
            file("src/main.rs"),
            file("other/src.txt"),
            file("src/lib.rs"),
        ]);
        let mut request = SearchRequest {
            generation: 0,
            pane_id: PaneId::new(1),
            request_id: 0,
            query: "src".into(),
            include_hidden: true,
            catalog: catalog.clone(),
        };
        let mut cache = RankCache::default();
        let mut matcher = Matcher::new(Config::DEFAULT.match_paths());
        let mut search = |request: &SearchRequest, cache: &mut RankCache| {
            run_search_cached(
                request,
                &Query::parse(&request.query).unwrap(),
                &mut matcher,
                cache,
                || false,
                |candidate| candidate.identity.clone(),
            )
            .unwrap()
        };
        assert_eq!(search(&request, &mut cache)[0].display, "other/src.txt");
        request.query.push('/');
        assert_eq!(search(&request, &mut cache).len(), 2);
        assert_eq!(cache.score_calls, 3);
        request.query.push_str("ma");
        assert_eq!(search(&request, &mut cache)[0].display, "src/main.rs");
        assert_eq!(cache.score_calls, 2);
        assert_eq!(
            search(&request, &mut cache),
            searched(&catalog, &request.query, true)
        );
        assert_eq!(cache.score_calls, 0);
    }

    #[test]
    fn removed_directory_prefixes_filter_sealed_and_overlay_paths_exactly() {
        let c = catalog(vec![
            file("deleted/child.txt"),
            file("src/日本語 folder/child.txt"),
            file("src/日本語 folderish/keep.txt"),
            file("src-copy/keep.txt"),
            file("keep/sibling.txt"),
        ]);
        {
            let mut overlay = c.overlay.lock().unwrap();
            let overlay = Arc::make_mut(&mut overlay);
            overlay
                .removed_directories
                .extend((0..512).map(|index| format!("unused-{index}").into_boxed_str()));
            overlay.removed_directories.insert("deleted".into());
            overlay
                .removed_directories
                .insert("src/日本語 folder".into());
            for path in ["deleted/overlay.txt", "src/日本語 folderish/overlay.txt"] {
                overlay.entries.insert(path.into(), Some(file(path)));
                overlay.order.push(path.into());
            }
        }

        let mut results = searched(&c, "under:.", true)
            .into_iter()
            .map(|hit| hit.display)
            .collect::<Vec<_>>();
        results.sort();
        assert_eq!(
            results,
            [
                "keep/sibling.txt",
                "src-copy/keep.txt",
                "src/日本語 folderish/keep.txt",
                "src/日本語 folderish/overlay.txt",
            ]
        );
    }

    #[test]
    fn directory_scope_is_component_exact_and_does_not_expand_the_catalog() {
        let c = catalog(vec![
            file("root.txt"),
            file("src/a.txt"),
            file("src/日本語 folder/b.txt"),
            file("src-copy/a.txt"),
        ]);
        let added = "src/new.txt";
        {
            let mut overlay = c.overlay.lock().unwrap();
            let overlay = Arc::make_mut(&mut overlay);
            overlay.entries.insert(added.into(), Some(file(added)));
            overlay.order.push(added.into());
        }
        let hits = |query: &str| {
            let mut names = searched(&c, query, false)
                .into_iter()
                .map(|h| h.display)
                .collect::<Vec<_>>();
            names.sort();
            names
        };
        assert_eq!(hits("in:."), ["root.txt"]);
        assert_eq!(hits("in:src ext:txt"), ["src/a.txt", "src/new.txt"]);
        assert_eq!(
            hits("under:src glob:?.txt"),
            ["src/a.txt", "src/日本語 folder/b.txt"]
        );
        assert_eq!(
            hits(r#"in:"src\日本語 folder" b"#),
            ["src/日本語 folder/b.txt"]
        );
        assert!(hits("under:sr").is_empty());
    }
    #[test]
    fn explicit_modes_and_attributes_apply_to_catalog_and_overlay() {
        let c = catalog(vec![
            file("src/資料.txt"),
            file("src/資料1.TXT"),
            file("src/資料.md"),
            file("no.bin"),
        ]);
        {
            let mut overlay = c.overlay.lock().unwrap();
            let overlay = Arc::make_mut(&mut overlay);
            overlay
                .entries
                .insert("報告 doc.txt".into(), Some(file("報告 doc.txt")));
            overlay.order.push("報告 doc.txt".into());
        }
        let hits = |query: &str| {
            searched(&c, query, false)
                .into_iter()
                .map(|h| h.display)
                .collect::<Vec<_>>()
        };
        assert_eq!(hits("exact:資料.txt"), ["src/資料.txt"]);
        assert_eq!(hits("kind:file ext:txt glob:資料?.*"), ["src/資料1.TXT"]);
        assert_eq!(hits("path:contains:src/資料1"), ["src/資料1.TXT"]);
        assert_eq!(hits(r"ext:md,txt re:^報告 .*\.txt$"), ["報告 doc.txt"]);
        assert_eq!(hits("資料 ext:md"), ["src/資料.md"]);
        assert!(hits("kind:dir ext:txt").is_empty());
    }
    #[test]
    fn whitespace_tokens_all_must_match() {
        let results = matched(
            vec![
                file("src/main.rs"),
                file("src/lib.rs"),
                file("tests/main.rs"),
            ],
            "path:src main",
            true,
        );
        assert_eq!(results, ["src/main.rs"]);
    }

    #[test]
    fn lowercase_fuzzy_is_insensitive_but_uppercase_fuzzy_is_sensitive() {
        let files = vec![file("Foo.txt"), file("foo.txt"), file("FOO.txt")];
        assert_eq!(matched(files.clone(), "foo", true).len(), 3);
        assert_eq!(matched(files.clone(), "Foo", true), ["Foo.txt"]);
        assert_eq!(matched(files.clone(), "FOO", true), ["FOO.txt"]);
        assert!(matched(files, "fOo", true).is_empty());
    }

    #[test]
    fn path_fuzzy_smart_case_includes_dot_paths() {
        let files = vec![
            file("Src/.Config/file.txt"),
            file("src/.config/file.txt"),
            file("src/Config/file.txt"),
        ];
        assert_eq!(
            matched(files.clone(), "path:Src/.Config", true),
            ["Src/.Config/file.txt"]
        );
        assert!(matched(files, "path:SRC/.Config", true).is_empty());
    }

    #[test]
    fn explicit_patterns_use_smart_case_without_applying_it_to_attributes() {
        let files = vec![file("Foo.TXT"), file("foo.txt"), file("FOO.txt")];
        assert_eq!(matched(files.clone(), "contains:foo", true).len(), 3);
        assert_eq!(matched(files.clone(), "contains:Foo", true), ["Foo.TXT"]);
        assert_eq!(matched(files.clone(), "glob:Foo.*", true), ["Foo.TXT"]);
        assert_eq!(matched(files.clone(), "exact:Foo.TXT", true), ["Foo.TXT"]);
        assert_eq!(matched(files.clone(), r"re:^Foo\.", true), ["Foo.TXT"]);
        assert_eq!(matched(files, "ext:TXT foo", true).len(), 3);
    }

    #[test]
    fn hidden_candidates_are_filtered_unless_requested() {
        let candidates = vec![
            SearchCandidate::new("visible.txt".to_owned(), EntryKind::File, false),
            SearchCandidate::new(".hidden.txt".to_owned(), EntryKind::File, true),
        ];
        assert_eq!(matched(candidates.clone(), "under:.", false).len(), 1);
        assert_eq!(matched(candidates.clone(), "under:.", true).len(), 2);
        assert!(matched(candidates, "hidden", false).is_empty());
    }

    #[test]
    fn fuzzy_ties_prefer_shorter_displayed_path_before_lexical_order() {
        let results = matched(
            vec![file("a/alpha-long.txt"), file("z/alpha.txt")],
            "alpha",
            true,
        );
        assert_eq!(results, ["z/alpha.txt", "a/alpha-long.txt"]);
    }

    #[test]
    fn parallel_fuzzy_scan_ranks_late_strong_match_and_cached_results_match_fresh() {
        let catalog = catalog(Vec::new());
        for batch in 0..3 {
            catalog.append_build_batch(
                (0..4096)
                    .map(|index| file(&format!("weak-{batch}-{index:04}-a-l-p-h-a.txt")))
                    .collect(),
            );
        }
        catalog.append_build_batch(vec![file("alpha.txt")]);
        let mut request = SearchRequest {
            generation: 0,
            pane_id: PaneId::new(1),
            request_id: 0,
            query: "alph".into(),
            include_hidden: true,
            catalog: catalog.clone(),
        };
        let mut matcher = Matcher::new(Config::DEFAULT.match_paths());
        let mut cache = RankCache::default();
        let first = run_search_cached(
            &request,
            &Query::parse(&request.query).unwrap(),
            &mut matcher,
            &mut cache,
            || false,
            |candidate| candidate.identity.clone(),
        )
        .unwrap();
        assert_eq!(first[0].display, "alpha.txt");

        request.query.push('a');
        let cached = run_search_cached(
            &request,
            &Query::parse(&request.query).unwrap(),
            &mut matcher,
            &mut cache,
            || false,
            |candidate| candidate.identity.clone(),
        )
        .unwrap();
        let fresh = run_search(
            &request,
            &Query::parse(&request.query).unwrap(),
            &mut matcher,
            || false,
            |candidate| candidate.identity.clone(),
        )
        .unwrap();
        assert_eq!(cached, fresh);
    }

    #[test]
    fn equal_scores_break_ties_by_path_ascending() {
        // 同一basename・同一構造→同点。path昇順で決定的に並ぶ。
        let results = matched(
            vec![file("z/item.txt"), file("a/item.txt"), file("m/item.txt")],
            "item.txt",
            true,
        );
        assert_eq!(results, ["a/item.txt", "m/item.txt", "z/item.txt"]);
    }

    #[test]
    fn empty_query_returns_no_results_and_explicit_scope_returns_bounded_rows() {
        let candidates = (0..(PICKER_RESULT_LIMIT + 50))
            .map(|index| file(&format!("item-{index:04}.txt")))
            .collect::<Vec<_>>();
        assert!(matched(candidates.clone(), "", true).is_empty());
        assert!(matched(candidates.clone(), "  ", true).is_empty());
        let results = matched(candidates, "under:.", true);
        assert_eq!(results.len(), PICKER_RESULT_LIMIT);
        assert_eq!(results[0], "item-0000.txt");
        assert_eq!(results[1], "item-0001.txt");
    }

    #[test]
    fn limited_fuzzy_results_match_full_score_and_path_sort() {
        for count in [
            PICKER_RESULT_LIMIT - 1,
            PICKER_RESULT_LIMIT,
            PICKER_RESULT_LIMIT + 1,
            250,
        ] {
            let candidates = (0..count)
                .rev()
                .map(|index| {
                    if index % 5 == 0 {
                        file(&format!("{index:04}/i_t_e_m.txt"))
                    } else {
                        file(&format!("{index:04}/item.txt"))
                    }
                })
                .collect::<Vec<_>>();
            let pattern = Pattern::parse("item", CaseMatching::Ignore, Normalization::Smart);
            let mut matcher = Matcher::new(Config::DEFAULT.match_paths());
            let mut expected = candidates
                .iter()
                .filter_map(|candidate| {
                    let (_, name) = candidate.display.rsplit_once('/').unwrap();
                    let haystack = Utf32String::from(name);
                    pattern
                        .score(haystack.slice(..), &mut matcher)
                        .map(|score| (candidate.display.to_string(), score))
                })
                .collect::<Vec<_>>();
            assert_eq!(expected.len(), count);
            assert!(expected.iter().any(|(_, score)| *score != expected[0].1));
            expected.sort_by(|left, right| right.1.cmp(&left.1).then_with(|| left.0.cmp(&right.0)));
            expected.truncate(PICKER_RESULT_LIMIT);
            assert_eq!(
                matched(candidates, "item", true),
                expected
                    .into_iter()
                    .map(|(path, _)| path)
                    .collect::<Vec<_>>()
            );
        }
    }

    #[test]
    fn cached_plain_prefix_rescores_only_previous_matches_and_rechecks_access() {
        let candidates = (0..1_000)
            .map(|i| file(&format!("other-{i:04}.txt")))
            .chain((0..200).map(|i| file(&format!("items-{i:04}.txt"))))
            .collect::<Vec<_>>();
        let catalog = catalog(candidates);
        let mut matcher = Matcher::new(Config::DEFAULT.match_paths());
        let mut cache = RankCache::default();
        let mut request = SearchRequest {
            generation: 0,
            pane_id: PaneId::new(1),
            request_id: 0,
            query: "items".into(),
            include_hidden: true,
            catalog: catalog.clone(),
        };
        let mut search = |request: &SearchRequest, cache: &mut RankCache, accepted: bool| {
            run_search_cached(
                request,
                &Query::parse(&request.query).unwrap(),
                &mut matcher,
                cache,
                || false,
                |_| accepted.then_some(FileIdentity { volume: 0, file: 0 }),
            )
            .unwrap()
        };
        let first = search(&request, &mut cache, true);
        assert_eq!(cache.score_calls, 1_200);
        assert_eq!(first.len(), PICKER_RESULT_LIMIT);
        // Cache all name matches, not just the displayed top 100.
        assert_eq!(cache.chunks[0].rows.len(), 200);
        assert!(search(&request, &mut cache, false).is_empty());
        assert_eq!(cache.score_calls, 0);
        assert_eq!(search(&request, &mut cache, true), first);
        assert_eq!(cache.score_calls, 0);

        request.query.push_str("0199");
        let narrowed = search(&request, &mut cache, true);
        assert_eq!(cache.score_calls, 200);
        assert_eq!(narrowed, searched(&catalog, &request.query, true));
        assert_eq!(narrowed[0].display, "items-0199.txt");

        // A broader query, explicit operator, different hidden policy,
        // or replacement catalog must not accidentally omit candidates.
        request.query = "item".into();
        assert_eq!(
            search(&request, &mut cache, true),
            searched(&catalog, "item", true)
        );
        assert_eq!(cache.score_calls, 1_200);
        request.query = "exact:items-0199.txt".into();
        assert_eq!(
            search(&request, &mut cache, true),
            searched(&catalog, &request.query, true)
        );
        assert_eq!(cache.score_calls, 1_200);
        request.include_hidden = false;
        let _ = search(&request, &mut cache, true);
        assert_eq!(cache.score_calls, 1_200);
    }

    #[test]
    fn interrupted_prefix_cache_refines_completed_chunks_and_ignores_replacements() {
        let initial = (0..10)
            .map(|row| {
                if row == 0 {
                    file("item-0-keep.txt")
                } else {
                    file(&format!("other-0-{row}.txt"))
                }
            })
            .collect();
        let source = catalog(initial);
        for chunk in 1..9 {
            let entries = (0..10)
                .map(|row| {
                    if row == 0 {
                        file(&format!("item-{chunk}-keep.txt"))
                    } else {
                        file(&format!("other-{chunk}-{row}.txt"))
                    }
                })
                .collect();
            source.append_build_batch(entries);
        }
        let mut matcher = Matcher::new(Config::DEFAULT.match_paths());
        let mut cache = RankCache::default();
        let mut request = SearchRequest {
            generation: 0,
            pane_id: PaneId::new(1),
            request_id: 0,
            query: "item".into(),
            include_hidden: true,
            catalog: source.clone(),
        };
        let checks = std::sync::atomic::AtomicUsize::new(0);
        let cancel_at = 1 + 1 + 8 * 10 + 8 + 1;
        assert!(
            run_search_cached(
                &request,
                &Query::parse(&request.query).unwrap(),
                &mut matcher,
                &mut cache,
                || checks.fetch_add(1, Ordering::Relaxed) + 1 == cancel_at,
                |candidate| candidate.identity.clone(),
            )
            .is_none()
        );
        assert_eq!(checks.load(Ordering::Relaxed), cancel_at);
        assert_eq!(cache.chunks.len(), 8);

        request.query = "item-0".into();
        let narrowed = run_search_cached(
            &request,
            &Query::parse(&request.query).unwrap(),
            &mut matcher,
            &mut cache,
            || false,
            |candidate| candidate.identity.clone(),
        )
        .unwrap();
        assert_eq!(narrowed, searched(&source, "item-0", true));
        assert_eq!(cache.score_calls, 18);

        let replacement = catalog(vec![file("item-0-replacement.txt")]);
        request.catalog = replacement.clone();
        let replaced = run_search_cached(
            &request,
            &Query::parse(&request.query).unwrap(),
            &mut matcher,
            &mut cache,
            || false,
            |candidate| candidate.identity.clone(),
        )
        .unwrap();
        assert_eq!(replaced, searched(&replacement, "item-0", true));
        assert_eq!(cache.score_calls, 1);

        {
            let mut overlay = replacement.overlay.lock().unwrap();
            let overlay = Arc::make_mut(&mut overlay);
            overlay
                .entries
                .insert("item-0-replacement.txt".into(), None);
            overlay.order.push("item-0-replacement.txt".into());
            overlay.entries.insert(
                "item-0-overlay.txt".into(),
                Some(file("item-0-overlay.txt")),
            );
            overlay.order.push("item-0-overlay.txt".into());
        }
        let changed = run_search_cached(
            &request,
            &Query::parse(&request.query).unwrap(),
            &mut matcher,
            &mut cache,
            || false,
            |candidate| candidate.identity.clone(),
        )
        .unwrap();
        assert_eq!(changed, searched(&replacement, "item-0", true));
        assert_eq!(changed[0].display, "item-0-overlay.txt");
    }

    #[test]
    fn cached_scores_respect_appended_chunks_and_overlay_mutations() {
        let catalog = catalog(vec![file("item-a.txt"), file("item-b.txt")]);
        let mut cache = RankCache::default();
        let mut matcher = Matcher::new(Config::DEFAULT.match_paths());
        let request = SearchRequest {
            generation: 0,
            pane_id: PaneId::new(1),
            request_id: 0,
            query: "item".into(),
            include_hidden: false,
            catalog: catalog.clone(),
        };
        let mut search = |cache: &mut RankCache| {
            run_search_cached(
                &request,
                &Query::parse(&request.query).unwrap(),
                &mut matcher,
                cache,
                || false,
                |candidate| candidate.identity.clone(),
            )
            .unwrap()
        };
        let first = search(&mut cache);
        assert_eq!(cache.score_calls, 2);
        catalog.append_build_batch(vec![file("item-c.txt")]);
        {
            let mut overlay = catalog.overlay.lock().unwrap();
            let overlay = Arc::make_mut(&mut overlay);
            overlay.entries.insert("item-a.txt".into(), None);
            overlay.order.push("item-a.txt".into());
        }
        let changed = search(&mut cache);
        assert_eq!(cache.score_calls, 1);
        assert_eq!(changed, searched(&catalog, "item", false));
        assert!(changed.iter().all(|hit| hit.display != "item-a.txt"));
        assert!(changed.iter().any(|hit| hit.display == "item-c.txt"));
        Arc::make_mut(&mut catalog.overlay.lock().unwrap())
            .entries
            .clear();
        let restored = search(&mut cache);
        assert_eq!(cache.score_calls, 0);
        assert_eq!(restored, searched(&catalog, "item", false));
        assert!(first.iter().all(|hit| restored.contains(hit)));
    }

    #[test]
    fn identical_local_catalog_updates_do_not_cancel_the_running_query() {
        let (tx, _rx) = mpsc::channel();
        let worker =
            PickerSearchWorker::new(CountingSender::new(tx, Arc::new(QueueGauge::new()))).unwrap();
        let catalog = catalog(vec![file("item.txt")]);
        let pane = PaneId::new(1);
        worker.request(pane, 1, "item".into(), false, catalog.clone());
        let first = worker.generation.load(Ordering::Acquire);
        worker.request(pane, 1, "item".into(), false, catalog.clone());
        assert_eq!(worker.generation.load(Ordering::Acquire), first);
        worker.request(pane, 2, "item".into(), false, catalog.clone());
        let replaced = worker.generation.load(Ordering::Acquire);
        assert!(replaced > first);
        worker.invalidate_pending();
        worker.request(pane, 2, "item".into(), false, catalog);
        assert!(worker.generation.load(Ordering::Acquire) > replaced + 1);
    }

    #[test]
    fn rejected_rows_across_ranked_batches_preserve_tie_order_and_limit() {
        let candidates = (0..500)
            .rev()
            .map(|index| file(&format!("dir-{index:04}/item.txt")))
            .collect::<Vec<_>>();
        let catalog = catalog(candidates);
        let request = SearchRequest {
            generation: 0,
            pane_id: PaneId::new(1),
            request_id: 0,
            query: "item.txt".to_owned(),
            include_hidden: true,
            catalog,
        };
        let mut matcher = Matcher::new(Config::DEFAULT.match_paths());
        let results = run_search(
            &request,
            &Query::parse(&request.query).unwrap(),
            &mut matcher,
            || false,
            |candidate| {
                let index = candidate
                    .display
                    .split('/')
                    .next()
                    .unwrap()
                    .strip_prefix("dir-")
                    .unwrap()
                    .parse::<usize>()
                    .unwrap();
                (index % 2 == 1).then_some(FileIdentity { volume: 0, file: 0 })
            },
        )
        .unwrap();

        let expected = (1..=PICKER_RESULT_LIMIT * 2)
            .step_by(2)
            .map(|index| format!("dir-{index:04}/item.txt"))
            .collect::<Vec<_>>();
        assert_eq!(results.len(), PICKER_RESULT_LIMIT);
        assert_eq!(
            results
                .into_iter()
                .map(|hit| hit.display)
                .collect::<Vec<_>>(),
            expected
        );
    }

    #[test]
    fn delayed_first_catalog_cannot_bind_replacement_of_the_panes_opened_root() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        std::fs::create_dir(&root).unwrap();
        let opened = fyler_fsops::catalog::current_root_identity(&root).unwrap();
        std::fs::rename(&root, dir.path().join("old")).unwrap();
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("unrelated.txt"), "test").unwrap();
        let replacement = fyler_fsops::catalog::current_root_identity(&root).unwrap();
        let (tx, rx) = mpsc::channel();
        let mut service = CatalogService::new(CountingSender::new(tx, Arc::new(QueueGauge::new())));
        let [first, fresh] = [1, 2].map(PaneId::new);
        service.register_pane(first, root.clone(), Some(opened), false);
        let old = service.get_for(first, &root).unwrap();
        let event = rx.recv_timeout(Duration::from_secs(3)).unwrap();
        assert!(matches!(
            event,
            AppEvent::CatalogChanged { error: Some(_), .. }
        ));
        assert!(old.failed.load(Ordering::Acquire));
        assert!(old.chunks().is_empty());
        // A new, explicitly bound pane at the same spelling gets a separate
        // catalog; its rows, size and selection never flow to the first.
        service.register_pane(fresh, root.clone(), Some(replacement), false);
        let new = service.get_for(fresh, &root).unwrap();
        assert!(!Arc::ptr_eq(&old, &new));
        assert!(!old.owns(&new.root));
        assert!(new.readable());
        service.register_pane(first, root.clone(), None, false);
        assert!(service.get_for(first, &root).is_none());
        assert!(service.get_for(fresh, &root).is_some());
    }

    #[test]
    fn catalog_is_shared_until_the_last_pane_leaves_the_root() {
        let gauge = Arc::new(QueueGauge::new());
        let (tx, _rx) = mpsc::channel();
        let mut service = CatalogService::new(CountingSender::new(tx, gauge));
        let root = PathBuf::from("shared-root");
        let catalog = catalog(Vec::new());
        let key = RootKey {
            path: root.clone(),
            identity: FileIdentity { volume: 2, file: 3 },
        };
        service.catalogs.insert(key.clone(), Arc::clone(&catalog));
        service.pane_roots.insert(PaneId::new(1), key.clone());
        service.pane_roots.insert(PaneId::new(2), key);

        service.remove_pane(PaneId::new(1));
        assert!(service.get_for(PaneId::new(2), &root).is_some());
        assert!(!catalog.cancel.load(Ordering::Relaxed));

        service.remove_pane(PaneId::new(2));
        assert!(service.catalogs.is_empty());
        assert!(catalog.cancel.load(Ordering::Relaxed));
    }
    #[test]
    fn parent_catalog_is_retained_for_child_navigation_and_reused_on_return() {
        let gauge = Arc::new(QueueGauge::new());
        let (tx, _rx) = mpsc::channel();
        let mut service = CatalogService::new(CountingSender::new(tx, gauge));
        let pane = PaneId::new(1);
        let parent = PathBuf::from("parent");
        let child = parent.join("child");
        let parent_key = RootKey {
            path: parent.clone(),
            identity: FileIdentity { volume: 2, file: 3 },
        };
        let parent_catalog = catalog(Vec::new());
        service
            .catalogs
            .insert(parent_key.clone(), Arc::clone(&parent_catalog));
        service.pane_roots.insert(pane, parent_key.clone());

        service.register_pane(
            pane,
            child.clone(),
            Some(FileIdentity { volume: 2, file: 4 }),
            true,
        );
        assert!(service.catalogs.contains_key(&parent_key));
        assert!(!parent_catalog.cancel.load(Ordering::Acquire));

        service.register_pane(
            pane,
            parent.clone(),
            Some(FileIdentity { volume: 2, file: 3 }),
            false,
        );
        assert!(Arc::ptr_eq(
            &parent_catalog,
            &service.get_for(pane, &parent).unwrap()
        ));
        assert!(service.catalogs.contains_key(&parent_key));
        assert!(!parent_catalog.cancel.load(Ordering::Acquire));
    }

    #[test]
    fn replaced_parent_identity_is_not_reused_after_child_navigation() {
        let gauge = Arc::new(QueueGauge::new());
        let (tx, _rx) = mpsc::channel();
        let mut service = CatalogService::new(CountingSender::new(tx, gauge));
        let pane = PaneId::new(1);
        let parent = PathBuf::from("parent");
        let parent_key = RootKey {
            path: parent.clone(),
            identity: FileIdentity { volume: 2, file: 3 },
        };
        let parent_catalog = catalog(Vec::new());
        service
            .catalogs
            .insert(parent_key.clone(), Arc::clone(&parent_catalog));
        service.pane_roots.insert(pane, parent_key.clone());

        service.register_pane(
            pane,
            parent.join("child"),
            Some(FileIdentity { volume: 2, file: 4 }),
            true,
        );
        service.register_pane(
            pane,
            parent.clone(),
            Some(FileIdentity { volume: 2, file: 5 }),
            false,
        );

        assert!(!service.catalogs.contains_key(&parent_key));
        assert!(parent_catalog.cancel.load(Ordering::Acquire));
        assert_ne!(
            service.pane_roots.get(&pane).unwrap().identity,
            parent_key.identity
        );
    }

    #[test]
    fn child_projection_rebases_paths_and_preserves_hidden_coverage() {
        let temp = tempfile::tempdir().unwrap();
        let parent = temp.path();
        let child = parent.join("child");
        std::fs::create_dir(&child).unwrap();
        let file_path = child.join("file.txt");
        std::fs::write(&file_path, "contents").unwrap();
        let child_identity = fyler_fsops::catalog::current_root_identity(&child).unwrap();
        let file_identity = fyler_fsops::catalog::current_candidate_identity(
            parent,
            "child/file.txt",
            EntryKind::File,
            true,
        )
        .unwrap();
        let mut child_candidate = SearchCandidate::new("child".to_owned(), EntryKind::Dir, false);
        child_candidate.identity = Some(child_identity.clone());
        let mut file_candidate =
            SearchCandidate::new("child/file.txt".to_owned(), EntryKind::File, true);
        file_candidate.identity = Some(file_identity);
        let mut catalog = SearchCatalog::new(parent);
        catalog.source =
            OnceLock::from(fyler_fsops::catalog::current_root_identity(parent).unwrap());
        catalog.append_build_batch(vec![child_candidate, file_candidate]);
        catalog.complete.store(true, Ordering::Release);

        assert!(catalog.child_snapshot(&child, &child_identity).is_none());
        catalog.coverage_complete.store(true, Ordering::Release);
        let projected = catalog.child_snapshot(&child, &child_identity).unwrap();
        assert_eq!(projected.len(), 1);
        assert_eq!(projected[0].display.as_ref(), "file.txt");
        assert!(projected[0].hidden);

        let changed_directory = child.join("nested");
        std::fs::create_dir(&changed_directory).unwrap();
        catalog.update_overlay(parent, &BTreeSet::from([changed_directory]));
        assert!(catalog.child_snapshot(&child, &child_identity).is_none());
    }
    #[test]
    fn build_batch_directory_is_tombstoned_through_dir_index() {
        let root = tempfile::tempdir().unwrap();
        let catalog = Arc::new(SearchCatalog::new(root.path()));
        catalog.append_build_batch(vec![
            SearchCandidate::new("built-dir".to_owned(), EntryKind::Dir, false),
            SearchCandidate::new("built-dir/child".to_owned(), EntryKind::File, false),
        ]);

        catalog.update_overlay(
            root.path(),
            &[root.path().join("built-dir")].into_iter().collect(),
        );

        for query in ["under:.", "built"] {
            assert!(searched(&catalog, query, true).is_empty());
        }
    }

    #[test]
    fn overlay_create_update_delete_and_rename_affect_real_search() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("old.txt"), b"x").unwrap();
        std::fs::rename(root.path().join("old.txt"), root.path().join("renamed.txt")).unwrap();
        std::fs::write(root.path().join("created.txt"), b"x").unwrap();
        std::fs::create_dir(root.path().join("updated.txt")).unwrap();
        std::fs::create_dir(root.path().join("nested")).unwrap();
        std::fs::write(root.path().join("nested/created.txt"), b"x").unwrap();
        let catalog = catalog(vec![
            file("untouched.txt"),
            file("old.txt"),
            file("deleted.txt"),
            file("updated.txt"),
        ]);
        catalog.update_overlay(
            root.path(),
            &[
                "old.txt",
                "renamed.txt",
                "created.txt",
                "deleted.txt",
                "updated.txt",
                "nested/created.txt",
            ]
            .into_iter()
            .map(|path| root.path().join(path))
            .collect(),
        );

        let hits = searched(&catalog, "under:.", false);
        assert_eq!(
            hits.iter()
                .map(|hit| hit.display.as_str())
                .collect::<Vec<_>>(),
            [
                "untouched.txt",
                "created.txt",
                "nested/created.txt",
                "renamed.txt",
                "updated.txt"
            ]
        );
        assert_eq!(hits[4].target.kind, EntryKind::Dir);
        for (query, expected, kind) in [
            ("path:nested created", "nested/created.txt", EntryKind::File),
            ("renamed", "renamed.txt", EntryKind::File),
            ("updated", "updated.txt", EntryKind::Dir),
        ] {
            let hits = searched(&catalog, query, false);
            assert_eq!(hits.len(), 1);
            assert_eq!(hits[0].display, expected);
            assert_eq!(hits[0].target.kind, kind);
        }
        assert_eq!(searched(&catalog, "created", false).len(), 2);
        for query in ["old", "deleted"] {
            assert!(searched(&catalog, query, false).is_empty());
        }
        assert!(searched(&catalog, "nested", false).is_empty());
    }

    #[test]
    fn overlay_hidden_policy_does_not_restore_shadowed_chunk_entries() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join(".hidden.txt"), b"x").unwrap();
        std::fs::write(root.path().join("visible.txt"), b"x").unwrap();
        let catalog = catalog(vec![file(".hidden.txt")]);
        catalog.update_overlay(
            root.path(),
            &[
                root.path().join(".hidden.txt"),
                root.path().join("visible.txt"),
            ]
            .into_iter()
            .collect(),
        );

        for query in ["under:.", "txt"] {
            let visible = searched(&catalog, query, false);
            assert_eq!(visible.len(), 1);
            assert_eq!(visible[0].display, "visible.txt");
            let mut all = searched(&catalog, query, true)
                .into_iter()
                .map(|hit| hit.display)
                .collect::<Vec<_>>();
            all.sort();
            assert_eq!(all, [".hidden.txt", "visible.txt"]);
        }
    }

    #[test]
    fn replacing_directory_with_file_excludes_old_children_across_updates() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("item");
        let catalog = catalog(vec![
            SearchCandidate::new("item".into(), EntryKind::Dir, false),
            file("item/child.txt"),
        ]);
        std::fs::write(&path, b"replacement").unwrap();
        let paths = BTreeSet::from([path]);
        for _ in 0..2 {
            catalog.update_overlay(root.path(), &paths);
            assert!(searched(&catalog, "child", true).is_empty());
            assert_eq!(searched(&catalog, "under:.", true)[0].display, "item");
        }
    }

    #[test]
    fn deleting_directory_tombstones_overlay_added_descendants() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("X")).unwrap();
        std::fs::write(root.path().join("X/a"), b"x").unwrap();
        let catalog = catalog(vec![
            SearchCandidate::new("X".to_owned(), EntryKind::Dir, false),
            file("X/sealed"),
            file("XY/kept"),
        ]);
        catalog.update_overlay(
            root.path(),
            &[root.path().join("X"), root.path().join("X/a")]
                .into_iter()
                .collect(),
        );
        for query in ["under:.", "path:X"] {
            let mut visible = searched(&catalog, query, true)
                .into_iter()
                .map(|hit| hit.display)
                .collect::<Vec<_>>();
            visible.sort();
            assert_eq!(visible, ["X", "X/a", "X/sealed", "XY/kept"]);
        }

        std::fs::remove_dir_all(root.path().join("X")).unwrap();
        catalog.update_overlay(root.path(), &[root.path().join("X")].into_iter().collect());

        for query in ["under:.", "path:X"] {
            let hits = searched(&catalog, query, true);
            assert_eq!(hits.len(), 1);
            assert_eq!(hits[0].display, "XY/kept");
        }
    }

    #[test]
    fn cancelled_search_returns_no_results() {
        let catalog = catalog(vec![file("item.txt")]);
        let request = SearchRequest {
            generation: 7,
            pane_id: PaneId::new(1),
            request_id: 1,
            query: "item".to_owned(),
            include_hidden: true,
            catalog: Arc::clone(&catalog),
        };
        let mut matcher = Matcher::new(Config::DEFAULT.match_paths());
        assert!(
            run_search(
                &request,
                &Query::parse(&request.query).unwrap(),
                &mut matcher,
                || true,
                |_| { Some(FileIdentity { volume: 0, file: 0 }) }
            )
            .is_none()
        );
    }

    #[test]
    fn superseded_search_aborts_mid_scan_for_chunks_and_overlay() {
        for query in ["under:.", "item"] {
            for overlay_only in [false, true] {
                let candidates = (0..1_024)
                    .map(|index| {
                        SearchCandidate::new(format!("item-{index:04}.txt"), EntryKind::File, true)
                    })
                    .collect::<Vec<_>>();
                let catalog = if overlay_only {
                    let catalog = catalog(Vec::new());
                    {
                        let mut overlay = catalog.overlay.lock().unwrap();
                        let overlay = Arc::make_mut(&mut overlay);
                        for candidate in candidates {
                            overlay.order.push(candidate.display.clone());
                            overlay
                                .entries
                                .insert(candidate.display.clone(), Some(candidate));
                        }
                    }
                    catalog
                } else {
                    catalog(candidates)
                };
                let request = SearchRequest {
                    generation: 7,
                    pane_id: PaneId::new(1),
                    request_id: 1,
                    query: query.to_owned(),
                    include_hidden: false,
                    catalog: Arc::clone(&catalog),
                };
                let generation = AtomicU64::new(request.generation);
                let mut matcher = Matcher::new(Config::DEFAULT.match_paths());
                let scan_checks = std::sync::atomic::AtomicUsize::new(0);
                let result = run_search(
                    &request,
                    &Query::parse(&request.query).unwrap(),
                    &mut matcher,
                    || {
                        let checks = scan_checks.fetch_add(1, Ordering::Relaxed) + 1;
                        if checks == 32 {
                            generation.fetch_add(1, Ordering::AcqRel);
                        }
                        generation.load(Ordering::Acquire) != request.generation
                    },
                    |candidate| candidate.identity.clone(),
                );

                assert!(result.is_none(), "query={query:?}, overlay={overlay_only}");
                assert_eq!(
                    scan_checks.load(Ordering::Relaxed),
                    32,
                    "cancel must stop a partially scanned catalog"
                );
                assert!(scan_checks.load(Ordering::Relaxed) < 1_024);
            }
        }
    }

    #[test]
    fn search_worker_latest_query_wins() {
        let gauge = Arc::new(QueueGauge::new());
        let (tx, rx) = mpsc::channel();
        let worker = PickerSearchWorker::new(CountingSender::new(tx, gauge)).unwrap();
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("item-49999.txt"), b"x").unwrap();
        let mut catalog = catalog(
            (0..50_000)
                .map(|index| {
                    SearchCandidate::new(format!("item-{index:05}.txt"), EntryKind::File, false)
                })
                .collect(),
        );
        Arc::get_mut(&mut catalog).unwrap().root = Arc::from(root.path());
        worker.request(
            PaneId::new(1),
            1,
            "item".to_owned(),
            false,
            Arc::clone(&catalog),
        );
        worker.request(PaneId::new(1), 2, "49999".to_owned(), false, catalog);
        let event = rx.recv_timeout(Duration::from_secs(2)).unwrap();
        let GuiEvent::PickerResults {
            request_id,
            query,
            results,
            ..
        } = event
        else {
            panic!("unexpected event");
        };
        assert_eq!(query, "49999");
        assert_eq!(request_id, 2);
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].display, "item-49999.txt");
        assert!(rx.recv_timeout(Duration::from_millis(50)).is_err());
    }

    #[cfg(windows)]
    #[test]
    fn worker_shows_stale_snapshot_identity_but_rejects_it_on_selection() {
        let (tx, rx) = mpsc::channel();
        let worker =
            PickerSearchWorker::new(CountingSender::new(tx, Arc::new(QueueGauge::new()))).unwrap();
        let root = tempfile::tempdir().unwrap();
        let live_path = root.path().join("live-item.txt");
        let stale_path = root.path().join("stale-item.txt");
        std::fs::write(&live_path, b"live").unwrap();
        std::fs::write(&stale_path, b"stale").unwrap();
        let source = Arc::new(SearchCatalog::new(root.path()));
        assert!(source.readable());
        fyler_fsops::catalog::build_catalog(
            root.path(),
            &source.cancel,
            |batch| source.append_build_batch(batch),
            |_| {},
        )
        .unwrap()
        .unwrap();
        source.complete.store(true, Ordering::Release);
        std::fs::remove_file(&stale_path).unwrap();

        worker.request(PaneId::new(1), 1, "item".into(), false, source.clone());
        let event = rx.recv_timeout(Duration::from_secs(2)).unwrap();
        let GuiEvent::PickerResults { results, .. } = event else {
            panic!("unexpected event");
        };
        let live = results
            .iter()
            .find(|hit| hit.display == "live-item.txt")
            .unwrap();
        let stale = results
            .iter()
            .find(|hit| hit.display == "stale-item.txt")
            .unwrap();
        assert_eq!(results.len(), 2);
        assert!(
            source
                .check_selection(
                    &stale.target.root,
                    "stale-item.txt",
                    stale.target.kind,
                    false,
                    "item",
                )
                .is_none()
        );
        assert_eq!(
            source
                .check_selection(
                    &live.target.root,
                    "live-item.txt",
                    live.target.kind,
                    false,
                    "item",
                )
                .as_ref(),
            Some(&live.target.identity)
        );
        let replacement = root.path().join("replacement.txt");
        std::fs::write(&replacement, b"replacement").unwrap();
        std::fs::remove_file(&live_path).unwrap();
        std::fs::rename(&replacement, &live_path).unwrap();
        assert_ne!(
            source
                .check_selection(
                    &live.target.root,
                    "live-item.txt",
                    live.target.kind,
                    false,
                    "item",
                )
                .unwrap(),
            live.target.identity.clone()
        );
    }

    #[test]
    fn stale_snapshot_row_is_shown_but_rejected_when_selected() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("stale.txt");
        std::fs::write(&path, b"snapshot entry").unwrap();
        let candidate = fyler_fsops::catalog::candidate_for_path(root.path(), &path)
            .unwrap()
            .unwrap();
        let identity = candidate.identity.clone().unwrap();
        let mut source = catalog(vec![candidate]);
        Arc::get_mut(&mut source).unwrap().root = Arc::from(root.path());
        std::fs::remove_file(&path).unwrap();

        let hits = searched(&source, "stale", true);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].target.identity, identity);
        assert!(
            source
                .check_selection(
                    &hits[0].target.root,
                    "stale.txt",
                    hits[0].target.kind,
                    true,
                    "stale",
                )
                .is_none()
        );
    }

    #[test]
    fn workspace_queries_keep_equal_names_distinct_and_exclude_closed_roots() {
        let (tx, rx) = mpsc::channel();
        let worker =
            PickerSearchWorker::new(CountingSender::new(tx, Arc::new(QueueGauge::new()))).unwrap();
        let (events, _) = mpsc::channel();
        let mut service =
            CatalogService::new(CountingSender::new(events, Arc::new(QueueGauge::new())));
        let dirs = [tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()];
        let mut sources = vec![];
        for (n, dir) in dirs.iter().enumerate() {
            let root = dir.path().to_owned();
            std::fs::write(root.join("same.txt"), b"test").unwrap();
            let entry = fyler_fsops::catalog::candidate_for_path(&root, &root.join("same.txt"))
                .unwrap()
                .unwrap();
            let mut source = catalog(vec![entry]);
            Arc::get_mut(&mut source).unwrap().root = Arc::from(root.as_path());
            let key = RootKey {
                identity: fyler_fsops::catalog::current_root_identity(&root).unwrap(),
                path: root,
            };
            service
                .pane_roots
                .insert(PaneId::new(n as u64 + 1), key.clone());
            service.catalogs.insert(key, source.clone());
            sources.push(source);
        }
        let mut picker = ActivePicker {
            pane_id: PaneId::new(1),
            request_id: Some(11),
            root: dirs[0].path().into(),
            query: "same".into(),
            include_hidden: false,
            other_roots: vec![(PaneId::new(2), dirs[1].path().into(), true)],
        };
        assert_eq!(picker.owner(dirs[1].path()), None);
        picker.refresh(&service, &worker);
        let receive = || match rx.recv_timeout(Duration::from_secs(3)).unwrap() {
            GuiEvent::PickerResults {
                results,
                indexed_count,
                query,
                ..
            } => {
                assert_eq!(indexed_count, results.len());
                (query, results)
            }
            _ => panic!("unexpected event"),
        };
        assert_eq!(receive().1[0].display, "same.txt");
        picker.query = "workspace: path:same".into();
        picker.request_id = Some(12);
        assert_eq!(picker.owner(dirs[1].path()), Some((PaneId::new(2), true)));
        picker.refresh(&service, &worker);
        assert_eq!(receive().1.len(), 1);
        let (query, hits) = receive();
        assert_eq!(query, picker.query);
        assert_eq!(hits.len(), 2);
        for (hit, dir) in hits.iter().zip(&dirs) {
            assert_eq!(
                hit.display,
                dir.path().join("same.txt").display().to_string()
            );
            assert_eq!(hit.target.path.to_string(), "same.txt");
        }
        let hit = &hits[1].target;
        assert_eq!(
            sources[1].check_selection(
                &hit.root,
                "same.txt",
                hit.kind,
                true,
                "workspace: path:same"
            ),
            Some(hit.identity.clone())
        );
        let replacement = SearchCatalog::new(&hit.root);
        assert!(
            replacement
                .check_selection(
                    &hit.root,
                    "same.txt",
                    hit.kind,
                    true,
                    "workspace: path:same"
                )
                .is_none()
        );
        service.remove_pane(PaneId::new(2));
        assert!(
            sources[1]
                .check_selection(
                    &hit.root,
                    "same.txt",
                    hit.kind,
                    true,
                    "workspace: path:same"
                )
                .is_none()
        );
        picker.request_id = Some(13);
        picker.refresh(&service, &worker);
        let hits = receive().1;
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].target.root.as_ref(), dirs[0].path());
    }
}
